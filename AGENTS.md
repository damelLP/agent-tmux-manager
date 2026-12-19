# AGENTS.md

For coding agents (and people) working in this repository. `CLAUDE.md` links here.

## What is here

| Crate | What it is |
|---|---|
| `atm-core` | Pure types: ids, addresses, messages, process identity, records, limits, the state folder layout |
| `atm-protocol` | The wire format between `atm` and `atmd`: requests, replies, error codes |
| `atm-sandbox` | The bubblewrap box: path checks, login mounts, grant subsets, the bwrap command line |
| `atm-{claude,pi,codex,agy,freehand}-adapter` | How atm starts each harness. Everything harness-specific lives in its adapter |
| `atmd` | The daemon: starts and stops agents, routes messages, history, schedules, channels |
| `atm` (crate `atm-cli`) | The command line, `atm chat` and `atm web` |
| `atm-standin` | Test tooling: a fake atmd for chat demos and tests. Not published |
| root package `atm` | The `atm`, `atmd` and `atm-launcher` binaries |
| `crates/channels/atm-wa` | The WhatsApp bridge, its own workspace and lockfile. Not published |

## Rules

- Smallest change that works, run for real, then small steps. If a plan keeps growing, look for a simpler route.
- `main` always works: nothing merges unless fmt, clippy and the tests below pass.
- Check real harness behaviour before building on it, and see the change work once against a real harness.
  Say in the commit what you could not run.
- No `unwrap`, `expect`, `panic!` or indexing that can panic in production code; tests may.
- Harness knowledge stays in its adapter crate.
- Tests start their own private `atmd` and state folder; never test against a live atm.
- No machine paths, real names or private details in anything tracked. Fixtures use made-up people.
- Commit user docs only (README, setup). Plans and design notes stay out of git.
- Conventional Commit subjects (`fix(atmd): ...`), one logical step each, with a body saying why.
- Never bypass a check (`--no-verify`, force push). If a check looks wrong, ask.
- Releases: bumping the version on `main` releases it (`.github/workflows/release.yml`); a new crate goes into
  that file's publish order.

## Commands

```sh
git config core.hooksPath .githooks   # once per clone: fmt on commit, clippy and tests on push
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo clippy --no-default-features --all-targets --locked -- -D warnings  # Claude-only
env -u ATM_CORE_HOME -u ATM_AGENT -u ATM_SOCKET TMPDIR=/tmp cargo test --workspace --locked --no-fail-fast

# Build Claude-only, then with each optional adapter on its own.
cargo build --locked --no-default-features
cargo build --locked --no-default-features --features pi
cargo build --locked --no-default-features --features codex
cargo build --locked --no-default-features --features agy
cargo build --locked --no-default-features --features freehand

# atm-wa is a separate workspace.
cargo fmt --manifest-path crates/channels/atm-wa/Cargo.toml --check
cargo clippy --manifest-path crates/channels/atm-wa/Cargo.toml --all-targets --locked -- -D warnings
cargo test --manifest-path crates/channels/atm-wa/Cargo.toml --locked
```

Runtime needs `bwrap` and `tmux`; `nvim` is optional.
