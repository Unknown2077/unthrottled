use std::fs;
use std::path::PathBuf;

use crate::config::PowerSource;
use crate::logger::Logger;

pub trait PowerDetector: Send {
    fn detect(&self, sysfs_glob: &str, logger: &Logger) -> PowerSource;
}

pub struct LinuxPowerDetector<F>
where
    F: Fn() -> Result<bool, String> + Send,
{
    upower_fallback: F,
}

impl<F> LinuxPowerDetector<F>
where
    F: Fn() -> Result<bool, String> + Send,
{
    pub fn new(upower_fallback: F) -> Self {
        Self { upower_fallback }
    }
}

impl<F> PowerDetector for LinuxPowerDetector<F>
where
    F: Fn() -> Result<bool, String> + Send,
{
    fn detect(&self, sysfs_glob: &str, logger: &Logger) -> PowerSource {
        let mut paths: Vec<PathBuf> = match glob::glob(sysfs_glob) {
            Ok(entries) => entries.filter_map(Result::ok).collect(),
            Err(err) => {
                logger.warn(&format!(
                    "Invalid Sysfs_Power_Path pattern '{sysfs_glob}': {err}. Trying UPower."
                ));
                Vec::new()
            }
        };
        paths.sort();

        let mut values = Vec::new();
        let mut errors = Vec::new();

        for path in paths {
            match read_online_flag(&path) {
                Ok(val) => values.push(val),
                Err(err) => errors.push(format!("{}: {err}", path.display())),
            }
        }

        if values.contains(&1) {
            if !errors.is_empty() {
                logger.warn(&format!(
                    "Sysfs_Power_Path read failed for {} path(s): {}",
                    errors.len(),
                    errors.join("; ")
                ));
            }
            return PowerSource::Ac;
        }

        if !values.is_empty() && errors.is_empty() {
            return PowerSource::Battery;
        }

        if !errors.is_empty() {
            logger.warn(&format!(
                "Sysfs_Power_Path read failed for {} path(s): {}. Trying UPower method.",
                errors.len(),
                errors.join("; ")
            ));
        } else {
            logger.warn("No valid Sysfs_Power_Path found! Trying UPower method.");
        }

        match (self.upower_fallback)() {
            Ok(on_battery) => {
                if on_battery {
                    PowerSource::Battery
                } else {
                    PowerSource::Ac
                }
            }
            Err(_) => {
                logger.warn(
                    "No valid power detection methods found. Assuming that the system is running on battery power.",
                );
                PowerSource::Battery
            }
        }
    }
}

fn read_online_flag(path: &PathBuf) -> Result<u8, String> {
    let raw = fs::read_to_string(path).map_err(|err| err.to_string())?;
    let val: u8 = raw
        .trim()
        .parse()
        .map_err(|_| format!("expected 0 or 1, got '{}'", raw.trim()))?;
    if val != 0 && val != 1 {
        return Err(format!("expected 0 or 1, got {val}"));
    }
    Ok(val)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("unthrottled_{label}_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn detects_ac_when_any_adapter_is_online() {
        let dir = unique_temp_dir("ac_multi");
        fs::write(dir.join("AC0"), "0\n").unwrap();
        fs::write(dir.join("AC1"), "1\n").unwrap();

        let detector = LinuxPowerDetector::new(|| Err("no dbus".to_owned()));
        let logger = Logger::new(false, None).unwrap();
        let pattern = format!("{}/AC*", dir.display());

        assert_eq!(detector.detect(&pattern, &logger), PowerSource::Ac);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn detects_battery_when_all_adapters_offline() {
        let dir = unique_temp_dir("bat");
        fs::write(dir.join("AC0"), "0\n").unwrap();

        let detector = LinuxPowerDetector::new(|| Ok(false));
        let logger = Logger::new(false, None).unwrap();
        let pattern = format!("{}/AC*", dir.display());

        assert_eq!(detector.detect(&pattern, &logger), PowerSource::Battery);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn falls_back_to_upower_when_sysfs_missing() {
        let detector = LinuxPowerDetector::new(|| Ok(false));
        let logger = Logger::new(false, None).unwrap();
        assert_eq!(
            detector.detect("/nonexistent/unthrottled_power_*", &logger),
            PowerSource::Ac
        );
    }
}
