//! Keeps a durable copy of the webmail settings directory in one Kubernetes Secret.
//!
//! A port of `settings-sync/sync.py`; the README describes the behaviour. Log lines, the environment, exit codes
//! and the requests are those of the Python program.

mod api;
mod env;
mod snapshot;
mod sync;
mod watch;

use std::process::ExitCode;
use std::time::Duration;

use watch::{LoopError, Watcher};

fn log(msg: &str) {
    println!("{msg}");
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("cmlw-settings-sync: {msg}");
            ExitCode::FAILURE
        }
    }
}

/// An `Err` is what ends the Python program with a traceback: exit 1, the text on stderr.
fn run() -> Result<(), String> {
    let cfg = env::Config::from_env()?;
    let api = api::Api::new(&cfg)?;
    let once = std::env::args_os().skip(1).any(|a| a == "--once");
    let interval = cfg.interval;
    let mut watcher = None;
    if !once {
        // the watch comes before the first pass so no change falls between the two
        match Watcher::new(&cfg.data_dir) {
            Ok(w) => watcher = Some(w),
            Err(e) => log(&format!(
                "bulwark-settings-sync: inotify is not available ({e}); checking every {} s instead",
                env::general(interval)
            )),
        }
    }
    let mut last = None;
    match api.read() {
        Ok(Some(stored)) if !stored.is_empty() => match snapshot::checksum_of_archive(&stored) {
            Ok(digest) => last = Some(digest),
            Err(kind) => log_unreadable_secret(kind),
        },
        Ok(_) => {}
        Err(e) => log_unreadable_secret(e.0),
    }
    log(&format!(
        "bulwark-settings-sync: started; the Secret {}",
        if last.is_some() {
            "holds a copy"
        } else {
            "is empty"
        }
    ));

    let mut syncer = sync::Syncer {
        api: &api,
        root: &cfg.data_dir,
        max_encoded: cfg.max_encoded,
        last,
    };

    if once {
        syncer.do_pass()?;
        return Ok(());
    }
    if let Some(mut watcher) = watcher {
        log(&format!(
            "bulwark-settings-sync: watching the data directory for changes (inotify, {} s debounce)",
            env::general(cfg.debounce)
        ));
        // runs the pass at start
        match watch::watch_loop(
            &mut watcher,
            || syncer.do_pass(),
            cfg.debounce,
            interval,
            watch::MAX_WAIT,
            &watch::monotonic(),
        ) {
            Ok(()) => return Ok(()),
            Err(LoopError::Pass(msg)) => return Err(msg),
            Err(LoopError::Watch(e)) => log(&format!(
                "bulwark-settings-sync: the watch failed ({e}); checking every {} s instead",
                env::general(interval)
            )),
        }
    }
    loop {
        syncer.do_pass()?;
        // as time.sleep(): a negative, endless or undefined period ends the program
        let pause = Duration::try_from_secs_f64(interval)
            .map_err(|_| "INTERVAL is not a usable sleep length".to_string())?;
        std::thread::sleep(pause);
    }
}

fn log_unreadable_secret(kind: &str) {
    log(&format!(
        "bulwark-settings-sync: could not read the Secret ({kind}); will write on the first change"
    ));
}
