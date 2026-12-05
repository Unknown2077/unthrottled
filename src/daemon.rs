use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime};

use thiserror::Error;

use crate::config::{AppConfig, ConfigError, PowerProfileConfig, PowerSource, load_config_file};
use crate::logger::{Logger, STATUS_ERR, STATUS_OK};
use crate::mmio::MmioIo;
use crate::msr::{
    Capabilities, MsrError, MsrIo, read_and_reset_thermal_status, read_icc_max_raw,
    read_undervolt_raw,
};
use crate::power::PowerDetector;
use crate::registers::{
    CurrentPlane, Msr, PkgPowerLimitFields, PlatformInfo, RaplUnits, RegisterError, VoltagePlane,
    clear_bdprochot, decode_icc_max_amps, decode_undervolt_mv, encode_hwp_request,
    encode_icc_max_write, encode_time_window, encode_trip_temp, encode_undervolt_write,
    extract_bits, watts_to_power_ticks,
};

const HWP_REAPPLY_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerMethod {
    Polling,
    Dbus,
}

#[derive(Debug)]
pub enum DaemonEvent {
    PowerChanged(PowerSource),
    ResumedFromSleep,
    DbusDisconnected(Option<String>),
    Shutdown,
}

#[derive(Debug, Error)]
pub enum DaemonError {
    #[error(transparent)]
    Config(#[from] ConfigError),

    #[error(transparent)]
    Msr(#[from] MsrError),

    #[error("invalid package power limits in [{profile}]: {source}")]
    InvalidPowerLimit {
        profile: &'static str,
        #[source]
        source: RegisterError,
    },

    #[error("D-Bus listener exited unexpectedly: {0}")]
    DbusFailed(String),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProfileRegisters {
    pub temperature_target: Option<u64>,
    pub pkg_power_limit: Option<u64>,
    pub config_tdp_control: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RegisterPlan {
    pub ac: ProfileRegisters,
    pub battery: ProfileRegisters,
}

impl RegisterPlan {
    pub const fn for_source(&self, source: PowerSource) -> &ProfileRegisters {
        match source {
            PowerSource::Ac => &self.ac,
            PowerSource::Battery => &self.battery,
        }
    }

    pub fn compute(
        platform_info: PlatformInfo,
        config: &AppConfig,
        msr: &dyn MsrIo,
        logger: &Logger,
    ) -> Result<Self, DaemonError> {
        let mut plan = Self::default();
        for source in config.configured_sources() {
            let Some(profile) = config.profile(source) else {
                continue;
            };
            let computed = compute_profile_registers(platform_info, source, profile, msr, logger)?;
            match source {
                PowerSource::Ac => plan.ac = computed,
                PowerSource::Battery => plan.battery = computed,
            }
        }
        Ok(plan)
    }
}

fn compute_profile_registers(
    platform_info: PlatformInfo,
    source: PowerSource,
    profile: &PowerProfileConfig,
    msr: &dyn MsrIo,
    logger: &Logger,
) -> Result<ProfileRegisters, DaemonError> {
    let source_name = source.as_str();
    let mut regs = ProfileRegisters::default();

    if !platform_info.feature_programmable_temperature_target {
        logger.warn("Setting temperature target is not supported by this CPU");
    } else if let Some(trip_temp_c) = profile.trip_temp_c {
        let critical_temp = msr.read_bits_cpu(Msr::TemperatureTarget, 16, 23, 0)? as u8;
        let encoding = encode_trip_temp(critical_temp, trip_temp_c);
        if let Some((orig, clamped, min_c, max_c)) = encoding.clamped_range {
            logger.notice(&format!(
                "Overriding \"Trip_Temp_C\" in \"{source_name}\" to stay within [{min_c}, {max_c}] C: {orig:.1} -> {clamped:.1}"
            ));
        }
        if let Some((raw_offset, clamped_c)) = encoding.clamped_six_bit {
            logger.notice(&format!(
                "Overriding \"Trip_Temp_C\" in \"{source_name}\": offset {raw_offset} exceeds the 6-bit MSR field, clamping to {clamped_c} C"
            ));
        }
        regs.temperature_target = Some(encoding.msr_value);
    } else {
        logger.info(&format!(
            "{source_name} trip temperature is disabled in config."
        ));
    }

    if profile.pl1_tdp_w.is_some()
        || profile.pl1_duration_s.is_some()
        || profile.pl2_tdp_w.is_some()
        || profile.pl2_duration_s.is_some()
    {
        let rapl_units = RaplUnits::decode(msr.read_cpu(Msr::RaplPowerUnit, 0)?);
        let current_raw = msr.read_flattened(Msr::PkgPowerLimit, 0, 55, logger)?;
        let current = PkgPowerLimitFields::decode(current_raw);

        let pl1 = match profile.pl1_tdp_w {
            Some(watts) => watts_to_power_ticks("PL1", watts, rapl_units.power_unit_watts)
                .map_err(|source| DaemonError::InvalidPowerLimit {
                    profile: source_name,
                    source,
                })?,
            None => {
                logger.info(&format!("{source_name} PL1_Tdp_W disabled in config."));
                current.pl1
            }
        };

        let tw1 = match profile.pl1_duration_s {
            Some(secs) => encode_time_window(secs, rapl_units.time_unit_secs).map_err(|source| {
                DaemonError::InvalidPowerLimit {
                    profile: source_name,
                    source,
                }
            })?,
            None => {
                logger.info(&format!("{source_name} PL1_Duration_s disabled in config."));
                current.tw1
            }
        };

        let pl2 = match profile.pl2_tdp_w {
            Some(watts) => watts_to_power_ticks("PL2", watts, rapl_units.power_unit_watts)
                .map_err(|source| DaemonError::InvalidPowerLimit {
                    profile: source_name,
                    source,
                })?,
            None => {
                logger.info(&format!("{source_name} PL2_Tdp_W disabled in config."));
                current.pl2
            }
        };

        let tw2 = match profile.pl2_duration_s {
            Some(secs) => encode_time_window(secs, rapl_units.time_unit_secs).map_err(|source| {
                DaemonError::InvalidPowerLimit {
                    profile: source_name,
                    source,
                }
            })?,
            None => {
                logger.info(&format!("{source_name} PL2_Duration_s disabled in config."));
                current.tw2
            }
        };

        let encoded = PkgPowerLimitFields { pl1, tw1, pl2, tw2 }
            .encode()
            .map_err(|source| DaemonError::InvalidPowerLimit {
                profile: source_name,
                source,
            })?;
        regs.pkg_power_limit = Some(encoded);
    } else {
        logger.info(&format!(
            "{source_name} package power limits are disabled in config."
        ));
    }

    if let Some(c_tdp) = profile.c_tdp {
        if !platform_info.feature_programmable_tdp_limit {
            logger.warn("cTDP setting not supported by this CPU");
        } else if i32::from(platform_info.number_of_additional_tdp_profiles) < c_tdp {
            logger.warn("the configured cTDP profile is not supported by this CPU");
        } else {
            regs.config_tdp_control = Some(c_tdp.max(0) as u64);
        }
    }

    Ok(regs)
}

pub struct HardwareController {
    msr: Arc<dyn MsrIo>,
    mmio: Option<Box<dyn MmioIo>>,
    capabilities: Capabilities,
    logger: Arc<Logger>,
}

impl HardwareController {
    pub fn new(
        msr: Arc<dyn MsrIo>,
        mmio: Option<Box<dyn MmioIo>>,
        capabilities: Capabilities,
        logger: Arc<Logger>,
    ) -> Self {
        Self {
            msr,
            mmio,
            capabilities,
            logger,
        }
    }

    pub fn read_platform_info(&self) -> Result<PlatformInfo, MsrError> {
        Ok(PlatformInfo::decode(
            self.msr.read_cpu(Msr::PlatformInfo, 0)?,
        ))
    }

    pub fn apply_undervolt(
        &self,
        config: &AppConfig,
        source: PowerSource,
    ) -> Result<(), MsrError> {
        if !self.capabilities.undervolt {
            return Ok(());
        }
        let Some(profile) = config.undervolt_for(source) else {
            return Ok(());
        };
        for plane in VoltagePlane::ALL {
            let offset_mv = profile.get(plane);
            let Ok(write_cmd) = encode_undervolt_write(plane, offset_mv) else {
                continue;
            };
            self.msr.write_all(Msr::OcMailbox, write_cmd)?;
            if self.logger.is_debug() {
                let expected = write_cmd & 0xFFFF_FFFF;
                let read_val = read_undervolt_raw(self.msr.as_ref(), plane, &self.logger)?;
                let read_mv = decode_undervolt_mv(read_val);
                let status = if expected == read_val {
                    STATUS_OK
                } else {
                    STATUS_ERR
                };
                self.logger.debug(&format!(
                    "Undervolt plane {} - write {offset_mv:.0} mV ({expected:#x}) - read {read_mv} mV ({read_val:#x}) - match {status}",
                    plane.name()
                ));
            }
        }
        Ok(())
    }

    pub fn apply_icc_max(&self, config: &AppConfig, source: PowerSource) -> Result<(), MsrError> {
        if !self.capabilities.iccmax {
            return Ok(());
        }
        let profile = config.iccmax_for(source);
        for plane in CurrentPlane::ALL {
            match profile.get(plane) {
                Some(amps) => {
                    let Ok(write_cmd) = encode_icc_max_write(plane, amps) else {
                        continue;
                    };
                    self.msr.write_all(Msr::OcMailbox, write_cmd)?;
                    if self.logger.is_debug() {
                        let expected = write_cmd & 0x3FF;
                        let read_val =
                            read_icc_max_raw(self.msr.as_ref(), plane, &self.logger)?;
                        let status = if expected == read_val {
                            STATUS_OK
                        } else {
                            STATUS_ERR
                        };
                        self.logger.debug(&format!(
                            "IccMax plane {} - write {:.2} A ({expected:#x}) - read {:.2} A ({read_val:#x}) - match {status}",
                            plane.name(),
                            decode_icc_max_amps(expected),
                            decode_icc_max_amps(read_val),
                        ));
                    }
                }
                None if config.any_iccmax_configured_for_plane(plane) => {
                    self.logger.warn(&format!(
                        "IccMax {} is not configured for the {} profile: leaving it untouched.",
                        plane.name(),
                        source.as_str()
                    ));
                }
                None => {}
            }
        }
        Ok(())
    }

    pub fn apply_hwp(&self, performance_mode: bool) -> Result<(), MsrError> {
        if !self.capabilities.hwp {
            return Ok(());
        }
        for cpu in self.msr.online_cpus()? {
            let current = self.msr.read_cpu(Msr::Ia32HwpRequest, cpu)?;
            let updated = encode_hwp_request(current, performance_mode);
            self.msr.write_cpu(Msr::Ia32HwpRequest, cpu, updated)?;
            if self.logger.is_debug() {
                let expected = extract_bits(updated, 24, 31);
                let read_val = self.msr.read_bits_cpu(Msr::Ia32HwpRequest, 24, 31, cpu)?;
                let status = if expected == read_val {
                    STATUS_OK
                } else {
                    STATUS_ERR
                };
                self.logger.debug(&format!(
                    "HWP CPU {cpu} - write \"{expected:#04x}\" - read \"{read_val:#04x}\" - match {status}"
                ));
            }
        }
        Ok(())
    }

    pub fn apply_disable_bdprochot(&self) -> Result<(), MsrError> {
        let current = self.msr.read_flattened(Msr::PowerCtl, 0, 63, &self.logger)?;
        let updated = clear_bdprochot(current);
        self.msr.write_all(Msr::PowerCtl, updated)?;
        if self.logger.is_debug() {
            let read_val = self.msr.read_bits_cpu(Msr::PowerCtl, 0, 0, 0)?;
            let status = if read_val == 0 { STATUS_OK } else { STATUS_ERR };
            self.logger.debug(&format!(
                "BDPROCHOT - write \"0x00\" - read \"{read_val:#04x}\" - match {status}"
            ));
        }
        Ok(())
    }

    pub fn apply_profile_registers(&mut self, regs: &ProfileRegisters) -> Result<(), MsrError> {
        if let Some(temp_target) = regs.temperature_target {
            self.msr.write_all(Msr::TemperatureTarget, temp_target)?;
            if self.logger.is_debug() {
                let read_val =
                    self.msr
                        .read_flattened(Msr::TemperatureTarget, 24, 29, &self.logger)?;
                let expected = temp_target >> 24;
                let status = if expected == read_val {
                    STATUS_OK
                } else {
                    STATUS_ERR
                };
                self.logger.debug(&format!(
                    "TEMPERATURE_TARGET - write {expected:#x} - read {read_val:#x} - match {status}"
                ));
            }
        }

        if let Some(c_tdp) = regs.config_tdp_control {
            self.msr.write_all(Msr::ConfigTdpControl, c_tdp)?;
            if self.logger.is_debug() {
                let read_val =
                    self.msr
                        .read_flattened(Msr::ConfigTdpControl, 0, 1, &self.logger)?;
                let status = if c_tdp == read_val {
                    STATUS_OK
                } else {
                    STATUS_ERR
                };
                self.logger.debug(&format!(
                    "CONFIG_TDP_CONTROL - write {c_tdp:#x} - read {read_val:#x} - match {status}"
                ));
            }
        }

        if let Some(pkg_limit) = regs.pkg_power_limit {
            self.msr.write_all(Msr::PkgPowerLimit, pkg_limit)?;
            if self.logger.is_debug() {
                let read_val =
                    self.msr
                        .read_flattened(Msr::PkgPowerLimit, 0, 55, &self.logger)?;
                let status = if pkg_limit == read_val {
                    STATUS_OK
                } else {
                    STATUS_ERR
                };
                self.logger.debug(&format!(
                    "MSR PACKAGE_POWER_LIMIT - write {pkg_limit:#x} - read {read_val:#x} - match {status}"
                ));
            }

            if let Some(ref mmio) = self.mmio {
                match mmio.write64(0, pkg_limit) {
                    Ok(()) => {
                        if self.logger.is_debug() {
                            match mmio.read64(0) {
                                Ok(read_val) => {
                                    let status = if pkg_limit == read_val {
                                        STATUS_OK
                                    } else {
                                        STATUS_ERR
                                    };
                                    self.logger.debug(&format!(
                                        "MCHBAR PACKAGE_POWER_LIMIT - write {pkg_limit:#x} - read {read_val:#x} - match {status}"
                                    ));
                                }
                                Err(err) => {
                                    self.logger.warn(&format!(
                                        "Unable to read back MCHBAR package power limits ({err}); disabling only MMIO writes."
                                    ));
                                    self.mmio = None;
                                }
                            }
                        }
                    }
                    Err(err) => {
                        self.logger.warn(&format!(
                            "Unable to write MCHBAR package power limits ({err}); disabling only MMIO writes."
                        ));
                        self.mmio = None;
                    }
                }
            }
        }

        Ok(())
    }
}

pub fn encode_power_source_atomic(source: PowerSource) -> u8 {
    match source {
        PowerSource::Ac => 0,
        PowerSource::Battery => 1,
    }
}

pub fn decode_power_source_atomic(raw: u8) -> PowerSource {
    if raw == 0 {
        PowerSource::Ac
    } else {
        PowerSource::Battery
    }
}

pub struct DaemonRunner {
    config_path: PathBuf,
    config: AppConfig,
    regs: RegisterPlan,
    controller: HardwareController,
    power_detector: Box<dyn PowerDetector>,
    shared_power_source: Arc<AtomicU8>,
    power_method: PowerMethod,
    current_source: PowerSource,
    applied_source: PowerSource,
    next_hwp_write: Option<Instant>,
    last_config_mtime: Option<SystemTime>,
    logger: Arc<Logger>,
}

impl DaemonRunner {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config_path: PathBuf,
        config: AppConfig,
        regs: RegisterPlan,
        controller: HardwareController,
        power_detector: Box<dyn PowerDetector>,
        initial_source: PowerSource,
        shared_power_source: Arc<AtomicU8>,
        logger: Arc<Logger>,
    ) -> Self {
        let last_config_mtime = if config.autoreload {
            read_mtime(&config_path)
        } else {
            None
        };
        shared_power_source.store(encode_power_source_atomic(initial_source), Ordering::Relaxed);
        Self {
            config_path,
            config,
            regs,
            controller,
            power_detector,
            shared_power_source,
            power_method: PowerMethod::Polling,
            current_source: initial_source,
            applied_source: initial_source,
            next_hwp_write: None,
            last_config_mtime,
            logger,
        }
    }

    pub fn apply_initial(&self) -> Result<(), DaemonError> {
        if !self.config.enabled {
            return Ok(());
        }
        self.controller
            .apply_undervolt(&self.config, self.current_source)?;
        self.controller
            .apply_icc_max(&self.config, self.current_source)?;
        if let Some(hwp_mode) = self.config.hwp_performance_for(self.current_source) {
            self.controller.apply_hwp(hwp_mode)?;
        }
        Ok(())
    }

    pub fn run(mut self, rx: Receiver<DaemonEvent>) -> Result<(), DaemonError> {
        loop {
            let wait_duration = self.step()?;
            match rx.recv_timeout(wait_duration) {
                Ok(event) => {
                    if !self.handle_event(event)? {
                        break;
                    }
                    while let Ok(queued) = rx.try_recv() {
                        if !self.handle_event(queued)? {
                            return Ok(());
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        Ok(())
    }

    pub fn handle_event(&mut self, event: DaemonEvent) -> Result<bool, DaemonError> {
        match event {
            DaemonEvent::PowerChanged(source) => {
                self.power_method = PowerMethod::Dbus;
                self.current_source = source;
                self.shared_power_source
                    .store(encode_power_source_atomic(source), Ordering::Relaxed);
                Ok(true)
            }
            DaemonEvent::ResumedFromSleep => {
                if self.config.enabled {
                    self.controller
                        .apply_undervolt(&self.config, self.current_source)?;
                    self.controller
                        .apply_icc_max(&self.config, self.current_source)?;
                    self.next_hwp_write = None;
                }
                Ok(true)
            }
            DaemonEvent::DbusDisconnected(Some(err)) => Err(DaemonError::DbusFailed(err)),
            DaemonEvent::DbusDisconnected(None) => Err(DaemonError::DbusFailed(
                "D-Bus connection closed unexpectedly".to_owned(),
            )),
            DaemonEvent::Shutdown => Ok(false),
        }
    }

    pub fn step(&mut self) -> Result<Duration, DaemonError> {
        if self.config.autoreload
            && let Some(mtime) = read_mtime(&self.config_path)
            && self.last_config_mtime != Some(mtime)
        {
            self.last_config_mtime = Some(mtime);
            self.try_reload_config()?;
        }

        if self.power_method == PowerMethod::Polling {
            let detected = self
                .power_detector
                .detect(&self.config.sysfs_power_path, &self.logger);
            self.current_source = detected;
            self.shared_power_source
                .store(encode_power_source_atomic(detected), Ordering::Relaxed);
        }

        let source = self.current_source;

        if !self.config.enabled {
            self.applied_source = source;
            return Ok(self.config.update_rate(source));
        }

        if self.logger.is_debug() {
            let thermal = read_and_reset_thermal_status(self.controller.msr.as_ref())?;
            for (core_idx, status) in thermal {
                for (name, val) in status.debug_entries() {
                    self.logger
                        .debug(&format!("core {core_idx} thermal status: {name} = {val}"));
                }
            }
        }

        if source != self.applied_source {
            self.logger.info(&format!(
                "Power source changed: {} -> {}",
                self.applied_source.as_str(),
                source.as_str()
            ));
            self.controller.apply_undervolt(&self.config, source)?;
            self.controller.apply_icc_max(&self.config, source)?;
            if self.config.hwp_enabled() {
                if source == PowerSource::Ac {
                    self.next_hwp_write = None;
                } else {
                    self.controller.apply_hwp(false)?;
                }
            }
            self.applied_source = source;
        }

        let profile_regs = *self.regs.for_source(source);
        self.controller.apply_profile_registers(&profile_regs)?;

        if self
            .config
            .profile(source)
            .is_some_and(|profile| profile.disable_bdprochot)
        {
            self.controller.apply_disable_bdprochot()?;
        }

        if self.config.hwp_enabled() && source == PowerSource::Ac {
            let now = Instant::now();
            if self.next_hwp_write.is_none_or(|due| now >= due) {
                self.controller.apply_hwp(true)?;
                self.next_hwp_write = Some(now + HWP_REAPPLY_INTERVAL);
            }
        }

        Ok(self.config.update_rate(source))
    }

    fn try_reload_config(&mut self) -> Result<(), DaemonError> {
        let new_config = match load_config_file(&self.config_path, &self.logger) {
            Ok(cfg) => cfg,
            Err(err) => {
                self.logger.error(&format!(
                    "Autoreload failed ({err}); keeping previous configuration."
                ));
                return Ok(());
            }
        };

        if !new_config.enabled {
            self.logger.info("Reloading changes.");
            self.config = new_config;
            self.regs = RegisterPlan::default();
            return Ok(());
        }

        let platform_info = self.controller.read_platform_info()?;
        let new_regs = match RegisterPlan::compute(
            platform_info,
            &new_config,
            self.controller.msr.as_ref(),
            &self.logger,
        ) {
            Ok(regs) => regs,
            Err(DaemonError::InvalidPowerLimit { profile, source }) => {
                self.logger.error(&format!(
                    "Autoreload failed (invalid package power limits in [{profile}]: {source}); keeping previous configuration."
                ));
                return Ok(());
            }
            Err(err) => return Err(err),
        };

        self.controller
            .apply_undervolt(&new_config, self.current_source)?;
        self.controller
            .apply_icc_max(&new_config, self.current_source)?;
        if let Some(hwp_mode) = new_config.hwp_performance_for(self.current_source) {
            self.controller.apply_hwp(hwp_mode)?;
        }
        self.logger.info("Reloading changes.");
        self.config = new_config;
        self.regs = new_regs;
        Ok(())
    }
}

fn read_mtime(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).ok()?.modified().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::parse_config_str;
    use crate::mmio::MmioError;
    use crate::registers::{HWP_DEFAULT_VALUE, HWP_PERFORMANCE_VALUE};
    use std::collections::HashMap;
    use std::sync::Mutex;

    struct MockMsr {
        cpus: Vec<u32>,
        regs: Mutex<HashMap<(u32, Msr), u64>>,
        writes: Mutex<Vec<(u32, Msr, u64)>>,
    }

    impl MockMsr {
        fn new() -> Self {
            let mut regs = HashMap::new();
            for cpu in [0u32, 1] {
                regs.insert(
                    (cpu, Msr::PlatformInfo),
                    (1u64 << 29) | (1u64 << 30) | (2u64 << 33),
                );
                regs.insert((cpu, Msr::TemperatureTarget), 100u64 << 16);
                regs.insert(
                    (cpu, Msr::RaplPowerUnit),
                    3u64 | (16u64 << 8) | (10u64 << 16),
                );
                regs.insert((cpu, Msr::PkgPowerLimit), 0x0000_80C8_0001_8078);
                regs.insert((cpu, Msr::OcMailbox), 0);
                regs.insert((cpu, Msr::Ia32HwpRequest), 0x4000_8000);
                regs.insert((cpu, Msr::PowerCtl), 0x0001);
            }
            Self {
                cpus: vec![0, 1],
                regs: Mutex::new(regs),
                writes: Mutex::new(Vec::new()),
            }
        }

        fn take_writes(&self) -> Vec<(u32, Msr, u64)> {
            std::mem::take(&mut *self.writes.lock().unwrap())
        }
    }

    impl MsrIo for MockMsr {
        fn online_cpus(&self) -> Result<Vec<u32>, MsrError> {
            Ok(self.cpus.clone())
        }

        fn read_cpu(&self, msr: Msr, cpu: u32) -> Result<u64, MsrError> {
            Ok(*self.regs.lock().unwrap().get(&(cpu, msr)).unwrap_or(&0))
        }

        fn write_cpu(&self, msr: Msr, cpu: u32, value: u64) -> Result<(), MsrError> {
            self.regs.lock().unwrap().insert((cpu, msr), value);
            self.writes.lock().unwrap().push((cpu, msr, value));
            Ok(())
        }
    }

    struct MockMmio {
        value: Arc<Mutex<u64>>,
        fail_writes: bool,
    }

    impl MmioIo for MockMmio {
        fn read64(&self, _offset: usize) -> Result<u64, MmioError> {
            Ok(*self.value.lock().unwrap())
        }

        fn write64(&self, _offset: usize, value: u64) -> Result<(), MmioError> {
            if self.fail_writes {
                return Err(MmioError::OutOfBounds {
                    offset: 0,
                    len: 8,
                    size: 0,
                });
            }
            *self.value.lock().unwrap() = value;
            Ok(())
        }
    }

    struct FixedPowerDetector(PowerSource);

    impl PowerDetector for FixedPowerDetector {
        fn detect(&self, _sysfs_glob: &str, _logger: &Logger) -> PowerSource {
            self.0
        }
    }

    fn all_caps() -> Capabilities {
        Capabilities {
            undervolt: true,
            iccmax: true,
            hwp: true,
            monitor_domains: Vec::new(),
        }
    }

    fn sample_config() -> &'static str {
        r#"
[GENERAL]
Enabled: True
Autoreload: False

[AC]
Update_Rate_s: 5
PL1_Tdp_W: 15
PL1_Duration_s: 28
PL2_Tdp_W: 25
PL2_Duration_S: 0.002
Trip_Temp_C: 85
HWP_Mode: True
Disable_BDPROCHOT: True

[BATTERY]
Update_Rate_s: 30
PL1_Tdp_W: 10
PL1_Duration_s: 28
PL2_Tdp_W: 18
PL2_Duration_S: 0.002
Trip_Temp_C: 80

[UNDERVOLT.AC]
CORE: -80
CACHE: -80

[UNDERVOLT.BATTERY]
CORE: -50
CACHE: -50
"#
    }

    #[test]
    fn applies_ac_profile_switches_on_dbus_and_reapplies_on_resume() {
        let logger = Arc::new(Logger::new(false, None).unwrap());
        let msr = Arc::new(MockMsr::new());
        let mmio_val = Arc::new(Mutex::new(0u64));
        let mmio = Box::new(MockMmio {
            value: Arc::clone(&mmio_val),
            fail_writes: false,
        });
        let config = parse_config_str(sample_config(), &logger).unwrap();
        let platform = PlatformInfo::decode(msr.read_cpu(Msr::PlatformInfo, 0).unwrap());
        let regs = RegisterPlan::compute(platform, &config, msr.as_ref(), &logger).unwrap();
        let controller =
            HardwareController::new(msr.clone(), Some(mmio), all_caps(), logger.clone());
        let mut runner = DaemonRunner::new(
            PathBuf::from("/nonexistent"),
            config,
            regs,
            controller,
            Box::new(FixedPowerDetector(PowerSource::Ac)),
            PowerSource::Ac,
            Arc::new(AtomicU8::new(0)),
            logger,
        );

        runner.apply_initial().unwrap();
        assert_eq!(runner.step().unwrap(), Duration::from_secs(5));
        assert_eq!(*mmio_val.lock().unwrap(), regs.ac.pkg_power_limit.unwrap());
        assert_eq!(msr.read_cpu(Msr::PowerCtl, 0).unwrap() & 1, 0);
        assert_eq!(
            extract_bits(msr.read_cpu(Msr::Ia32HwpRequest, 0).unwrap(), 24, 31),
            u64::from(HWP_PERFORMANCE_VALUE)
        );

        // Resume resets HWP timer and reapplies undervolt
        msr.take_writes();
        assert!(runner.handle_event(DaemonEvent::ResumedFromSleep).unwrap());
        let resume_writes = msr.take_writes();
        assert!(resume_writes.iter().any(|&(_, reg, _)| reg == Msr::OcMailbox));
        runner.step().unwrap();
        let post_resume_writes = msr.take_writes();
        assert!(
            post_resume_writes
                .iter()
                .any(|&(_, reg, _)| reg == Msr::Ia32HwpRequest)
        );

        // D-Bus switch to Battery restores default HWP
        assert!(
            runner
                .handle_event(DaemonEvent::PowerChanged(PowerSource::Battery))
                .unwrap()
        );
        assert_eq!(runner.step().unwrap(), Duration::from_secs(30));
        assert_eq!(
            *mmio_val.lock().unwrap(),
            regs.battery.pkg_power_limit.unwrap()
        );
        assert_eq!(
            extract_bits(msr.read_cpu(Msr::Ia32HwpRequest, 0).unwrap(), 24, 31),
            u64::from(HWP_DEFAULT_VALUE)
        );
    }

    #[test]
    fn omitted_hwp_mode_never_touches_hwp_request_msr() {
        let logger = Arc::new(Logger::new(false, None).unwrap());
        let msr = Arc::new(MockMsr::new());
        let raw = "[GENERAL]\nEnabled: True\n[AC]\nUpdate_Rate_s: 5\nPL1_Tdp_W: 15\n";
        let config = parse_config_str(raw, &logger).unwrap();
        let platform = PlatformInfo::decode(msr.read_cpu(Msr::PlatformInfo, 0).unwrap());
        let regs = RegisterPlan::compute(platform, &config, msr.as_ref(), &logger).unwrap();
        let controller = HardwareController::new(msr.clone(), None, all_caps(), logger.clone());
        let mut runner = DaemonRunner::new(
            PathBuf::from("/nonexistent"),
            config,
            regs,
            controller,
            Box::new(FixedPowerDetector(PowerSource::Ac)),
            PowerSource::Ac,
            Arc::new(AtomicU8::new(0)),
            logger,
        );

        runner.apply_initial().unwrap();
        runner.step().unwrap();
        let writes = msr.take_writes();
        assert!(!writes.iter().any(|&(_, reg, _)| reg == Msr::Ia32HwpRequest));
        assert_eq!(
            extract_bits(msr.read_cpu(Msr::Ia32HwpRequest, 0).unwrap(), 24, 31),
            0x40
        );
    }

    #[test]
    fn disabled_config_blocks_both_apply_initial_and_step() {
        let logger = Arc::new(Logger::new(false, None).unwrap());
        let msr = Arc::new(MockMsr::new());
        let raw = "[GENERAL]\nEnabled: False\n[AC]\nUpdate_Rate_s: 2\nHWP_Mode: True\n[UNDERVOLT.AC]\nCORE: -50\n";
        let config = parse_config_str(raw, &logger).unwrap();
        let controller = HardwareController::new(msr.clone(), None, all_caps(), logger.clone());
        let mut runner = DaemonRunner::new(
            PathBuf::from("/nonexistent"),
            config,
            RegisterPlan::default(),
            controller,
            Box::new(FixedPowerDetector(PowerSource::Ac)),
            PowerSource::Ac,
            Arc::new(AtomicU8::new(0)),
            logger,
        );

        runner.apply_initial().unwrap();
        assert_eq!(runner.step().unwrap(), Duration::from_secs(2));
        assert!(msr.take_writes().is_empty());
    }

    #[test]
    fn mmio_write_failure_disables_mmio_without_breaking_msr_writes() {
        let logger = Arc::new(Logger::new(false, None).unwrap());
        let msr = Arc::new(MockMsr::new());
        let failing_mmio = Box::new(MockMmio {
            value: Arc::new(Mutex::new(0)),
            fail_writes: true,
        });
        let raw = "[GENERAL]\nEnabled: True\n[AC]\nUpdate_Rate_s: 2\nPL1_Tdp_W: 15\n";
        let config = parse_config_str(raw, &logger).unwrap();
        let platform = PlatformInfo::decode(msr.read_cpu(Msr::PlatformInfo, 0).unwrap());
        let regs = RegisterPlan::compute(platform, &config, msr.as_ref(), &logger).unwrap();
        let controller = HardwareController::new(
            msr.clone(),
            Some(failing_mmio),
            all_caps(),
            logger.clone(),
        );
        let mut runner = DaemonRunner::new(
            PathBuf::from("/nonexistent"),
            config,
            regs,
            controller,
            Box::new(FixedPowerDetector(PowerSource::Ac)),
            PowerSource::Ac,
            Arc::new(AtomicU8::new(0)),
            logger,
        );

        runner.step().unwrap();
        assert!(
            msr.take_writes()
                .iter()
                .any(|&(_, reg, _)| reg == Msr::PkgPowerLimit)
        );
        // Subsequent step continues writing MSR cleanly after MMIO was disabled
        runner.step().unwrap();
        assert!(
            msr.take_writes()
                .iter()
                .any(|&(_, reg, _)| reg == Msr::PkgPowerLimit)
        );
    }

    #[test]
    fn dbus_disconnect_returns_error_for_systemd_restart() {
        let logger = Arc::new(Logger::new(false, None).unwrap());
        let msr = Arc::new(MockMsr::new());
        let raw = "[GENERAL]\nEnabled: True\n[AC]\nUpdate_Rate_s: 2\n";
        let config = parse_config_str(raw, &logger).unwrap();
        let controller = HardwareController::new(msr, None, all_caps(), logger.clone());
        let mut runner = DaemonRunner::new(
            PathBuf::from("/nonexistent"),
            config,
            RegisterPlan::default(),
            controller,
            Box::new(FixedPowerDetector(PowerSource::Ac)),
            PowerSource::Ac,
            Arc::new(AtomicU8::new(0)),
            logger,
        );

        assert!(matches!(
            runner.handle_event(DaemonEvent::DbusDisconnected(None)),
            Err(DaemonError::DbusFailed(_))
        ));
        assert!(!runner.handle_event(DaemonEvent::Shutdown).unwrap());
    }

    #[test]
    fn autoreload_handles_invalid_edit_then_disabled_transition() {
        let nanos = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("unthrottled_autoreload_{nanos}.conf"));
        let enabled_cfg = "[GENERAL]\nEnabled: True\nAutoreload: True\n[AC]\nUpdate_Rate_s: 2\nPL1_Tdp_W: 15\n";
        fs::write(&path, enabled_cfg).unwrap();

        let logger = Arc::new(Logger::new(false, None).unwrap());
        let msr = Arc::new(MockMsr::new());
        let config = load_config_file(&path, &logger).unwrap();
        let platform = PlatformInfo::decode(msr.read_cpu(Msr::PlatformInfo, 0).unwrap());
        let regs = RegisterPlan::compute(platform, &config, msr.as_ref(), &logger).unwrap();
        let controller = HardwareController::new(msr.clone(), None, all_caps(), logger.clone());
        let mut runner = DaemonRunner::new(
            path.clone(),
            config,
            regs,
            controller,
            Box::new(FixedPowerDetector(PowerSource::Ac)),
            PowerSource::Ac,
            Arc::new(AtomicU8::new(0)),
            logger,
        );

        runner.step().unwrap();
        assert!(!msr.take_writes().is_empty());

        // Malformed mid-edit file must not crash; previous known-good config stays active
        std::thread::sleep(Duration::from_millis(20));
        fs::write(&path, "BROKEN SYNTAX WITHOUT HEADER").unwrap();
        runner.step().unwrap();
        assert!(!msr.take_writes().is_empty());

        // Valid edit disabling the daemon enforces write barrier
        std::thread::sleep(Duration::from_millis(20));
        let disabled_cfg = "[GENERAL]\nEnabled: False\nAutoreload: True\n[AC]\nUpdate_Rate_s: 2\nPL1_Tdp_W: 15\n";
        fs::write(&path, disabled_cfg).unwrap();
        runner.step().unwrap();
        assert!(msr.take_writes().is_empty());

        let _ = fs::remove_file(path);
    }
}
