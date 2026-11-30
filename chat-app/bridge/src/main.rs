mod assets;
mod dashboard;
mod files;
mod http;
mod notify;
mod policy;
mod preview;
mod relay;
mod sections;
#[cfg(test)]
mod tests;

use std::{io::Write, net::Ipv4Addr, path::PathBuf};

use anyhow::{ensure, Context, Result};
use axum::{
    http::{HeaderValue, Uri},
    Extension,
};
use clap::Parser;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

/// Serve ATM chat on loopback, behind Tailscale Serve.
#[derive(Parser)]
struct Args {
    #[arg(long)]
    owner_login: String,
    #[arg(long)]
    public_origin: String,
    #[arg(long)]
    socket: PathBuf,
    #[arg(long, default_value_t = 8765)]
    port: u16,
    #[arg(long)]
    page_dir: Option<PathBuf>,
    /// Enable HTTP uploads and downloads from this directory.
    #[arg(long)]
    files_dir: Option<PathBuf>,
    /// Allow file reads under an existing canonical directory (repeatable).
    #[arg(long = "serve-root", value_name = "DIR", requires = "files_dir")]
    serve_roots: Vec<PathBuf>,
    /// Opt in to phone push; store private notification state outside served directories.
    #[arg(long)]
    notify_dir: Option<PathBuf>,
    /// Store sidebar sections in an existing private directory outside served roots.
    #[arg(long)]
    sections_dir: Option<PathBuf>,
    /// Enable static Dashboard snapshots from a separate, quota-backed store.
    #[arg(long)]
    dashboard_dir: Option<PathBuf>,
    /// Enable link previews with a private store outside served roots.
    #[arg(long)]
    previews_dir: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let serve_port = origin_port(&args.public_origin)?;
    ensure!(
        !args.owner_login.is_empty() && args.owner_login.bytes().all(|b| b.is_ascii_graphic()),
        "invalid owner login"
    );
    ensure!(!args.socket.as_os_str().is_empty(), "empty socket path");
    let stop = CancellationToken::new();
    let mut excluded = args.serve_roots.clone();
    excluded.extend(args.files_dir.iter().cloned());
    match args.page_dir.clone().map_or_else(assets::default_dir, Ok) {
        Ok(dir) => excluded.push(dir),
        Err(error) if args.dashboard_dir.is_some() => {
            return Err(error).context("resolve default shell directory for Dashboard preflight");
        }
        Err(_) => {}
    }
    if let Some(dir) = args.dashboard_dir.clone() {
        let mut others = excluded.clone();
        others.extend(args.notify_dir.iter().chain(&args.sections_dir).cloned());
        let job = files::detached(move || dashboard::check_roots(&dir, others))?;
        tokio::time::timeout(relay::IO, job)
            .await
            .context("Dashboard root preflight timed out")???;
    }
    let notifications = if let Some(dir) = args.notify_dir.clone() {
        match notify::Notifications::start(dir, excluded.clone(), args.socket.clone(), stop.clone())
            .await
        {
            Ok(n) => Some(n),
            Err(error) => {
                eprintln!("Chat notifications disabled: {error:#}");
                None
            }
        }
    } else {
        None
    };
    let state = http::AppState {
        login: HeaderValue::from_str(&args.owner_login).context("invalid owner login")?,
        origin: HeaderValue::from_str(&args.public_origin)?,
        assets: assets::load(args.page_dir).await?,
        socket: args.socket,
        stop: stop.clone(),
    };
    let store = if let Some(root) = args.files_dir {
        Some(
            files::Store::prepare(root, args.serve_roots)
                .await
                .context("prepare file roots")?,
        )
    } else {
        None
    };
    let dashboard = if let Some(dir) = args.dashboard_dir {
        excluded.push(dir.clone());
        match dashboard::Dashboard::start(dir, stop.clone()).await {
            Ok(dashboard) => Some(dashboard),
            Err(error) => {
                eprintln!("Chat Dashboard disabled: {error:#}");
                None
            }
        }
    } else {
        None
    };
    let mut app = http::router_with_features(state, store, notifications, dashboard);
    if let Some(dir) = args.previews_dir {
        if let Some(host) = preview_host(&args.public_origin) {
            let mut roots = excluded.clone();
            roots.extend(args.notify_dir.iter().chain(&args.sections_dir).cloned());
            let previews = preview::Previews::prepare(
                dir,
                roots,
                args.owner_login.clone(),
                host,
                stop.clone(),
            )
            .await;
            if let Err(error) = &previews {
                eprintln!("Chat link previews unavailable: {error}");
            }
            app = app.layer(Extension(previews.ok()));
        } else {
            eprintln!("Chat link previews off: public origin needs a DNS hostname");
        }
    }
    if let Some(dir) = args.sections_dir {
        excluded.extend(args.notify_dir);
        let settings = sections::Store::prepare(dir, excluded, args.owner_login).await;
        if settings.is_err() {
            eprintln!("Chat sections unavailable: use a private directory outside served roots");
        }
        app = app.layer(Extension(settings.ok()));
    }
    let bind = TcpListener::bind((Ipv4Addr::LOCALHOST, args.port));
    let listener = tokio::time::timeout(relay::IO, bind).await??;
    let addr = listener.local_addr()?;
    let ready = format!(
        "Local: http://{addr}/\nTailnet: {}/\ntailscale serve --https={serve_port} http://{addr}",
        args.public_origin
    );
    tokio::task::spawn_blocking(move || writeln!(std::io::stdout().lock(), "{ready}")).await??;
    axum::serve(http::TimedListener(listener), app)
        .with_graceful_shutdown(async move {
            let _ = tokio::signal::ctrl_c().await;
            stop.cancel();
        })
        .await?;
    Ok(())
}

fn preview_host(origin: &str) -> Option<String> {
    origin
        .parse::<Uri>()
        .ok()?
        .host()
        .and_then(preview::own_host)
}

#[cfg(test)]
#[test]
fn preview_setup_normalizes_mixed_case_and_the_final_dot() {
    assert_eq!(
        preview_host("https://CHAT.fixture.invalid.").as_deref(),
        Some("chat.fixture.invalid")
    );
}

fn origin_port(origin: &str) -> Result<u16> {
    let uri: Uri = origin.parse().context("invalid public origin")?;
    let host = uri.host().context("public origin needs a host")?;
    let port = uri.port_u16().unwrap_or(443);
    let canonical = if port == 443 {
        format!("https://{host}")
    } else {
        format!("https://{host}:{port}")
    };
    let dns = host
        .bytes()
        .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'-'));
    ensure!(
        origin == canonical && port != 0 && dns,
        "expected canonical https://host[:port]"
    );
    Ok(port)
}

#[cfg(test)]
#[test]
fn serve_root_requires_files_dir() {
    let result = Args::try_parse_from([
        "atm-chat-bridge",
        "--owner-login",
        "fixture-owner",
        "--public-origin",
        "https://fixture.invalid",
        "--socket",
        "fixture.sock",
        "--serve-root",
        "/fixture/docs/plans",
    ]);
    assert_eq!(
        result.err().map(|error| error.kind()),
        Some(clap::error::ErrorKind::MissingRequiredArgument),
    );
}
