use std::path::PathBuf;
use std::time::Duration;

use clap::Parser;

pub const DEFAULT_CONFIG_PATH: &str = "/etc/throttled.conf";

#[derive(Debug, Clone, Parser)]
#[command(
    name = "unthrottled",
    version,
    about = "Override Intel CPU thermal and power throttling limits"
)]
pub struct CliArgs {
    #[arg(long, conflicts_with = "monitor", help = "Add debug info and register readback checks")]
    pub debug: bool,

    #[arg(
        long,
        value_name = "UPDATE_RATE",
        num_args = 0..=1,
        default_missing_value = "1.0",
        value_parser = parse_positive_finite_duration_secs,
        conflicts_with = "debug",
        help = "Realtime monitoring of throttling causes and power (default 1s)"
    )]
    pub monitor: Option<f64>,

    #[arg(
        long,
        default_value = DEFAULT_CONFIG_PATH,
        value_name = "PATH",
        help = "Override default config file path"
    )]
    pub config: PathBuf,

    #[arg(long, help = "Bypass kernel and CPU compatibility checks (experts only)")]
    pub force: bool,

    #[arg(long, value_name = "PATH", help = "Log to file instead of stdout/stderr")]
    pub log: Option<PathBuf>,
}

fn parse_positive_finite_duration_secs(raw: &str) -> Result<f64, String> {
    let number: f64 = raw
        .parse()
        .map_err(|_| format!("'{raw}' is not a valid number"))?;
    if !number.is_finite() || number <= 0.0 || Duration::try_from_secs_f64(number).is_err() {
        return Err(format!("'{raw}' must be a finite positive duration in seconds"));
    }
    Ok(number)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_throttled() {
        let args = CliArgs::try_parse_from(["unthrottled"]).expect("default parse should succeed");
        assert!(!args.debug);
        assert!(args.monitor.is_none());
        assert_eq!(args.config, PathBuf::from(DEFAULT_CONFIG_PATH));
        assert!(!args.force);
        assert!(args.log.is_none());
    }

    #[test]
    fn monitor_accepts_default_and_custom_rate() {
        let default_mon = CliArgs::try_parse_from(["unthrottled", "--monitor"])
            .expect("bare --monitor should default to 1.0s");
        assert_eq!(default_mon.monitor, Some(1.0));

        let custom_mon = CliArgs::try_parse_from(["unthrottled", "--monitor", "0.25"])
            .expect("custom --monitor rate should parse");
        assert_eq!(custom_mon.monitor, Some(0.25));
    }

    #[test]
    fn rejects_invalid_monitor_rate_and_conflicts() {
        assert!(CliArgs::try_parse_from(["unthrottled", "--monitor", "0"]).is_err());
        assert!(CliArgs::try_parse_from(["unthrottled", "--monitor", "-2.5"]).is_err());
        assert!(CliArgs::try_parse_from(["unthrottled", "--monitor", "nan"]).is_err());
        assert!(CliArgs::try_parse_from(["unthrottled", "--monitor", "inf"]).is_err());
        assert!(CliArgs::try_parse_from(["unthrottled", "--monitor", "1e20"]).is_err());
        assert!(CliArgs::try_parse_from(["unthrottled", "--monitor", "1e308"]).is_err());
        assert!(CliArgs::try_parse_from(["unthrottled", "--debug", "--monitor"]).is_err());
    }
}
