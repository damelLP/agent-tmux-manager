#!/usr/bin/env bash
# Install the latest ATM release for x86_64 Linux (glibc).
set -euo pipefail

repo=damelLP/agent-tmux-manager
target=x86_64-unknown-linux-gnu

error() { printf 'error: %s\n' "$*" >&2; exit 1; }
warn() { printf 'warning: %s\n' "$*" >&2; }

os=$(uname -s)
arch=$(uname -m)
if [[ "$os/$arch" != Linux/x86_64 ]]; then
    error "Unsupported platform: $os/$arch. Prebuilt ATM binaries require x86_64 Linux (glibc)."
fi
for tool in curl tar; do
    command -v "$tool" >/dev/null || error "$tool is required to download and unpack ATM."
done

install_dir=${ATM_INSTALL_DIR:-$HOME/.local/bin}
[[ "$install_dir" = /* ]] || install_dir="$PWD/$install_dir"

tag=$(curl -fsSL "https://api.github.com/repos/$repo/releases/latest" |
    sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p') ||
    error 'Could not fetch the latest ATM release from GitHub.'
[[ "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] || error 'Could not determine the latest ATM version.'

scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
printf 'Downloading ATM %s for %s...\n' "$tag" "$target"
curl -fsSL -o "$scratch/atm.tar.gz" "https://github.com/$repo/releases/download/$tag/atm-$target.tar.gz" ||
    error "Could not download the $target archive for ATM $tag."

dir="atm-${tag#v}"
bins=("$dir/atm" "$dir/atmd" "$dir/atm-launcher")
tar -xzf "$scratch/atm.tar.gz" -C "$scratch" -- "${bins[@]}" ||
    error "Could not unpack the expected binaries from ATM $tag."
files=()
for bin in "${bins[@]}"; do
    [[ -f "$scratch/$bin" && ! -L "$scratch/$bin" ]] || error "Invalid binary in release archive: $bin"
    files+=("$scratch/$bin")
done

mkdir -p -- "$install_dir"
install -m755 -- "${files[@]}" "$install_dir/"
printf 'Installed atm, atmd and atm-launcher in %s\n' "$install_dir"

command -v bwrap >/dev/null || warn 'Install bubblewrap (bwrap) to run sandboxed agents.'
command -v tmux >/dev/null || warn 'Install tmux for agent sessions and atm chat.'
if command -v nvim >/dev/null; then
    nvim_version=$(nvim --version 2>/dev/null | sed -n '1s/^NVIM v\([0-9]*\)\.\([0-9]*\).*/\1 \2/p')
    read -r nvim_major nvim_minor <<<"${nvim_version:-0 0}"
    if (( nvim_major == 0 && nvim_minor < 10 )); then
        warn "nvim $nvim_major.$nvim_minor is too old for Vim keys in atm chat; it needs 0.10 or newer."
    fi
fi
case ":$PATH:" in
    *":$install_dir:"*) ;;
    *)
        warn "$install_dir is not in your PATH. Add this to your shell profile:"
        printf '  export PATH=%q:%s\n' "$install_dir" "\"\$PATH\""
        ;;
esac
printf '\nStart the daemon: atmd\nIn another terminal: atm help\n'
