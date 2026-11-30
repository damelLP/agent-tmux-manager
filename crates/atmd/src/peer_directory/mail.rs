//! Diagnostic mail phase, after the peer's TLS pin and Hello have been checked.
//! Each side gets at most one note before its existing Seats frame. Seats ends
//! that side's turn even when it has nothing pending. No new frame is needed.

use super::{read_frame, write_frame, Budget, Error, HostId, PeerFrame, PeerStream};
use atm_org::{PeerMessage, PeerOrigin};
#[cfg(test)]
use {super::Device, std::future::Future};

pub(super) fn decode(peer: &HostId, frame: PeerFrame) -> Option<PeerMessage> {
    let PeerFrame::Send { id, from, to, body } = frame else {
        return None;
    };
    // The stream already bounded the entire line, including JSON escaping.
    if id == 0 || body.trim().is_empty() {
        return None;
    }
    Some(PeerMessage {
        origin: PeerOrigin {
            host: peer.clone(),
            from: from.parse().ok()?,
            id,
        },
        to: to.parse().ok()?,
        body,
    })
}

/// Created only after a receipt matches the attempt on its authenticated stream.
pub(super) struct MatchedReceipt {
    peer: HostId,
    frame: PeerFrame,
}

impl MatchedReceipt {
    pub(super) async fn resolve(
        self,
        journal: &mut super::outbound::Journal,
        local: &HostId,
    ) -> Result<Option<bool>, super::outbound::Error> {
        journal.resolve(local, &self.peer, self.frame).await
    }

    #[cfg(test)]
    pub(super) async fn commit(
        self,
        journal: &mut super::outbound::Journal,
        local: &HostId,
        b: Budget<'_>,
        expected: Device,
        observe: impl Future<Output = Option<Device>>,
    ) -> Result<(), Error> {
        if super::within(b, observe).await? != Some(expected) {
            return Err(Error::Config("peer device changed before receipt commit"));
        }
        let persisted = self.resolve(journal, local).await?;
        persisted.map(|_| ()).ok_or(Error::BadFrame)
    }
}

async fn send_turn(
    stream: &mut PeerStream<HostId>,
    seats: PeerFrame,
    queued: Option<PeerFrame>,
    b: Budget<'_>,
    persist: impl AsyncFnOnce(MatchedReceipt) -> Result<(), Error>,
) -> Result<(), Error> {
    if let Some(note @ PeerFrame::Send { id, .. }) = queued {
        write_frame(stream, note, b).await?;
        let frame = match read_frame(stream, b).await? {
            frame @ PeerFrame::Receipt { id: observed, .. } if observed == id => frame,
            _ => return Err(Error::BadFrame),
        };
        persist(MatchedReceipt {
            peer: stream.expected_peer().clone(),
            frame,
        })
        .await?;
    } else if queued.is_some() {
        return Err(Error::BadFrame);
    }
    write_frame(stream, seats, b).await
}

async fn receive_turn<T>(
    stream: &mut PeerStream<HostId>,
    b: Budget<'_>,
    receive: (
        impl AsyncFnOnce(&HostId, PeerFrame) -> Result<bool, Error>,
        impl AsyncFnOnce(PeerFrame) -> Result<T, Error>,
    ),
) -> Result<T, Error> {
    let (accept, install) = receive;
    let seats = match read_frame(stream, b).await? {
        note @ PeerFrame::Send { id, .. } => {
            // Only the receiver's committed inbox writer can return true.
            // Unavailable or uncertain writes do not emit a negative receipt;
            // the original outbound remains pending after the stream closes.
            let accepted = super::within(b, accept(stream.expected_peer(), note)).await??;
            write_frame(stream, PeerFrame::Receipt { id, accepted }, b).await?;
            read_frame(stream, b).await?
        }
        seats => seats,
    };
    super::within(b, install(seats)).await?
}

pub(super) async fn round<T>(
    stream: &mut PeerStream<HostId>,
    seats: PeerFrame,
    queued: Option<PeerFrame>,
    initiator: bool,
    b: Budget<'_>,
    receive: (
        impl AsyncFnOnce(&HostId, PeerFrame) -> Result<bool, Error>,
        impl AsyncFnOnce(PeerFrame) -> Result<T, Error>,
    ),
    persist: impl AsyncFnOnce(MatchedReceipt) -> Result<(), Error>,
) -> Result<T, Error> {
    if initiator {
        send_turn(stream, seats, queued, b, persist).await?;
        receive_turn(stream, b, receive).await
    } else {
        let installed = receive_turn(stream, b, receive).await?;
        send_turn(stream, seats, queued, b, persist).await?;
        Ok(installed)
    }
}
