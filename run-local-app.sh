#!/usr/bin/env bash
set -euo pipefail
umask 077

# Never let build tools, Python or cloudflared inherit credentials from the
# operator's shell. Desktop secrets are supplied later through stdin or a
# private temporary token file.
unset ROBLOX_API_KEY TUNNEL_TOKEN TUNNEL_TOKEN_FILE TUNNEL_CRED_FILE \
  TUNNEL_CRED_CONTENTS CLOUDFLARE_API_TOKEN CLOUDFLARE_API_KEY \
  CLOUDFLARE_EMAIL CF_API_TOKEN DISCORD_TOKEN DUCKDNS_TOKEN SECRET_ID \
  SESSION_TOKEN_ID
while IFS= read -r name; do
  case "$name" in
    TUNNEL_*|CLOUDFLARE_*|CF_*) unset "$name" ;;
  esac
done < <(compgen -e)

cd "$(dirname "$0")"

REPO="hello29384/scprp-map-importer"

sha256_file() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print $1}'
  else
    openssl dgst -sha256 "$1" | awk '{print $NF}'
  fi
}

HAVE_CARGO=0
if command -v cargo >/dev/null 2>&1; then
  HAVE_CARGO=1
fi
if ! command -v python3 >/dev/null 2>&1; then
  echo "python3 was not found. Install Python 3.10 or newer with Tkinter." >&2
  exit 1
fi
if ! python3 -c 'import tkinter' >/dev/null 2>&1; then
  echo "Python's tkinter module is missing. Install your platform's Tk/Tkinter package." >&2
  exit 1
fi

VENV="$PWD/.venv-local"
if [ ! -x "$VENV/bin/python" ]; then
  python3 -m venv "$VENV"
fi
if ! "$VENV/bin/python" -c 'import tkinterdnd2' >/dev/null 2>&1; then
  "$VENV/bin/python" -m pip install --disable-pip-version-check --require-hashes \
    --only-binary=:all: --no-cache-dir -r requirements-local-app.txt
fi

if [ "$HAVE_CARGO" -eq 1 ]; then
  cargo build --release -p bot
elif [ -x "$PWD/target/release/bot" ]; then
  echo "Using the existing target/release/bot; no cargo needed." >&2
else
  # Fresh PC with no Rust toolchain. Releases publish the desktop app, which
  # has the bot inside it, so there is no separate bot to download: the
  # packaged executable is the only supported no-toolchain route.
  echo "cargo was not found and target/release/bot does not exist." >&2
  echo "Releases ship the packaged app instead, which needs no build:" >&2
  echo "  https://github.com/${REPO}/releases/latest" >&2
  echo "Or install the Rust toolchain from https://rustup.rs and rerun." >&2
  exit 1
fi

# cloudflared is the only external tool the app needs. Fetch a pinned,
# checksum-verified copy into the project folder on first launch so the app
# works without any manual setup.
if ! command -v cloudflared >/dev/null 2>&1 && [ ! -x "$PWD/cloudflared" ]; then
  CF_VERSION="2026.11.2"
  case "$(uname -s)-$(uname -m)" in
    Linux-x86_64|Linux-amd64)
      ASSET="cloudflared-linux-amd64"
      SHA="56f13335143ec0e22772963290683a84a04114a35ec64cbc794a4d39ff9bb8cf" ;;
    Linux-aarch64|Linux-arm64)
      ASSET="cloudflared-linux-arm64"
      SHA="04a7b7f08bce85d56b26ffe1fdbfbb21a074495a363d16f0783c40e25b5c5281" ;;
    Darwin-x86_64)
      ASSET="cloudflared-darwin-amd64.tgz"
      SHA="6153d9ec629174882a3adbff2f7dc5a24b4f3bdd7ccc38eaa84fba26eb890311" ;;
    Darwin-arm64)
      ASSET="cloudflared-darwin-arm64.tgz"
      SHA="f6d58eeec91ad1ec5fd1f7e4a587303772929b2625be5d24068033851c36ff55" ;;
    *)
      echo "cloudflared was not found and this platform is not auto-installed." >&2
      echo "Install cloudflared ${CF_VERSION} manually, or choose Public URL in Settings." >&2
      ASSET="" ;;
  esac
  if [ -n "$ASSET" ]; then
    echo "Installing cloudflared ${CF_VERSION} for the tunnel..." >&2
    TMP_CF="$(mktemp "${TMPDIR:-/tmp}/scprp-cf.XXXXXX")"
    trap 'rm -f "$TMP_CF"' EXIT
    curl -fsSL --retry 3 -o "$TMP_CF" \
      "https://github.com/cloudflare/cloudflared/releases/download/${CF_VERSION}/${ASSET}"
    ACTUAL="$(sha256_file "$TMP_CF")"
    if [ "$ACTUAL" != "$SHA" ]; then
      echo "cloudflared checksum mismatch; refusing to install." >&2
      exit 1
    fi
    case "$ASSET" in
      *.tgz) tar xzf "$TMP_CF" -C "$PWD" cloudflared ;;
      *) cp "$TMP_CF" "$PWD/cloudflared" ;;
    esac
    chmod 755 "$PWD/cloudflared"
    rm -f "$TMP_CF"
    trap - EXIT
  fi
fi

exec "$VENV/bin/python" local_app.py --bot target/release/bot "$@"
