//! Run a private real atmd with specific syscalls denied by a test-only seccomp filter.

#![allow(clippy::panic, clippy::unwrap_used)]

mod support;

use std::fs;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::Command;
use support::Sandbox;

fn load(offset: usize) -> libc::sock_filter {
    libc::sock_filter {
        code: (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16,
        jt: 0,
        jf: 0,
        k: offset as u32,
    }
}

fn eq(value: u32, otherwise_skip: u8) -> libc::sock_filter {
    libc::sock_filter {
        code: (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16,
        jt: 0,
        jf: otherwise_skip,
        k: value,
    }
}

fn ret(value: u32) -> libc::sock_filter {
    libc::sock_filter {
        code: (libc::BPF_RET | libc::BPF_K) as u16,
        jt: 0,
        jf: 0,
        k: value,
    }
}

const NR: usize = std::mem::offset_of!(libc::seccomp_data, nr);
// Classic BPF loads a native-endian word; select the low 32 bits of getsockopt's int arguments.
const LEVEL: usize = std::mem::offset_of!(libc::seccomp_data, args)
    + size_of::<u64>()
    + if cfg!(target_endian = "big") { 4 } else { 0 };
const OPTNAME: usize = LEVEL + size_of::<u64>();

fn filter(command: &mut Command, mut instructions: Vec<libc::sock_filter>) {
    // SAFETY: the child only makes prctl calls and constructs errno errors before exec. Its copy
    // of the filter instructions stays alive through both calls.
    unsafe {
        command.pre_exec(move || {
            let program = libc::sock_fprog {
                len: instructions.len() as u16,
                filter: instructions.as_mut_ptr(),
            };
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                || libc::prctl(
                    libc::PR_SET_SECCOMP,
                    libc::SECCOMP_MODE_FILTER,
                    &raw const program,
                ) != 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

fn peerpidfd_error(command: &mut Command, error: i32) {
    filter(
        command,
        vec![
            load(NR),
            eq(libc::SYS_getsockopt as u32, 5),
            load(LEVEL),
            eq(libc::SOL_SOCKET as u32, 3),
            load(OPTNAME),
            eq(libc::SO_PEERPIDFD as u32, 1),
            ret(libc::SECCOMP_RET_ERRNO | error as u32),
            ret(libc::SECCOMP_RET_ALLOW),
        ],
    );
}

fn has_peerpidfd() -> bool {
    let (stream, _peer) = UnixStream::pair().unwrap();
    let mut fd: libc::c_int = -1;
    let mut len = size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: the descriptor is live and the two output pointers are valid for the call.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERPIDFD,
            (&raw mut fd).cast(),
            &mut len,
        )
    };
    if rc == 0 {
        // SAFETY: success returned a new descriptor owned by the caller.
        drop(unsafe { OwnedFd::from_raw_fd(fd) });
        return true;
    }
    let error = io::Error::last_os_error();
    assert_eq!(error.raw_os_error(), Some(libc::ENOPROTOOPT), "{error}");
    false
}

fn atm(sb: &Sandbox, args: &[&str]) -> String {
    let output = sb.atm(args);
    assert!(
        output.status.success(),
        "atm {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn check_person(sb: &Sandbox) {
    let login = Command::new("id").arg("-un").output().unwrap();
    assert!(login.status.success());
    let login = String::from_utf8(login.stdout).unwrap();
    assert_eq!(atm(sb, &["me"]), format!("@{login}"));
}

#[test]
fn missing_peerpidfd_still_identifies_person_and_agent() {
    let sb = Sandbox::scripted();
    let mut daemon = sb.atmd_with(&[], |command| peerpidfd_error(command, libc::ENOPROTOOPT));
    check_person(&sb);
    atm(&sb, &["start", "reviewer", "--harness", "claude"]);
    let command = r#""$ATM" me"#;
    // The scripted harness logs its command's status and stdout before replying.
    let reply = atm(
        &sb,
        &[
            "send",
            "reviewer",
            "--wait",
            &format!("run {command} ; say done"),
        ],
    );
    assert!(reply.ends_with("\nreviewer: done\n"), "{reply:?}");
    assert_eq!(
        sb.logged("ran"),
        [format!("{command} -> 0: reviewer (ephemeral)")]
    );
    atm(&sb, &["stop", "reviewer"]);
    daemon.child.kill().unwrap();
    daemon.child.wait().unwrap();
    let stderr = daemon.stderr();
    assert_eq!(stderr.matches("using weaker caller identity").count(), 1);
}

#[test]
fn fallback_holds_peers_before_they_send_a_request() {
    let sb = Sandbox::new();
    let daemon = sb.atmd_with(&[], |command| peerpidfd_error(command, libc::ENOPROTOOPT));
    let idle: Vec<_> = (0..2)
        .map(|_| UnixStream::connect(sb.paths.socket()).unwrap())
        .collect();
    // This later connection is behind both idle sockets in the listener's accept queue.
    check_person(&sb);
    let pid = std::process::id().to_string();
    let holds = fs::read_dir(format!("/proc/{}/fdinfo", daemon.child.id()))
        .unwrap()
        .flatten()
        .filter_map(|entry| fs::read_to_string(entry.path()).ok())
        .filter(|info| {
            info.lines()
                .any(|line| line.strip_prefix("Pid:").is_some_and(|p| p.trim() == pid))
        })
        .count();
    // At most one other hold on our pid could remain from the daemon startup readiness probe.
    assert!(holds >= idle.len(), "only {holds} early peer holds");
}

#[test]
fn unexpected_peerpidfd_error_refuses_the_request() {
    let sb = Sandbox::new();
    let _daemon = sb.atmd_with(&[], |command| peerpidfd_error(command, libc::EINVAL));
    let output = sb.atm(&["me"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("cannot tell who is calling"));
}

#[test]
fn peerpidfd_identifies_person_even_if_pidfd_open_is_denied() {
    if !has_peerpidfd() {
        // Write directly so libtest's output capture does not hide a skip on success.
        writeln!(
            io::stderr(),
            "skipping strong-path check: kernel lacks SO_PEERPIDFD"
        )
        .unwrap();
        return;
    }
    let sb = Sandbox::new();
    let _daemon = sb.atmd_with(&[], |command| {
        filter(
            command,
            vec![
                load(NR),
                eq(libc::SYS_pidfd_open as u32, 1),
                ret(libc::SECCOMP_RET_ERRNO | libc::EPERM as u32),
                ret(libc::SECCOMP_RET_ALLOW),
            ],
        );
    });
    check_person(&sb);
}
