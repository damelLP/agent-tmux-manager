//! `atm-standin`: test tooling, not a mode of `atmd`. Serves atm's real protocol on the socket of a private
//! `ATM_CORE_HOME` and plays scripted agents, so chat can be tried and tested with no real daemon or harness.
//!
//! Every caller is the person whose login runs it. Speeds: `ATM_STANDIN_BEAT_MS` (between two steps, default
//! 1800) and `ATM_STANDIN_HOLD_MS` (the hold after an interrupt, default 120000).

mod seats;
mod serve;
mod world;

use atm_core::address::Address;
use atm_core::paths::Paths;
use serve::Shared;
use std::fs::{self, DirBuilder};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::ExitCode;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;
use world::{Timing, World};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("atm-standin: {message}");
            ExitCode::FAILURE
        }
    }
}

fn env_ms(name: &str, default: u64) -> Result<u64, String> {
    match std::env::var(name) {
        Ok(text) => text
            .parse()
            .map_err(|_| format!("{name} must be a number of milliseconds")),
        Err(_) => Ok(default),
    }
}

fn run() -> Result<(), String> {
    // Never the default state folder: that is where a real atmd would live.
    let root = std::env::var_os("ATM_CORE_HOME")
        .filter(|r| !r.is_empty())
        .ok_or("set ATM_CORE_HOME to a private folder; the stand-in never uses the default one")?;
    let paths = Paths::at(root);
    let defaults = Timing::default();
    let timing = Timing {
        beat_ms: env_ms("ATM_STANDIN_BEAT_MS", defaults.beat_ms)?,
        hold_ms: env_ms("ATM_STANDIN_HOLD_MS", defaults.hold_ms)?,
    };
    let login = std::env::var("USER")
        .ok()
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| "owner".into());
    let me: Address = format!("@{login}")
        .parse()
        .map_err(|e| format!("cannot use the login as an address: {e}"))?;

    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(paths.run())
        .map_err(|e| format!("cannot create {}: {e}", paths.run().display()))?;
    let socket = paths.socket();
    if UnixStream::connect(&socket).is_ok() {
        return Err(format!("something already answers on {}", socket.display()));
    }
    let _ = fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket)
        .map_err(|e| format!("cannot listen on {}: {e}", socket.display()))?;
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("cannot protect {}: {e}", socket.display()))?;

    let now = serve::now();
    let mut world = World::new(me.clone(), paths, timing, now)
        .map_err(|e| format!("cannot seed stand-in seats: {e}"))?;
    if std::env::var("ATM_STANDIN_WEB_DEMO").as_deref() == Ok("1") {
        world.web_demo(now);
    }
    let shared = Arc::new(Shared {
        world: Mutex::new(world),
        changed: Condvar::new(),
    });
    let ticker = Arc::clone(&shared);
    thread::Builder::new()
        .name("tick".into())
        .spawn(move || loop {
            thread::sleep(Duration::from_millis(100));
            ticker.change(|w, now| w.tick(now));
        })
        .map_err(|e| format!("cannot start the clock: {e}"))?;

    eprintln!(
        "atm-standin: serving {} as {me} (beat {} ms, hold {} ms)",
        socket.display(),
        timing.beat_ms,
        timing.hold_ms
    );
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let shared = Arc::clone(&shared);
        let me = me.clone();
        let _ = thread::Builder::new().spawn(move || {
            let _ = serve::handle(&shared, &me, stream);
        });
    }
    Ok(())
}
