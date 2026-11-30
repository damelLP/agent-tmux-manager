#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use std::{cell::RefCell, future::ready};

const OWN: &str = "chat.example.invalid";
const URL: &str = "https://preview.example.invalid/sample";
// Synthetic: a complete, ordinary HTML head for the injected GET.
const HEAD: &[u8] = b"<head><title>A fixture</title></head>";

fn public() -> IpAddr {
    "8.8.8.8".parse().unwrap()
}

#[test]
fn production_curl_has_one_pin_and_no_ambient_transport_options() {
    for (ip, pin) in [
        ("8.8.8.8", "preview.invalid:443:8.8.8.8"),
        ("2606:4700::1", "preview.invalid:443:[2606:4700::1]"),
    ] {
        let cmd = curl("preview.invalid", ip.parse().unwrap());
        let args: Vec<_> = cmd
            .as_std()
            .get_args()
            .map(|v| v.to_str().unwrap())
            .collect();
        assert_eq!(
            args,
            [
                "--disable",
                "--globoff",
                "--noproxy",
                "*",
                "--proto",
                "=https",
                "--http1.1",
                "--silent",
                "--no-buffer",
                "--connect-timeout",
                "4",
                "--max-time",
                "8",
                "--max-redirs",
                "0",
                "--request",
                "GET",
                "--user-agent",
                "atm-link-preview/1",
                "--header",
                "Accept: text/html",
                "--write-out",
                "%{stderr}%{remote_ip}\n",
                "--resolve",
                pin,
                "--max-filesize",
                "262144",
                "--config",
                "-"
            ]
        );
    }
    // The aggregate header cap precedes buffering; the real-pipe boundary test covers the consumer.
    assert_eq!(MAX_HEADERS, 16_384);
}

#[tokio::test(start_paused = true)]
async fn delayed_exit_retains_the_slot_after_the_no_card_answer() {
    // Synthetic: the OS wait is pending across the grace deadline, then reports exit on demand.
    let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
    let slot = slots.clone().acquire_owned().await.unwrap();
    let (exit, receipt) = tokio::sync::oneshot::channel();
    let (answer, mut read) = tokio::sync::oneshot::channel();
    let wait = async { receipt.await.unwrap() };
    let mut task = Box::pin(answer_after_exit(
        None::<Reply>,
        |reply| answer.send(reply).ok().unwrap(),
        slot,
        wait,
    ));
    assert!(futures_util::poll!(&mut task).is_pending());
    tokio::time::advance(Duration::from_secs(3)).await;
    let _ = futures_util::poll!(&mut task);
    assert!(read.try_recv().unwrap().is_none());
    assert_eq!(
        slots.available_permits(),
        0,
        "a response is not an exit receipt"
    );
    exit.send(()).unwrap();
    task.await;
    assert_eq!(slots.available_permits(), 1);
}

#[tokio::test(start_paused = true)]
async fn wait_errors_other_than_echild_keep_the_slot_until_a_receipt() {
    use std::os::unix::process::ExitStatusExt;

    struct InjectedWait {
        error: Option<io::Error>,
        receipt: oneshot::Receiver<io::Result<ExitStatus>>,
    }

    impl Wait for InjectedWait {
        async fn wait(&mut self) -> io::Result<ExitStatus> {
            if let Some(error) = self.error.take() {
                return Err(error);
            }
            (&mut self.receipt).await.unwrap()
        }
    }

    // Synthetic: inject an OS error, then either of the results that confirm exit.
    for receipt in [
        Ok(ExitStatus::from_raw(0)),
        Err(io::Error::from_raw_os_error(libc::ECHILD)),
    ] {
        let slots = Arc::new(tokio::sync::Semaphore::new(1));
        let slot = slots.clone().acquire_owned().await.unwrap();
        let (confirmed, result) = oneshot::channel();
        let (answer, mut read) = oneshot::channel();
        let mut child = InjectedWait {
            error: Some(io::Error::from_raw_os_error(libc::EIO)),
            receipt: result,
        };
        let wait = wait_for_exit(&mut child);
        let mut task = Box::pin(answer_after_exit(
            None::<Reply>,
            |reply| answer.send(reply).ok().unwrap(),
            slot,
            wait,
        ));
        assert!(
            futures_util::poll!(&mut task).is_pending(),
            "EIO is not a receipt"
        );
        assert_eq!(slots.available_permits(), 0);
        tokio::time::advance(REAP_GRACE * 2).await;
        assert!(futures_util::poll!(&mut task).is_pending());
        assert!(read.try_recv().unwrap().is_none());
        assert_eq!(
            slots.available_permits(),
            0,
            "not reaped at the grace deadline"
        );
        confirmed.send(receipt).unwrap();
        assert!(futures_util::poll!(&mut task).is_ready());
        assert_eq!(slots.available_permits(), 1);
    }
}

fn html(peer: IpAddr) -> Reply {
    Reply {
        peer,
        body: Body::Html(HEAD.into(), Media::Html),
    }
}

#[tokio::test]
async fn canonical_own_host_and_invalid_configuration_never_reach_dns() {
    for (own, input) in [
        ("CHAT.fixture.invalid.", "https://chat.fixture.invalid/x"),
        ("bad..invalid", URL),
        ("chat.fixture.invalid..", URL),
        ("", URL),
        ("https://chat.fixture.invalid", URL),
        ("127.0.0.1", URL),
    ] {
        let page = fetch_with(
            input,
            own,
            |_| -> std::future::Ready<Option<Vec<IpAddr>>> {
                panic!("unexpected lookup for {own:?}")
            },
            |_, _, _| -> std::future::Ready<Option<Reply>> { panic!("unexpected GET") },
            &CancellationToken::new(),
        )
        .await;
        assert_eq!(page, None);
    }
}

#[tokio::test]
async fn mixed_lookup_is_refused_without_starting_a_get() {
    let observed = RefCell::new(Vec::new());
    let outcome = fetch_with(
        URL,
        OWN,
        |host| {
            observed.borrow_mut().push(host);
            ready(Some(vec![public(), "10.1.2.3".parse().unwrap()]))
        },
        |_, _, _| -> std::future::Ready<Option<Reply>> { panic!("mixed answer must not connect") },
        &CancellationToken::new(),
    )
    .await;
    assert_eq!(outcome, None);
    assert_eq!(*observed.borrow(), ["preview.example.invalid"]);
}

#[tokio::test]
async fn rebinding_resolver_is_asked_once_and_get_receives_checked_address() {
    let resolutions = RefCell::new(Vec::new());
    let requested = RefCell::new(Vec::new());
    let page = fetch_with(
        URL,
        OWN,
        |host| {
            resolutions.borrow_mut().push(host);
            ready(Some(vec![if resolutions.borrow().len() == 1 {
                public()
            } else {
                "127.0.0.1".parse().unwrap()
            }]))
        },
        |url, pin, _| {
            requested.borrow_mut().push((url.as_str().to_owned(), pin));
            ready(Some(html(pin)))
        },
        &CancellationToken::new(),
    )
    .await;
    assert_eq!(*resolutions.borrow(), ["preview.example.invalid"]);
    assert_eq!(*requested.borrow(), [(URL.to_owned(), public())]);
    assert_eq!(page.unwrap().title, "A fixture");
}

#[tokio::test]
async fn forbidden_redirects_cannot_start_another_get() {
    for (location, resolve_count) in [
        ("https://cgn.example.invalid/", 2),
        ("https://loop.example.invalid/", 2),
        ("https://100.64.0.10/", 1),
        ("https://127.0.0.1/", 1),
        ("http://other.example.invalid/", 1),
        ("https://other.example.invalid:8443/", 1),
        ("https://chat.example.invalid/x", 1),
    ] {
        let hosts = RefCell::new(Vec::new());
        let gets = RefCell::new(Vec::new());
        let outcome = fetch_with(
            URL,
            OWN,
            |host| {
                let addr = match host.as_str() {
                    "cgn.example.invalid" => "100.64.0.10".parse().unwrap(),
                    "loop.example.invalid" => "127.0.0.1".parse().unwrap(),
                    _ => public(),
                };
                hosts.borrow_mut().push(host);
                ready(Some(vec![addr]))
            },
            |url, pin, _| {
                gets.borrow_mut().push((url.as_str().to_owned(), pin));
                ready(Some(Reply {
                    peer: pin,
                    body: Body::Redirect(location.into()),
                }))
            },
            &CancellationToken::new(),
        )
        .await;
        assert_eq!(*gets.borrow(), [(URL.to_owned(), public())], "{location}");
        assert_eq!(hosts.borrow().len(), resolve_count, "{location}");
        assert_eq!(outcome, None, "{location}");
    }
}

#[tokio::test]
async fn three_redirects_are_allowed_but_the_fourth_is_not_resolved() {
    for fourth in [false, true] {
        let gets = RefCell::new(Vec::new());
        let resolved = RefCell::new(Vec::new());
        let outcome = fetch_with(
            "https://a0.invalid/",
            OWN,
            |host| {
                resolved.borrow_mut().push(host);
                ready(Some(vec![public()]))
            },
            |url, pin, _| {
                gets.borrow_mut().push(url.host().to_owned());
                let n = gets.borrow().len();
                ready(Some(if n == 4 && !fourth {
                    html(pin)
                } else {
                    Reply {
                        peer: pin,
                        body: Body::Redirect(format!("https://a{n}.invalid/")),
                    }
                }))
            },
            &CancellationToken::new(),
        )
        .await;
        let expected = ["a0.invalid", "a1.invalid", "a2.invalid", "a3.invalid"];
        assert_eq!(*gets.borrow(), expected);
        assert_eq!(*resolved.borrow(), expected);
        assert_eq!(
            outcome.map(|page| page.title),
            (!fourth).then(|| "A fixture".into())
        );
    }
}

#[tokio::test]
async fn wrong_reported_peer_drops_a_complete_head_or_redirect() {
    for body in [
        Body::Html(HEAD.into(), Media::Html),
        Body::Redirect("https://next.invalid/".into()),
    ] {
        let mut responses = Some(body);
        let page = fetch_with(
            URL,
            OWN,
            |host| {
                assert_eq!(host, "preview.example.invalid");
                ready(Some(vec![public()]))
            },
            |_, _, _| {
                ready(Some(Reply {
                    peer: "1.1.1.1".parse().unwrap(),
                    body: responses.take().unwrap(),
                }))
            },
            &CancellationToken::new(),
        )
        .await;
        assert!(responses.is_none());
        assert_eq!(page, None);
    }
}

#[tokio::test]
async fn production_fetch_rejects_loopback_answers_without_connecting() {
    for ip in ["127.0.0.1", "::1", "::ffff:127.0.0.1"] {
        let mut resolved = false;
        let page = fetch_with(
            URL,
            OWN,
            |_| {
                resolved = true;
                ready(Some(vec![ip.parse().unwrap()]))
            },
            |_, _, _| -> std::future::Ready<Option<Reply>> {
                panic!("loopback answer {ip} must not reach GET");
            },
            &CancellationToken::new(),
        )
        .await;
        assert!(resolved);
        assert_eq!(page, None);
    }
}

#[tokio::test(start_paused = true)]
async fn redirects_share_a_ten_second_deadline() {
    let start = Instant::now();
    let calls = RefCell::new(Vec::new());
    let (finish, resolved) = tokio::sync::oneshot::channel();
    let mut resolved = Some(resolved);
    let stop = CancellationToken::new();
    let mut task = Box::pin(fetch_with(
        URL,
        OWN,
        |host| {
            let wait = if host == "preview.example.invalid" {
                resolved.take()
            } else {
                None
            };
            async move {
                if let Some(wait) = wait {
                    wait.await.unwrap();
                }
                Some(vec![public()])
            }
        },
        |url, pin, deadline| {
            let mut calls = calls.borrow_mut();
            calls.push((url.host().to_owned(), deadline - start));
            ready(Some(if calls.len() == 1 {
                Reply {
                    peer: pin,
                    body: Body::Redirect("https://next.invalid/".into()),
                }
            } else {
                html(pin)
            }))
        },
        &stop,
    ));
    assert!(futures_util::poll!(&mut task).is_pending());
    tokio::time::advance(Duration::from_secs(6)).await;
    finish.send(()).unwrap();
    assert!(matches!(
        futures_util::poll!(&mut task),
        std::task::Poll::Ready(Some(_))
    ));
    assert_eq!(
        *calls.borrow(),
        [
            ("preview.example.invalid".to_owned(), Duration::from_secs(8)),
            ("next.invalid".to_owned(), Duration::from_secs(10)),
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn a_stalled_dns_lookup_has_a_hop_deadline() {
    let started = RefCell::new(0);
    let stop = CancellationToken::new();
    let mut task = Box::pin(fetch_with(
        URL,
        OWN,
        |_| {
            *started.borrow_mut() += 1;
            std::future::pending::<Option<Vec<IpAddr>>>()
        },
        |_, _, _| -> std::future::Ready<Option<Reply>> { panic!("no completed lookup") },
        &stop,
    ));
    assert!(futures_util::poll!(&mut task).is_pending());
    assert_eq!(*started.borrow(), 1);
    tokio::time::advance(std::time::Duration::from_secs(7)).await;
    assert!(futures_util::poll!(&mut task).is_pending());
    tokio::time::advance(std::time::Duration::from_secs(2)).await;
    assert_eq!(futures_util::poll!(&mut task), std::task::Poll::Ready(None));
}
