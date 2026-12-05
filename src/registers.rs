use thiserror::Error;

pub const TRIP_TEMP_MIN_C: u8 = 40;
pub const TRIP_TEMP_MAX_C: u8 = 97;
pub const TRIP_TEMP_CRITICAL_MARGIN_C: u8 = 3;
pub const TRIP_OFFSET_MAX_BITS: u8 = 63;

pub const PKG_POWER_LIMIT_POWER_MASK: u16 = (1 << 15) - 1;
pub const PKG_POWER_LIMIT_TIME_WINDOW_MASK: u8 = (1 << 7) - 1;

pub const HWP_PERFORMANCE_VALUE: u8 = 0x20;
pub const HWP_DEFAULT_VALUE: u8 = 0x80;

pub const UNDERVOLT_TICKS_PER_MV: f64 = 1.024;
pub const UNDERVOLT_MIN_TICKS: i32 = -(1 << 10);
pub const UNDERVOLT_MAX_TICKS: i32 = 0;

pub const ICCMAX_STEPS_PER_AMP: f64 = 4.0;
pub const ICCMAX_MAX_FIELD: u16 = 0x3FF;

pub const FIXED_DRAM_ENERGY_UNIT_JOULES: f64 = 15.3e-6;

#[derive(Debug, Error, PartialEq)]
pub enum RegisterError {
    #[error("{field} value {value} does not fit its {bits}-bit field")]
    FieldOutOfRange {
        field: &'static str,
        value: u64,
        bits: u8,
    },

    #[error("{field} must be at least one power-unit tick, got 0")]
    ZeroPowerLimit { field: &'static str },

    #[error("unable to encode time window {duration_secs}s with time unit {time_unit_secs}s")]
    TimeWindowOutOfRange {
        duration_secs: f64,
        time_unit_secs: f64,
    },

    #[error("undervolt offset must be between {min_mv} and 0 mV, got {value}")]
    InvalidUndervolt { min_mv: f64, value: f64 },

    #[error("IccMax must be between 0 (exclusive) and {max_amps} A (quantized >= 0.25 A), got {value}")]
    InvalidIccMax { max_amps: f64, value: f64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum Msr {
    PlatformInfo = 0xCE,
    OcMailbox = 0x150,
    Ia32PerfStatus = 0x198,
    Ia32ThermStatus = 0x19C,
    TemperatureTarget = 0x1A2,
    PowerCtl = 0x1FC,
    RaplPowerUnit = 0x606,
    PkgPowerLimit = 0x610,
    PkgEnergyStatus = 0x611,
    DramEnergyStatus = 0x619,
    Pp1EnergyStatus = 0x641,
    ConfigTdpControl = 0x64B,
    Ia32HwpRequest = 0x774,
}

impl Msr {
    pub const fn address(self) -> u64 {
        self as u64
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::PlatformInfo => "MSR_PLATFORM_INFO",
            Self::OcMailbox => "MSR_OC_MAILBOX",
            Self::Ia32PerfStatus => "IA32_PERF_STATUS",
            Self::Ia32ThermStatus => "IA32_THERM_STATUS",
            Self::TemperatureTarget => "MSR_TEMPERATURE_TARGET",
            Self::PowerCtl => "MSR_POWER_CTL",
            Self::RaplPowerUnit => "MSR_RAPL_POWER_UNIT",
            Self::PkgPowerLimit => "MSR_PKG_POWER_LIMIT",
            Self::PkgEnergyStatus => "MSR_INTEL_PKG_ENERGY_STATUS",
            Self::DramEnergyStatus => "MSR_DRAM_ENERGY_STATUS",
            Self::Pp1EnergyStatus => "MSR_PP1_ENERGY_STATUS",
            Self::ConfigTdpControl => "MSR_CONFIG_TDP_CONTROL",
            Self::Ia32HwpRequest => "IA32_HWP_REQUEST",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum VoltagePlane {
    Core = 0,
    Gpu = 1,
    Cache = 2,
    Uncore = 3,
    AnalogIo = 4,
}

impl VoltagePlane {
    pub const ALL: [Self; 5] = [
        Self::Core,
        Self::Gpu,
        Self::Cache,
        Self::Uncore,
        Self::AnalogIo,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Core => "CORE",
            Self::Gpu => "GPU",
            Self::Cache => "CACHE",
            Self::Uncore => "UNCORE",
            Self::AnalogIo => "ANALOGIO",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum CurrentPlane {
    Core = 0,
    Gpu = 1,
    Cache = 2,
}

impl CurrentPlane {
    pub const ALL: [Self; 3] = [Self::Core, Self::Gpu, Self::Cache];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Core => "CORE",
            Self::Gpu => "GPU",
            Self::Cache => "CACHE",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name.to_ascii_uppercase().as_str() {
            "CORE" => Some(Self::Core),
            "GPU" => Some(Self::Gpu),
            "CACHE" => Some(Self::Cache),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerDomain {
    Package,
    Graphics,
    Dram,
}

impl PowerDomain {
    pub const ALL: [Self; 3] = [Self::Package, Self::Graphics, Self::Dram];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Package => "Package",
            Self::Graphics => "Graphics",
            Self::Dram => "DRAM",
        }
    }

    pub const fn msr(self) -> Msr {
        match self {
            Self::Package => Msr::PkgEnergyStatus,
            Self::Graphics => Msr::Pp1EnergyStatus,
            Self::Dram => Msr::DramEnergyStatus,
        }
    }
}

pub const fn extract_bits(value: u64, from_bit: u8, to_bit: u8) -> u64 {
    assert!(from_bit <= to_bit && to_bit < 64);
    let width = (to_bit - from_bit) as u32 + 1;
    let mask = if width == 64 {
        u64::MAX
    } else {
        (1u64 << width) - 1
    };
    (value >> from_bit) & mask
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlatformInfo {
    pub maximum_non_turbo_ratio: u8,
    pub maximum_efficiency_ratio: u8,
    pub minimum_operating_ratio: u8,
    pub feature_ppin_cap: bool,
    pub feature_programmable_turbo_ratio: bool,
    pub feature_programmable_tdp_limit: bool,
    pub number_of_additional_tdp_profiles: u8,
    pub feature_programmable_temperature_target: bool,
    pub feature_low_power_mode: bool,
}

impl PlatformInfo {
    pub const fn decode(raw: u64) -> Self {
        Self {
            maximum_non_turbo_ratio: extract_bits(raw, 8, 15) as u8,
            maximum_efficiency_ratio: extract_bits(raw, 40, 47) as u8,
            minimum_operating_ratio: extract_bits(raw, 48, 55) as u8,
            feature_ppin_cap: extract_bits(raw, 23, 23) == 1,
            feature_programmable_turbo_ratio: extract_bits(raw, 28, 28) == 1,
            feature_programmable_tdp_limit: extract_bits(raw, 29, 29) == 1,
            feature_programmable_temperature_target: extract_bits(raw, 30, 30) == 1,
            feature_low_power_mode: extract_bits(raw, 32, 32) == 1,
            number_of_additional_tdp_profiles: extract_bits(raw, 33, 34) as u8,
        }
    }

    pub fn debug_entries(&self) -> [(&'static str, u8); 9] {
        [
            ("maximum non turbo ratio", self.maximum_non_turbo_ratio),
            ("maximum efficiency ratio", self.maximum_efficiency_ratio),
            ("minimum operating ratio", self.minimum_operating_ratio),
            ("feature ppin cap", u8::from(self.feature_ppin_cap)),
            (
                "feature programmable turbo ratio",
                u8::from(self.feature_programmable_turbo_ratio),
            ),
            (
                "feature programmable tdp limit",
                u8::from(self.feature_programmable_tdp_limit),
            ),
            (
                "number of additional tdp profiles",
                self.number_of_additional_tdp_profiles,
            ),
            (
                "feature programmable temperature target",
                u8::from(self.feature_programmable_temperature_target),
            ),
            (
                "feature low power mode",
                u8::from(self.feature_low_power_mode),
            ),
        ]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThermalStatus {
    pub thermal_limit_status: bool,
    pub thermal_limit_log: bool,
    pub prochot_or_forcepr_status: bool,
    pub prochot_or_forcepr_log: bool,
    pub crit_temp_status: bool,
    pub crit_temp_log: bool,
    pub thermal_threshold1_status: bool,
    pub thermal_threshold1_log: bool,
    pub thermal_threshold2_status: bool,
    pub thermal_threshold2_log: bool,
    pub power_limit_status: bool,
    pub power_limit_log: bool,
    pub current_limit_status: bool,
    pub current_limit_log: bool,
    pub cross_domain_limit_status: bool,
    pub cross_domain_limit_log: bool,
    pub cpu_temp: u8,
    pub temp_resolution: u8,
    pub reading_valid: bool,
}

impl ThermalStatus {
    pub const fn decode(raw: u64) -> Self {
        Self {
            thermal_limit_status: extract_bits(raw, 0, 0) == 1,
            thermal_limit_log: extract_bits(raw, 1, 1) == 1,
            prochot_or_forcepr_status: extract_bits(raw, 2, 2) == 1,
            prochot_or_forcepr_log: extract_bits(raw, 3, 3) == 1,
            crit_temp_status: extract_bits(raw, 4, 4) == 1,
            crit_temp_log: extract_bits(raw, 5, 5) == 1,
            thermal_threshold1_status: extract_bits(raw, 6, 6) == 1,
            thermal_threshold1_log: extract_bits(raw, 7, 7) == 1,
            thermal_threshold2_status: extract_bits(raw, 8, 8) == 1,
            thermal_threshold2_log: extract_bits(raw, 9, 9) == 1,
            power_limit_status: extract_bits(raw, 10, 10) == 1,
            power_limit_log: extract_bits(raw, 11, 11) == 1,
            current_limit_status: extract_bits(raw, 12, 12) == 1,
            current_limit_log: extract_bits(raw, 13, 13) == 1,
            cross_domain_limit_status: extract_bits(raw, 14, 14) == 1,
            cross_domain_limit_log: extract_bits(raw, 15, 15) == 1,
            cpu_temp: extract_bits(raw, 16, 22) as u8,
            temp_resolution: extract_bits(raw, 27, 30) as u8,
            reading_valid: extract_bits(raw, 31, 31) == 1,
        }
    }

    pub fn debug_entries(&self) -> [(&'static str, u8); 19] {
        [
            ("thermal limit status", u8::from(self.thermal_limit_status)),
            ("thermal limit log", u8::from(self.thermal_limit_log)),
            (
                "prochot or forcepr status",
                u8::from(self.prochot_or_forcepr_status),
            ),
            (
                "prochot or forcepr log",
                u8::from(self.prochot_or_forcepr_log),
            ),
            ("crit temp status", u8::from(self.crit_temp_status)),
            ("crit temp log", u8::from(self.crit_temp_log)),
            (
                "thermal threshold1 status",
                u8::from(self.thermal_threshold1_status),
            ),
            (
                "thermal threshold1 log",
                u8::from(self.thermal_threshold1_log),
            ),
            (
                "thermal threshold2 status",
                u8::from(self.thermal_threshold2_status),
            ),
            (
                "thermal threshold2 log",
                u8::from(self.thermal_threshold2_log),
            ),
            ("power limit status", u8::from(self.power_limit_status)),
            ("power limit log", u8::from(self.power_limit_log)),
            ("current limit status", u8::from(self.current_limit_status)),
            ("current limit log", u8::from(self.current_limit_log)),
            (
                "cross domain limit status",
                u8::from(self.cross_domain_limit_status),
            ),
            (
                "cross domain limit log",
                u8::from(self.cross_domain_limit_log),
            ),
            ("cpu temp", self.cpu_temp),
            ("temp resolution", self.temp_resolution),
            ("reading valid", u8::from(self.reading_valid)),
        ]
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RaplUnits {
    pub power_unit_watts: f64,
    pub energy_unit_joules: f64,
    pub time_unit_secs: f64,
}

impl RaplUnits {
    pub fn decode(raw: u64) -> Self {
        let power_exp = extract_bits(raw, 0, 3) as u32;
        let energy_exp = extract_bits(raw, 8, 12) as u32;
        let time_exp = extract_bits(raw, 16, 19) as u32;
        Self {
            power_unit_watts: 1.0 / (1u64 << power_exp) as f64,
            energy_unit_joules: 1.0 / (1u64 << energy_exp) as f64,
            time_unit_secs: 1.0 / (1u64 << time_exp) as f64,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PkgPowerLimitFields {
    pub pl1: u16,
    pub tw1: u8,
    pub pl2: u16,
    pub tw2: u8,
}

impl PkgPowerLimitFields {
    pub const fn decode(raw: u64) -> Self {
        Self {
            pl1: extract_bits(raw, 0, 14) as u16,
            tw1: extract_bits(raw, 17, 23) as u8,
            pl2: extract_bits(raw, 32, 46) as u16,
            tw2: extract_bits(raw, 49, 55) as u8,
        }
    }

    pub fn encode(self) -> Result<u64, RegisterError> {
        if self.pl1 == 0 {
            return Err(RegisterError::ZeroPowerLimit { field: "PL1" });
        }
        if self.pl1 > PKG_POWER_LIMIT_POWER_MASK {
            return Err(RegisterError::FieldOutOfRange {
                field: "PL1",
                value: u64::from(self.pl1),
                bits: 15,
            });
        }
        if self.tw1 > PKG_POWER_LIMIT_TIME_WINDOW_MASK {
            return Err(RegisterError::FieldOutOfRange {
                field: "TW1",
                value: u64::from(self.tw1),
                bits: 7,
            });
        }
        if self.pl2 == 0 {
            return Err(RegisterError::ZeroPowerLimit { field: "PL2" });
        }
        if self.pl2 > PKG_POWER_LIMIT_POWER_MASK {
            return Err(RegisterError::FieldOutOfRange {
                field: "PL2",
                value: u64::from(self.pl2),
                bits: 15,
            });
        }
        if self.tw2 > PKG_POWER_LIMIT_TIME_WINDOW_MASK {
            return Err(RegisterError::FieldOutOfRange {
                field: "TW2",
                value: u64::from(self.tw2),
                bits: 7,
            });
        }

        Ok(u64::from(self.pl1)
            | (1u64 << 15)
            | (1u64 << 16)
            | (u64::from(self.tw1) << 17)
            | (u64::from(self.pl2) << 32)
            | (1u64 << 47)
            | (u64::from(self.tw2) << 49))
    }
}

pub fn encode_time_window(duration_secs: f64, time_unit_secs: f64) -> Result<u8, RegisterError> {
    if !duration_secs.is_finite() || !time_unit_secs.is_finite() || time_unit_secs <= 0.0 {
        return Err(RegisterError::TimeWindowOutOfRange {
            duration_secs,
            time_unit_secs,
        });
    }
    for exp_y in 0u8..32 {
        let pow2 = (1u64 << exp_y) as f64;
        for frac_z in 0u8..4 {
            let candidate = pow2 * (1.0 + f64::from(frac_z) / 4.0) * time_unit_secs;
            if duration_secs <= candidate {
                return Ok(exp_y | (frac_z << 5));
            }
        }
    }
    Err(RegisterError::TimeWindowOutOfRange {
        duration_secs,
        time_unit_secs,
    })
}

pub fn watts_to_power_ticks(
    field: &'static str,
    watts: f64,
    power_unit_watts: f64,
) -> Result<u16, RegisterError> {
    let raw = (watts / power_unit_watts).round_ties_even();
    if !raw.is_finite() || raw < 0.0 || raw > f64::from(PKG_POWER_LIMIT_POWER_MASK) {
        return Err(RegisterError::FieldOutOfRange {
            field,
            value: if raw.is_finite() && raw > 0.0 {
                raw.min(u64::MAX as f64) as u64
            } else {
                0
            },
            bits: 15,
        });
    }
    Ok(raw as u16)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TripTempEncoding {
    pub msr_value: u64,
    pub offset: u8,
    pub clamped_range: Option<(f64, f64, u8, u8)>,
    pub clamped_six_bit: Option<(u16, u8)>,
}

pub fn encode_trip_temp(critical_temp_c: u8, configured_trip_c: f64) -> TripTempEncoding {
    let max_allowed = TRIP_TEMP_MAX_C.min(critical_temp_c.saturating_sub(TRIP_TEMP_CRITICAL_MARGIN_C));
    let min_allowed = TRIP_TEMP_MIN_C.min(max_allowed);

    let clamped_temp = configured_trip_c.clamp(f64::from(min_allowed), f64::from(max_allowed));
    let clamped_range = if (clamped_temp - configured_trip_c).abs() > f64::EPSILON {
        Some((configured_trip_c, clamped_temp, min_allowed, max_allowed))
    } else {
        None
    };

    let raw_offset = (f64::from(critical_temp_c) - clamped_temp)
        .round_ties_even()
        .max(0.0) as u16;
    let (offset, clamped_six_bit) = if raw_offset > u16::from(TRIP_OFFSET_MAX_BITS) {
        let clamped_c = critical_temp_c.saturating_sub(TRIP_OFFSET_MAX_BITS);
        (TRIP_OFFSET_MAX_BITS, Some((raw_offset, clamped_c)))
    } else {
        (raw_offset as u8, None)
    };

    TripTempEncoding {
        msr_value: u64::from(offset) << 24,
        offset,
        clamped_range,
        clamped_six_bit,
    }
}

pub fn undervolt_mv_to_ticks(offset_mv: f64) -> Result<i32, RegisterError> {
    let min_mv = f64::from(UNDERVOLT_MIN_TICKS) / UNDERVOLT_TICKS_PER_MV;
    if !offset_mv.is_finite() || offset_mv < min_mv || offset_mv > 0.0 {
        return Err(RegisterError::InvalidUndervolt {
            min_mv,
            value: offset_mv,
        });
    }
    let ticks = (offset_mv * UNDERVOLT_TICKS_PER_MV).round_ties_even() as i32;
    if !(UNDERVOLT_MIN_TICKS..=UNDERVOLT_MAX_TICKS).contains(&ticks) {
        return Err(RegisterError::InvalidUndervolt {
            min_mv,
            value: offset_mv,
        });
    }
    Ok(ticks)
}

pub fn encode_undervolt_write(plane: VoltagePlane, offset_mv: f64) -> Result<u64, RegisterError> {
    let ticks = undervolt_mv_to_ticks(offset_mv)?;
    let encoded_offset = u64::from((ticks as u32) & 0x7FF) << 21;
    Ok(0x8000_0011_0000_0000 | (u64::from(plane as u8) << 40) | encoded_offset)
}

pub const fn encode_undervolt_read(plane: VoltagePlane) -> u64 {
    0x8000_0010_0000_0000 | ((plane as u64) << 40)
}

pub fn decode_undervolt_mv(raw_msr: u64) -> i32 {
    let raw_offset = ((raw_msr & 0xFFE0_0000) >> 21) as i32;
    let signed_ticks = if raw_offset < 0x400 {
        raw_offset
    } else {
        -(0x800 - raw_offset)
    };
    (f64::from(signed_ticks) / UNDERVOLT_TICKS_PER_MV).round_ties_even() as i32
}

pub fn icc_max_amps_to_field(amps: f64) -> Result<u16, RegisterError> {
    let max_amps = f64::from(ICCMAX_MAX_FIELD) / ICCMAX_STEPS_PER_AMP;
    if !amps.is_finite() || amps <= 0.0 || amps > max_amps {
        return Err(RegisterError::InvalidIccMax {
            max_amps,
            value: amps,
        });
    }
    let field = (amps * ICCMAX_STEPS_PER_AMP).floor() as u16;
    if !(1..=ICCMAX_MAX_FIELD).contains(&field) {
        return Err(RegisterError::InvalidIccMax {
            max_amps,
            value: amps,
        });
    }
    Ok(field)
}

pub fn encode_icc_max_write(plane: CurrentPlane, amps: f64) -> Result<u64, RegisterError> {
    let field = icc_max_amps_to_field(amps)?;
    Ok(0x8000_0017_0000_0000 | (u64::from(plane as u8) << 40) | u64::from(field))
}

pub const fn encode_icc_max_read(plane: CurrentPlane) -> u64 {
    0x8000_0016_0000_0000 | ((plane as u64) << 40)
}

pub fn decode_icc_max_amps(raw_msr: u64) -> f64 {
    f64::from((raw_msr & 0x3FF) as u16) / ICCMAX_STEPS_PER_AMP
}

pub const fn encode_hwp_request(current_value: u64, performance_mode: bool) -> u64 {
    let epp = if performance_mode {
        HWP_PERFORMANCE_VALUE as u64
    } else {
        HWP_DEFAULT_VALUE as u64
    };
    (current_value & 0xFFFF_FFFF_00FF_FFFF) | (epp << 24)
}

pub const fn clear_bdprochot(current_value: u64) -> u64 {
    current_value & !1u64
}

pub fn decode_vcore_mv(perf_status_raw: u64) -> f64 {
    extract_bits(perf_status_raw, 32, 47) as f64 / 8192.0 * 1000.0
}

pub fn calc_rapl_watts(
    prev_counter: u32,
    curr_counter: u32,
    energy_unit_joules: f64,
    elapsed_secs: f64,
) -> f64 {
    if elapsed_secs <= 0.0 {
        return 0.0;
    }
    let delta_ticks = curr_counter.wrapping_sub(prev_counter);
    (f64::from(delta_ticks) * energy_unit_joules) / elapsed_secs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bit_extraction_handles_single_range_and_full_width() {
        let sample = 0xDEAD_BEEF_CAFE_BABEu64;
        assert_eq!(extract_bits(sample, 0, 63), sample);
        assert_eq!(extract_bits(sample, 0, 7), 0xBE);
        assert_eq!(extract_bits(sample, 56, 63), 0xDE);
        assert_eq!(extract_bits(1u64 << 29, 29, 29), 1);
    }

    #[test]
    fn pkg_power_limit_round_trips_and_validates_bounds() {
        let fields = PkgPowerLimitFields {
            pl1: 120,
            tw1: 0x6E,
            pl2: 200,
            tw2: 0x01,
        };
        let encoded = fields.encode().expect("valid fields should encode");
        assert_eq!(PkgPowerLimitFields::decode(encoded), fields);
        assert_eq!(extract_bits(encoded, 15, 16), 0b11);
        assert_eq!(extract_bits(encoded, 47, 47), 1);

        let zero_pl1 = PkgPowerLimitFields { pl1: 0, ..fields };
        assert!(matches!(
            zero_pl1.encode(),
            Err(RegisterError::ZeroPowerLimit { field: "PL1" })
        ));

        let overflow_pl2 = PkgPowerLimitFields {
            pl2: 0x8000,
            ..fields
        };
        assert!(matches!(
            overflow_pl2.encode(),
            Err(RegisterError::FieldOutOfRange { field: "PL2", .. })
        ));
    }

    #[test]
    fn time_window_encoding_matches_intel_sdm() {
        let time_unit = 1.0 / 1024.0;
        let tw_28s = encode_time_window(28.0, time_unit).expect("28s should fit");
        let exp_y = tw_28s & 0x1F;
        let frac_z = (tw_28s >> 5) & 0x03;
        let decoded_secs = (1u64 << exp_y) as f64 * (1.0 + f64::from(frac_z) / 4.0) * time_unit;
        assert!(decoded_secs >= 28.0);
        assert!(decoded_secs <= 32.0);
    }

    #[test]
    fn undervolt_encoding_round_trips_and_rejects_overflow() {
        let cmd = encode_undervolt_write(VoltagePlane::Core, -80.0).expect("-80mV is valid");
        assert_eq!(decode_undervolt_mv(cmd), -80);
        assert_eq!(cmd >> 32, 0x8000_0011);

        let gpu_cmd = encode_undervolt_write(VoltagePlane::Gpu, -50.0).expect("-50mV is valid");
        assert_eq!(decode_undervolt_mv(gpu_cmd), -50);
        assert_eq!(gpu_cmd >> 32, 0x8000_0111);

        assert!(encode_undervolt_write(VoltagePlane::Core, 10.0).is_err());
        assert!(encode_undervolt_write(VoltagePlane::Core, -1001.0).is_err());
        assert!(encode_undervolt_write(VoltagePlane::Core, -1000.0).is_ok());

        // Verify Python banker's rounding parity at half-tick / half-mV boundaries
        assert_eq!(decode_undervolt_mv(0x7C0u64 << 21), -62);
        assert_eq!(
            encode_undervolt_write(VoltagePlane::Core, -0.48828125).unwrap(),
            0x8000_0011_0000_0000
        );
        assert_eq!(watts_to_power_ticks("PL1", 15.0625, 0.125).unwrap(), 120);
        assert_eq!(encode_trip_temp(100, 85.5).offset, 14);
    }

    #[test]
    fn icc_max_floors_and_validates_range() {
        assert_eq!(icc_max_amps_to_field(10.2).unwrap(), 40);
        let cmd = encode_icc_max_write(CurrentPlane::Cache, 64.5).expect("64.5A valid");
        assert_eq!(cmd >> 32, 0x8000_0217);
        assert!((decode_icc_max_amps(cmd) - 64.5).abs() < f64::EPSILON);

        assert!(icc_max_amps_to_field(0.0).is_err());
        assert!(icc_max_amps_to_field(0.24).is_err());
        assert!(icc_max_amps_to_field(256.0).is_err());
        assert_eq!(icc_max_amps_to_field(255.75).unwrap(), 0x3FF);
    }

    #[test]
    fn trip_temp_clamps_margin_and_six_bit_offset() {
        let normal = encode_trip_temp(100, 85.0);
        assert_eq!(normal.offset, 15);
        assert_eq!(normal.msr_value, 15u64 << 24);
        assert!(normal.clamped_range.is_none());
        assert!(normal.clamped_six_bit.is_none());

        let high = encode_trip_temp(100, 99.0);
        assert_eq!(high.offset, 3);
        assert!(high.clamped_range.is_some());

        let wide_offset = encode_trip_temp(110, 40.0);
        assert_eq!(wide_offset.offset, 63);
        assert_eq!(wide_offset.clamped_six_bit, Some((70, 47)));
    }

    #[test]
    fn rapl_energy_handles_32bit_wraparound() {
        let watts = calc_rapl_watts(u32::MAX - 99, 100, 1.0 / 65536.0, 1.0);
        let expected = 200.0 / 65536.0;
        assert!((watts - expected).abs() < 1e-12);
    }
}
