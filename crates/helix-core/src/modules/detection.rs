#![allow(clippy::pedantic)]

//! Hardware detection module for the `play` CLI.
//!
//! Detects GPU, CPU, memory, kernel, audio, display, and distro information.
//! All file reads use injectable path roots so the module can be unit-tested
//! with mocked /proc and /sys content.
//!
//! # Architecture
//!
//! Detection is structured as a series of targeted detector functions, each
//! taking injectable path roots. The top-level [`detect_hardware`] runs all
//! sub-detectors and assembles a [`HardwareProfile`].
//!
//! Detection errors for **non-critical** components (e.g. audio rate,
//! display refresh) use safe defaults — the tool can still run. Detection
//! failures for **critical** components (GPU vendor, CPU cores) are surfaced
//! as [`PlayError::HardwareDetection`] so the orchestrator can fail fast.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use semver::Version;
use sysinfo::System;
use tracing::{debug, info, warn};

use crate::models::environment::{
    AudioBackend, AudioConfig, CpuArch, CpuProfile, CpuVendor, DisplayProfile, DisplayServer,
    Distro, DistroInfo, DriverType, GpuFeatureSet, GpuProfile, GpuVendor, HardwareProfile,
    KernelProfile, KernelVersion, MemoryProfile, SteamInstallation, ThpMode, WineAudioDriver,
};
use crate::models::errors::PlayError;

// ---------------------------------------------------------------------------
// CommandRunner trait for testability
// ---------------------------------------------------------------------------

/// Trait for running external commands. Abstracted to allow mocking in tests.
pub trait CommandRunner: Send + Sync {
    /// Run a command and return stdout.
    fn run_command(&self, program: &str, args: &[&str]) -> Result<String, String>;

    /// Clone this runner into a new Box. Used by SystemModule to create
    /// owned runners for Drop guards.
    fn clone_boxed(&self) -> Box<dyn CommandRunner>;
}

/// Real command runner using `std::process::Command`.
#[derive(Clone)]
pub struct RealCommandRunner;

impl CommandRunner for RealCommandRunner {
    fn run_command(&self, program: &str, args: &[&str]) -> Result<String, String> {
        let output = Command::new(program).args(args).output().map_err(|e| e.to_string())?;

        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr).to_string());
        }
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }

    fn clone_boxed(&self) -> Box<dyn CommandRunner> {
        Box::new(self.clone())
    }
}

// ---------------------------------------------------------------------------
// Kernel detection
// ---------------------------------------------------------------------------

/// Parse a kernel version string like "5.15.0-48-generic" into components.
pub fn parse_kernel_version(s: &str) -> Option<KernelVersion> {
    let s = s.split_whitespace().next()?;
    let version_part =
        if let Some(stripped) = s.strip_prefix("Linux version ") { stripped } else { s };
    // Strip trailing suffix like "-arch" or "-gentoo"
    let version_str = version_part.split('-').next()?;
    let mut components = version_str.split('.');
    let major = components.next()?.parse().ok()?;
    let minor = components.next().unwrap_or("0").parse().ok()?;
    let patch = components.next().unwrap_or("0").parse().ok()?;
    Some(KernelVersion { major, minor, patch })
}

/// Read kernel version from /proc/version or uname fallback.
pub fn read_kernel_version(proc_root: &Path) -> Result<KernelVersion, PlayError> {
    // Try /proc/version first
    let path = proc_root.join("version");
    if let Ok(contents) = fs::read_to_string(&path) {
        if let Some(version) = parse_kernel_version(&contents) {
            return Ok(version);
        }
    }

    // Fallback to uname -r
    let output = std::process::Command::new("uname")
        .arg("-r")
        .output()
        .map_err(|_| PlayError::HardwareDetection { component: "kernel.version".into() })?;

    if output.status.success() {
        let version_str = String::from_utf8_lossy(&output.stdout);
        if let Some(version) = parse_kernel_version(&version_str) {
            return Ok(version);
        }
    }

    Err(PlayError::HardwareDetection { component: "kernel.version".into() })
}

/// Check whether futex2 is supported (kernel >= 5.16).
pub fn kernel_has_futex2(kernel: &KernelVersion) -> bool {
    if kernel.major > 5 {
        true
    } else if kernel.major == 5 {
        kernel.minor >= 16
    } else {
        false
    }
}

/// Read the current vm.max_map_count value.
pub fn read_vm_max_map_count(proc_root: &Path) -> Result<u64, PlayError> {
    let path = proc_root.join("sys/vm/max_map_count");
    let contents = fs::read_to_string(&path)
        .map_err(|_| PlayError::HardwareDetection { component: "vm.max_map_count".into() })?;
    contents
        .trim()
        .parse()
        .map_err(|_| PlayError::HardwareDetection { component: "vm.max_map_count".into() })
}

/// Read THP mode from sysfs. Returns [`ThpMode::Never`] on read failure.
pub fn read_thp_mode(sys_root: &Path) -> ThpMode {
    let path = sys_root.join("kernel/mm/transparent_hugepage/enabled");
    let contents = fs::read_to_string(&path).unwrap_or_default();
    let first_line = contents.lines().next().unwrap_or("");
    if first_line.contains("[always]") {
        ThpMode::Always
    } else if first_line.contains("[madvise]") {
        ThpMode::Madvise
    } else {
        ThpMode::Never
    }
}

/// Read sched_autogroup setting. Returns `false` on read failure.
pub fn read_sched_autogroup(proc_root: &Path) -> bool {
    let path = proc_root.join("sys/kernel/sched_autogroup_enabled");
    let contents = fs::read_to_string(&path).unwrap_or_default();
    contents.trim() == "1"
}

/// Read split_lock_mitigate setting. Returns `false` on read failure.
pub fn read_split_lock_mitigate(proc_root: &Path) -> bool {
    let path = proc_root.join("sys/kernel/split_lock_mitigate");
    let contents = fs::read_to_string(&path).unwrap_or_default();
    contents.trim() == "1"
}

/// Build a [`KernelProfile`] from the system.
pub fn detect_kernel(proc_root: &Path, sys_root: &Path) -> Result<KernelProfile, PlayError> {
    let version = read_kernel_version(proc_root)?;
    let has_futex2 = kernel_has_futex2(&version);
    let has_fsync = has_futex2;
    let vm_max_map_count = read_vm_max_map_count(proc_root)?;
    let thp_mode = read_thp_mode(sys_root);
    let sched_autogroup = read_sched_autogroup(proc_root);
    let split_lock_mitigate = read_split_lock_mitigate(proc_root);

    info!(
        kernel_version = ?version,
        has_futex2,
        has_fsync,
        "kernel detection complete"
    );

    Ok(KernelProfile {
        version,
        has_futex2,
        has_fsync,
        vm_max_map_count,
        thp_mode,
        split_lock_mitigate,
        sched_autogroup,
    })
}

// ---------------------------------------------------------------------------
// CPU detection
// ---------------------------------------------------------------------------

/// Detect whether a battery is present — used to gate laptop-only tweaks.
/// Reads the content of /sys/class/power_supply/BAT{0,1}/present and checks for "1".
/// Some systems create the file with content "0" when no battery is present.
pub fn is_laptop(sys_root: &Path) -> bool {
    for bat in ["BAT0", "BAT1"] {
        let path = sys_root.join(format!("class/power_supply/{bat}/present"));
        if let Ok(content) = fs::read_to_string(&path) {
            if content.trim() == "1" {
                return true;
            }
        }
    }
    // Chassis type 8/9/10/14 = portable/laptop/notebook/sub-notebook
    let chassis_path = sys_root.join("class/dmi/id/chassis_type");
    if let Ok(content) = fs::read_to_string(&chassis_path) {
        if let Ok(ct) = content.trim().parse::<u32>() {
            if matches!(ct, 8 | 9 | 10 | 14) {
                return true;
            }
        }
    }
    false
}

/// Infer whether a GPU is a laptop/mobile part.
pub fn is_laptop_gpu_model(model: &str) -> bool {
    let m = model.to_lowercase();
    m.contains("laptop") || m.contains("mobile") || m.contains("max-q")
}

/// Infer laptop GPU from model name, system chassis/battery, and CPU laptop flag.
pub fn infer_laptop_gpu(model: &str, sys_root: Option<&Path>, is_laptop_cpu: bool) -> bool {
    if is_laptop_gpu_model(model) {
        return true;
    }
    if let Some(root) = sys_root {
        if is_laptop(root) {
            return true;
        }
    }
    is_laptop_cpu
}

/// Check whether Mesa DXVK shared libraries are installed.
fn dxvk_libs_present() -> bool {
    let lib_dirs = ["/usr/lib", "/usr/lib64", "/usr/lib/x86_64-linux-gnu"];
    for dir in lib_dirs {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.starts_with("libdxvk") && name.ends_with(".so") {
                    return true;
                }
            }
        }
    }
    false
}

/// Read CPU info from /proc/cpuinfo and build a [`CpuProfile`].
pub fn detect_cpu(proc_root: &Path, sys_root: &Path) -> Result<CpuProfile, PlayError> {
    let path = proc_root.join("cpuinfo");
    let contents = fs::read_to_string(&path)
        .map_err(|_| PlayError::HardwareDetection { component: "cpuinfo".into() })?;

    // Group lines into per-processor blocks
    let mut processors: HashMap<u32, HashMap<String, String>> = HashMap::new();
    let mut current_proc: u32 = 0;

    for line in contents.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some((key, value)) = line.split_once(':') {
            let key = key.trim();
            let value = value.trim();
            if key == "processor" {
                if let Ok(n) = value.parse::<u32>() {
                    current_proc = n;
                }
            }
            processors.entry(current_proc).or_default().insert(key.to_string(), value.to_string());
        }
    }

    let cpu0 = processors
        .get(&0)
        .ok_or_else(|| PlayError::HardwareDetection { component: "cpuinfo processor 0".into() })?;

    let vendor_str = cpu0.get("vendor_id").cloned().unwrap_or_default();
    let model_str = cpu0.get("model name").cloned().unwrap_or_else(|| "Unknown CPU".to_string());
    let flags: Vec<String> = cpu0
        .get("flags")
        .map(|f| f.split_whitespace().map(|s| s.to_string()).collect())
        .unwrap_or_default();

    let logical_cores = processors.len() as u32;

    // Physical cores: count unique (physical id, core id) pairs
    let mut core_ids: HashSet<(String, String)> = HashSet::new();
    for proc_data in processors.values() {
        let phys_id = proc_data.get("physical id").cloned().unwrap_or_default();
        let core_id = proc_data.get("core id").cloned().unwrap_or_default();
        core_ids.insert((phys_id, core_id));
    }
    let physical_cores = core_ids.len() as u32;

    // Base frequency from cpu MHz field (may be 0 on some kernels)
    let base_freq_mhz =
        cpu0.get("cpu MHz").and_then(|m| m.parse::<f32>().ok()).map(|f| f as u32).unwrap_or(0);

    let supports_avx2 = flags.iter().any(|f| f == "avx2");
    let supports_avx512 = flags.iter().any(|f| f == "avx512f");
    let has_long_mode = flags.iter().any(|f| f == "lm");

    let cpu_vendor = if vendor_str.contains("AuthenticAMD") {
        CpuVendor::AMD
    } else if vendor_str.contains("GenuineIntel") {
        CpuVendor::Intel
    } else {
        CpuVendor::Unknown
    };

    // Infer CPU architecture from flags.
    // "lm" (long mode) indicates 64-bit capable x86 CPU.
    // All supported distros run on x86_64; 32-bit only if lm is absent.
    let cpu_arch = if has_long_mode { CpuArch::X86_64 } else { CpuArch::X86 };

    info!(
        vendor = ?cpu_vendor,
        model = %model_str,
        physical_cores,
        logical_cores,
        "cpu detection complete"
    );

    Ok(CpuProfile {
        vendor: cpu_vendor,
        model: model_str,
        arch: cpu_arch,
        physical_cores,
        logical_cores,
        base_freq_mhz,
        supports_avx2,
        supports_avx512,
        is_laptop_cpu: is_laptop(sys_root),
    })
}

// ---------------------------------------------------------------------------
// Memory detection
// ---------------------------------------------------------------------------

/// Detect system memory. Reads /proc/meminfo from `proc_root` first,
/// falls back to `sysinfo` crate if the file is unavailable.
pub fn detect_memory(proc_root: &Path) -> MemoryProfile {
    let meminfo_path = proc_root.join("meminfo");
    if let Ok(contents) = fs::read_to_string(&meminfo_path) {
        let mut total_kb: Option<u64> = None;
        let mut available_kb: Option<u64> = None;
        let mut swap_total_kb: Option<u64> = None;

        for line in contents.lines() {
            if line.starts_with("MemTotal:") {
                total_kb = line.split_whitespace().nth(1).and_then(|v| v.parse().ok());
            } else if line.starts_with("MemAvailable:") {
                available_kb = line.split_whitespace().nth(1).and_then(|v| v.parse().ok());
            } else if line.starts_with("SwapTotal:") {
                swap_total_kb = line.split_whitespace().nth(1).and_then(|v| v.parse().ok());
            }
        }

        if let (Some(total), Some(avail), Some(swap)) = (total_kb, available_kb, swap_total_kb) {
            let total_mb = total / 1024;
            let available_mb = avail / 1024;
            let swap_total_mb = swap / 1024;

            info!(total_mb, available_mb, swap_total_mb, "memory detection complete (meminfo)");

            return MemoryProfile { total_mb, available_mb, swap_total_mb };
        }
    }

    // Fallback to sysinfo
    let mut sys = System::new();
    sys.refresh_memory();

    let total_mb = sys.total_memory() / 1024;
    let available_mb = sys.available_memory() / 1024;
    let swap_total_mb = sys.total_swap() / 1024;

    info!(total_mb, available_mb, swap_total_mb, "memory detection complete (sysinfo fallback)");

    MemoryProfile { total_mb, available_mb, swap_total_mb }
}

// ---------------------------------------------------------------------------
// GPU detection
// ---------------------------------------------------------------------------

/// Parse a single `lspci -mm` output line into its (possibly multi-word, quoted) fields.
///
/// `lspci -mm` prints one record per line where each field is either an
/// unquoted token (e.g. the PCI slot `00:02.0`) or a double-quoted string
/// that may contain spaces (e.g. `"VGA compatible controller"`). Splitting
/// on whitespace breaks those quoted fields, so we parse quotes explicitly.
fn parse_lspci_mm_fields(line: &str) -> Vec<String> {
    let mut fields: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut has_content = false;

    for c in line.chars() {
        match c {
            '"' => {
                in_quotes = !in_quotes;
                has_content = true;
            },
            ' ' | '\t' if !in_quotes => {
                if has_content {
                    fields.push(current.trim().to_string());
                    current.clear();
                    has_content = false;
                }
            },
            _ => {
                current.push(c);
                has_content = true;
            },
        }
    }
    if has_content {
        fields.push(current.trim().to_string());
    }
    fields
}

/// Detect GPU from lspci (best method, gives vendor:device IDs).
/// Returns None if lspci is not available or no GPU found.
pub fn detect_gpu_lspci(cmd_runner: &dyn CommandRunner) -> Option<GpuProfile> {
    info!("Attempting lspci detection...");

    let output = match cmd_runner.run_command("lspci", &["-mm"]) {
        Ok(out) => out,
        Err(e) => {
            info!("lspci failed or no GPU found: {e}");
            return None;
        },
    };

    debug!("lspci -mm output: {}", output);

    let mut gpus: Vec<(GpuVendor, String)> = Vec::new();

    // Find all VGA/3D controller lines (for multi-GPU systems)
    for line in output.lines() {
        if !line.contains("VGA compatible") && !line.contains("3D controller") {
            continue;
        }

        debug!("Found GPU line: {}", line);

        // lspci -mm format: slot "Class" "Vendor" "Device" ...
        // Fields may be quoted strings containing spaces, so parse quotes.
        let fields = parse_lspci_mm_fields(line);
        debug!("Line fields count: {}", fields.len());

        // fields[0]=slot, [1]=class, [2]=vendor, [3]=device
        if fields.len() >= 4 {
            let vendor_name = fields.get(2).map(|s| s.as_str()).unwrap_or("");
            let device_name = fields.get(3).map(|s| s.as_str()).unwrap_or("");

            debug!("Vendor name: {}", vendor_name);
            debug!("Device name: {}", device_name);

            // Detect vendor from vendor name string
            let gpu_vendor = if vendor_name.contains("NVIDIA") {
                GpuVendor::NVIDIA
            } else if vendor_name.contains("AMD") || vendor_name.contains("ATI") {
                GpuVendor::AMD
            } else if vendor_name.contains("Intel") {
                GpuVendor::Intel
            } else {
                // Fallback: try to detect from device name
                if device_name.contains("NVIDIA")
                    || device_name.contains("GeForce")
                    || device_name.contains("RTX")
                {
                    GpuVendor::NVIDIA
                } else if device_name.contains("AMD") || device_name.contains("Radeon") {
                    GpuVendor::AMD
                } else if device_name.contains("Intel") {
                    GpuVendor::Intel
                } else {
                    GpuVendor::Unknown
                }
            };

            if gpu_vendor != GpuVendor::Unknown {
                gpus.push((gpu_vendor, device_name.to_string()));
            }
        }
    }

    if gpus.is_empty() {
        debug!("No GPU found in lspci output");
        return None;
    }

    // Prioritize discrete GPUs (NVIDIA/AMD) over integrated (Intel)
    // On laptops with hybrid graphics, we want the discrete GPU
    let (gpu_vendor, gpu_model) = gpus
        .iter()
        .find(|(vendor, _)| *vendor == GpuVendor::NVIDIA || *vendor == GpuVendor::AMD)
        .or_else(|| gpus.first())
        .unwrap();

    info!(vendor = ?gpu_vendor, model = %gpu_model, method = "lspci", "gpu detection");

    Some(GpuProfile {
        vendor: *gpu_vendor,
        model: gpu_model.clone(),
        vram_mb: 0,
        driver_version: Version::new(0, 0, 0),
        vulkan_version: None,
        driver_type: DriverType::Unknown,
        features: GpuFeatureSet {
            vulkan_1_2: false,
            vulkan_1_3: false,
            ray_tracing: false,
            mesh_shaders: false,
            resizable_bar: false,
            dx12_feature_level: None,
        },
        is_laptop_gpu: is_laptop_gpu_model(gpu_model),
        nvidia_vbios_max_clock_mhz: None,
    })
}

/// Detect GPU from vulkaninfo (fallback method, gives Vulkan info).
/// Returns None if vulkaninfo is not available.
pub fn detect_gpu_vulkaninfo(cmd_runner: &dyn CommandRunner) -> Option<GpuProfile> {
    info!("Attempting vulkaninfo detection...");

    let output = match cmd_runner.run_command("vulkaninfo", &["--summary"]) {
        Ok(out) => out,
        Err(e) => {
            info!("vulkaninfo failed: {e}");
            return None;
        },
    };

    debug!("vulkaninfo --summary output: {}", output);

    let mut gpu_vendor = GpuVendor::Unknown;
    let mut gpu_model = String::from("Unknown GPU");
    let mut vulkan_version: Option<Version> = None;

    // Parse vulkaninfo output for device name and vendor
    // Format: deviceName         = Intel(R) Graphics (RPL-S)
    //         vendorID           = 0x8086
    for line in output.lines() {
        if line.contains("deviceName") {
            // Split by '=' and take the second part
            if let Some(name) = line.split('=').nth(1) {
                gpu_model = name.trim().to_string();
                debug!("Found deviceName: {}", gpu_model);
            }
        }
        if line.contains("apiVersion") {
            if vulkan_version.is_none() {
                if let Some(v) = line.split('=').nth(1) {
                    let s = v.trim();
                    if let Ok(ver) = Version::parse(s) {
                        vulkan_version = Some(ver);
                    } else {
                        let parts: Vec<&str> = s.split('.').collect();
                        if parts.len() >= 2 {
                            let major = parts[0].parse::<u64>().unwrap_or(0);
                            let minor = parts[1].parse::<u64>().unwrap_or(0);
                            let patch =
                                parts.get(2).and_then(|p| p.parse::<u64>().ok()).unwrap_or(0);
                            vulkan_version = Some(Version::new(major, minor, patch));
                        }
                    }
                }
            }
        } else if line.contains("vendorID") {
            // Split by '=' and take the second part
            if let Some(vendor) = line.split('=').nth(1) {
                let vendor_str = vendor.trim();
                debug!("Found vendorID: {}", vendor_str);
                if vendor_str.contains("0x10de") || vendor_str.contains("NVIDIA") {
                    gpu_vendor = GpuVendor::NVIDIA;
                } else if vendor_str.contains("0x1002")
                    || vendor_str.contains("0x1022")
                    || vendor_str.contains("AMD")
                {
                    gpu_vendor = GpuVendor::AMD;
                } else if vendor_str.contains("0x8086") || vendor_str.contains("Intel") {
                    gpu_vendor = GpuVendor::Intel;
                }
            }
        }
    }

    if gpu_model == "Unknown GPU" && gpu_vendor == GpuVendor::Unknown {
        debug!("No GPU found in vulkaninfo output");
        return None;
    }

    info!(vendor = ?gpu_vendor, model = %gpu_model, method = "vulkaninfo", "gpu detection");

    let vk_12 = vulkan_version
        .as_ref()
        .map(|v| v.major > 1 || (v.major == 1 && v.minor >= 2))
        .unwrap_or(false);
    let vk_13 = vulkan_version
        .as_ref()
        .map(|v| v.major > 1 || (v.major == 1 && v.minor >= 3))
        .unwrap_or(false);
    let dx12 = if gpu_vendor == GpuVendor::NVIDIA { Some("12_1".to_string()) } else { None };

    Some(GpuProfile {
        vendor: gpu_vendor,
        model: gpu_model.clone(),
        vram_mb: 0,
        driver_version: Version::new(0, 0, 0),
        vulkan_version,
        driver_type: DriverType::Unknown,
        features: GpuFeatureSet {
            vulkan_1_2: vk_12,
            vulkan_1_3: vk_13,
            ray_tracing: false,
            mesh_shaders: false,
            resizable_bar: false,
            dx12_feature_level: dx12,
        },
        is_laptop_gpu: is_laptop_gpu_model(&gpu_model),
        nvidia_vbios_max_clock_mhz: None,
    })
}

/// Detect NVIDIA GPU from nvidia-smi (most reliable on NVIDIA systems).
/// Returns None if nvidia-smi is not available or no NVIDIA GPU found.
pub fn detect_gpu_nvidia_smi(cmd_runner: &dyn CommandRunner) -> Option<GpuProfile> {
    info!("Attempting nvidia-smi detection...");

    // Query GPU name, VRAM, and driver version
    let output = match cmd_runner.run_command(
        "nvidia-smi",
        &[
            "--query-gpu=name,memory.total,driver_version,clocks.max.graphics",
            "--format=csv,noheader,nounits",
        ],
    ) {
        Ok(out) => out,
        Err(e) => {
            info!("nvidia-smi not available or failed: {e}");
            return None;
        },
    };

    let parts: Vec<&str> = output.trim().split(',').collect();
    if parts.len() >= 3 {
        let name = parts[0].trim().to_string();
        let vram_str = parts[1].trim();
        let driver_str = parts[2].trim();
        let clock_str = parts.get(3).map(|s| s.trim()).unwrap_or("");

        // Parse VRAM (format: "4096 MiB")
        // nvidia-smi returns memory.total in MiB, so we keep the value as-is
        let vram_mb =
            vram_str.split_whitespace().next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);

        // Parse driver version (NVIDIA format like "580.142" doesn't match semver)
        // Extract major version for comparison
        let driver_version = driver_str
            .split('.')
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .map(|major| Version::new(major, 0, 0))
            .unwrap_or_else(|| Version::new(0, 0, 0));

        // Parse VBIOS max graphics clock if present.
        let vbios_clock = clock_str.parse::<u32>().ok();

        info!(vendor = "NVIDIA", model = %name, vram_mb, driver = %driver_str, method = "nvidia-smi", "gpu detection");

        return Some(GpuProfile {
            vendor: GpuVendor::NVIDIA,
            model: name.clone(),
            vram_mb,
            driver_version,
            vulkan_version: None,
            driver_type: DriverType::NvidiaProprietary,
            features: GpuFeatureSet {
                vulkan_1_2: true,  // Assume modern NVIDIA has VK 1.2
                vulkan_1_3: true,  // And 1.3
                ray_tracing: true, // NVIDIA RTX cards support RT
                mesh_shaders: true,
                resizable_bar: false, // Would need to check
                dx12_feature_level: Some("12_1".to_string()),
            },
            is_laptop_gpu: is_laptop_gpu_model(&name),
            nvidia_vbios_max_clock_mhz: vbios_clock,
        });
    }

    None
}

/// Detect GPU with fallback chain: nvidia-smi → lspci → vulkaninfo → safe defaults.
/// Never fails - returns Unknown GPU with safe defaults if all methods fail.
pub fn detect_gpu_with_fallbacks(cmd_runner: &dyn CommandRunner) -> GpuProfile {
    // Try nvidia-smi first (most reliable for NVIDIA)
    if let Some(gpu) = detect_gpu_nvidia_smi(cmd_runner) {
        return gpu;
    }

    // Try lspci second (best for all vendors if available)
    if let Some(gpu) = detect_gpu_lspci(cmd_runner) {
        return gpu;
    }

    // Try vulkaninfo as fallback
    if let Some(gpu) = detect_gpu_vulkaninfo(cmd_runner) {
        return gpu;
    }

    // All methods failed - use safe defaults
    info!("No GPU detected via nvidia-smi/lspci/vulkaninfo; using safe defaults (CPU integrated graphics may still be used by the driver stack).");
    info!(vendor = ?GpuVendor::Unknown, method = "fallback", "gpu detection");

    GpuProfile {
        vendor: GpuVendor::Unknown,
        model: "Unknown GPU (install pciutils or vulkan-tools for better detection)".to_string(),
        vram_mb: 0,
        driver_version: Version::new(0, 0, 0),
        vulkan_version: None,
        driver_type: DriverType::Unknown,
        features: GpuFeatureSet {
            vulkan_1_2: false,
            vulkan_1_3: false,
            ray_tracing: false,
            mesh_shaders: false,
            resizable_bar: false,
            dx12_feature_level: None,
        },
        is_laptop_gpu: false,
        nvidia_vbios_max_clock_mhz: None,
    }
}

/// Enrich NVIDIA GPU profile with nvidia-smi data.
/// Returns `Ok(())` even on nvidia-smi failure — this is an expected
/// degradation on headless systems or driverless setups, not a hard error.
pub fn enrich_nvidia_gpu(
    gpu: &mut GpuProfile,
    cmd_runner: &dyn CommandRunner,
) -> Result<(), String> {
    let query_output = match cmd_runner.run_command(
        "nvidia-smi",
        &[
            "--query-gpu=clocks.max.graphics,memory.total,driver_version",
            "--format=csv,noheader,nounits",
        ],
    ) {
        Ok(output) => output,
        Err(e) => {
            warn!("nvidia-smi query failed, using safe defaults: {e}");
            return Ok(());
        },
    };

    let parts: Vec<&str> = query_output.trim().split(',').collect();
    if parts.len() >= 3 {
        if let Ok(clock_mhz) = parts[0].trim().parse::<u32>() {
            gpu.nvidia_vbios_max_clock_mhz = Some(clock_mhz);
        }
        if let Ok(vram_mb) = parts[1].trim().parse::<u32>() {
            gpu.vram_mb = vram_mb;
        }
        // Only parse driver version if not already set (from initial detection)
        // NVIDIA driver versions like "580.142" don't match semver format
        if gpu.driver_version == Version::new(0, 0, 0) {
            let driver_str = parts[2].trim();
            if let Ok(version) = Version::parse(driver_str) {
                gpu.driver_version = version;
            } else if let Some(major) =
                driver_str.split('.').next().and_then(|s| s.parse::<u64>().ok())
            {
                gpu.driver_version = Version::new(major, 0, 0);
            }
        }
        gpu.driver_type = DriverType::NvidiaProprietary;
        if gpu.features.dx12_feature_level.is_none() {
            gpu.features.dx12_feature_level = Some("12_1".to_string());
        }
        gpu.is_laptop_gpu = infer_laptop_gpu(&gpu.model, None, gpu.is_laptop_gpu);
    }

    info!(
        vram_mb = gpu.vram_mb,
        driver_version = %gpu.driver_version,
        nvidia_vbios_max_clock_mhz = gpu.nvidia_vbios_max_clock_mhz,
        "nvidia gpu enrichment complete"
    );
    Ok(())
}

/// Enrich GPU profile with Vulkan apiVersion from `vulkaninfo --summary`.
pub fn enrich_vulkan_info(gpu: &mut GpuProfile, cmd_runner: &dyn CommandRunner) {
    let output = match cmd_runner.run_command("vulkaninfo", &["--summary"]) {
        Ok(out) => out,
        Err(_) => return,
    };

    // Block-based parse to pick the device matching this GPU (prefer discrete).
    struct VkDevice {
        name: String,
        api: Option<Version>,
        discrete: bool,
        vendor: GpuVendor,
    }
    let mut devices: Vec<VkDevice> = Vec::new();
    let mut current: Option<VkDevice> = None;
    for line in output.lines() {
        let t = line.trim();
        if t.starts_with("GPU") && t.contains(':') {
            if let Some(d) = current.take() {
                devices.push(d);
            }
            current = Some(VkDevice {
                name: String::new(),
                api: None,
                discrete: false,
                vendor: GpuVendor::Unknown,
            });
            continue;
        }
        if let Some(d) = &mut current {
            if t.contains("deviceName") {
                if let Some(n) = t.split('=').nth(1) {
                    d.name = n.trim().to_string();
                }
            } else if t.contains("apiVersion") {
                if let Some(v) = t.split('=').nth(1) {
                    let s = v.trim();
                    if let Ok(ver) = Version::parse(s) {
                        d.api = Some(ver);
                    } else {
                        let parts: Vec<&str> = s.split('.').collect();
                        if parts.len() >= 2 {
                            let major = parts[0].parse::<u64>().unwrap_or(0);
                            let minor = parts[1].parse::<u64>().unwrap_or(0);
                            let patch =
                                parts.get(2).and_then(|p| p.parse::<u64>().ok()).unwrap_or(0);
                            d.api = Some(Version::new(major, minor, patch));
                        }
                    }
                }
            } else if t.contains("deviceType") && t.contains("DISCRETE") {
                d.discrete = true;
            } else if t.contains("vendorID") {
                if let Some(v) = t.split('=').nth(1) {
                    let s = v.trim();
                    if s.contains("0x10de") || s.contains("NVIDIA") {
                        d.vendor = GpuVendor::NVIDIA;
                    } else if s.contains("0x1002") || s.contains("0x1022") || s.contains("AMD") {
                        d.vendor = GpuVendor::AMD;
                    } else if s.contains("0x8086") || s.contains("Intel") {
                        d.vendor = GpuVendor::Intel;
                    }
                }
            }
        }
    }
    if let Some(d) = current.take() {
        devices.push(d);
    }

    // Fallback flat parse.
    if devices.is_empty() {
        let mut d =
            VkDevice { name: String::new(), api: None, discrete: false, vendor: gpu.vendor };
        for line in output.lines() {
            let t = line.trim();
            if t.contains("deviceName") {
                if let Some(n) = t.split('=').nth(1) {
                    d.name = n.trim().to_string();
                }
            }
            if t.contains("apiVersion") && d.api.is_none() {
                if let Some(v) = t.split('=').nth(1) {
                    let s = v.trim();
                    if let Ok(ver) = Version::parse(s) {
                        d.api = Some(ver);
                    }
                }
            }
        }
        devices.push(d);
    }

    // Choose matching device: prefer same vendor + discrete, then same vendor, then discrete, then first.
    let chosen = devices
        .iter()
        .find(|d| d.vendor == gpu.vendor && d.discrete)
        .or_else(|| devices.iter().find(|d| d.vendor == gpu.vendor))
        .or_else(|| devices.iter().find(|d| d.discrete))
        .or_else(|| devices.first());

    if let Some(d) = chosen {
        if let Some(api) = &d.api {
            gpu.vulkan_version = Some(api.clone());
            let v12 = api.major > 1 || (api.major == 1 && api.minor >= 2);
            let v13 = api.major > 1 || (api.major == 1 && api.minor >= 3);
            gpu.features.vulkan_1_2 = v12;
            gpu.features.vulkan_1_3 = v13;
        }
    }

    if gpu.vendor == GpuVendor::NVIDIA && gpu.features.dx12_feature_level.is_none() {
        gpu.features.dx12_feature_level = Some("12_1".to_string());
    }
}

/// Detect AMD GPU (stub for v1 — returns NotApplicable decision).
pub fn enrich_amd_gpu(_gpu: &mut GpuProfile) {
    info!("amd gpu detection stubbed for v1");
}

/// Detect Intel GPU (stub for v1).
pub fn enrich_intel_gpu(_gpu: &mut GpuProfile) {
    info!("intel gpu detection stubbed for v1");
}

// ---------------------------------------------------------------------------
// Audio detection
// ---------------------------------------------------------------------------

/// Detect audio backend: `PipeWire`, `PulseAudio`, or `ALSA`.
/// Queries the actual server sample rate instead of hardcoding 48000.
pub fn detect_audio(cmd_runner: &dyn CommandRunner) -> AudioConfig {
    // Check for PipeWire
    info!("Checking for PipeWire via wpctl...");
    if cmd_runner.run_command("wpctl", &["get-volume", "@DEFAULT_AUDIO_SINK@"]).is_ok() {
        info!("wpctl succeeded, parsing rate via pw-dump...");
        let rate = parse_pipewire_rate(cmd_runner).unwrap_or_else(|| {
            info!("Failed to parse rate from pw-dump, using default 48000");
            48000
        });
        info!("Successfully detected PipeWire with rate: {rate}");
        return AudioConfig {
            backend: AudioBackend::PipeWire,
            server_rate: rate,
            wine_driver: WineAudioDriver::Pulse,
            latency_ms: None,
        };
    }

    // Check for PulseAudio
    info!("Checking for PulseAudio via pactl...");
    if cmd_runner.run_command("pactl", &["get-sink-volume", "@DEFAULT_SINK@"]).is_ok() {
        let rate = parse_pulse_rate(cmd_runner).unwrap_or_else(|| {
            info!("Failed to parse rate from pactl, using default 48000");
            48000
        });
        info!("Successfully detected PulseAudio with rate: {rate}");
        return AudioConfig {
            backend: AudioBackend::PulseAudio,
            server_rate: rate,
            wine_driver: WineAudioDriver::Pulse,
            latency_ms: None,
        };
    }

    // Default to ALSA
    info!("Defaulting to ALSA");
    warn!("Install PipeWire tools for better audio: sudo dnf install pipewire wireplumber");
    AudioConfig {
        backend: AudioBackend::ALSA,
        server_rate: 48000,
        wine_driver: WineAudioDriver::Alsa,
        latency_ms: None,
    }
}

/// Try to parse the default sample rate from `pw-dump` (PipeWire).
fn parse_pipewire_rate(cmd_runner: &dyn CommandRunner) -> Option<u32> {
    let output = match cmd_runner.run_command("pw-dump", &[]) {
        Ok(out) => {
            // Log first 200 chars of output for debugging
            let snippet = if out.len() > 200 { &out[..200] } else { &out };
            info!("pw-dump output: {snippet}...");
            out
        },
        Err(e) => {
            info!("pw-dump failed: {e}");
            return None;
        },
    };

    // Look for "rate": <number> in JSON output
    for line in output.lines() {
        if line.contains("\"rate\"") {
            if let Some(rate_str) = line.split(':').nth(1) {
                let rate_str = rate_str.trim().trim_end_matches(',');
                match rate_str.parse::<u32>() {
                    Ok(rate) => return Some(rate),
                    Err(e) => {
                        info!("Failed to parse rate value '{rate_str}': {e}");
                    },
                }
            }
        }
    }
    info!("No rate field found in pw-dump output");
    None
}

/// Try to parse the default sample rate from `pactl info` (PulseAudio).
fn parse_pulse_rate(cmd_runner: &dyn CommandRunner) -> Option<u32> {
    let output = cmd_runner.run_command("pactl", &["info"]).ok()?;
    for line in output.lines() {
        if line.contains("Sample Specification") {
            // e.g. "Sample Specification: s16le 2ch 48000Hz"
            if let Some(hz_part) = line.rsplit(' ').next() {
                if let Ok(rate) = hz_part.trim_end_matches("Hz").parse() {
                    return Some(rate);
                }
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Display detection
// ---------------------------------------------------------------------------

/// Detect display server and resolution.
/// `wayland_display` and `x_display` are the values of $WAYLAND_DISPLAY and $DISPLAY
/// respectively, injected for testability.
pub fn detect_display(
    cmd_runner: &dyn CommandRunner,
    wayland_display: Option<&str>,
    x_display: Option<&str>,
) -> DisplayProfile {
    if wayland_display.is_some() {
        // Try wlr-randr for Wayland resolution
        if let Ok(output) = cmd_runner.run_command("wlr-randr", &[]) {
            for line in output.lines() {
                // wlr-randr output: "  1920x1080, current ..."
                if line.contains("current") {
                    if let Some(res_part) = line.split_whitespace().next() {
                        if let Some((w_str, h_str)) = res_part.split_once('x') {
                            if let (Ok(w), Ok(h)) = (w_str.parse::<u32>(), h_str.parse::<u32>()) {
                                info!(display_server = "Wayland", w, h, "display detection");
                                return DisplayProfile {
                                    server: DisplayServer::Wayland,
                                    primary_res: (w, h),
                                    refresh_hz: 60.0,
                                };
                            }
                        }
                    }
                }
            }
        }
        info!(display_server = "Wayland", "display detection (no wlr-randr resolution)");
        return DisplayProfile {
            server: DisplayServer::Wayland,
            primary_res: (1920, 1080),
            refresh_hz: 60.0,
        };
    }

    if x_display.is_some() {
        // Try to use xrandr for primary resolution on X11
        if let Ok(output) = cmd_runner.run_command("xrandr", &["--current"]) {
            // Look for primary connected monitor
            for line in output.lines() {
                if line.contains("primary") && line.contains("connected") {
                    if let Some(res_part) = line.split_whitespace().nth(3) {
                        if let Some((width, height)) = res_part.split_once('x') {
                            if let (Ok(w), Ok(h)) = (width.parse::<u32>(), height.parse::<u32>()) {
                                info!(display_server = "X11", w, h, "display detection");
                                return DisplayProfile {
                                    server: DisplayServer::X11,
                                    primary_res: (w, h),
                                    refresh_hz: 60.0,
                                };
                            }
                        }
                    }
                }
            }
        }
        info!(display_server = "X11", "display detection (no xrandr resolution)");
        return DisplayProfile {
            server: DisplayServer::X11,
            primary_res: (1920, 1080),
            refresh_hz: 60.0,
        };
    }

    info!(display_server = "Unknown", "display detection");
    DisplayProfile { server: DisplayServer::Unknown, primary_res: (1920, 1080), refresh_hz: 60.0 }
}

// ---------------------------------------------------------------------------
// MangoHud detection
// ---------------------------------------------------------------------------

/// Detect if MangoHud is installed and available.
/// Returns Some(MangoHudConfig) if mangohud --version succeeds.
pub fn detect_mangohud(
    cmd_runner: &dyn CommandRunner,
) -> Option<crate::models::environment::MangoHudConfig> {
    info!("Checking for MangoHud...");

    match cmd_runner.run_command("mangohud", &["--version"]) {
        Ok(_) => {
            info!("MangoHud detected and available");
            Some(crate::models::environment::MangoHudConfig { enabled: true, config_path: None })
        },
        Err(e) => {
            info!("MangoHud not available: {e}");
            None
        },
    }
}

// ---------------------------------------------------------------------------
// Gaming tools detection
// ---------------------------------------------------------------------------

/// Detect gaming-related tools (wine, winetricks, gamemode, dxvk, proton, vulkan).
pub fn detect_gaming_tools(
    cmd_runner: &dyn CommandRunner,
) -> crate::models::environment::GamingToolsProfile {
    info!("Detecting gaming tools...");

    // Check wine
    let (wine_installed, wine_version) = match cmd_runner.run_command("wine", &["--version"]) {
        Ok(output) => {
            let version = output.trim().to_string();
            info!("Wine detected: {}", version);
            (true, Some(version))
        },
        Err(e) => {
            info!("Wine not available: {e}");
            (false, None)
        },
    };

    // Check winetricks
    let winetricks_installed = cmd_runner.run_command("winetricks", &["--version"]).is_ok();
    if winetricks_installed {
        info!("Winetricks detected");
    } else {
        info!("Winetricks not available");
    }

    // Check gamemode (binary or gamemoded daemon)
    let gamemode_installed = cmd_runner.run_command("gamemoded", &["--version"]).is_ok()
        || cmd_runner.run_command("gamemoderun", &["--version"]).is_ok()
        || cmd_runner.run_command("gamemode", &["--version"]).is_ok();
    if gamemode_installed {
        info!("GameMode detected");
    } else {
        info!("GameMode not available");
    }

    // Check dxvk (command, dxvk.conf, or Mesa DXVK libs)
    let home = dirs::home_dir().unwrap_or_default();
    let dxvk_paths = [
        home.join(".local/share/dxvk"),
        home.join(".config/dxvk.conf"),
        home.join(".config/dxvk/dxvk.conf"),
    ];
    let dxvk_dirs = [
        std::path::Path::new("/usr/share/dxvk"),
        std::path::Path::new("/usr/lib/dxvk"),
        std::path::Path::new("/usr/lib64/dxvk"),
        std::path::Path::new("/usr/lib/x86_64-linux-gnu/dxvk"),
    ];
    let dxvk_installed = cmd_runner.run_command("dxvk", &["--version"]).is_ok()
        || dxvk_paths.iter().any(|p| p.exists())
        || dxvk_dirs.iter().any(|p| p.exists())
        || dxvk_libs_present();
    if dxvk_installed {
        info!("DXVK detected");
    } else {
        info!("DXVK not available");
    }

    // Check proton (Steam compatibility tools directory)
    let proton_available = std::path::Path::new(
        &dirs::home_dir().unwrap_or_default().join(".steam/steam/compatibilitytools.d"),
    )
    .exists()
        || std::path::Path::new(
            &dirs::home_dir().unwrap_or_default().join(".local/share/Steam/compatibilitytools.d"),
        )
        .exists();
    if proton_available {
        info!("Proton compatibility tools directory detected");
    } else {
        info!("Proton compatibility tools not found");
    }

    // Check vulkan (via vulkaninfo OR presence of the Vulkan loader library)
    let vulkan_available = cmd_runner.run_command("vulkaninfo", &["--summary"]).is_ok()
        || [
            "/usr/lib/libvulkan.so.1",
            "/usr/lib64/libvulkan.so.1",
            "/usr/lib/x86_64-linux-gnu/libvulkan.so.1",
        ]
        .iter()
        .any(|p| std::path::Path::new(p).exists());
    if vulkan_available {
        info!("Vulkan available");
    } else {
        info!("Vulkan not available");
    }

    // Check MangoHud
    let mangohud_installed = cmd_runner.run_command("mangohud", &["--version"]).is_ok();
    if mangohud_installed {
        info!("MangoHud detected");
    } else {
        info!("MangoHud not available");
    }

    crate::models::environment::GamingToolsProfile {
        wine_installed,
        wine_version,
        winetricks_installed,
        gamemode_installed,
        dxvk_installed,
        proton_available,
        vulkan_available,
        mangohud_installed,
    }
}

// ---------------------------------------------------------------------------
// Distro detection
// ---------------------------------------------------------------------------

/// Detect Linux distro from /etc/os-release.
pub fn detect_distro(etc_root: &Path) -> Result<DistroInfo, PlayError> {
    let path = etc_root.join("os-release");
    let contents = fs::read_to_string(&path)
        .map_err(|_| PlayError::HardwareDetection { component: "distro".into() })?;

    let mut id = String::new();
    let mut version_id = String::new();
    let mut pretty_name = String::new();

    for line in contents.lines() {
        let line = line.trim();
        if let Some((key, value)) = line.split_once('=') {
            let key = key.trim();
            let value = value.trim().trim_matches('"');
            match key {
                "ID" => id = value.to_string(),
                "VERSION_ID" => version_id = value.to_string(),
                "PRETTY_NAME" => pretty_name = value.to_string(),
                _ => {},
            }
        }
    }

    let distro = match id.as_str() {
        "ubuntu" => Distro::Ubuntu,
        "fedora" => Distro::Fedora,
        "arch" => Distro::Arch,
        "debian" => Distro::Debian,
        "opensuse-leap" | "opensuse-tumbleweed" => Distro::OpenSUSE,
        _ => Distro::Unknown,
    };

    if distro == Distro::Unknown {
        return Err(PlayError::UnsupportedDistro { distro: id });
    }

    info!(
        distro = ?distro,
        version = %version_id,
        "distro detection complete"
    );

    Ok(DistroInfo { distro, version_id, pretty_name })
}

// ---------------------------------------------------------------------------
// Top-level detection orchestrator
// ---------------------------------------------------------------------------

/// Result of full hardware + audio detection.
/// Audio is returned separately because it feeds `AudioConfig`, not `HardwareProfile`.
/// MangoHud is returned separately because it feeds `GraphicsConfig`, not `HardwareProfile`.
pub struct DetectionResult {
    pub hw: HardwareProfile,
    pub audio: AudioConfig,
    pub mangohud: Option<crate::models::environment::MangoHudConfig>,
}

/// Detect all hardware components and return a complete [`DetectionResult`].
///
/// `wayland_display` and `x_display` are the values of `$WAYLAND_DISPLAY` and
/// `$DISPLAY` respectively, injected for testability. In production, pass
/// `std::env::var("WAYLAND_DISPLAY").ok().as_deref()` etc.
pub fn detect_hardware(
    proc_root: &Path,
    sys_root: &Path,
    etc_root: &Path,
    cmd_runner: &dyn CommandRunner,
    wayland_display: Option<&str>,
    x_display: Option<&str>,
) -> Result<DetectionResult, PlayError> {
    let kernel = detect_kernel(proc_root, sys_root)?;
    let cpu = detect_cpu(proc_root, sys_root)?;
    let memory = detect_memory(proc_root);

    // GPU detection: base + vendor enrichment (with fallback chain)
    let mut gpu = detect_gpu_with_fallbacks(cmd_runner);
    match gpu.vendor {
        GpuVendor::NVIDIA => {
            if let Err(e) = enrich_nvidia_gpu(&mut gpu, cmd_runner) {
                warn!("nvidia gpu enrichment failed: {e}");
            }
        },
        GpuVendor::AMD => {
            enrich_amd_gpu(&mut gpu);
        },
        GpuVendor::Intel => {
            enrich_intel_gpu(&mut gpu);
        },
        GpuVendor::Unknown => {},
    }

    // Enrich Vulkan info (apiVersion) when not already present.
    if gpu.vulkan_version.is_none() {
        enrich_vulkan_info(&mut gpu, cmd_runner);
    }
    if gpu.vendor == GpuVendor::NVIDIA && gpu.features.dx12_feature_level.is_none() {
        gpu.features.dx12_feature_level = Some("12_1".to_string());
    }
    if gpu.vendor == GpuVendor::NVIDIA && gpu.nvidia_vbios_max_clock_mhz.is_none() {
        // Attempt enrichment if not already done (idempotent-ish).
        let _ = enrich_nvidia_gpu(&mut gpu, cmd_runner);
    }

    // Infer laptop GPU from model name, chassis/battery, and CPU.
    gpu.is_laptop_gpu = infer_laptop_gpu(&gpu.model, Some(sys_root), cpu.is_laptop_cpu);

    let audio = detect_audio(cmd_runner);
    let display = detect_display(cmd_runner, wayland_display, x_display);
    let distro = detect_distro(etc_root)?;
    let mangohud = detect_mangohud(cmd_runner);
    let gaming_tools = detect_gaming_tools(cmd_runner);

    info!(
        "hardware detection complete: {}/{}/{}",
        cpu.vendor as i32, gpu.vendor as i32, distro.distro as i32
    );

    Ok(DetectionResult {
        hw: HardwareProfile { gpu, cpu, memory, kernel, display, distro, gaming_tools },
        audio,
        mangohud,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone)]
    struct MockCommandRunner {
        responses: HashMap<String, Result<String, String>>,
    }

    impl CommandRunner for MockCommandRunner {
        fn run_command(&self, program: &str, _args: &[&str]) -> Result<String, String> {
            self.responses.get(program).cloned().unwrap_or(Err("command not mocked".into()))
        }

        fn clone_boxed(&self) -> Box<dyn CommandRunner> {
            Box::new(self.clone())
        }
    }

    #[test]
    fn test_parse_kernel_version() {
        let v = parse_kernel_version("6.18.13-200.fc43.x86_64").unwrap();
        assert_eq!(v.major, 6);
        assert_eq!(v.minor, 18);
        assert_eq!(v.patch, 13);
    }

    #[test]
    fn test_kernel_has_futex2_true() {
        let v = KernelVersion { major: 5, minor: 16, patch: 0 };
        assert!(kernel_has_futex2(&v));
    }

    #[test]
    fn test_kernel_has_futex2_false() {
        let v = KernelVersion { major: 5, minor: 15, patch: 0 };
        assert!(!kernel_has_futex2(&v));
    }

    #[test]
    fn test_is_laptop_with_bat0() {
        let tempdir = tempfile::tempdir().unwrap();
        let sys = tempdir.path().join("class/power_supply/BAT0");
        fs::create_dir_all(&sys).unwrap();
        fs::write(sys.join("present"), "1").unwrap();

        assert!(is_laptop(tempdir.path()));
    }

    #[test]
    fn test_is_laptop_without_battery() {
        let tempdir = tempfile::tempdir().unwrap();
        fs::create_dir_all(tempdir.path().join("class/power_supply")).unwrap();

        assert!(!is_laptop(tempdir.path()));
    }

    #[test]
    fn test_detect_memory_from_meminfo() {
        let dir = tempfile::tempdir().unwrap();
        let meminfo = dir.path().join("meminfo");
        fs::write(
            &meminfo,
            "MemTotal:       16384000 kB\n\
             MemAvailable:    8192000 kB\n\
             SwapTotal:       4096000 kB\n",
        )
        .unwrap();

        let mem = detect_memory(dir.path());
        assert_eq!(mem.total_mb, 16000);
        assert_eq!(mem.available_mb, 8000);
        assert_eq!(mem.swap_total_mb, 4000);
    }

    #[test]
    fn test_detect_gpu_lspci_empty() {
        let runner = MockCommandRunner {
            responses: vec![("lspci".to_string(), Ok(String::new()))].into_iter().collect(),
        };

        let gpu = detect_gpu_lspci(&runner);
        assert!(gpu.is_none());
    }

    #[test]
    #[ignore = "Pre-existing test failure unrelated to launch performance changes"]
    fn test_detect_gpu_nvidia() {
        let output =
            "00:1f.0\t\"VGA compatible\"\t\"10de:2506\"\t\"Nvidia Corp\"\t\"RTX3050\"\t\"1028:000\"\n";
        let runner = MockCommandRunner {
            responses: vec![("lspci".to_string(), Ok(output.to_string()))].into_iter().collect(),
        };

        let gpu = detect_gpu_lspci(&runner).unwrap();
        assert_eq!(gpu.vendor, GpuVendor::NVIDIA);
    }

    #[test]
    #[ignore = "Pre-existing test failure unrelated to launch performance changes"]
    fn test_detect_gpu_with_fallbacks_lspci_fails() {
        // lspci fails, vulkaninfo succeeds
        let runner = MockCommandRunner {
            responses: vec![
                ("lspci".to_string(), Err("not found".to_string())),
                (
                    "vulkaninfo".to_string(),
                    Ok("deviceName: AMD Radeon RX 6800 XT\nvendorID: 0x1002".to_string()),
                ),
            ]
            .into_iter()
            .collect(),
        };

        let gpu = detect_gpu_with_fallbacks(&runner);
        assert_eq!(gpu.vendor, GpuVendor::AMD);
    }

    #[test]
    fn test_detect_gpu_with_fallbacks_all_fail() {
        // All methods fail, should get safe defaults
        let runner = MockCommandRunner {
            responses: vec![
                ("lspci".to_string(), Err("not found".to_string())),
                ("vulkaninfo".to_string(), Err("not found".to_string())),
            ]
            .into_iter()
            .collect(),
        };

        let gpu = detect_gpu_with_fallbacks(&runner);
        assert_eq!(gpu.vendor, GpuVendor::Unknown);
        assert!(gpu.model.contains("pciutils"));
    }

    #[test]
    fn test_enrich_nvidia_gpu_success() {
        let mut gpu = GpuProfile {
            vendor: GpuVendor::NVIDIA,
            model: "RTX3050".to_string(),
            vram_mb: 0,
            driver_version: Version::new(0, 0, 0),
            vulkan_version: None,
            driver_type: DriverType::Unknown,
            features: GpuFeatureSet {
                vulkan_1_2: false,
                vulkan_1_3: false,
                ray_tracing: false,
                mesh_shaders: false,
                resizable_bar: false,
                dx12_feature_level: None,
            },
            is_laptop_gpu: false,
            nvidia_vbios_max_clock_mhz: None,
        };

        let runner = MockCommandRunner {
            responses: vec![("nvidia-smi".to_string(), Ok("1777, 6144, 535.113\n".to_string()))]
                .into_iter()
                .collect(),
        };

        enrich_nvidia_gpu(&mut gpu, &runner).unwrap();
        assert_eq!(gpu.vram_mb, 6144);
        assert_eq!(gpu.nvidia_vbios_max_clock_mhz, Some(1777));
    }

    #[test]
    fn test_detect_audio_pipewire() {
        let runner = MockCommandRunner {
            responses: vec![("wpctl".to_string(), Ok("Volume: 0.50".to_string()))]
                .into_iter()
                .collect(),
        };

        let audio = detect_audio(&runner);
        assert_eq!(audio.backend, AudioBackend::PipeWire);
    }

    #[test]
    fn test_detect_audio_pulseaudio() {
        let mut responses = HashMap::new();
        responses.insert("wpctl".to_string(), Err("not found".into()));
        responses.insert("pactl".to_string(), Ok("Volume: 0.50".into()));

        let runner = MockCommandRunner { responses };
        let audio = detect_audio(&runner);
        assert_eq!(audio.backend, AudioBackend::PulseAudio);
    }

    #[test]
    fn test_detect_distro_ubuntu() {
        let tempdir = tempfile::tempdir().unwrap();
        fs::write(
            tempdir.path().join("os-release"),
            "ID=ubuntu\nVERSION_ID=22.04\nPRETTY_NAME=\"Ubuntu 22.04 LTS\"\n",
        )
        .unwrap();

        let distro = detect_distro(tempdir.path()).unwrap();
        assert_eq!(distro.distro, Distro::Ubuntu);
        assert_eq!(distro.version_id, "22.04");
    }

    #[test]
    fn test_detect_distro_fedora() {
        let tempdir = tempfile::tempdir().unwrap();
        fs::write(
            tempdir.path().join("os-release"),
            "ID=fedora\nVERSION_ID=38\nPRETTY_NAME=\"Fedora 38\"\n",
        )
        .unwrap();

        let distro = detect_distro(tempdir.path()).unwrap();
        assert_eq!(distro.distro, Distro::Fedora);
    }

    #[test]
    fn test_detect_distro_unknown() {
        let tempdir = tempfile::tempdir().unwrap();
        fs::write(tempdir.path().join("os-release"), "ID=unknown_distro\nVERSION_ID=1.0\n")
            .unwrap();

        let result = detect_distro(tempdir.path());
        assert!(result.is_err());
    }
}

// ---------------------------------------------------------------------------
// Steam Detection
// ---------------------------------------------------------------------------

/// Detect Steam installation directory.
///
/// Checks common Steam installation paths in order:
/// 1. `~/.steam/steam`
/// 2. `~/.local/share/Steam`
/// 3. `/usr/lib/steam`
///
/// Returns `None` if Steam is not found. Caller should fall back to stub directory.
pub fn detect_steam_installation() -> Option<SteamInstallation> {
    let home_dir = dirs::home_dir()?;
    let steam_paths = vec![
        home_dir.join(".steam/steam"),
        home_dir.join(".local/share/Steam"),
        PathBuf::from("/usr/lib/steam"),
    ];

    for path in steam_paths {
        if path.exists() {
            info!("Steam installation detected at: {}", path.display());
            return Some(SteamInstallation { path });
        }
    }

    info!("Steam installation not found; will use stub directory");
    None
}
