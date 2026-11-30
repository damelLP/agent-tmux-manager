//! GNU libc getent 2.44 returned one STREAM/DGRAM/RAW row per IPv4 or
//! IPv6 address, with an optional canonical name, and exit 2 for an unknown
//! name. A deliberately held getent exited and was reaped on SIGKILL.

use std::{collections::HashSet, future::Future, net::IpAddr, process::Stdio, sync::Arc};
use tokio::{
    io::AsyncReadExt,
    process::{Child, Command},
    sync::{oneshot, OwnedSemaphorePermit},
};
use tokio_util::sync::CancellationToken;

use super::{fetch, page::Page};

const MAX_OUTPUT: usize = 16 * 1024;

fn parse(output: &[u8]) -> Option<Vec<IpAddr>> {
    let rows = std::str::from_utf8(output).ok()?.strip_suffix('\n')?;
    let mut unique = HashSet::new();
    let mut addresses = Vec::new();
    for row in rows.split('\n') {
        if !row
            .bytes()
            .all(|b| b.is_ascii_graphic() || matches!(b, b' ' | b'\t'))
        {
            return None;
        }
        let mut fields = row.split_ascii_whitespace();
        let ip = fields.next()?.parse().ok()?;
        if !matches!(fields.next()?, "STREAM" | "DGRAM" | "RAW") {
            return None;
        }
        if fields.next().is_some_and(|name| {
            !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
        }) || fields.next().is_some()
        {
            return None;
        }
        if unique.insert(ip) {
            addresses.push(ip);
        }
    }
    Some(addresses)
}

fn command(host: &str) -> Command {
    #[cfg(test)]
    let program = tests::GETENT
        .try_with(|(path, _)| path.clone())
        .unwrap_or_else(|_| "getent".into());
    #[cfg(not(test))]
    let program = "getent";
    let mut cmd = Command::new(program);
    cmd.env_clear()
        .args(["ahosts", host])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    cmd
}

async fn read_or_kill(child: &mut Child, expire: impl Future<Output = ()>) -> Option<Vec<IpAddr>> {
    let read = async {
        let mut data = Vec::new();
        child
            .stdout
            .take()?
            .take(MAX_OUTPUT as u64 + 1)
            .read_to_end(&mut data)
            .await
            .ok()?;
        if data.len() > MAX_OUTPUT || !child.wait().await.ok()?.success() {
            return None;
        }
        parse(&data)
    };
    let result = tokio::select! {
        biased;
        () = expire => None,
        result = read => result,
    };
    if child.id().is_some() {
        let _ = child.start_kill();
    }
    result
}

fn lookup(
    jobs: &mut Vec<oneshot::Receiver<()>>,
    host: String,
    slot: Arc<OwnedSemaphorePermit>,
) -> impl Future<Output = Option<Vec<IpAddr>>> + use<> {
    let (send, receive) = oneshot::channel();
    #[cfg(not(test))]
    let stop = CancellationToken::new();
    #[cfg(test)]
    let stop = tests::GETENT
        .try_with(|(_, stop)| stop.clone())
        .unwrap_or_default();
    let cancel_on_drop = stop.clone().drop_guard();
    let mut cmd = command(&host);
    let (done, joined) = oneshot::channel();
    jobs.push(joined);
    tokio::spawn(async move {
        if stop.is_cancelled() {
            return;
        }
        let Ok(mut child) = cmd.spawn() else { return };
        let answer = read_or_kill(&mut child, stop.cancelled()).await;
        finish_lookup(answer, send, done, slot, fetch::wait_for_exit(&mut child)).await;
    });
    async move {
        let _cancel = cancel_on_drop;
        receive.await.ok()?
    }
}

pub(super) async fn page(
    url: &str,
    own_host: &str,
    stop: &CancellationToken,
    slot: OwnedSemaphorePermit,
) -> Option<Page> {
    let mut jobs = Vec::new();
    let slot = Arc::new(slot);
    let page = fetch::get(
        url,
        own_host,
        |host| lookup(&mut jobs, host, slot.clone()),
        stop,
        slot.clone(),
    )
    .await;
    drop(slot);
    // Joining a cancelled lookup confirms exit or handoff to its slot-owning reaper.
    for job in jobs {
        let _ = job.await;
    }
    page
}

async fn finish_lookup(
    result: Option<Vec<IpAddr>>,
    answer: oneshot::Sender<Option<Vec<IpAddr>>>,
    done: oneshot::Sender<()>,
    slot: Arc<OwnedSemaphorePermit>,
    wait: impl Future<Output = ()>,
) {
    fetch::answer_after_exit(
        result,
        |result| {
            let _ = answer.send(result);
            let _ = done.send(());
        },
        slot,
        wait,
    )
    .await;
}

#[cfg(test)]
#[path = "resolver_tests.rs"]
mod tests;
