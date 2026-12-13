//! Asking a paired daemon: the connector's side of the exchange.
//!
//! The owner must be able to tell two failures apart. *Unreachable*: no connection could be made. *Refused*:
//! a connection was made and no reply opened, because the peer closed before its nonce, closed after it
//! with no reply, sent a reply that did not open, or the deadline passed: a wrong key, name or address on
//! either side. A reply that opens still needs to carry the expected answer. If a request was sent but
//! there was no usable reply, the connector does not know whether the request was carried out. `list`
//! changes nothing at the peer; `deliver` retries with the same origin.

use super::config::Peer;
use super::door::{Answer, Asked, Listed, Row};
use super::handshake::{request_fits, strict, Calling, Failed, LINE};
use super::wire::{after, Stop, Wire};
use atm_core::registry::valid_id;
use atm_core::render::one_line;
use atm_protocol::code;
use serde::Serialize;
use serde_json::{json, Value};
use std::net::TcpStream;
use std::time::Duration;

/// How long a connection to a peer may take to be made.
pub(super) const CONNECT: Duration = Duration::from_secs(2);

/// How asking a peer ended.
pub(super) enum Outcome {
    Answered(Vec<Row>),
    Unreachable,
    Refused(Why),
}

/// Why a peer that was reached gave no list. For the local log: it holds nothing the peer sent.
#[derive(Debug, thiserror::Error)]
pub(super) enum Why {
    #[error("no connection could be made")]
    Unreachable,
    #[error("its request line would be too long")]
    RequestTooLong,
    #[error("{0}")]
    Handshake(#[from] Failed),
    #[error("{0}")]
    Wire(#[from] Stop),
    #[error("it does not understand the peer list request")]
    UnknownMethod,
    #[error("it has switched this link off")]
    Off,
    #[error("its reply opened but the peer did not accept the calling device's tailnet login")]
    LoginCheck,
    #[error("its reply opened and was an error")]
    Error,
    #[error("its reply opened and was not a list")]
    NotAList,
    #[error("its reply opened and was not a peer answer")]
    MalformedReply,
    #[error("{0}")]
    NoReceipt(Box<Why>),
}

/// Asks `peer` for the agents this install, `own`, may reach there. All of it, the connection included,
/// ends within `exchange`.
pub(super) fn ask(own: &str, peer: &Peer, limit: Duration) -> Outcome {
    match exchange(own, peer, limit, "list", json!({})) {
        Ok(Answer::Result(result)) => {
            rows(result).map_or(Outcome::Refused(Why::NotAList), Outcome::Answered)
        }
        Ok(Answer::Error(error)) if error.code == code::UNKNOWN_METHOD => {
            Outcome::Refused(Why::UnknownMethod)
        }
        Ok(Answer::Error(error)) if error.code == code::PEER_OFF => Outcome::Refused(Why::Off),
        // The list handler does not use REFUSED; for list it comes from the door's login check.
        Ok(Answer::Error(error))
            if matches!(
                error.code.as_str(),
                code::REFUSED | code::CALLER_CHECK_FAILED
            ) =>
        {
            Outcome::Refused(Why::LoginCheck)
        }
        Ok(Answer::Error(_)) => Outcome::Refused(Why::Error),
        Err(Why::Unreachable) => Outcome::Unreachable,
        Err(why) => Outcome::Refused(why),
    }
}

pub(super) fn exchange(
    own: &str,
    peer: &Peer,
    limit: Duration,
    method: &str,
    params: impl Serialize,
) -> Result<Answer, Why> {
    let request = serde_json::to_vec(&Asked {
        method: method.to_owned(),
        params,
    })
    .map_err(|_| Failed::Seal)?;
    if !request_fits(request.len()) {
        return Err(Why::RequestTooLong);
    }
    let deadline = after(limit);
    // Exactly the address the config has for the peer. Nothing is sent under a routing lock.
    let stream = TcpStream::connect_timeout(&peer.address, CONNECT.min(limit))
        .map_err(|_| Why::Unreachable)?;
    let mut wire = Wire::until(stream, deadline);
    let (calling, first) = Calling::new(own, peer.name.as_str())?;
    wire.write_line(&first)?;
    let keys = calling.keys(&peer.key, &wire.read_line(LINE)?)?;
    let (third, opener) = keys.seal(&request)?;
    // From the first write of the sealed request onward, an error cannot prove it was not handled.
    let receipt = || -> Result<_, Why> {
        wire.write_line(&third)?;
        Ok(opener.open(&wire.read_line(LINE)?)?)
    };
    let reply = receipt().map_err(|why| Why::NoReceipt(Box::new(why)))?;
    strict::<Answer>(&reply).map_err(|_| Why::MalformedReply)
}

/// The rows of a `list` result, checked here, before any local caller sees them: the peer holds the pair's
/// key, and is still another machine. Objects may carry additional fields, but every name must be a name;
/// a result that is anything else is no list. A summary is made one line: an
/// agent reads `atm list` through a pipe, where nothing else would stop a newline in a remote summary from
/// adding a row.
fn rows(result: Value) -> Option<Vec<Row>> {
    let agents = result.as_object()?.get("agents")?.as_array()?;
    if !agents.iter().all(Value::is_object) {
        return None;
    }
    let Listed { agents } = serde_json::from_value(result).ok()?;
    if !agents.iter().all(|row| valid_id(&row.name)) {
        return None;
    }
    Some(
        (agents.into_iter())
            .map(|row| Row {
                summary: one_line(&row.summary),
                name: row.name,
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(result: Value) -> Option<Vec<String>> {
        rows(result).map(|rows| rows.into_iter().map(|row| row.name).collect())
    }

    #[test]
    fn the_rows_of_a_reply_require_names_and_summaries_but_allow_extensions() {
        assert_eq!(ids(json!({"agents": []})), Some(vec![]));
        assert_eq!(
            ids(
                json!({"agents": [{"name": "builder", "summary": "Builds"}, {"name": "a.b", "summary": ""}]})
            ),
            Some(vec!["builder".to_owned(), "a.b".to_owned()])
        );
        assert_eq!(
            ids(
                json!({"agents": [{"name": "builder", "summary": "Builds", "extra": true}], "more": 1})
            ),
            Some(vec!["builder".to_owned()])
        );
        // A summary is made one line, whatever it carries.
        let listed = rows(json!({"agents": [{
            "name": "builder",
            "summary": "Builds\nfake@south  running\u{1b}[2J\u{2028}x\u{202e}y\ttab",
        }]}))
        .unwrap();
        assert_eq!(
            listed[0].summary,
            "Builds\\nfake@south  running\\u{1b}[2J\\u{2028}x\\u{202e}y\\ttab"
        );
        for result in [
            json!({}),
            json!([]),
            json!([[]]),
            json!({"agents": {}}),
            json!({"agents": [{"name": "builder"}]}),
            json!({"agents": [{"id": "builder", "summary": ""}]}),
            json!({"agents": [["builder", ""]]}),
            json!({"agents": [{"name": "not a name", "summary": ""}]}),
            json!({"agents": [{"name": "", "summary": ""}]}),
            json!({"agents": [{"name": "builder@south", "summary": ""}]}),
            json!({"agents": [{"name": "a\nb", "summary": ""}]}),
        ] {
            assert!(rows(result.clone()).is_none(), "{result}");
        }
    }
}
