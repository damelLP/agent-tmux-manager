#!/usr/bin/env bash
# Try atm web with scripted agents, not the live daemon. Enter prints another pairing code.
set -euo pipefail
cd "$(dirname "$0")/.."
public=${ATM_WEB_DEMO_PUBLIC_URL:-}
login=${ATM_WEB_DEMO_LOGIN:-}
port=${ATM_WEB_DEMO_PORT:-0}
if [[ ! "$port" =~ ^[0-9]{1,5}$ ]] || ((10#$port > 65535)); then
  printf 'web-demo: ATM_WEB_DEMO_PORT must be a decimal port from 0 to 65535\n' >&2
  exit 1
fi
port=$((10#$port))
if [[ -z "$public" || -z "$login" || "$public$login" =~ [[:cntrl:]] ]]; then
  printf 'web-demo: set ATM_WEB_DEMO_PUBLIC_URL (the public HTTPS origin) and ATM_WEB_DEMO_LOGIN\n' >&2
  exit 1
fi
# Quote literal TOML strings; the server validates the origin and login as usual.
toml_string() {
  local val=$1
  val=${val//\\/\\\\}
  val=${val//\"/\\\"}
  printf '"%s"' "$val"
}
cargo build -q -p atm -p atm-standin
ATM=$PWD/target/debug/atm
STANDIN=$PWD/target/debug/atm-standin
DEMO=$(mktemp -d /tmp/atm-web-demo.XXXXXX)
standin_pid=
web_pid=
cleanup() {
  if [[ -n "$web_pid" ]]; then kill "$web_pid" 2>/dev/null || true; wait "$web_pid" 2>/dev/null || true; fi
  if [[ -n "$standin_pid" ]]; then kill "$standin_pid" 2>/dev/null || true; wait "$standin_pid" 2>/dev/null || true; fi
  rm -rf -- "$DEMO"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' HUP TERM

unset ATM_AGENT
export HOME=$DEMO/home ATM_CORE_HOME=$DEMO/core
export XDG_STATE_HOME=$HOME/state ATM_SOCKET=$ATM_CORE_HOME/run/atmd.sock
mkdir -m 0700 "$HOME" "$ATM_CORE_HOME" "$XDG_STATE_HOME"
printf '[web]\nport = %d\npublic_url = %s\nlogin = %s\n' "$port" "$(toml_string "$public")" "$(toml_string "$login")" > "$ATM_CORE_HOME/config.toml"
USER=demo ATM_STANDIN_WEB_DEMO=1 "$STANDIN" > "$DEMO/standin.log" 2>&1 &
standin_pid=$!
for _ in $(seq 100); do
  [[ -S "$ATM_SOCKET" ]] && break
  kill -0 "$standin_pid" 2>/dev/null || break
  sleep 0.05
done
if ! "$ATM" status >/dev/null; then
  printf 'web-demo: the private stand-in did not start\n' >&2
  exit 1
fi
"$ATM" web > "$DEMO/web.log" 2>&1 &
web_pid=$!
address=
for _ in $(seq 100); do
  address=$(grep -m1 '^atm web: listening on ' "$DEMO/web.log" || true)
  [[ -n "$address" ]] && break
  kill -0 "$web_pid" 2>/dev/null || break
  sleep 0.05
done
if [[ -z "$address" ]]; then
  printf 'web-demo: the private server did not start\n' >&2
  grep . "$DEMO/web.log" >&2 || true
  exit 1
fi
backend=${address#atm web: listening on }
printf 'Point Tailscale Serve at %s\n' "$backend"
printf 'Open %s\n' "$public"
new_code() { printf 'Pairing code (five minutes): %s\n' "$("$ATM" web pair)"; }
new_code
printf 'Press Enter for a fresh code, Ctrl-C to stop.\n'
while kill -0 "$web_pid" 2>/dev/null && kill -0 "$standin_pid" 2>/dev/null; do
  if IFS= read -r -t 1 line; then
    [[ -n "$line" ]] || new_code
  else
    # With stdin closed (for example, a scripted smoke test), do not busy-loop.
    sleep 0.1
  fi
done
printf 'web-demo: a private process stopped\n' >&2
exit 1
