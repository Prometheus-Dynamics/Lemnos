//! `lemnos-orion [--log-level error|warn|info|debug]`: publishes every device lemnosd serves to
//! Orion.

use std::process::ExitCode;
use std::sync::{Arc, mpsc};

use lemnos_orion::config::{Config, parse_log_level};
use lemnos_orion::{
    Shared, calls, files, log, log_error, log_warn, publish, set_log_level, source,
};

fn main() -> ExitCode {
    lemnos_linux_sys::stderr::stamp_unless_journal();
    let env_level = std::env::var("LEMNOS_LOG").ok();
    match parse_log_level(env_level.as_deref(), std::env::args().skip(1)) {
        Ok(level) => set_log_level(level),
        Err(error) => {
            log_error(&error);
            return ExitCode::FAILURE;
        }
    }
    let config = match Config::from_env() {
        Ok(config) => config,
        Err(error) => {
            log_error(&error);
            return ExitCode::FAILURE;
        }
    };
    // As root, the drop to the identity the environment names, before any thread starts.
    if let Some(run_as) = &config.run_as {
        match lemnos_linux_sys::privilege::observe() {
            Ok(now) if now.euid == 0 => {
                if let Err(error) = lemnos_orion::privilege::drop_as(run_as) {
                    log_error(&error);
                    return ExitCode::FAILURE;
                }
            }
            Ok(_) => log_warn("not root: running as this user, without a drop"),
            Err(error) => {
                log_error(&format!("reading the credentials: {error}"));
                return ExitCode::FAILURE;
            }
        }
    }
    let shared = match Shared::new() {
        Ok(shared) => Arc::new(shared),
        Err(error) => {
            log_error(&format!("cannot make the wake-up socket: {error}"));
            return ExitCode::FAILURE;
        }
    };
    let (jobs, queue) = mpsc::channel();
    let mut threads = vec![
        {
            let socket = config.lemnosd_socket.clone();
            let shared = Arc::clone(&shared);
            let period = config.period;
            let samples_period = config.samples_period;
            std::thread::Builder::new()
                .name("lemnosd".to_owned())
                .spawn(move || source::run(&socket, &shared, period, samples_period))
        },
        {
            let socket = config.lemnosd_socket.clone();
            let shared = Arc::clone(&shared);
            let lease = config.lease;
            std::thread::Builder::new()
                .name("calls".to_owned())
                .spawn(move || calls::run(&socket, &queue, &shared, lease))
        },
        {
            let config = config.clone();
            let shared = Arc::clone(&shared);
            std::thread::Builder::new()
                .name("files".to_owned())
                .spawn(move || files::run(&config, &shared))
        },
    ];
    // The named files are served only when `LEMNOS_ORION_NAMED_FILES` names their device.
    if let Some(device) = lemnos_orion::named::Lemnosd::device_from_env() {
        let (address, socket) = (config.orion.clone(), config.lemnosd_socket.clone());
        let shared = Arc::clone(&shared);
        threads.push(
            std::thread::Builder::new()
                .name("named".to_owned())
                .spawn(move || {
                    lemnos_orion::named::run(&address, &socket, &device, &shared);
                }),
        );
    }
    for thread in threads {
        if let Err(error) = thread {
            log(&format!("cannot start a thread: {error}"));
            return ExitCode::FAILURE;
        }
    }
    if let Some(notice) = lemnos_orion::links::start_notice(&config.links) {
        log(notice);
    }
    // One thread per USB function whose endpoints are offered as a link.
    for link in config.links.clone() {
        let config = config.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("link-{}", link.link))
            .spawn(move || lemnos_orion::links::run(&config, &link));
        if let Err(error) = spawned {
            log(&format!("cannot start a link thread: {error}"));
            return ExitCode::FAILURE;
        }
    }
    publish::run(&config, &shared, &jobs);
    // A configuration the comm core refuses is a failure of the service, not a clean stop.
    if shared.refusal().is_some() {
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
