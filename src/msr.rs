use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::process::Command;

use thiserror::Error;

use crate::logger::Logger;
use crate::platform::{TRUSTED_MODPROBE_PATHS, resolve_trusted_binary};
use crate::registers::{
    CurrentPlane, Msr, PowerDomain, ThermalStatus, VoltagePlane, decode_icc_max_amps,
    decode_undervolt_mv, encode_icc_max_read, encode_undervolt_read, extract_bits,
};

const DEV_CPU_DIR: &str = "/dev/cpu";
const SYS_MSR_MODULE: &str = "/sys/module/msr";
const SYS_MSR_ALLOW_WRITES: &str = "/sys/module/msr/parameters/allow_writes";

#[derive(Debug, Error)]
pub enum MsrError {
    #[error("unable to load the msr kernel module via modprobe: {0}")]
    ModprobeFailed(String),

    #[error("no MSR devices found under /dev/cpu after loading the msr module")]
    NoDevices,

    #[error("CPU {cpu} has no MSR device or went offline while accessing {msr} ({addr:#x})")]
    CpuOffline {
        cpu: u32,
        msr: &'static str,
        addr: u64,
    },

    #[error(
        "unable to {op} MSR {msr} ({addr:#x}): check msr.allow_writes=on and disable kernel lockdown (Secure Boot)"
    )]
    PermissionDenied {
        op: &'static str,
        msr: &'static str,
        addr: u64,
    },

    #[error("I/O error while attempting to {op} MSR {msr} ({addr:#x}): {source}")]
    Io {
        op: &'static str,
        msr: &'static str,
        addr: u64,
        #[source]
        source: io::Error,
    },
}

pub trait MsrIo: Send + Sync {
    fn online_cpus(&self) -> Result<Vec<u32>, MsrError>;
    fn read_cpu(&self, msr: Msr, cpu: u32) -> Result<u64, MsrError>;
    fn write_cpu(&self, msr: Msr, cpu: u32, value: u64) -> Result<(), MsrError>;

    fn read_bits_cpu(&self, msr: Msr, from_bit: u8, to_bit: u8, cpu: u32) -> Result<u64, MsrError> {
        Ok(extract_bits(self.read_cpu(msr, cpu)?, from_bit, to_bit))
    }

    fn read_all(&self, msr: Msr) -> Result<Vec<(u32, u64)>, MsrError> {
        let cpus = self.online_cpus()?;
        let mut results = Vec::with_capacity(cpus.len());
        for cpu in cpus {
            results.push((cpu, self.read_cpu(msr, cpu)?));
        }
        Ok(results)
    }

    fn read_flattened(
        &self,
        msr: Msr,
        from_bit: u8,
        to_bit: u8,
        logger: &Logger,
    ) -> Result<u64, MsrError> {
        let readings = self.read_all(msr)?;
        let Some(&(_, first_raw)) = readings.first() else {
            return Err(MsrError::NoDevices);
        };
        let first_val = extract_bits(first_raw, from_bit, to_bit);
        let differs = readings
            .iter()
            .skip(1)
            .any(|&(_, raw)| extract_bits(raw, from_bit, to_bit) != first_val);
        if differs {
            logger.warn(&format!(
                "Found multiple values for {} ({:#x}). This should never happen.",
                msr.name(),
                msr.address()
            ));
        }
        Ok(first_val)
    }

    fn write_all(&self, msr: Msr, value: u64) -> Result<(), MsrError> {
        for cpu in self.online_cpus()? {
            self.write_cpu(msr, cpu, value)?;
        }
        Ok(())
    }
}

#[derive(Debug, Default)]
pub struct LinuxMsr;

impl LinuxMsr {
    pub fn unlock_allow_writes(logger: &Logger) {
        logger.info("Trying to unlock MSR allow_writes.");
        if !Path::new(SYS_MSR_MODULE).exists()
            && load_msr_module().is_err()
        {
            return;
        }
        if Path::new(SYS_MSR_ALLOW_WRITES).exists()
            && fs::write(SYS_MSR_ALLOW_WRITES, "on").is_err()
        {
            logger.warn(
                "Unable to set MSR allow_writes to on. You might experience warnings in kernel logs.",
            );
        }
    }

    fn msr_path(cpu: u32) -> String {
        format!("{DEV_CPU_DIR}/{cpu}/msr")
    }

    fn ensure_cpu_device(cpu: u32, msr: Msr) -> Result<String, MsrError> {
        let path = Self::msr_path(cpu);
        if !Path::new(&path).exists() && !Path::new(SYS_MSR_MODULE).exists() {
            load_msr_module()?;
        }
        if !Path::new(&path).exists() {
            return Err(MsrError::CpuOffline {
                cpu,
                msr: msr.name(),
                addr: msr.address(),
            });
        }
        Ok(path)
    }
}

impl MsrIo for LinuxMsr {
    fn online_cpus(&self) -> Result<Vec<u32>, MsrError> {
        let mut cpus = list_dev_cpu_indices();
        if cpus.is_empty() || !Path::new(&Self::msr_path(cpus[0])).exists() {
            load_msr_module()?;
            cpus = list_dev_cpu_indices();
        }
        if cpus.is_empty() || !Path::new(&Self::msr_path(cpus[0])).exists() {
            return Err(MsrError::NoDevices);
        }
        Ok(cpus)
    }

    fn read_cpu(&self, msr: Msr, cpu: u32) -> Result<u64, MsrError> {
        let path = Self::ensure_cpu_device(cpu, msr)?;
        let file = OpenOptions::new()
            .read(true)
            .open(&path)
            .map_err(|err| map_io_error(err, "read", msr, cpu))?;
        let mut buf = [0u8; 8];
        file.read_exact_at(&mut buf, msr.address())
            .map_err(|err| map_io_error(err, "read", msr, cpu))?;
        Ok(u64::from_ne_bytes(buf))
    }

    fn write_cpu(&self, msr: Msr, cpu: u32, value: u64) -> Result<(), MsrError> {
        let path = Self::ensure_cpu_device(cpu, msr)?;
        let file = OpenOptions::new()
            .write(true)
            .open(&path)
            .map_err(|err| map_io_error(err, "write", msr, cpu))?;
        file.write_all_at(&value.to_ne_bytes(), msr.address())
            .map_err(|err| map_io_error(err, "write", msr, cpu))
    }
}

fn list_dev_cpu_indices() -> Vec<u32> {
    let Ok(entries) = fs::read_dir(DEV_CPU_DIR) else {
        return Vec::new();
    };
    let mut indices: Vec<u32> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
        .collect();
    indices.sort_unstable();
    indices
}

fn load_msr_module() -> Result<(), MsrError> {
    let modprobe = resolve_trusted_binary(&TRUSTED_MODPROBE_PATHS)
        .ok_or_else(|| MsrError::ModprobeFailed("modprobe not found in /usr/sbin or /sbin".to_owned()))?;
    let status = Command::new(modprobe)
        .arg("msr")
        .status()
        .map_err(|err| MsrError::ModprobeFailed(err.to_string()))?;
    if !status.success() {
        return Err(MsrError::ModprobeFailed(format!("exit status {status}")));
    }
    Ok(())
}

fn map_io_error(err: io::Error, op: &'static str, msr: Msr, cpu: u32) -> MsrError {
    match err.raw_os_error() {
        Some(libc::ENOENT) => MsrError::CpuOffline {
            cpu,
            msr: msr.name(),
            addr: msr.address(),
        },
        Some(libc::EPERM | libc::EACCES) => MsrError::PermissionDenied {
            op,
            msr: msr.name(),
            addr: msr.address(),
        },
        _ => MsrError::Io {
            op,
            msr: msr.name(),
            addr: msr.address(),
            source: err,
        },
    }
}

#[derive(Debug, Clone)]
pub struct Capabilities {
    pub undervolt: bool,
    pub iccmax: bool,
    pub hwp: bool,
    pub monitor_domains: Vec<PowerDomain>,
}

pub fn probe_capabilities(
    msr: &dyn MsrIo,
    probe_monitor_domains: bool,
    logger: &Logger,
) -> Capabilities {
    logger.info("Testing if undervolt is supported...");
    let undervolt = read_all_undervolt_raw(msr, logger).is_ok();
    if !undervolt {
        logger.warn("Undervolt seems not to be supported by your system, disabling.");
    }

    logger.info("Testing if IccMax is supported...");
    let iccmax = read_all_icc_max_raw(msr, logger).is_ok();
    if !iccmax {
        logger.warn("IccMax seems not to be supported by your system, disabling.");
    }

    logger.info("Testing if HWP is supported...");
    let hwp = msr
        .read_cpu(Msr::Ia32HwpRequest, 0)
        .and_then(|val| msr.write_cpu(Msr::Ia32HwpRequest, 0, val))
        .is_ok();
    if !hwp {
        logger.warn("HWP seems not to be supported by your system, disabling.");
    }

    let mut monitor_domains = Vec::new();
    if probe_monitor_domains {
        for domain in PowerDomain::ALL {
            if msr.read_cpu(domain.msr(), 0).is_ok() {
                monitor_domains.push(domain);
            } else {
                logger.warn(&format!(
                    "{} power monitoring is not supported by your system, disabling.",
                    domain.name()
                ));
            }
        }
    }

    Capabilities {
        undervolt,
        iccmax,
        hwp,
        monitor_domains,
    }
}

pub fn read_undervolt_raw(
    msr: &dyn MsrIo,
    plane: VoltagePlane,
    logger: &Logger,
) -> Result<u64, MsrError> {
    msr.write_all(Msr::OcMailbox, encode_undervolt_read(plane))?;
    Ok(msr.read_flattened(Msr::OcMailbox, 0, 63, logger)? & 0xFFFF_FFFF)
}

pub fn read_all_undervolt_raw(
    msr: &dyn MsrIo,
    logger: &Logger,
) -> Result<[(VoltagePlane, u64); 5], MsrError> {
    let mut out = [(VoltagePlane::Core, 0u64); 5];
    for (idx, plane) in VoltagePlane::ALL.into_iter().enumerate() {
        out[idx] = (plane, read_undervolt_raw(msr, plane, logger)?);
    }
    Ok(out)
}

pub fn read_all_undervolt_mv(
    msr: &dyn MsrIo,
    logger: &Logger,
) -> Result<[(VoltagePlane, i32); 5], MsrError> {
    let raw = read_all_undervolt_raw(msr, logger)?;
    let mut out = [(VoltagePlane::Core, 0i32); 5];
    for (idx, (plane, val)) in raw.into_iter().enumerate() {
        out[idx] = (plane, decode_undervolt_mv(val));
    }
    Ok(out)
}

pub fn read_icc_max_raw(
    msr: &dyn MsrIo,
    plane: CurrentPlane,
    logger: &Logger,
) -> Result<u64, MsrError> {
    msr.write_all(Msr::OcMailbox, encode_icc_max_read(plane))?;
    Ok(msr.read_flattened(Msr::OcMailbox, 0, 63, logger)? & 0x3FF)
}

pub fn read_all_icc_max_raw(
    msr: &dyn MsrIo,
    logger: &Logger,
) -> Result<[(CurrentPlane, u64); 3], MsrError> {
    let mut out = [(CurrentPlane::Core, 0u64); 3];
    for (idx, plane) in CurrentPlane::ALL.into_iter().enumerate() {
        out[idx] = (plane, read_icc_max_raw(msr, plane, logger)?);
    }
    Ok(out)
}

pub fn read_all_icc_max_amps(
    msr: &dyn MsrIo,
    logger: &Logger,
) -> Result<[(CurrentPlane, f64); 3], MsrError> {
    let raw = read_all_icc_max_raw(msr, logger)?;
    let mut out = [(CurrentPlane::Core, 0.0f64); 3];
    for (idx, (plane, val)) in raw.into_iter().enumerate() {
        out[idx] = (plane, decode_icc_max_amps(val));
    }
    Ok(out)
}

pub fn read_and_reset_thermal_status(msr: &dyn MsrIo) -> Result<Vec<(u32, ThermalStatus)>, MsrError> {
    let readings = msr.read_all(Msr::Ia32ThermStatus)?;
    msr.write_all(Msr::Ia32ThermStatus, 0)?;
    Ok(readings
        .into_iter()
        .map(|(cpu, raw)| (cpu, ThermalStatus::decode(raw)))
        .collect())
}
