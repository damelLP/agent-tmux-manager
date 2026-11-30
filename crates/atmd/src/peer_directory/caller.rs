//! Local Unix peer proof, never a caller-supplied pane or name.

use crate::{discovery::collect_ancestor_pids, tmux};
use atm_tmux::RealTmuxClient;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use tokio::net::UnixStream;

#[derive(Debug)]
pub(crate) struct LocalPeer {
    pid: u32,
    pidfd: OwnedFd,
}

impl LocalPeer {
    pub(crate) fn capture(stream: &UnixStream) -> Option<Self> {
        let cred = stream.peer_cred().ok()?;
        // SAFETY: geteuid has no preconditions and does not write memory.
        if cred.uid() != unsafe { libc::geteuid() } {
            return None;
        }
        let pid = u32::try_from(cred.pid()?).ok().filter(|pid| *pid > 0)?;
        let mut fd: libc::c_int = -1;
        let mut len = std::mem::size_of_val(&fd) as libc::socklen_t;
        // SAFETY: the valid AF_UNIX socket is borrowed for the call, and fd/len
        // have the sizes and lifetimes getsockopt needs for this Linux option.
        let result = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERPIDFD,
                (&mut fd as *mut libc::c_int).cast(),
                &mut len,
            )
        };
        if result != 0 || fd < 0 {
            return None;
        }
        // SAFETY: SO_PEERPIDFD returned a new owned close-on-exec descriptor.
        let pidfd = unsafe { OwnedFd::from_raw_fd(fd) };
        Some(Self { pid, pidfd })
    }

    pub(super) fn live(&self) -> bool {
        let mut probe = libc::pollfd {
            fd: self.pidfd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: exactly one initialized pollfd, and a zero timeout never waits.
        (unsafe { libc::poll(&mut probe, 1, 0) }) == 0
    }

    pub(super) async fn pane(&self, tmux_client: &RealTmuxClient) -> Option<String> {
        if !self.live() {
            return None;
        }
        let panes = tmux::list_pane_pids(tmux_client).await.ok()?;
        let pid = self.pid;
        let pane = tokio::task::spawn_blocking(move || {
            tmux::find_pane_for_pid(pid, &collect_ancestor_pids(pid), &panes)
        })
        .await
        .ok()?;
        // A pidfd does not pin the numeric PID, so reject if its original
        // process exited while tmux or procfs were being consulted.
        self.live().then_some(pane).flatten()
    }
}
