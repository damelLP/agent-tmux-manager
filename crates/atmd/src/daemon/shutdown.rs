//! Wake the accept loop on SIGTERM or SIGINT, even when no client is connecting.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixListener;

pub(super) struct Shutdown(OwnedFd);

impl Shutdown {
    /// Install before starting any other daemon threads: they inherit the blocked signals.
    pub(super) fn listen() -> io::Result<Self> {
        // Reap our own children even if the daemon was launched with SIGCHLD ignored.
        // SAFETY: called before any threads or children; SIG_DFL is valid for SIGCHLD.
        if unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) } == libc::SIG_ERR {
            return Err(io::Error::last_os_error());
        }
        let set = signals();
        mask(libc::SIG_BLOCK, &set)?;
        // SAFETY: `set` is initialized and lives past the call; the returned fd is new.
        let fd = unsafe { libc::signalfd(-1, &set, libc::SFD_CLOEXEC | libc::SFD_NONBLOCK) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: success returned a new fd owned by this thread.
        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    /// `false` when it is time to shut down, even if a connection is also ready.
    pub(super) fn next(&self, listener: &UnixListener) -> io::Result<bool> {
        let mut fds = [self.0.as_raw_fd(), listener.as_raw_fd()].map(|fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        });
        loop {
            // SAFETY: `fds` contains two live descriptors and lives past the call.
            if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) } >= 0 {
                if fds[0].revents & libc::POLLIN != 0 {
                    return Ok(false);
                }
                if fds[1].revents & libc::POLLIN != 0 {
                    return Ok(true);
                }
                return Err(io::Error::other("unexpected daemon poll events"));
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
}

fn signals() -> libc::sigset_t {
    // SAFETY: the set is initialized by sigemptyset before any other use.
    unsafe {
        let mut set = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigaddset(&mut set, libc::SIGINT);
        set
    }
}

fn mask(how: libc::c_int, set: &libc::sigset_t) -> io::Result<()> {
    // SAFETY: `set` is initialized, and a null pointer means the old mask is not needed.
    let error = unsafe { libc::pthread_sigmask(how, set, std::ptr::null_mut()) };
    if error == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(error))
    }
}
