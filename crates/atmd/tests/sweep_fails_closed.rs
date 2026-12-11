//! One test in a binary of its own: it takes away this process's open files for a moment, which would break
//! any test running beside it.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use atmd::procid::{kill_left_by_unreaped, Held};
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::time::Duration;

const LONG: Duration = Duration::from_secs(60);

/// Sets how many files this process may have open, and returns what it was.
fn open_files(limit: Option<libc::rlim_t>) -> libc::rlim_t {
    let mut now = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `now` is a live rlimit, read and then written back with only its soft limit changed.
    unsafe {
        assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut now), 0);
        let was = now.rlim_cur;
        if let Some(limit) = limit {
            now.rlim_cur = limit;
            assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &now), 0);
        }
        was
    }
}

#[test]
fn a_pass_that_cannot_look_is_an_error_and_never_nothing_left() {
    // What the dead leader leaves comes to this process, as it comes to `atmd`, so that it can be reaped here.
    // SAFETY: a prctl that takes integers only.
    assert_eq!(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) }, 0);
    // A session leader with one member, killed and not reaped: what a killed channel keeper looks like.
    let mut leader = Command::new("setsid")
        .args(["sh", "-c", "sleep 60 & echo $!; wait"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(leader.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let member_pid: libc::pid_t = line.trim().parse().unwrap();
    let member = Held::open_pid(member_pid as u32).unwrap().unwrap();
    let dead = Held::open_pid(leader.id()).unwrap().unwrap();
    dead.signal(libc::SIGKILL).unwrap();
    assert!(dead.exited(LONG).unwrap());

    // With no file to open, the pass can read nothing. It must say so, not report that nothing is left.
    let was = open_files(Some(0));
    let blind = kill_left_by_unreaped(leader.id());
    open_files(Some(was));
    let error = blind.expect_err("a pass that could not look found nothing left");
    assert_eq!(error.raw_os_error(), Some(libc::EMFILE), "{error}");
    assert!(!member.exited(Duration::ZERO).unwrap());

    // Able to look again, it finds the member and ends it.
    assert_eq!(kill_left_by_unreaped(leader.id()).unwrap(), 1);
    assert!(member.exited(LONG).unwrap());
    assert_eq!(kill_left_by_unreaped(leader.id()).unwrap(), 0);
    leader.wait().unwrap();
    // SAFETY: waits for one process that is now this one's child; the status is not wanted.
    let reaped = unsafe { libc::waitpid(member_pid, std::ptr::null_mut(), 0) };
    assert_eq!(reaped, member_pid);
}
