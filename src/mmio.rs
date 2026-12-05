use std::fs::{self, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;
use std::process::Command;
use std::ptr::{self, NonNull};

use thiserror::Error;

use crate::cpu::{
    MCHBAR_ENABLE_BIT, MCHBAR_PACKAGE_POWER_LIMIT_OFFSET, MCHBAR_PACKAGE_POWER_LIMIT_SIZE,
    PCI_HOST_BRIDGE_SYSFS_PATH, PCI_VENDOR_ID_INTEL, mchbar_address_mask,
};
use crate::logger::Logger;
use crate::platform::resolve_trusted_binary;

const DEV_MEM_PATH: &str = "/dev/mem";
const PCI_MCHBAR_CONFIG_OFFSET: u64 = 0x48;
const TRUSTED_SETPCI_PATHS: [&str; 3] = ["/usr/bin/setpci", "/usr/sbin/setpci", "/sbin/setpci"];

#[derive(Debug, Error)]
pub enum MmioError {
    #[error("unable to determine system page size")]
    InvalidPageSize,

    #[error("invalid MMIO mapping size {size} at {phys_addr:#x}")]
    InvalidMappingSize { phys_addr: u64, size: usize },

    #[error("physical address {phys_addr:#x} cannot be represented as mmap offset")]
    AddressOutOfRange { phys_addr: u64 },

    #[error("opening {DEV_MEM_PATH}: {0}")]
    OpenDevMem(#[source] io::Error),

    #[error("mapping {DEV_MEM_PATH} at {phys_addr:#x}: {source}")]
    MmapFailed {
        phys_addr: u64,
        #[source]
        source: io::Error,
    },

    #[error("MMIO access at offset {offset} (len {len}) is out of bounds (region size {size})")]
    OutOfBounds {
        offset: usize,
        len: usize,
        size: usize,
    },

    #[error("MMIO access at offset {offset} is not {align}-byte aligned")]
    Unaligned { offset: usize, align: usize },
}

pub trait MmioIo: Send {
    fn read64(&self, offset: usize) -> Result<u64, MmioError>;
    fn write64(&self, offset: usize, value: u64) -> Result<(), MmioError>;
}

pub struct DevMemMmio {
    mapping: NonNull<u8>,
    aligned_size: usize,
    page_offset: usize,
    requested_size: usize,
}

// SAFETY: `DevMemMmio` owns its mmap region exclusively and performs volatile MMIO reads/writes.
unsafe impl Send for DevMemMmio {}

impl DevMemMmio {
    pub fn open(phys_addr: u64, size: usize) -> Result<Self, MmioError> {
        if size == 0 {
            return Err(MmioError::InvalidMappingSize { phys_addr, size });
        }

        // SAFETY: `sysconf(_SC_PAGESIZE)` has no preconditions.
        let raw_page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if raw_page_size <= 0 {
            return Err(MmioError::InvalidPageSize);
        }
        let page_size = raw_page_size as u64;
        let aligned_phys = phys_addr - (phys_addr % page_size);
        let page_offset = usize::try_from(phys_addr - aligned_phys)
            .map_err(|_| MmioError::InvalidMappingSize { phys_addr, size })?;
        let aligned_size = size
            .checked_add(page_offset)
            .filter(|&total| total <= isize::MAX as usize)
            .ok_or(MmioError::InvalidMappingSize { phys_addr, size })?;
        let mmap_offset = libc::off_t::try_from(aligned_phys)
            .map_err(|_| MmioError::AddressOutOfRange { phys_addr })?;

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_SYNC)
            .open(DEV_MEM_PATH)
            .map_err(MmioError::OpenDevMem)?;

        // SAFETY: Valid file descriptor and validated page-aligned offset/size for `/dev/mem` mmap.
        let mapped = unsafe {
            libc::mmap(
                ptr::null_mut(),
                aligned_size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                mmap_offset,
            )
        };
        let mmap_err = if mapped == libc::MAP_FAILED {
            Some(io::Error::last_os_error())
        } else {
            None
        };
        drop(file);

        if let Some(source) = mmap_err {
            return Err(MmioError::MmapFailed { phys_addr, source });
        }

        let mapping = NonNull::new(mapped.cast::<u8>()).ok_or_else(|| MmioError::MmapFailed {
            phys_addr,
            source: io::Error::other("mmap returned null"),
        })?;

        Ok(Self {
            mapping,
            aligned_size,
            page_offset,
            requested_size: size,
        })
    }

    fn ptr_for_u64(&self, offset: usize) -> Result<*mut u64, MmioError> {
        const WIDTH: usize = std::mem::size_of::<u64>();
        let end = offset.checked_add(WIDTH).ok_or(MmioError::OutOfBounds {
            offset,
            len: WIDTH,
            size: self.requested_size,
        })?;
        if end > self.requested_size {
            return Err(MmioError::OutOfBounds {
                offset,
                len: WIDTH,
                size: self.requested_size,
            });
        }
        let adjusted = self
            .page_offset
            .checked_add(offset)
            .ok_or(MmioError::OutOfBounds {
                offset,
                len: WIDTH,
                size: self.requested_size,
            })?;
        if !adjusted.is_multiple_of(WIDTH) {
            return Err(MmioError::Unaligned {
                offset: adjusted,
                align: WIDTH,
            });
        }
        // SAFETY: `adjusted + WIDTH <= self.aligned_size <= isize::MAX` and 8-byte aligned.
        let byte_ptr = unsafe { self.mapping.as_ptr().add(adjusted) };
        Ok(byte_ptr.cast::<u64>())
    }
}

impl MmioIo for DevMemMmio {
    fn read64(&self, offset: usize) -> Result<u64, MmioError> {
        let ptr = self.ptr_for_u64(offset)?;
        // SAFETY: Bounds and alignment checked in `ptr_for_u64`.
        Ok(unsafe { ptr::read_volatile(ptr) })
    }

    fn write64(&self, offset: usize, value: u64) -> Result<(), MmioError> {
        let ptr = self.ptr_for_u64(offset)?;
        // SAFETY: Bounds and alignment checked in `ptr_for_u64`.
        unsafe { ptr::write_volatile(ptr, value) };
        Ok(())
    }
}

impl Drop for DevMemMmio {
    fn drop(&mut self) {
        // SAFETY: `self.mapping` was returned by `mmap` with length `self.aligned_size`.
        unsafe {
            libc::munmap(self.mapping.as_ptr().cast(), self.aligned_size);
        }
    }
}

pub fn open_mchbar_power_limit(logger: &Logger) -> Option<Box<dyn MmioIo>> {
    let base = discover_mchbar_base(logger)?;
    let phys_addr = base + MCHBAR_PACKAGE_POWER_LIMIT_OFFSET;
    let region = match DevMemMmio::open(phys_addr, MCHBAR_PACKAGE_POWER_LIMIT_SIZE) {
        Ok(mmio) => mmio,
        Err(err) => {
            logger.debug(&format!("MCHBAR mmap error: {err}"));
            logger.warn("Unable to open /dev/mem. MMIO package power-limit writes are disabled.");
            logger.warn(
                "Check CONFIG_DEVMEM=y and that kernel lockdown is disabled (CONFIG_IO_STRICT_DEVMEM can also block this region).",
            );
            return None;
        }
    };

    match region.read64(0) {
        Ok(u64::MAX) => {
            logger.warn(&format!(
                "MCHBAR at {phys_addr:#x} returned all-ones (0xffffffffffffffff); disabling MMIO package power-limit writes."
            ));
            None
        }
        Ok(raw) => {
            logger.debug(&format!(
                "MCHBAR PACKAGE_POWER_LIMIT mapped at {phys_addr:#x} (initial={raw:#x})"
            ));
            Some(Box::new(region))
        }
        Err(err) => {
            logger.warn(&format!(
                "Unable to probe MCHBAR at {phys_addr:#x} ({err}); disabling MMIO package power-limit writes."
            ));
            None
        }
    }
}

pub fn discover_mchbar_base(logger: &Logger) -> Option<u64> {
    let Some((vendor_id, device_id)) = read_host_bridge_identity() else {
        logger.warn(
            "Could not identify the PCI host bridge; disabling only MMIO package power-limit writes.",
        );
        return None;
    };

    if vendor_id != PCI_VENDOR_ID_INTEL {
        logger.warn(&format!(
            "PCI host bridge vendor {vendor_id:#06x} is not Intel; disabling only MMIO package power-limit writes."
        ));
        return None;
    }

    let Some(address_mask) = mchbar_address_mask(device_id) else {
        logger.warn(&format!(
            "Unknown Intel PCI host bridge device {device_id:#06x}; disabling only MMIO package power-limit writes."
        ));
        return None;
    };

    if let Some(mchbar) = read_mchbar_from_sysfs_config(logger)
        && let Some(base) = validate_mchbar_value(mchbar, address_mask)
    {
        return Some(base);
    }

    for method in [Some("ecam"), None] {
        let Some(low) = read_mchbar_dword_setpci(method, "48.l", logger) else {
            continue;
        };
        let Some(high) = read_mchbar_dword_setpci(method, "4c.l", logger) else {
            continue;
        };
        let mchbar = u64::from(low) | (u64::from(high) << 32);
        if let Some(base) = validate_mchbar_value(mchbar, address_mask) {
            return Some(base);
        }
    }

    logger.warn(
        "Could not read a valid enabled MCHBAR base via sysfs PCI config or setpci; disabling only MMIO package power-limit writes.",
    );
    None
}

pub const fn validate_mchbar_value(mchbar: u64, address_mask: u64) -> Option<u64> {
    let allowed_mask = address_mask | MCHBAR_ENABLE_BIT;
    if (mchbar & MCHBAR_ENABLE_BIT) == 0 || (mchbar & !allowed_mask) != 0 {
        return None;
    }
    let base = mchbar & address_mask;
    if base == 0 {
        return None;
    }
    Some(base)
}

fn read_host_bridge_identity() -> Option<(u16, u16)> {
    let vendor = read_pci_hex_u16("vendor")?;
    let device = read_pci_hex_u16("device")?;
    Some((vendor, device))
}

fn read_pci_hex_u16(attr: &str) -> Option<u16> {
    let path = Path::new(PCI_HOST_BRIDGE_SYSFS_PATH).join(attr);
    let raw = fs::read_to_string(path).ok()?;
    parse_exact_hex_u16(raw.trim())
}

fn parse_exact_hex_u16(raw: &str) -> Option<u16> {
    let hex = raw.strip_prefix("0x")?;
    if hex.len() != 4 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    u16::from_str_radix(hex, 16).ok()
}

fn parse_exact_hex_u32(raw: &str) -> Option<u32> {
    if raw.len() != 8 || !raw.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(raw, 16).ok()
}

fn read_mchbar_from_sysfs_config(logger: &Logger) -> Option<u64> {
    let path = Path::new(PCI_HOST_BRIDGE_SYSFS_PATH).join("config");
    let file = match fs::File::open(&path) {
        Ok(file) => file,
        Err(err) => {
            logger.debug(&format!("MCHBAR sysfs config open failed: {err}"));
            return None;
        }
    };
    let mut buf = [0u8; 8];
    if let Err(err) = file.read_exact_at(&mut buf, PCI_MCHBAR_CONFIG_OFFSET) {
        logger.debug(&format!("MCHBAR sysfs config read failed: {err}"));
        return None;
    }
    Some(u64::from_le_bytes(buf))
}

fn read_mchbar_dword_setpci(method: Option<&str>, register: &str, logger: &Logger) -> Option<u32> {
    let setpci = resolve_trusted_binary(&TRUSTED_SETPCI_PATHS)?;
    let mut cmd = Command::new(setpci);
    if let Some(access_method) = method {
        cmd.args(["-A", access_method]);
    }
    cmd.args(["-s", "0000:00:00.0", register]);

    let output = match cmd.output() {
        Ok(out) => out,
        Err(_) => return None,
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        logger.debug(&format!(
            "MCHBAR - setpci {} probe failed: {}",
            method.unwrap_or("default"),
            stderr.trim()
        ));
        return None;
    }
    let trimmed = std::str::from_utf8(&output.stdout).ok()?.trim();
    parse_exact_hex_u32(trimmed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpu::MCHBAR_ADDRESS_MASK_39_15;

    #[test]
    fn validates_mchbar_enable_alignment_and_bounds() {
        let valid_bar = 0xFED1_0000u64 | MCHBAR_ENABLE_BIT;
        assert_eq!(
            validate_mchbar_value(valid_bar, MCHBAR_ADDRESS_MASK_39_15),
            Some(0xFED1_0000)
        );
        assert_eq!(
            validate_mchbar_value(0xFED1_0000, MCHBAR_ADDRESS_MASK_39_15),
            None
        );
        assert_eq!(
            validate_mchbar_value(0xFED1_0004 | MCHBAR_ENABLE_BIT, MCHBAR_ADDRESS_MASK_39_15),
            None
        );
        assert_eq!(
            validate_mchbar_value((1u64 << 45) | MCHBAR_ENABLE_BIT, MCHBAR_ADDRESS_MASK_39_15),
            None
        );
        assert_eq!(
            validate_mchbar_value(MCHBAR_ENABLE_BIT, MCHBAR_ADDRESS_MASK_39_15),
            None
        );
    }

    #[test]
    fn rejects_invalid_sizes_and_non_hex_pci_strings() {
        assert!(matches!(
            DevMemMmio::open(0xFED1_59A0, 0),
            Err(MmioError::InvalidMappingSize { .. })
        ));
        assert!(matches!(
            DevMemMmio::open(0xFED1_59A0, usize::MAX),
            Err(MmioError::InvalidMappingSize { .. })
        ));
        assert!(matches!(
            DevMemMmio::open(u64::MAX - 0xFFF, 8),
            Err(MmioError::AddressOutOfRange { .. })
        ));
        assert_eq!(parse_exact_hex_u16("0x8086"), Some(0x8086));
        assert_eq!(parse_exact_hex_u16("0x+123"), None);
        assert_eq!(parse_exact_hex_u32("+1234567"), None);
        assert_eq!(parse_exact_hex_u32("fed10001"), Some(0xFED1_0001));
    }
}
