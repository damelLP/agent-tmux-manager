use super::msg::{output, MessageFormat};
use anyhow::{Context, Result};
use atm_core::HostId;
use atm_org::{AgentId, MessageId};
use serde::Deserialize;
use std::{io::Write, time::Duration};

#[derive(Debug, clap::Subcommand)]
pub enum PeerAction {
    /// Queue a text note to a configured host's named seat
    Send {
        to: String,
        #[arg(long)]
        body: String,
    },
    /// Reply to a remote note by its local inbox ID
    Reply {
        id: MessageId,
        #[arg(long)]
        body: String,
    },
    /// Show local seats and the last authenticated peer snapshot
    Seats {
        #[arg(long, value_enum, default_value = "text")]
        format: MessageFormat,
    },
}

#[derive(Deserialize)]
struct Seat {
    host: HostId,
    name: AgentId,
    online: bool,
}

fn destination(to: &str) -> Result<(HostId, AgentId)> {
    let (host, to) = to.split_once(':').context("expected host:project/name")?;
    Ok((host.parse()?, to.parse()?))
}

async fn queue(method: &str, params: serde_json::Value) -> Result<()> {
    #[derive(Deserialize)]
    struct Queued {
        id: u64,
    }
    let raw = super::rpc::call(method, params, Duration::from_secs(25)).await?;
    let queued: Queued = serde_json::from_value(raw).context("invalid peer send result")?;
    super::output::stdout(|out| Ok(writeln!(out, "{} queued", queued.id)?))
}

pub async fn cmd_peer(action: PeerAction) -> Result<()> {
    let format = match action {
        PeerAction::Send { to, body } => {
            let (host, to) = destination(&to)?;
            return queue(
                "peer.send",
                serde_json::json!({"host": host, "to": to, "body": body}),
            )
            .await;
        }
        PeerAction::Reply { id, body } => {
            return queue("peer.reply", serde_json::json!({"id": id, "body": body})).await;
        }
        PeerAction::Seats { format } => format,
    };
    let data =
        super::rpc::call("peer.seats", serde_json::json!({}), Duration::from_secs(7)).await?;
    super::output::stdout(|out| {
        match format {
            MessageFormat::Json => output(&data, format, "", out)?,
            MessageFormat::Text => {
                let seats: Vec<Seat> =
                    serde_json::from_value(data).context("invalid peer seats from daemon")?;
                for seat in seats {
                    let status = if seat.online { "online" } else { "offline" };
                    writeln!(out, "{}:{}\t{status}", seat.host, seat.name)?;
                }
            }
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn peer_send_requires_a_qualified_named_seat() {
        assert!(destination("beta:same/worker").is_ok());
        for bad in [
            "same/worker",
            "beta:owner",
            "beta:system",
            "beta:same/worker:extra",
        ] {
            assert!(destination(bad).is_err(), "accepted {bad}");
        }
    }
}
