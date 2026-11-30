use super::*;
use std::{
    fs,
    future::{poll_fn, Future},
    os::unix::fs::DirBuilderExt,
    task::Poll,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
};

#[tokio::test]
async fn sections_busy_does_not_stall_chat() {
    timeout(Duration::from_secs(60), async {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("sections");
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let store = Store::prepare(dir, Vec::new(), "fixture".into()).await.unwrap();
        let (entered, started) = oneshot::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let first = tokio::spawn(store.clone().run(move |_| {
            entered.send(()).unwrap();
            blocked.recv()?;
            Ok(())
        }));
        started.await.unwrap();
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());

        // The requester is gone, but the worker's permit must still be held.
        assert!(store.lane.clone().try_acquire_owned().is_err());
        let mut second = Box::pin(store.clone().run(|_| Ok(())));
        poll_fn(|cx| {
            assert!(second.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        }).await;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = crate::http::router(crate::http::AppState {
            login: HeaderValue::from_static("fixture"),
            origin: HeaderValue::from_static("https://fixture.invalid"),
            assets: Default::default(),
            socket: tmp.path().join("unused.sock"),
            stop: Default::default(),
        }).layer(Extension(Some(store)));
        let bridge = tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
        let mut socket = TcpStream::connect(addr).await.unwrap();
        socket.write_all(b"GET /health HTTP/1.1\r\nHost: fixture\r\nTailscale-User-Login: fixture\r\nConnection: close\r\n\r\n").await.unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        release.send(()).unwrap();
        second.await.unwrap();
        bridge.abort();
    }).await.unwrap();
}

#[test]
fn sections_failed_rename_leaves_the_existing_layout_intact() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("sections");
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let store = Store::open(dir.clone(), Vec::new(), "fixture".into()).unwrap();
    let original = fs::read(dir.join(FILE)).unwrap();
    // Pretend the sibling temporary file could not be persisted, independent of uid.
    let wrong = dir.join("directory");
    fs::create_dir(&wrong).unwrap();
    assert!(store::save(&dir, "directory", &original).is_err());
    assert!(wrong.is_dir());
    assert_eq!(fs::read(dir.join(FILE)).unwrap(), original);
    assert_eq!(store.load().unwrap().unwrap().layout.revision, 0);
}
