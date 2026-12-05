use std::ffi::CStr;
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};

use flate2::read::GzDecoder;
use thiserror::Error;

use crate::logger::Logger;

const LOCKDOWN_PATH: &str = "/sys/kernel/security/lockdown";
const PROC_CONFIG_GZ: &str = "/proc/config.gz";
pub const TRUSTED_MODPROBE_PATHS: [&str; 2] = ["/usr/sbin/modprobe", "/sbin/modprobe"];

#[derive(Debug, Error)]
pub enum PlatformError {
    #[error("root privileges are required (run as root or via systemd/sudo)")]
    NotRoot,

    #[error("bad kernel config: CONFIG_X86_MSR must be built-in (y) or module (m)")]
    MissingMsrSupport,
}

pub fn resolve_trusted_binary(candidates: &[&'static str]) -> Option<&'static str> {
    candidates
        .iter()
        .copied()
        .find(|path| Path::new(path).is_file())
}

pub fn check_kernel(logger: &Logger) -> Result<(), PlatformError> {
    // SAFETY: `geteuid` has no preconditions and always succeeds.
    if unsafe { libc::geteuid() } != 0 {
        return Err(PlatformError::NotRoot);
    }

    if let Ok(lockdown) = fs::read_to_string(LOCKDOWN_PATH)
        && !lockdown.contains("[none]")
    {
        logger.warn("Kernel lockdown is active: MSR and /dev/mem writes will be blocked.");
    }

    let Some(kernel_config) = read_kernel_config() else {
        logger.warn("Unable to obtain and validate kernel config.");
        return Ok(());
    };

    validate_kernel_config_str(&kernel_config, logger)
}

pub fn validate_kernel_config_str(
    kernel_config: &str,
    logger: &Logger,
) -> Result<(), PlatformError> {
    let mut has_devmem = false;
    let mut has_x86_msr = false;

    for line in kernel_config.lines() {
        let trimmed = line.trim();
        if trimmed == "CONFIG_DEVMEM=y" {
            has_devmem = true;
        } else if trimmed == "CONFIG_X86_MSR=y" || trimmed == "CONFIG_X86_MSR=m" {
            has_x86_msr = true;
        }
    }

    if !has_devmem {
        logger.warn("Bad kernel config: you need CONFIG_DEVMEM=y.");
    }
    if !has_x86_msr {
        return Err(PlatformError::MissingMsrSupport);
    }
    Ok(())
}

fn read_kernel_config() -> Option<String> {
    if let Some(release) = kernel_release() {
        let boot_path = format!("/boot/config-{release}");
        if let Ok(content) = fs::read_to_string(&boot_path) {
            return Some(content);
        }
    }

    let proc_gz = Path::new(PROC_CONFIG_GZ);
    if !proc_gz.is_file()
        && let Some(modprobe) = resolve_trusted_binary(&TRUSTED_MODPROBE_PATHS)
    {
        let _ = Command::new(modprobe)
            .arg("configs")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let file = File::open(proc_gz).ok()?;
    let mut decoder = GzDecoder::new(file);
    let mut content = String::new();
    decoder.read_to_string(&mut content).ok()?;
    Some(content)
}

fn kernel_release() -> Option<String> {
    let mut uts: libc::utsname = unsafe { std::mem::zeroed() };
    // SAFETY: `uts` is a valid pointer to initialized memory.
    if unsafe { libc::uname(&mut uts) } != 0 {
        return None;
    }
    // SAFETY: `uname` guarantees NUL-terminated strings inside `uts.release`.
    let cstr = unsafe { CStr::from_ptr(uts.release.as_ptr()) };
    cstr.to_str().ok().map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_kernel_config_lines_strictly() {
        let logger = Logger::new(false, None).expect("logger");
        assert!(validate_kernel_config_str("CONFIG_DEVMEM=y\nCONFIG_X86_MSR=m\n", &logger).is_ok());
        assert!(
            validate_kernel_config_str("# CONFIG_X86_MSR is not set\nCONFIG_DEVMEM=y\n", &logger)
                .is_err()
        );
    }
}
