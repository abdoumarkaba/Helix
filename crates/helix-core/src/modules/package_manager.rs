#![allow(clippy::pedantic)]

//! Package manager detection and abstraction layer.
//!
//! Provides a trait-based abstraction over various Linux distro package managers
//! (apt, dnf, pacman, zypper) and detection logic to identify the available manager.

use crate::models::errors::PlayError;
use crate::modules::detection::CommandRunner;

fn running_as_root() -> bool {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| s.lines().find(|l| l.starts_with("Uid:")).map(|l| l.to_owned()))
        .and_then(|l| l.split_whitespace().nth(1).map(|u| u == "0"))
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Package-manager abstraction
// ---------------------------------------------------------------------------

/// Capability that can be mapped to a package name per distro.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Capability {
    GameMode,
    MangoHud,
    Vulkan,
    VulkanTools,
    WineBase,
    CabExtract,
    GpuDriverNvidia,
    GpuDriverMesa,
    VulkanLoader,
    VulkanIcdMesa,
    VulkanIcdNvidia,
    LinuxFirmware,
    Wine32,
    VulkanLoader32,
    Tar,
    Zstd,
    Curl,
    LinuxTools,
    Tuned,
}

/// Trait for distro package managers.
pub trait PackageManager: Send + Sync {
    fn prepare_multiarch(&self) -> Result<(), PlayError> {
        Ok(())
    }
    fn name(&self) -> &'static str;
    fn is_installed(&self, package: &str) -> bool;
    fn install(&self, packages: &[&str]) -> Result<(), PlayError>;
    fn package_for(&self, capability: Capability) -> Option<&'static str>;
}

macro_rules! pm_struct {
    ($name:ident) => {
        pub struct $name {
            runner: Box<dyn CommandRunner>,
        }
        impl $name {
            pub fn new(runner: Box<dyn CommandRunner>) -> Self {
                Self { runner }
            }
        }
        impl Default for $name {
            fn default() -> Self {
                Self { runner: Box::new(crate::modules::detection::RealCommandRunner) }
            }
        }
    };
}

pm_struct!(AptPm);
pm_struct!(DnfPm);
pm_struct!(PacmanPm);
pm_struct!(ZypperPm);

impl PackageManager for AptPm {
    fn prepare_multiarch(&self) -> Result<(), PlayError> {
        let _ = if running_as_root() {
            self.runner.run_command("dpkg", &["--add-architecture", "i386"])
        } else {
            self.runner.run_command("sudo", &["dpkg", "--add-architecture", "i386"])
        };
        let output = if running_as_root() {
            self.runner.run_command("apt-get", &["update"])
        } else {
            self.runner.run_command("sudo", &["apt-get", "update"])
        };
        match output {
            Ok(_) => Ok(()),
            Err(e) => Err(PlayError::PackageInstall {
                pm: "apt".into(),
                package: "multiarch".into(),
                stderr: e,
            }),
        }
    }
    fn name(&self) -> &'static str {
        "apt"
    }
    fn is_installed(&self, package: &str) -> bool {
        if self.runner.run_command("dpkg", &["-s", package]).is_ok() {
            return true;
        }
        match package {
            "wine64" | "wine32" | "wine" => self.runner.run_command("wine", &["--version"]).is_ok(),
            "libvulkan1:i386" | "vulkan-loader.i686" => {
                self.runner.run_command("vulkaninfo", &["--summary"]).is_ok()
            },
            "mangohud" => self.runner.run_command("mangohud", &["--version"]).is_ok(),
            "tar" => self.runner.run_command("tar", &["--version"]).is_ok(),
            "zstd" => self.runner.run_command("zstd", &["--version"]).is_ok(),
            "curl" => self.runner.run_command("curl", &["--version"]).is_ok(),
            "gamemode" => {
                self.runner.run_command("gamemoderun", &[]).is_ok()
                    || self.runner.run_command("gamemode", &["--version"]).is_ok()
            },
            _ => false,
        }
    }
    fn install(&self, packages: &[&str]) -> Result<(), PlayError> {
        let (program, base_args): (&str, Vec<&str>) = if running_as_root() {
            ("apt-get", vec!["install", "-y"])
        } else {
            ("sudo", vec!["apt-get", "install", "-y"])
        };
        let mut full_args = base_args;
        full_args.extend_from_slice(packages);
        match self.runner.run_command(program, &full_args) {
            Ok(_) => Ok(()),
            Err(e) => Err(PlayError::PackageInstall {
                pm: "apt".into(),
                package: packages.join(", "),
                stderr: e,
            }),
        }
    }
    fn package_for(&self, cap: Capability) -> Option<&'static str> {
        match cap {
            Capability::GameMode => Some("gamemode"),
            Capability::MangoHud => Some("mangohud"),
            Capability::Vulkan => Some("libvulkan1"),
            Capability::VulkanTools => Some("vulkan-tools"),
            Capability::WineBase => Some("wine64"),
            Capability::CabExtract => Some("cabextract"),
            Capability::GpuDriverNvidia => Some("nvidia-driver"),
            Capability::GpuDriverMesa => Some("mesa-vulkan-drivers"),
            Capability::VulkanLoader => Some("libvulkan1"),
            Capability::VulkanIcdMesa => Some("mesa-vulkan-drivers"),
            Capability::VulkanIcdNvidia => Some("nvidia-vulkan-icd"),
            Capability::LinuxFirmware => Some("linux-firmware"),
            Capability::Wine32 => Some("wine32"),
            Capability::VulkanLoader32 => Some("libvulkan1:i386"),
            Capability::Tar => Some("tar"),
            Capability::Zstd => Some("zstd"),
            Capability::Curl => Some("curl"),
            Capability::LinuxTools => Some("linux-tools"),
            Capability::Tuned => Some("tuned"),
        }
    }
}

impl PackageManager for DnfPm {
    fn name(&self) -> &'static str {
        "dnf"
    }
    fn is_installed(&self, package: &str) -> bool {
        if self.runner.run_command("rpm", &["-q", package]).is_ok() {
            return true;
        }
        match package {
            "wine" => self.runner.run_command("wine", &["--version"]).is_ok(),
            "vulkan-loader.i686" => self.runner.run_command("vulkaninfo", &["--summary"]).is_ok(),
            "mangohud" => self.runner.run_command("mangohud", &["--version"]).is_ok(),
            "tar" => self.runner.run_command("tar", &["--version"]).is_ok(),
            "zstd" => self.runner.run_command("zstd", &["--version"]).is_ok(),
            "curl" => self.runner.run_command("curl", &["--version"]).is_ok(),
            "gamemode" => {
                self.runner.run_command("gamemoderun", &[]).is_ok()
                    || self.runner.run_command("gamemode", &["--version"]).is_ok()
            },
            _ => false,
        }
    }
    fn install(&self, packages: &[&str]) -> Result<(), PlayError> {
        let (program, base_args): (&str, Vec<&str>) = if running_as_root() {
            ("dnf", vec!["install", "-y"])
        } else {
            ("sudo", vec!["dnf", "install", "-y"])
        };
        let mut full_args = base_args;
        full_args.extend_from_slice(packages);
        match self.runner.run_command(program, &full_args) {
            Ok(_) => Ok(()),
            Err(e) => Err(PlayError::PackageInstall {
                pm: "dnf".into(),
                package: packages.join(", "),
                stderr: e,
            }),
        }
    }
    fn package_for(&self, cap: Capability) -> Option<&'static str> {
        match cap {
            Capability::GameMode => Some("gamemode"),
            Capability::MangoHud => Some("mangohud"),
            Capability::Vulkan => Some("vulkan-loader"),
            Capability::VulkanTools => Some("vulkan-tools"),
            Capability::WineBase => Some("wine"),
            Capability::CabExtract => Some("cabextract"),
            Capability::GpuDriverNvidia => Some("akmod-nvidia"),
            Capability::GpuDriverMesa => Some("mesa-vulkan-drivers"),
            Capability::VulkanLoader => Some("vulkan-loader"),
            Capability::VulkanIcdMesa => Some("mesa-vulkan-drivers"),
            Capability::VulkanIcdNvidia => Some("nvidia-vulkan"),
            Capability::LinuxFirmware => Some("linux-firmware"),
            Capability::Wine32 => Some("wine"),
            Capability::VulkanLoader32 => Some("vulkan-loader.i686"),
            Capability::Tar => Some("tar"),
            Capability::Zstd => Some("zstd"),
            Capability::Curl => Some("curl"),
            Capability::LinuxTools => Some("linux-tools"),
            Capability::Tuned => Some("tuned"),
        }
    }
}

impl PackageManager for PacmanPm {
    fn name(&self) -> &'static str {
        "pacman"
    }
    fn is_installed(&self, package: &str) -> bool {
        if self.runner.run_command("pacman", &["-Q", package]).is_ok() {
            return true;
        }
        match package {
            "wine" => self.runner.run_command("wine", &["--version"]).is_ok(),
            "lib32-vulkan-icd-loader" => {
                self.runner.run_command("vulkaninfo", &["--summary"]).is_ok()
            },
            "lib32-glibc" => self.runner.run_command("wine", &["--version"]).is_ok(),
            "mangohud" => self.runner.run_command("mangohud", &["--version"]).is_ok(),
            "tar" => self.runner.run_command("tar", &["--version"]).is_ok(),
            "zstd" => self.runner.run_command("zstd", &["--version"]).is_ok(),
            "curl" => self.runner.run_command("curl", &["--version"]).is_ok(),
            "gamemode" => {
                self.runner.run_command("gamemoderun", &[]).is_ok()
                    || self.runner.run_command("gamemode", &["--version"]).is_ok()
            },
            _ => false,
        }
    }
    fn install(&self, packages: &[&str]) -> Result<(), PlayError> {
        let (program, base_args): (&str, Vec<&str>) = if running_as_root() {
            ("pacman", vec!["-S", "--noconfirm"])
        } else {
            ("sudo", vec!["pacman", "-S", "--noconfirm"])
        };
        let mut full_args = base_args;
        full_args.extend_from_slice(packages);
        match self.runner.run_command(program, &full_args) {
            Ok(_) => Ok(()),
            Err(e) => Err(PlayError::PackageInstall {
                pm: "pacman".into(),
                package: packages.join(", "),
                stderr: e,
            }),
        }
    }
    fn package_for(&self, cap: Capability) -> Option<&'static str> {
        match cap {
            Capability::GameMode => Some("gamemode"),
            Capability::MangoHud => Some("mangohud"),
            Capability::Vulkan => Some("vulkan-validation-layers"),
            Capability::VulkanTools => Some("vulkan-tools"),
            Capability::WineBase => Some("wine"),
            Capability::CabExtract => Some("cabextract"),
            Capability::GpuDriverNvidia => Some("nvidia"),
            Capability::GpuDriverMesa => Some("mesa"),
            Capability::VulkanLoader => Some("vulkan-icd-loader"),
            Capability::VulkanIcdMesa => Some("mesa"),
            Capability::VulkanIcdNvidia => Some("nvidia-utils"),
            Capability::LinuxFirmware => Some("linux-firmware"),
            Capability::Wine32 => Some("lib32-glibc"),
            Capability::VulkanLoader32 => Some("lib32-vulkan-icd-loader"),
            Capability::Tar => Some("tar"),
            Capability::Zstd => Some("zstd"),
            Capability::Curl => Some("curl"),
            Capability::LinuxTools => Some("linux-tools"),
            Capability::Tuned => Some("tuned"),
        }
    }
}

impl PackageManager for ZypperPm {
    fn name(&self) -> &'static str {
        "zypper"
    }
    fn is_installed(&self, package: &str) -> bool {
        if self.runner.run_command("rpm", &["-q", package]).is_ok() {
            return true;
        }
        match package {
            "wine" => self.runner.run_command("wine", &["--version"]).is_ok(),
            "libvulkan1-32bit" => self.runner.run_command("vulkaninfo", &["--summary"]).is_ok(),
            "wine-32bit" => self.runner.run_command("wine", &["--version"]).is_ok(),
            "mangohud" => self.runner.run_command("mangohud", &["--version"]).is_ok(),
            "tar" => self.runner.run_command("tar", &["--version"]).is_ok(),
            "zstd" => self.runner.run_command("zstd", &["--version"]).is_ok(),
            "curl" => self.runner.run_command("curl", &["--version"]).is_ok(),
            "gamemode" => {
                self.runner.run_command("gamemoderun", &[]).is_ok()
                    || self.runner.run_command("gamemode", &["--version"]).is_ok()
            },
            _ => false,
        }
    }
    fn install(&self, packages: &[&str]) -> Result<(), PlayError> {
        let (program, base_args): (&str, Vec<&str>) = if running_as_root() {
            ("zypper", vec!["install", "-y"])
        } else {
            ("sudo", vec!["zypper", "install", "-y"])
        };
        let mut full_args = base_args;
        full_args.extend_from_slice(packages);
        match self.runner.run_command(program, &full_args) {
            Ok(_) => Ok(()),
            Err(e) => Err(PlayError::PackageInstall {
                pm: "zypper".into(),
                package: packages.join(", "),
                stderr: e,
            }),
        }
    }
    fn package_for(&self, cap: Capability) -> Option<&'static str> {
        match cap {
            Capability::GameMode => Some("gamemode"),
            Capability::MangoHud => Some("mangohud"),
            Capability::Vulkan => Some("vulkan-loader"),
            Capability::VulkanTools => Some("vulkan-tools"),
            Capability::WineBase => Some("wine"),
            Capability::CabExtract => Some("cabextract"),
            Capability::GpuDriverNvidia => Some("nvidia-driver"),
            Capability::GpuDriverMesa => Some("Mesa"),
            Capability::VulkanLoader => Some("libvulkan1"),
            Capability::VulkanIcdMesa => Some("Mesa"),
            Capability::VulkanIcdNvidia => Some("nvidia-gl"),
            Capability::LinuxFirmware => Some("kernel-firmware"),
            Capability::Wine32 => Some("wine-32bit"),
            Capability::VulkanLoader32 => Some("libvulkan1-32bit"),
            Capability::Tar => Some("tar"),
            Capability::Zstd => Some("zstd"),
            Capability::Curl => Some("curl"),
            Capability::LinuxTools => Some("linux-tools"),
            Capability::Tuned => Some("tuned"),
        }
    }
}

pub fn detect_package_manager(
    cmd_runner: &dyn crate::modules::detection::CommandRunner,
) -> Result<Box<dyn PackageManager>, PlayError> {
    if cmd_runner.run_command("apt", &["--version"]).map(|_| true).unwrap_or(false) {
        return Ok(Box::new(AptPm::new(cmd_runner.clone_boxed())));
    }
    if cmd_runner.run_command("dnf", &["--version"]).map(|_| true).unwrap_or(false) {
        return Ok(Box::new(DnfPm::new(cmd_runner.clone_boxed())));
    }
    if cmd_runner.run_command("pacman", &["--version"]).map(|_| true).unwrap_or(false) {
        return Ok(Box::new(PacmanPm::new(cmd_runner.clone_boxed())));
    }
    if cmd_runner.run_command("zypper", &["--version"]).map(|_| true).unwrap_or(false) {
        return Ok(Box::new(ZypperPm::new(cmd_runner.clone_boxed())));
    }
    Err(PlayError::UnsupportedDistro { distro: "unknown".into() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::detection::CommandRunner;

    #[derive(Clone)]
    struct MockRunner {
        available: &'static str,
    }

    impl CommandRunner for MockRunner {
        fn run_command(&self, program: &str, _args: &[&str]) -> Result<String, String> {
            if program == self.available {
                Ok(String::new())
            } else {
                Err("not found".to_owned())
            }
        }
        fn clone_boxed(&self) -> Box<dyn CommandRunner> {
            Box::new(self.clone())
        }
    }

    #[test]
    fn pm_names() {
        assert_eq!(AptPm::default().name(), "apt");
        assert_eq!(DnfPm::default().name(), "dnf");
        assert_eq!(PacmanPm::default().name(), "pacman");
        assert_eq!(ZypperPm::default().name(), "zypper");
    }

    #[test]
    fn package_for_all_capabilities() {
        use Capability::*;
        let apt = AptPm::default();
        for cap in [
            GameMode,
            MangoHud,
            Vulkan,
            VulkanTools,
            WineBase,
            CabExtract,
            GpuDriverNvidia,
            GpuDriverMesa,
            VulkanLoader,
            VulkanIcdMesa,
            VulkanIcdNvidia,
            LinuxFirmware,
            Wine32,
            VulkanLoader32,
            Tar,
            Zstd,
            Curl,
            LinuxTools,
            Tuned,
        ] {
            assert!(apt.package_for(cap).is_some());
        }
        let dnf = DnfPm::default();
        for cap in [
            GameMode,
            MangoHud,
            Vulkan,
            VulkanTools,
            WineBase,
            CabExtract,
            GpuDriverNvidia,
            GpuDriverMesa,
            VulkanLoader,
            VulkanIcdMesa,
            VulkanIcdNvidia,
            LinuxFirmware,
            Wine32,
            VulkanLoader32,
            Tar,
            Zstd,
            Curl,
            LinuxTools,
            Tuned,
        ] {
            assert!(dnf.package_for(cap).is_some());
        }
        let pacman = PacmanPm::default();
        for cap in [
            GameMode,
            MangoHud,
            Vulkan,
            VulkanTools,
            WineBase,
            CabExtract,
            GpuDriverNvidia,
            GpuDriverMesa,
            VulkanLoader,
            VulkanIcdMesa,
            VulkanIcdNvidia,
            LinuxFirmware,
            Wine32,
            VulkanLoader32,
            Tar,
            Zstd,
            Curl,
            LinuxTools,
            Tuned,
        ] {
            assert!(pacman.package_for(cap).is_some());
        }
        let zypper = ZypperPm::default();
        for cap in [
            GameMode,
            MangoHud,
            Vulkan,
            VulkanTools,
            WineBase,
            CabExtract,
            GpuDriverNvidia,
            GpuDriverMesa,
            VulkanLoader,
            VulkanIcdMesa,
            VulkanIcdNvidia,
            LinuxFirmware,
            Wine32,
            VulkanLoader32,
            Tar,
            Zstd,
            Curl,
            LinuxTools,
            Tuned,
        ] {
            assert!(zypper.package_for(cap).is_some());
        }
    }

    #[test]
    fn detect_package_manager_apt() {
        let runner = MockRunner { available: "apt" };
        let pm = detect_package_manager(&runner).unwrap();
        assert_eq!(pm.name(), "apt");
    }
    #[test]
    fn detect_package_manager_dnf() {
        let runner = MockRunner { available: "dnf" };
        let pm = detect_package_manager(&runner).unwrap();
        assert_eq!(pm.name(), "dnf");
    }
    #[test]
    fn detect_package_manager_pacman() {
        let runner = MockRunner { available: "pacman" };
        let pm = detect_package_manager(&runner).unwrap();
        assert_eq!(pm.name(), "pacman");
    }
    #[test]
    fn detect_package_manager_zypper() {
        let runner = MockRunner { available: "zypper" };
        let pm = detect_package_manager(&runner).unwrap();
        assert_eq!(pm.name(), "zypper");
    }
    #[test]
    fn detect_package_manager_none() {
        let runner = MockRunner { available: "" };
        assert!(detect_package_manager(&runner).is_err());
    }
}
