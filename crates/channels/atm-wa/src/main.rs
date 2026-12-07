mod account;
mod atm;
mod attachment;
mod call;
mod config;
mod echo;
mod ingress;
mod people;
mod poll;
mod state;
mod voice;
mod wa;

// A fork can briefly inherit writable executables and lockfile descriptors.
#[cfg(test)]
static PROCESS_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

use std::{
    fmt::Write,
    io::{self, IsTerminal},
    path::{Path, PathBuf},
    process::ExitCode,
};

use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};
use config::Config;

#[derive(Parser)]
#[command(about = "Bridge WhatsApp and ATM agents")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Link a new WhatsApp companion device
    Pair {
        #[arg(long)]
        config: PathBuf,
    },
    /// Run the bridge in the foreground
    Run {
        #[arg(long)]
        config: PathBuf,
    },
    /// Manage WhatsApp people and their assistants
    Person {
        #[arg(long, global = true, default_value = "config.toml")]
        config: PathBuf,
        #[command(subcommand)]
        action: people::Action,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    let result = match Cli::parse().command {
        Command::Pair { config } => async {
            ensure!(
                io::stdout().is_terminal(),
                "pair requires a terminal on stdout for the QR code"
            );
            wa::pair(&Config::load(&config)?).await
        }
        .await
        .context("pair failed"),
        Command::Run { config } => run_command(&config).await,
        Command::Person { config, action } => people::update(&config, action).await,
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("atm-wa: {error:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run_command(config: &Path) -> Result<()> {
    let path = std::path::absolute(config).context("resolve config path")?;
    let config = Config::load(&path)?;
    if config.has_legacy_transcribe {
        eprintln!(
            "atm-wa: warning: transcribe moved to [transcribe] in atm's config.toml; ignoring"
        );
    }
    let transcribe = voice::TranscribeConfig::load_atm();
    match wa::run(&config, &path, transcribe.as_ref()).await {
        Err(error) if error.is::<wa::NeedsPairing>() => bail!(
            "{error} Run: atm channel stop whatsapp; atm-wa pair --config {}; atm channel start whatsapp",
            shell_quote(&path)
        ),
        result => result,
    }
}

fn shell_quote(path: &Path) -> String {
    if let Some(path) = path
        .to_str()
        .filter(|path| !path.chars().any(char::is_control))
    {
        return format!("'{}'", path.replace('\'', "'\\''"));
    }
    // Use Bash's ANSI-C quoting to stay on one log line and preserve non-UTF-8 paths.
    let mut quoted = String::from("$'");
    for byte in path.as_os_str().as_encoded_bytes() {
        write!(quoted, "\\x{byte:02x}").expect("format into String");
    }
    quoted.push('\'');
    quoted
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    #[test]
    fn shell_quote_preserves_control_and_non_utf8_bytes_on_one_line() {
        let path = Path::new(OsStr::from_bytes(b"/a\n\xff"));
        assert_eq!(shell_quote(path), "$'\\x2f\\x61\\x0a\\xff'");
    }
}
