#!/usr/bin/env bash
# Set up ATM's systemd user service after installing the binaries.
set -euo pipefail

error() { printf 'error: %s\n' "$*" >&2; exit 1; }

dry_run=0
force=0
for arg; do
    case "$arg" in
        --dry-run) dry_run=1 ;;
        --force) force=1 ;;
        -h|--help)
            printf '%s\n' 'Usage: bash install-service.sh [--dry-run] [--force]' \
                'Set ATM_INSTALL_DIR if atmd was installed outside ~/.local/bin.' \
                'Use --dry-run to preview changes, or --force to replace a different unit.'
            exit 0 ;;
        *) error "Unknown option: $arg (see --help)" ;;
    esac
done

install_dir=${ATM_INSTALL_DIR:-$HOME/.local/bin}
[[ "$install_dir" = /* ]] || install_dir="$PWD/$install_dir"
# A colon splits PATH; systemd rejects quotes, backslashes and control characters in ExecStart paths.
valid_dir() {
    case "$1" in
        *:*|*\'*|*\"*|*\\*|*[[:cntrl:]]*) return 1 ;;
        /*) return 0 ;;
        *) return 1 ;;
    esac
}
valid_dir "$install_dir" ||
    error 'The install directory must not contain colons, quotes, backslashes or control characters.'
config_dir=${XDG_CONFIG_HOME:-}
[[ "$config_dir" = /* ]] || config_dir="$HOME/.config"
unit_dir="$config_dir/systemd/user"
unit="$unit_dir/atmd.service"

# Quote spaces and double percent signs so paths aren't interpreted as systemd specifiers.
unit_quote() { printf '"%s"' "${1//%/%%}"; }

service_path=$install_dir
add_dir() {
    local dir=$1
    valid_dir "$dir" && [[ ":$service_path:" != *":$dir:"* ]] || return 0
    service_path+=":$dir"
}
# Look up only the tools atmd needs, not arbitrary entries (such as .) in the caller's PATH.
for tool in claude agy pi codex freehand node cargo rustc; do
    if exe=$(type -P -- "$tool"); then
        add_dir "${exe%/*}"
    fi
done
add_dir /usr/local/bin
add_dir /usr/bin

content="[Unit]
Description=ATM daemon

[Service]
ExecStart=$(unit_quote "$install_dir/atmd")
Environment=$(unit_quote "PATH=$service_path")
Restart=on-failure
KillMode=process

[Install]
WantedBy=default.target"

run() {
    if (( dry_run )); then
        printf '%q' "$1"
        shift
        printf ' %q' "$@"
        printf '\n'
    else
        "$@"
    fi
}

# Stage in the same directory, then install atomically. Without --force, a unit created
# after the check below still can't be overwritten. With --force, don't follow a symlink.
write_unit() (
    stage=$(mktemp -- "$unit_dir/.atmd.service.XXXXXX")
    trap 'rm -f -- "$stage"' EXIT
    printf '%s\n' "$content" >"$stage"
    chmod 0644 -- "$stage"
    if (( force )); then
        mv -fT -- "$stage" "$unit"
    else
        ln -T -- "$stage" "$unit" || error "Could not install $unit without overwriting it."
    fi
)

same=0
if [[ -e "$unit" || -L "$unit" ]]; then
    if [[ -f "$unit" && ! -L "$unit" ]] && cmp -s -- "$unit" <(printf '%s\n' "$content"); then
        same=1
    elif (( ! force )); then
        error "$unit differs. Review it and use --force to replace it."
    elif [[ -d "$unit" && ! -L "$unit" ]]; then
        error "$unit is a directory, not a unit file."
    fi
fi

if (( ! dry_run )); then
    [[ -f "$install_dir/atmd" && -x "$install_dir/atmd" ]] ||
        error "No executable at $install_dir/atmd. Install ATM first or set ATM_INSTALL_DIR."
    for tool in systemctl loginctl; do
        command -v "$tool" >/dev/null || error "$tool is required for this systemd user service."
    done
fi

if (( same )); then
    printf 'Keep %q (already matches).\n' "$unit"
else
    run mkdir -p -- "$unit_dir"
    if (( dry_run )); then
        printf 'Write %q:\n%s\n\n' "$unit" "$content"
    else
        write_unit
        printf 'Wrote %q\n' "$unit"
    fi
fi
run systemctl --user daemon-reload
run systemctl --user enable --now atmd.service
run loginctl enable-linger || error 'Could not enable linger. On some systems an administrator must run: sudo loginctl enable-linger "$(id -un)"'
