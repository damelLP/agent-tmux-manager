//! Revalidate the exact address on a kernel device, not just a configured name.

use super::Budget;
use std::{ffi::CStr, io, net::IpAddr, num::NonZeroI32, os::fd::AsRawFd, time::Duration};
use tokio::{
    net::TcpSocket,
    sync::{mpsc, oneshot},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

const NAME: &CStr = c"tailscale0";
const OBSERVATION: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Device(NonZeroI32);

impl Device {
    #[cfg(test)]
    pub(super) fn fixture(index: i32) -> Self {
        Self(NonZeroI32::new(index).unwrap())
    }

    pub(super) fn bind(self, socket: &TcpSocket) -> io::Result<()> {
        let index = self.0.get();
        // SAFETY: the socket is live; the kernel copies a single c_int from
        // this pointer. Binding by index cannot resolve a recycled name to
        // a different device between inspection and setsockopt.
        let status = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_BINDTOIFINDEX,
                (&raw const index).cast(),
                std::mem::size_of_val(&index) as libc::socklen_t,
            )
        };
        if status == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

type Query = oneshot::Sender<io::Result<Option<Device>>>;

pub(super) struct Observer(mpsc::Sender<Query>);

impl Observer {
    pub(super) fn start(ip: IpAddr) -> io::Result<Self> {
        let (send, mut queries) = mpsc::channel::<Query>(1);
        // One local-kernel query in flight. A stalled query cannot keep the
        // runtime alive or accumulate workers when a validation times out.
        std::thread::Builder::new()
            .name("atmd-peer-device".into())
            .spawn(move || {
                while let Some(reply) = queries.blocking_recv() {
                    if !reply.is_closed() {
                        let _ = reply.send(local_device(ip));
                    }
                }
            })?;
        Ok(Self(send))
    }

    pub(super) async fn current(&self, cancel: &CancellationToken) -> Option<Device> {
        let (reply, receive) = oneshot::channel();
        if self.0.try_send(reply).is_err() {
            return None;
        }
        match super::within(
            Budget {
                until: Instant::now() + OBSERVATION,
                cancel,
            },
            receive,
        )
        .await
        {
            Ok(Ok(Ok(device))) => device,
            Ok(Ok(Err(error))) => {
                tracing::debug!(%error, "Cannot inspect peer interface");
                None
            }
            _ => None,
        }
    }
}

fn local_device(ip: IpAddr) -> io::Result<Option<Device>> {
    struct Interfaces(*mut libc::ifaddrs);
    impl Drop for Interfaces {
        fn drop(&mut self) {
            // SAFETY: getifaddrs allocated this list; it is freed once here.
            unsafe { libc::freeifaddrs(self.0) };
        }
    }
    let Some(before) = device_index() else {
        return Ok(None);
    };
    let mut head = std::ptr::null_mut();
    // SAFETY: head is writable; on success libc owns the linked list.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let interfaces = Interfaces(head);
    let mut node = interfaces.0.cast_const();
    let mut has_address = false;
    // SAFETY: entries and fields are valid until freeifaddrs. Linux supplies
    // sockaddr_in/in6 for AF_INET/INET6 respectively.
    unsafe {
        while let Some(entry) = node.as_ref() {
            node = entry.ifa_next;
            let flags = entry.ifa_flags as libc::c_int;
            let required = libc::IFF_UP | libc::IFF_POINTOPOINT | libc::IFF_NOARP;
            if flags & required != required
                || flags & libc::IFF_LOOPBACK != 0
                || entry.ifa_name.is_null()
                || CStr::from_ptr(entry.ifa_name) != NAME
            {
                continue;
            }
            let addr = entry.ifa_addr.cast_const();
            let Some(base) = addr.as_ref() else { continue };
            let candidate = match i32::from(base.sa_family) {
                libc::AF_INET => IpAddr::from(
                    (*addr.cast::<libc::sockaddr_in>())
                        .sin_addr
                        .s_addr
                        .to_ne_bytes(),
                ),
                libc::AF_INET6 => {
                    IpAddr::from((*addr.cast::<libc::sockaddr_in6>()).sin6_addr.s6_addr)
                }
                _ => continue,
            };
            has_address |= candidate == ip;
        }
    }
    // getifaddrs need not provide a link-layer address for a TUN. Tie the
    // address observation to the same named interface index on both sides.
    Ok(Some(before).filter(|id| has_address && device_index() == Some(*id)))
}

fn device_index() -> Option<Device> {
    // SAFETY: NAME is a static NUL-terminated interface name.
    let index = unsafe { libc::if_nametoindex(NAME.as_ptr()) };
    NonZeroI32::new(i32::try_from(index).ok()?).map(Device)
}
