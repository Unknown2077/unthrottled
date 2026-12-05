mod cli;
mod config;
mod cpu;
mod daemon;
mod dbus;
mod logger;
mod mmio;
mod monitor;
mod msr;
mod platform;
mod power;
mod registers;

use std::process::ExitCode;
use std::sync::atomic::AtomicU8;
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use clap::Parser;
use signal_hook::consts::signal::{SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

use crate::cli::CliArgs;
use crate::config::load_config_file;
use crate::cpu::detect_cpu;
use crate::daemon::{DaemonEvent, DaemonRunner, HardwareController, RegisterPlan};
use crate::dbus::{query_upower_on_battery, run_dbus_listener};
use crate::logger::Logger;
use crate::mmio::open_mchbar_power_limit;
use crate::monitor::{log_initial_monitor_summary, run_monitor, signal_monitor_stop};
use crate::msr::{LinuxMsr, MsrIo, probe_capabilities};
use crate::platform::check_kernel;
use crate::power::{LinuxPowerDetector, PowerDetector};
use crate::registers::{Msr, PlatformInfo};

fn main() -> ExitCode {
    let args = CliArgs::parse();

    let logger = match Logger::new(args.debug, args.log.as_deref()) {
        Ok(logger) => Arc::new(logger),
        Err(err) => {
            eprintln!("[E] Unable to write to the log file: {err}");
            return ExitCode::FAILURE;
        }
    };

    match run(args, Arc::clone(&logger)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            logger.error(&msg);
            ExitCode::FAILURE
        }
    }
}

fn run(args: CliArgs, logger: Arc<Logger>) -> Result<(), String> {
    logger.info("Loading config file.");
    let config = load_config_file(&args.config, &logger).map_err(|err| err.to_string())?;
    if !config.enabled {
        logger.info("unthrottled is disabled in config file... Quitting.");
        return Ok(());
    }

    let cpuid = if !args.force {
        check_kernel(&logger).map_err(|err| err.to_string())?;
        let (detected_id, arch_name) = detect_cpu().map_err(|err| err.to_string())?;
        logger.info(&format!("Detected CPU architecture: Intel {arch_name}"));
        Some(detected_id)
    } else {
        None
    };

    LinuxMsr::unlock_allow_writes(&logger);

    let msr: Arc<dyn MsrIo> = Arc::new(LinuxMsr);
    let capabilities = probe_capabilities(msr.as_ref(), args.monitor.is_some(), &logger);

    let power_detector = LinuxPowerDetector::new(query_upower_on_battery);
    let initial_source = power_detector.detect(&config.sysfs_power_path, &logger);

    let platform_info = PlatformInfo::decode(
        msr.read_cpu(Msr::PlatformInfo, 0)
            .map_err(|err| err.to_string())?,
    );
    if logger.is_debug() {
        for (name, val) in platform_info.debug_entries() {
            logger.debug(&format!("cpu platform info: {name} = {val}"));
        }
    }

    let regs = RegisterPlan::compute(platform_info, &config, msr.as_ref(), &logger)
        .map_err(|err| err.to_string())?;

    let mmio = open_mchbar_power_limit(&logger);
    let controller = HardwareController::new(
        Arc::clone(&msr),
        mmio,
        capabilities.clone(),
        Arc::clone(&logger),
    );

    let shared_power_source = Arc::new(AtomicU8::new(0));
    let resume_required = config.should_listen_for_resume();
    let listen_resume_if_available = config.enabled && config.autoreload;

    let runner = DaemonRunner::new(
        args.config.clone(),
        config,
        regs,
        controller,
        Box::new(power_detector),
        initial_source,
        Arc::clone(&shared_power_source),
        Arc::clone(&logger),
    );

    runner.apply_initial().map_err(|err| err.to_string())?;

    if args.monitor.is_some() {
        log_initial_monitor_summary(msr.as_ref(), &capabilities, &logger)
            .map_err(|err| err.to_string())?;
    }

    let (event_tx, event_rx) = mpsc::channel::<DaemonEvent>();
    spawn_signal_thread(event_tx.clone())?;

    let dbus_tx = event_tx.clone();
    let dbus_logger = Arc::clone(&logger);
    thread::Builder::new()
        .name("dbus-listener".to_owned())
        .spawn(move || {
            let result = run_dbus_listener(
                resume_required,
                listen_resume_if_available,
                dbus_tx.clone(),
                &dbus_logger,
            );
            let event = match result {
                Ok(()) => DaemonEvent::DbusDisconnected(None),
                Err(err) => DaemonEvent::DbusDisconnected(Some(err.to_string())),
            };
            let _ = dbus_tx.send(event);
        })
        .map_err(|err| format!("failed to spawn D-Bus listener thread: {err}"))?;

    let monitor_stop = Arc::new((Mutex::new(false), Condvar::new()));
    let monitor_handle = if let Some(rate) = args.monitor {
        let mon_msr = Arc::clone(&msr);
        let mon_caps = capabilities;
        let mon_power = Arc::clone(&shared_power_source);
        let mon_stop = Arc::clone(&monitor_stop);
        let mon_logger = Arc::clone(&logger);
        let handle = thread::Builder::new()
            .name("monitor".to_owned())
            .spawn(move || {
                if let Err(err) = run_monitor(
                    mon_msr.as_ref(),
                    &mon_caps,
                    cpuid,
                    rate,
                    &mon_power,
                    &mon_stop,
                    &mon_logger,
                ) {
                    mon_logger.error(&format!("Monitor thread failed: {err}"));
                }
            })
            .map_err(|err| format!("failed to spawn monitor thread: {err}"))?;
        Some(handle)
    } else {
        None
    };

    logger.info("Starting main loop.");
    let run_result = runner.run(event_rx);

    signal_monitor_stop(&monitor_stop);
    if let Some(handle) = monitor_handle {
        let _ = handle.join();
    }

    run_result.map_err(|err| err.to_string())
}

fn spawn_signal_thread(tx: mpsc::Sender<DaemonEvent>) -> Result<(), String> {
    let mut signals = Signals::new([SIGINT, SIGTERM])
        .map_err(|err| format!("failed to register signal handlers: {err}"))?;
    thread::Builder::new()
        .name("signal-handler".to_owned())
        .spawn(move || {
            if signals.forever().next().is_some() {
                let _ = tx.send(DaemonEvent::Shutdown);
            }
        })
        .map_err(|err| format!("failed to spawn signal handler thread: {err}"))?;
    Ok(())
}
