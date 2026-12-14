use atm_core::limits::{BLOCKER_TIMEOUT, REPEAT_FLOOR, RETRY_GAP, WAIT_LIMIT};
use atm_core::paths::Paths;
use atmd::daemon;
use atmd::daemon::FOLLOW_WRITE;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let arg = args.next();
    if let Some(arg) = arg
        .as_deref()
        .filter(|arg| *arg != atmd::update::CHECK_SEATS_ARG)
    {
        if arg == daemon::CHILD_ARG {
            return match daemon::channel_child(args) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("atmd: cannot exec channel: {error}");
                    ExitCode::FAILURE
                }
            };
        }
        if arg == atmd::update::RUN_ARG {
            return match atmd::update::run(args) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("atmd: {error}");
                    ExitCode::FAILURE
                }
            };
        }
        eprintln!("atmd: takes no arguments");
        return ExitCode::FAILURE;
    }
    let home = std::env::var_os("HOME");
    // Every box is built around the home folder, so there is no running without one.
    let host_home = home
        .as_ref()
        .and_then(|home| std::fs::canonicalize(home).ok());
    let Some(host_home) = host_home.filter(|home| home.is_dir()) else {
        eprintln!("atmd: HOME is not set to an existing folder");
        return ExitCode::FAILURE;
    };
    // A test seam: the daemon's own tests run a stand-in that needs no user namespace.
    let bwrap_exe = std::env::var_os("ATM_CORE_BWRAP")
        .filter(|path| !path.is_empty())
        .map_or_else(|| PathBuf::from("/usr/bin/bwrap"), PathBuf::from);
    let paths = Paths::resolve(
        std::env::var_os("ATM_CORE_HOME"),
        home,
        std::env::var_os("XDG_CONFIG_HOME"),
    );
    let timeout = duration("ATM_CORE_BLOCKER_TIMEOUT_MS", BLOCKER_TIMEOUT);
    let wait_limit = duration("ATM_CORE_WAIT_LIMIT_MS", WAIT_LIMIT);
    // A test seam: how long a following client may leave its replies unread before it is dropped.
    let follow_write = duration("ATM_CORE_FOLLOW_WRITE_MS", FOLLOW_WRITE);
    // Test seams: the shortest repeat a schedule may have, and the time between a firing's tries.
    let repeat_floor = duration("ATM_CORE_REPEAT_FLOOR_MS", REPEAT_FLOOR);
    let retry_gap = duration("ATM_CORE_RETRY_GAP_MS", RETRY_GAP);
    // Test seams: how long an exchange with a paired daemon may take, how soon the peer door tries again to
    // bind its address, and how long the asker waits between attempts.
    let peer_exchange = duration("ATM_CORE_PEER_EXCHANGE_MS", daemon::peer::EXCHANGE);
    let peer_bind_again = duration("ATM_CORE_PEER_BIND_AGAIN_MS", daemon::peer::BIND_AGAIN);
    let peer_ask_again = duration("ATM_CORE_PEER_ASK_AGAIN_MS", daemon::peer::ASK_AGAIN);
    let peer_ask_again = if peer_ask_again.is_zero() {
        daemon::peer::ASK_AGAIN
    } else {
        peer_ask_again
    };
    let limits = daemon::Limits {
        timeout,
        wait_limit,
        follow_write,
        repeat_floor,
        retry_gap,
        peer_exchange,
        peer_bind_again,
        peer_ask_again,
        peer_ship_again: duration("ATM_CORE_PEER_SHIP_AGAIN_MS", daemon::peer::SHIP_AGAIN),
    };
    if arg.is_some() {
        let (Some(state), Some(atm), None) = (args.next(), args.next(), args.next()) else {
            eprintln!("atmd: usage: atmd --check-seats STATE INSTALLED_ATM");
            return ExitCode::FAILURE;
        };
        let checked = daemon::check_seats(
            paths,
            state.into(),
            bwrap_exe,
            host_home,
            atm.into(),
            limits,
        )
        .and_then(|report| {
            let stdout = std::io::stdout().lock();
            if std::env::var_os(atmd::update::CHECK_SEATS_REPORT)
                .is_some_and(|version| version == "2")
            {
                serde_json::to_writer(stdout, &report)?;
            } else {
                // Older installed updaters know only an array. They still collect stderr in the log.
                for warning in report.warnings {
                    eprintln!("stopped seat warning: {warning}");
                }
                serde_json::to_writer(stdout, &report.blocking)?;
            }
            Ok(())
        });
        return match checked {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("atmd: cannot check seats: {error}");
                ExitCode::FAILURE
            }
        };
    }
    match daemon::run(paths, bwrap_exe, host_home, limits) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("atmd: {error}");
            ExitCode::FAILURE
        }
    }
}

fn duration(name: &str, default: Duration) -> Duration {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .map_or(default, Duration::from_millis)
}
