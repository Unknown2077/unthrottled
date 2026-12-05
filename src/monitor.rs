use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::cpu::{CpuId, uses_fixed_dram_energy_unit};
use crate::daemon::decode_power_source_atomic;
use crate::logger::{Logger, STATUS_LIM, STATUS_OK};
use crate::msr::{
    Capabilities, MsrError, MsrIo, read_all_icc_max_amps, read_all_undervolt_mv,
};
use crate::registers::{
    FIXED_DRAM_ENERGY_UNIT_JOULES, Msr, PowerDomain, RaplUnits, calc_rapl_watts, decode_vcore_mv,
};

const MIN_MONITOR_INTERVAL_SECS: f64 = 0.1;

struct EnergySample {
    domain: PowerDomain,
    energy_unit_joules: f64,
    last_counter: u32,
    last_instant: Instant,
}

pub fn log_initial_monitor_summary(
    msr: &dyn MsrIo,
    capabilities: &Capabilities,
    logger: &Logger,
) -> Result<(), MsrError> {
    if !capabilities.undervolt {
        logger.debug_always("Undervolt offsets: unsupported");
    } else {
        let values = read_all_undervolt_mv(msr, logger)?;
        let summary = values
            .iter()
            .map(|(plane, mv)| format!("{}: {:.2} mV", plane.name(), f64::from(*mv)))
            .collect::<Vec<_>>()
            .join(" | ");
        logger.debug_always(&format!("Undervolt offsets: {summary}"));
    }

    if !capabilities.iccmax {
        logger.debug_always("IccMax: unsupported");
    } else {
        let values = read_all_icc_max_amps(msr, logger)?;
        let summary = values
            .iter()
            .map(|(plane, amps)| format!("{}: {amps:.2} A", plane.name()))
            .collect::<Vec<_>>()
            .join(" | ");
        logger.debug_always(&format!("IccMax: {summary}"));
    }

    Ok(())
}

pub fn run_monitor(
    msr: &dyn MsrIo,
    capabilities: &Capabilities,
    cpuid: Option<CpuId>,
    interval_secs: f64,
    shared_power_source: &AtomicU8,
    stop_signal: &(Mutex<bool>, Condvar),
    logger: &Logger,
) -> Result<(), MsrError> {
    let clamped = interval_secs.max(MIN_MONITOR_INTERVAL_SECS);
    let wait = Duration::try_from_secs_f64(clamped).unwrap_or(Duration::from_secs(1));

    let mut energy_samples = Vec::new();
    if !capabilities.monitor_domains.is_empty() {
        let rapl = RaplUnits::decode(msr.read_cpu(Msr::RaplPowerUnit, 0)?);
        let fixed_dram = cpuid.is_some_and(uses_fixed_dram_energy_unit);

        for &domain in &capabilities.monitor_domains {
            let unit = if domain == PowerDomain::Dram && fixed_dram {
                FIXED_DRAM_ENERGY_UNIT_JOULES
            } else {
                rapl.energy_unit_joules
            };
            let counter = msr.read_cpu(domain.msr(), 0)? as u32;
            energy_samples.push(EnergySample {
                domain,
                energy_unit_joules: unit,
                last_counter: counter,
                last_instant: Instant::now(),
            });
        }
    }

    logger.debug_always("Realtime monitoring of throttling causes:\n");

    let log_to_file = logger.has_log_file();
    let mut used_carriage_return = false;
    let (lock, condvar) = stop_signal;

    loop {
        if *lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
        {
            break;
        }

        let therm = msr.read_bits_cpu(Msr::Ia32ThermStatus, 0, 15, 0)?;
        let causes = [
            ("Thermal", 0u8),
            ("Power", 10),
            ("Current", 12),
            ("Cross-domain", 14),
        ];
        let cause_summary = causes
            .iter()
            .map(|&(label, bit)| {
                let badge = if ((therm >> bit) & 1) == 1 {
                    STATUS_LIM
                } else {
                    STATUS_OK
                };
                format!("{label}: {badge}")
            })
            .collect::<Vec<_>>()
            .join(" - ");

        let perf_raw = msr.read_cpu(Msr::Ia32PerfStatus, 0)?;
        let vcore_mv = decode_vcore_mv(perf_raw);

        let mut metrics = vec![format!("VCore: {vcore_mv:.0} mV")];
        let mut total_watts = 0.0f64;

        for sample in &mut energy_samples {
            let counter = msr.read_cpu(sample.domain.msr(), 0)? as u32;
            let now = Instant::now();
            let elapsed = now.duration_since(sample.last_instant).as_secs_f64();
            let watts = calc_rapl_watts(
                sample.last_counter,
                counter,
                sample.energy_unit_joules,
                elapsed,
            );
            sample.last_counter = counter;
            sample.last_instant = now;
            metrics.push(format!("{}: {watts:.1} W", sample.domain.name()));
            // Package already includes Graphics; DRAM is a separate domain.
            if sample.domain != PowerDomain::Graphics {
                total_watts += watts;
            }
        }
        metrics.push(format!("Total: {total_watts:.1} W"));

        let source = decode_power_source_atomic(shared_power_source.load(Ordering::Relaxed));
        let line = format!(
            "[{}] {cause_summary}  ||  {}",
            source.as_str(),
            metrics.join(" - ")
        );
        if log_to_file || !is_stdout_tty() {
            if used_carriage_return {
                logger.raw("", "\n");
                used_carriage_return = false;
            }
            logger.raw(&line, "\n");
        } else {
            let visible_len = crate::logger::strip_ansi_escapes(&line).len();
            let fits_single_line = terminal_columns().is_some_and(|cols| visible_len < cols);
            if fits_single_line {
                used_carriage_return = true;
                logger.raw(&format!("\r{line}\x1b[K"), "");
            } else {
                if used_carriage_return {
                    logger.raw("", "\n");
                    used_carriage_return = false;
                }
                logger.raw(&line, "\n");
            }
        }

        let guard = lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if *guard {
            break;
        }
        let (guard, _) = condvar
            .wait_timeout(guard, wait)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if *guard {
            break;
        }
    }

    if used_carriage_return {
        logger.raw("", "\n");
    }

    Ok(())
}

fn is_stdout_tty() -> bool {
    // SAFETY: `isatty` has no preconditions and returns 1 for a valid TTY fd.
    unsafe { libc::isatty(libc::STDOUT_FILENO) == 1 }
}

fn terminal_columns() -> Option<usize> {
    let mut winsize: libc::winsize = unsafe { std::mem::zeroed() };
    // SAFETY: `TIOCGWINSZ` writes a `libc::winsize` struct to the valid pointer.
    let rc = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut winsize) };
    if rc == 0 && winsize.ws_col > 0 {
        Some(usize::from(winsize.ws_col))
    } else {
        None
    }
}

pub fn signal_monitor_stop(stop_signal: &Arc<(Mutex<bool>, Condvar)>) {
    let (lock, condvar) = stop_signal.as_ref();
    let mut stopped = lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *stopped = true;
    condvar.notify_all();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::AtomicU32;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct MonitorMockMsr {
        pkg_counter: AtomicU32,
        dram_counter: AtomicU32,
    }

    impl MsrIo for MonitorMockMsr {
        fn online_cpus(&self) -> Result<Vec<u32>, MsrError> {
            Ok(vec![0])
        }

        fn read_cpu(&self, msr: Msr, _cpu: u32) -> Result<u64, MsrError> {
            match msr {
                Msr::RaplPowerUnit => Ok(3u64 | (16u64 << 8) | (10u64 << 16)),
                // Thermal status bit 0 = 1, Power limit bit 10 = 1, sticky log bit 13 = 1 (ignored)
                Msr::Ia32ThermStatus => Ok((1u64 << 0) | (1u64 << 10) | (1u64 << 13)),
                // VCore = 1000 mV (raw = 8192)
                Msr::Ia32PerfStatus => Ok(8192u64 << 32),
                Msr::PkgEnergyStatus => Ok(u64::from(
                    self.pkg_counter.fetch_add(65536, Ordering::Relaxed),
                )),
                Msr::DramEnergyStatus => Ok(u64::from(
                    self.dram_counter.fetch_add(1000, Ordering::Relaxed),
                )),
                Msr::Pp1EnergyStatus => Ok(0),
                _ => Ok(0),
            }
        }

        fn write_cpu(&self, _msr: Msr, _cpu: u32, _value: u64) -> Result<(), MsrError> {
            Ok(())
        }
    }

    #[test]
    fn pre_stopped_monitor_exits_immediately_and_handles_huge_interval() {
        let msr = MonitorMockMsr {
            pkg_counter: AtomicU32::new(u32::MAX - 10),
            dram_counter: AtomicU32::new(0),
        };
        let caps = Capabilities {
            undervolt: false,
            iccmax: false,
            hwp: false,
            monitor_domains: vec![PowerDomain::Package, PowerDomain::Dram],
        };
        let stop = Arc::new((Mutex::new(true), Condvar::new()));
        let logger = Logger::new(false, None).unwrap();

        run_monitor(
            &msr,
            &caps,
            Some(CpuId {
                family: 6,
                model: 85,
                stepping: 4,
            }),
            1e308,
            &AtomicU8::new(0),
            &stop,
            &logger,
        )
        .expect("pre-stopped monitor with huge interval must not panic");
    }

    #[test]
    fn monitor_logs_badges_vcore_and_wakes_promptly_on_stop() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let log_path = std::env::temp_dir().join(format!("unthrottled_mon_{nanos}.log"));
        let logger = Arc::new(Logger::new(false, Some(&log_path)).unwrap());
        let msr = Arc::new(MonitorMockMsr {
            pkg_counter: AtomicU32::new(u32::MAX - 100),
            dram_counter: AtomicU32::new(0),
        });
        let caps = Capabilities {
            undervolt: false,
            iccmax: false,
            hwp: false,
            monitor_domains: vec![PowerDomain::Package, PowerDomain::Dram],
        };
        let stop = Arc::new((Mutex::new(false), Condvar::new()));

        log_initial_monitor_summary(msr.as_ref(), &caps, &logger).unwrap();

        let stop_clone = Arc::clone(&stop);
        let killer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            signal_monitor_stop(&stop_clone);
        });

        run_monitor(
            msr.as_ref(),
            &caps,
            Some(CpuId {
                family: 6,
                model: 142,
                stepping: 12,
            }),
            10.0,
            &AtomicU8::new(0),
            &stop,
            &logger,
        )
        .unwrap();
        killer.join().unwrap();

        let contents = fs::read_to_string(&log_path).unwrap();
        assert!(contents.contains("Undervolt offsets: unsupported"));
        assert!(contents.contains("IccMax: unsupported"));
        assert!(contents.contains("Thermal: LIM"));
        assert!(contents.contains("Power: LIM"));
        assert!(contents.contains("Current: OK"));
        assert!(contents.contains("VCore: 1000 mV"));
        assert!(!contents.contains('\x1b'));

        let _ = fs::remove_file(log_path);
    }
}
