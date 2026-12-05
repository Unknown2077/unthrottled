use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::time::Duration;

use thiserror::Error;

use crate::logger::Logger;
use crate::registers::{
    CurrentPlane, TRIP_TEMP_MAX_C, TRIP_TEMP_MIN_C, VoltagePlane, icc_max_amps_to_field,
    undervolt_mv_to_ticks,
};

pub const DEFAULT_SYSFS_POWER_PATH: &str = "/sys/class/power_supply/AC*/online";
const DEFAULT_SECTION: &str = "DEFAULT";
const MIN_POSITIVE_SETTING: f64 = 0.001;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PowerSource {
    Ac,
    Battery,
}

impl PowerSource {
    pub const ALL: [Self; 2] = [Self::Ac, Self::Battery];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ac => "AC",
            Self::Battery => "BATTERY",
        }
    }
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read config file '{path}': {source}")]
    ReadFailed {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("invalid config syntax at line {line}: {detail}")]
    Syntax { line: usize, detail: String },

    #[error("at least one power profile ([AC] or [BATTERY]) is required")]
    NoPowerProfiles,

    #[error("the \"{option}\" parameter in [{section}] must be a boolean")]
    InvalidBoolean { section: String, option: String },

    #[error("the mandatory \"Update_Rate_s\" parameter in [{section}] must be a finite duration in seconds")]
    InvalidUpdateRate { section: String },

    #[error("the mandatory \"Update_Rate_s\" parameter is missing in the [{section}] profile")]
    MissingUpdateRate { section: String },
}

#[derive(Debug, Clone, PartialEq)]
pub struct PowerProfileConfig {
    pub update_rate: Duration,
    pub pl1_tdp_w: Option<f64>,
    pub pl1_duration_s: Option<f64>,
    pub pl2_tdp_w: Option<f64>,
    pub pl2_duration_s: Option<f64>,
    pub trip_temp_c: Option<f64>,
    pub c_tdp: Option<i32>,
    pub disable_bdprochot: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UndervoltProfile {
    offsets_mv: [f64; 5],
}

impl UndervoltProfile {
    pub const fn zeros() -> Self {
        Self {
            offsets_mv: [0.0; 5],
        }
    }

    pub const fn get(&self, plane: VoltagePlane) -> f64 {
        self.offsets_mv[plane as usize]
    }

    pub fn set(&mut self, plane: VoltagePlane, offset_mv: f64) {
        self.offsets_mv[plane as usize] = offset_mv;
    }

    pub fn has_nonzero(&self) -> bool {
        self.offsets_mv.iter().any(|&mv| mv != 0.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct IccMaxProfile {
    limits_amps: [Option<f64>; 3],
}

impl IccMaxProfile {
    pub const fn get(&self, plane: CurrentPlane) -> Option<f64> {
        self.limits_amps[plane as usize]
    }

    pub fn set(&mut self, plane: CurrentPlane, amps: Option<f64>) {
        self.limits_amps[plane as usize] = amps;
    }

    pub fn has_any(&self) -> bool {
        self.limits_amps.iter().any(Option::is_some)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct AppConfig {
    pub enabled: bool,
    pub sysfs_power_path: String,
    pub autoreload: bool,
    pub ac_hwp_mode: Option<bool>,
    pub ac: Option<PowerProfileConfig>,
    pub battery: Option<PowerProfileConfig>,
    pub undervolt_ac: Option<UndervoltProfile>,
    pub undervolt_battery: Option<UndervoltProfile>,
    pub iccmax_ac: IccMaxProfile,
    pub iccmax_battery: IccMaxProfile,
}

impl AppConfig {
    pub fn profile(&self, source: PowerSource) -> Option<&PowerProfileConfig> {
        match source {
            PowerSource::Ac => self.ac.as_ref(),
            PowerSource::Battery => self.battery.as_ref(),
        }
    }

    pub fn configured_sources(&self) -> Vec<PowerSource> {
        PowerSource::ALL
            .into_iter()
            .filter(|&source| self.profile(source).is_some())
            .collect()
    }

    pub fn update_rate(&self, source: PowerSource) -> Duration {
        if let Some(profile) = self.profile(source) {
            return profile.update_rate;
        }
        for fallback in PowerSource::ALL {
            if let Some(profile) = self.profile(fallback) {
                return profile.update_rate;
            }
        }
        unreachable!("validated AppConfig always contains at least one power profile")
    }

    pub fn undervolt_for(&self, source: PowerSource) -> Option<&UndervoltProfile> {
        match source {
            PowerSource::Ac => self.undervolt_ac.as_ref(),
            PowerSource::Battery => self.undervolt_battery.as_ref(),
        }
    }

    pub fn iccmax_for(&self, source: PowerSource) -> &IccMaxProfile {
        match source {
            PowerSource::Ac => &self.iccmax_ac,
            PowerSource::Battery => &self.iccmax_battery,
        }
    }

    pub fn any_iccmax_configured_for_plane(&self, plane: CurrentPlane) -> bool {
        self.iccmax_ac.get(plane).is_some() || self.iccmax_battery.get(plane).is_some()
    }

    pub fn should_listen_for_resume(&self) -> bool {
        if !self.enabled {
            return false;
        }
        let has_uv = self.undervolt_ac.is_some_and(|uv| uv.has_nonzero())
            || self.undervolt_battery.is_some_and(|uv| uv.has_nonzero());
        let has_icc = self.iccmax_ac.has_any() || self.iccmax_battery.has_any();
        has_uv || has_icc
    }

    pub fn hwp_performance_for(&self, source: PowerSource) -> Option<bool> {
        self.ac_hwp_mode
            .map(|enabled| enabled && source == PowerSource::Ac)
    }

    pub fn hwp_enabled(&self) -> bool {
        self.ac_hwp_mode == Some(true)
    }
}

pub fn load_config_file(path: &Path, logger: &Logger) -> Result<AppConfig, ConfigError> {
    let content = fs::read_to_string(path).map_err(|source| ConfigError::ReadFailed {
        path: path.display().to_string(),
        source,
    })?;
    parse_config_str(&content, logger)
}

pub fn parse_config_str(content: &str, logger: &Logger) -> Result<AppConfig, ConfigError> {
    let ini = IniDocument::parse(content)?;

    let has_ac = ini.has_section("AC");
    let has_battery = ini.has_section("BATTERY");
    if !has_ac && !has_battery {
        return Err(ConfigError::NoPowerProfiles);
    }

    let enabled = ini.get_bool_strict("GENERAL", "Enabled")?.unwrap_or(false);
    let autoreload = ini
        .get_bool_strict("GENERAL", "Autoreload")?
        .unwrap_or(false);
    let ac_hwp_mode = ini.get_bool_strict("AC", "HWP_Mode")?;
    let sysfs_power_path = if ini.has_section("GENERAL") {
        ini.get_str("GENERAL", "Sysfs_Power_Path")
            .unwrap_or(DEFAULT_SYSFS_POWER_PATH)
    } else {
        DEFAULT_SYSFS_POWER_PATH
    }
    .to_owned();

    let ac = if has_ac {
        Some(parse_power_profile(&ini, PowerSource::Ac, logger)?)
    } else {
        None
    };
    let battery = if has_battery {
        Some(parse_power_profile(&ini, PowerSource::Battery, logger)?)
    } else {
        None
    };

    let (undervolt_ac, undervolt_battery) = parse_undervolt_profiles(&ini, logger);
    let (iccmax_ac, iccmax_battery) = parse_iccmax_profiles(&ini, logger);

    Ok(AppConfig {
        enabled,
        sysfs_power_path,
        autoreload,
        ac_hwp_mode,
        ac,
        battery,
        undervolt_ac,
        undervolt_battery,
        iccmax_ac,
        iccmax_battery,
    })
}

fn parse_power_profile(
    ini: &IniDocument,
    source: PowerSource,
    logger: &Logger,
) -> Result<PowerProfileConfig, ConfigError> {
    let section = source.as_str();
    let disable_bdprochot = ini
        .get_bool_strict(section, "Disable_BDPROCHOT")?
        .unwrap_or(false);

    let update_rate = match parse_duration_with_default(ini, section, "Update_Rate_s") {
        DurationParse::Present(duration) => duration,
        DurationParse::Invalid { origin_section } => {
            return Err(ConfigError::InvalidUpdateRate {
                section: origin_section,
            });
        }
        DurationParse::Missing => {
            return Err(ConfigError::MissingUpdateRate {
                section: section.to_owned(),
            });
        }
    };

    let parse_positive_opt = |option: &str| -> Option<f64> {
        parse_optional_finite_f64(ini, section, option, logger)
            .map(|val| val.max(MIN_POSITIVE_SETTING))
    };

    let pl1_tdp_w = parse_positive_opt("PL1_Tdp_W");
    let pl1_duration_s = parse_positive_opt("PL1_Duration_s");
    let pl2_tdp_w = parse_positive_opt("PL2_Tdp_W");
    let pl2_duration_s = parse_positive_opt("PL2_Duration_s");

    let trip_temp_c = parse_optional_finite_f64(ini, section, "Trip_Temp_C", logger).map(|raw| {
        let clamped = raw.clamp(f64::from(TRIP_TEMP_MIN_C), f64::from(TRIP_TEMP_MAX_C));
        if (clamped - raw).abs() > f64::EPSILON {
            logger.notice(&format!(
                "Overriding invalid \"Trip_Temp_C\" value in \"{section}\": {raw:.1} -> {clamped:.1}"
            ));
        }
        clamped
    });

    let c_tdp = parse_optional_i32(ini, section, "cTDP", logger);

    Ok(PowerProfileConfig {
        update_rate,
        pl1_tdp_w,
        pl1_duration_s,
        pl2_tdp_w,
        pl2_duration_s,
        trip_temp_c,
        c_tdp,
        disable_bdprochot,
    })
}

fn parse_undervolt_profiles(
    ini: &IniDocument,
    logger: &Logger,
) -> (Option<UndervoltProfile>, Option<UndervoltProfile>) {
    let has_split = ini.has_section("UNDERVOLT.AC") || ini.has_section("UNDERVOLT.BATTERY");
    let has_shared = ini.has_section("UNDERVOLT");

    if !has_split && !has_shared {
        return (None, None);
    }

    let (ac, battery, shared_mismatch) = if has_split {
        // Synthesizing the missing split section still runs it through `[DEFAULT]` lookup & vetting.
        let ac_prof = parse_single_undervolt_section(ini, "UNDERVOLT.AC", logger);
        let bat_prof = parse_single_undervolt_section(ini, "UNDERVOLT.BATTERY", logger);
        let shared_mismatch = if has_shared {
            let shared = parse_single_undervolt_section(ini, "UNDERVOLT", logger);
            shared.get(VoltagePlane::Core) != shared.get(VoltagePlane::Cache)
        } else {
            false
        };
        (ac_prof, bat_prof, shared_mismatch)
    } else {
        let shared = parse_single_undervolt_section(ini, "UNDERVOLT", logger);
        (shared, shared, false)
    };

    if shared_mismatch
        || ac.get(VoltagePlane::Core) != ac.get(VoltagePlane::Cache)
        || battery.get(VoltagePlane::Core) != battery.get(VoltagePlane::Cache)
    {
        logger.warn("On Skylake and newer CPUs CORE and CACHE values should match!");
    }

    (Some(ac), Some(battery))
}

fn parse_single_undervolt_section(
    ini: &IniDocument,
    section: &str,
    logger: &Logger,
) -> UndervoltProfile {
    let mut profile = UndervoltProfile::zeros();
    for plane in VoltagePlane::ALL {
        let key = plane.name();
        let resolved = resolve_undervolt_value(ini, section, key, logger);
        profile.set(plane, resolved);
    }
    profile
}

fn resolve_undervolt_value(
    ini: &IniDocument,
    section: &str,
    plane_name: &str,
    logger: &Logger,
) -> f64 {
    for (origin, raw) in ini.lookup_layers(section, plane_name) {
        if raw.is_empty() {
            continue;
        }
        match raw.parse::<f64>() {
            Ok(val) if !val.is_finite() => {
                logger.warn_always(&format!(
                    "Invalid value for {plane_name} in [{origin}]: offset must be finite, got '{raw}'."
                ));
            }
            Ok(val) if val > 0.0 => {
                logger.notice(&format!(
                    "Overriding invalid \"{section}\" value in \"{plane_name}\" voltage plane: {val:.0} -> 0"
                ));
                return 0.0;
            }
            Ok(val) => match undervolt_mv_to_ticks(val) {
                Ok(_) => return val,
                Err(err) => {
                    logger.warn_always(&format!(
                        "Invalid value for {plane_name} in [{origin}]: {err}"
                    ));
                }
            },
            Err(_) => {
                logger.warn_always(&format!(
                    "Invalid value for {plane_name} in [{origin}]: expected a number, got '{raw}'."
                ));
            }
        }
    }
    0.0
}

fn parse_iccmax_profiles(ini: &IniDocument, logger: &Logger) -> (IccMaxProfile, IccMaxProfile) {
    let shared = parse_single_iccmax_section(ini, "ICCMAX", logger);
    let ac_specific = parse_single_iccmax_section(ini, "ICCMAX.AC", logger);
    let bat_specific = parse_single_iccmax_section(ini, "ICCMAX.BATTERY", logger);

    let mut ac = IccMaxProfile::default();
    let mut battery = IccMaxProfile::default();
    let mut any_enabled = false;

    for plane in CurrentPlane::ALL {
        let ac_val = ac_specific.get(plane).or_else(|| shared.get(plane));
        let bat_val = bat_specific.get(plane).or_else(|| shared.get(plane));
        if ac_val.is_some() || bat_val.is_some() {
            any_enabled = true;
        }
        ac.set(plane, ac_val);
        battery.set(plane, bat_val);
    }

    if any_enabled {
        logger.warn("Warning! Raising IccMax above design limits can damage your system!");
    }

    (ac, battery)
}

fn parse_single_iccmax_section(
    ini: &IniDocument,
    section: &str,
    logger: &Logger,
) -> IccMaxProfile {
    let mut profile = IccMaxProfile::default();
    if !ini.has_section(section) {
        return profile;
    }

    for option_key in ini.own_keys(section) {
        if CurrentPlane::from_name(option_key).is_none() {
            logger.warn_always(&format!(
                "Unknown IccMax plane \"{option_key}\" in [{section}]: ignoring it."
            ));
        }
    }

    for plane in CurrentPlane::ALL {
        let plane_name = plane.name();
        for (origin, raw) in ini.lookup_layers(section, plane_name) {
            if raw.is_empty() {
                continue;
            }
            match raw.parse::<f64>() {
                Ok(val) => match icc_max_amps_to_field(val) {
                    Ok(_) => {
                        profile.set(plane, Some(val));
                        break;
                    }
                    Err(err) => {
                        logger.warn_always(&format!(
                            "Invalid value for {plane_name} in [{origin}]: {err}"
                        ));
                    }
                },
                Err(_) => {
                    logger.warn_always(&format!(
                        "Invalid value for {plane_name} in [{origin}]: expected a number, got '{raw}'."
                    ));
                }
            }
        }
    }

    profile
}

enum DurationParse {
    Present(Duration),
    Invalid { origin_section: String },
    Missing,
}

fn parse_duration_with_default(ini: &IniDocument, section: &str, option: &str) -> DurationParse {
    let layers = ini.lookup_layers(section, option);
    if layers.is_empty() {
        return DurationParse::Missing;
    }
    let (origin, raw) = layers[0];
    match raw.parse::<f64>() {
        Ok(val) if val.is_finite() => {
            match Duration::try_from_secs_f64(val.max(MIN_POSITIVE_SETTING)) {
                Ok(duration) => DurationParse::Present(duration),
                Err(_) => DurationParse::Invalid {
                    origin_section: origin.to_owned(),
                },
            }
        }
        _ => DurationParse::Invalid {
            origin_section: origin.to_owned(),
        },
    }
}

fn parse_optional_finite_f64(
    ini: &IniDocument,
    section: &str,
    option: &str,
    logger: &Logger,
) -> Option<f64> {
    for (origin, raw) in ini.lookup_layers(section, option) {
        if raw.is_empty() {
            continue;
        }
        match raw.parse::<f64>() {
            Ok(val) if val.is_finite() => return Some(val),
            _ => {
                logger.warn_always(&format!(
                    "Invalid \"{option}\" value in [{origin}]: ignoring it."
                ));
            }
        }
    }
    None
}

fn parse_optional_i32(
    ini: &IniDocument,
    section: &str,
    option: &str,
    logger: &Logger,
) -> Option<i32> {
    for (origin, raw) in ini.lookup_layers(section, option) {
        if raw.is_empty() {
            continue;
        }
        match raw.parse::<i32>() {
            Ok(val) => return Some(val),
            Err(_) => {
                logger.warn_always(&format!(
                    "Invalid \"{option}\" value in [{origin}]: ignoring it."
                ));
            }
        }
    }
    None
}

struct IniDocument {
    defaults: HashMap<String, String>,
    sections: HashMap<String, HashMap<String, String>>,
}

impl IniDocument {
    fn parse(content: &str) -> Result<Self, ConfigError> {
        let mut defaults = HashMap::new();
        let mut sections: HashMap<String, HashMap<String, String>> = HashMap::new();
        let mut current_section: Option<String> = None;

        let stripped = content.strip_prefix('\u{feff}').unwrap_or(content);
        for (index, raw_line) in stripped.lines().enumerate() {
            let line_num = index + 1;
            let trimmed = raw_line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
                continue;
            }

            if let Some(rest) = trimmed.strip_prefix('[') {
                let Some(close_pos) = rest.find(']') else {
                    return Err(ConfigError::Syntax {
                        line: line_num,
                        detail: "unclosed section header".to_owned(),
                    });
                };
                let section_name = &rest[..close_pos];
                let trailing = rest[close_pos + 1..].trim();
                if !trailing.is_empty() && !trailing.starts_with('#') && !trailing.starts_with(';')
                {
                    return Err(ConfigError::Syntax {
                        line: line_num,
                        detail: format!("unexpected trailing text after section header: '{trailing}'"),
                    });
                }
                if section_name.trim().is_empty() {
                    return Err(ConfigError::Syntax {
                        line: line_num,
                        detail: "empty section header".to_owned(),
                    });
                }
                if section_name != DEFAULT_SECTION {
                    sections.entry(section_name.to_owned()).or_default();
                }
                current_section = Some(section_name.to_owned());
                continue;
            }

            let Some(ref section_name) = current_section else {
                return Err(ConfigError::Syntax {
                    line: line_num,
                    detail: "option declared before any [SECTION] header".to_owned(),
                });
            };

            let Some(delimiter_pos) = trimmed.find([':', '=']) else {
                return Err(ConfigError::Syntax {
                    line: line_num,
                    detail: format!("expected 'key: value' or 'key = value', got '{trimmed}'"),
                });
            };

            let key = trimmed[..delimiter_pos].trim().to_ascii_lowercase();
            let value = trimmed[delimiter_pos + 1..].trim().to_owned();
            if key.is_empty() {
                return Err(ConfigError::Syntax {
                    line: line_num,
                    detail: "empty option key".to_owned(),
                });
            }

            if section_name == DEFAULT_SECTION {
                defaults.insert(key, value);
            } else if let Some(map) = sections.get_mut(section_name) {
                map.insert(key, value);
            }
        }

        Ok(Self { defaults, sections })
    }

    fn has_section(&self, section: &str) -> bool {
        self.sections.contains_key(section)
    }

    fn own_keys(&self, section: &str) -> Vec<&str> {
        self.sections
            .get(section)
            .map(|map| map.keys().map(String::as_str).collect())
            .unwrap_or_default()
    }

    fn lookup_layers<'a, 's>(&'a self, section: &'s str, key: &str) -> Vec<(&'s str, &'a str)> {
        let lower = key.to_ascii_lowercase();
        let mut layers = Vec::with_capacity(2);
        if let Some(val) = self
            .sections
            .get(section)
            .and_then(|map| map.get(&lower))
        {
            layers.push((section, val.as_str()));
        }
        if let Some(val) = self.defaults.get(&lower) {
            layers.push((DEFAULT_SECTION, val.as_str()));
        }
        layers
    }

    fn get_str(&self, section: &str, key: &str) -> Option<&str> {
        self.lookup_layers(section, key)
            .into_iter()
            .next()
            .map(|(_, val)| val)
    }

    fn get_bool_strict(&self, section: &str, key: &str) -> Result<Option<bool>, ConfigError> {
        if !self.has_section(section) {
            return Ok(None);
        }
        let Some(raw) = self.get_str(section, key) else {
            return Ok(None);
        };
        parse_python_bool(raw)
            .map(Some)
            .ok_or_else(|| ConfigError::InvalidBoolean {
                section: section.to_owned(),
                option: key.to_owned(),
            })
    }
}

fn parse_python_bool(raw: &str) -> Option<bool> {
    match raw.to_ascii_lowercase().as_str() {
        "1" | "yes" | "true" | "on" => Some(true),
        "0" | "no" | "false" | "off" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_logger() -> Logger {
        Logger::new(false, None).expect("stdout logger")
    }

    #[test]
    fn parses_real_throttled_conf_format() {
        let raw = "\u{feff}\
[GENERAL] # main settings
Enabled: True
Sysfs_Power_Path: /sys/class/power_supply/AC*/online
Autoreload: True

[BATTERY]
Update_Rate_s: 30
PL1_Tdp_W: 15
PL1_Duration_s: 28
PL2_Tdp_W: 25
PL2_Duration_S: 0.002
Trip_Temp_C: 80
cTDP: 0
Disable_BDPROCHOT: False

[AC]
Update_Rate_s: 5
PL1_Tdp_W: 12
PL1_Duration_s: 28
PL2_Tdp_W: 18
PL2_Duration_S: 0.002
Trip_Temp_C: 85
cTDP: 0
Disable_BDPROCHOT: False

[UNDERVOLT.BATTERY]
CORE: -80
GPU: -50
CACHE: -80
UNCORE: 0
ANALOGIO: 0

[UNDERVOLT.AC]
CORE: -80
GPU: -50
CACHE: -80
UNCORE: 0
ANALOGIO: 0
";
        let cfg = parse_config_str(raw, &test_logger()).expect("valid config");
        assert!(cfg.enabled);
        assert!(cfg.autoreload);
        assert_eq!(cfg.ac_hwp_mode, None);
        assert_eq!(cfg.hwp_performance_for(PowerSource::Ac), None);
        assert_eq!(cfg.ac.as_ref().unwrap().pl2_duration_s, Some(0.002));
        assert_eq!(
            cfg.battery.as_ref().unwrap().update_rate,
            Duration::from_secs(30)
        );
        assert_eq!(
            cfg.undervolt_for(PowerSource::Ac)
                .unwrap()
                .get(VoltagePlane::Core),
            -80.0
        );
        assert!(cfg.should_listen_for_resume());
    }

    #[test]
    fn synthesizes_undervolt_with_default_inheritance() {
        let raw = r#"
[DEFAULT]
CORE: -50
[GENERAL]
Enabled: True
[AC]
Update_Rate_s: 5
[UNDERVOLT.AC]
GPU: -20
"#;
        let cfg = parse_config_str(raw, &test_logger()).expect("valid config");
        assert_eq!(
            cfg.undervolt_for(PowerSource::Ac)
                .unwrap()
                .get(VoltagePlane::Core),
            -50.0
        );
        assert_eq!(
            cfg.undervolt_for(PowerSource::Battery)
                .unwrap()
                .get(VoltagePlane::Core),
            -50.0
        );
        assert_eq!(
            cfg.undervolt_for(PowerSource::Battery)
                .unwrap()
                .get(VoltagePlane::Gpu),
            0.0
        );
    }

    #[test]
    fn clamps_positive_undervolt_and_trip_temp_and_validates_errors() {
        let raw = r#"
[GENERAL]
Enabled: True
[AC]
Update_Rate_s: 0
Trip_Temp_C: 110
[UNDERVOLT]
CORE: 25
CACHE: -10
"#;
        let cfg = parse_config_str(raw, &test_logger()).expect("clamped config");
        assert_eq!(
            cfg.ac.as_ref().unwrap().update_rate,
            Duration::from_millis(1)
        );
        assert_eq!(cfg.ac.as_ref().unwrap().trip_temp_c, Some(97.0));
        assert_eq!(
            cfg.undervolt_for(PowerSource::Ac)
                .unwrap()
                .get(VoltagePlane::Core),
            0.0
        );
        assert_eq!(
            cfg.undervolt_for(PowerSource::Battery)
                .unwrap()
                .get(VoltagePlane::Cache),
            -10.0
        );
    }

    #[test]
    fn rejects_missing_profiles_invalid_booleans_huge_rates_and_bad_headers() {
        assert!(matches!(
            parse_config_str("[GENERAL]\nEnabled: True\n", &test_logger()),
            Err(ConfigError::NoPowerProfiles)
        ));
        assert!(matches!(
            parse_config_str(
                "[GENERAL]\nEnabled: maybe\n[AC]\nUpdate_Rate_s: 5\n",
                &test_logger()
            ),
            Err(ConfigError::InvalidBoolean { .. })
        ));
        assert!(matches!(
            parse_config_str("[AC]\nPL1_Tdp_W: 20\n", &test_logger()),
            Err(ConfigError::MissingUpdateRate { .. })
        ));
        assert!(matches!(
            parse_config_str("[AC]\nUpdate_Rate_s: 1e20\n", &test_logger()),
            Err(ConfigError::InvalidUpdateRate { .. })
        ));
        assert!(matches!(
            parse_config_str("[AC]\nUpdate_Rate_s: 1e308\n", &test_logger()),
            Err(ConfigError::InvalidUpdateRate { .. })
        ));
        assert!(matches!(
            parse_config_str("[A][B]\nUpdate_Rate_s: 5\n", &test_logger()),
            Err(ConfigError::Syntax { .. })
        ));
    }
}
