#!/usr/bin/env bash
set -euo pipefail

REPO_DIR="${NGX_RTMP_RS_DIR:-}"
for d in "$REPO_DIR" /opt/nginx-rtmp-v2-kubo /opt/nginx-rtmp-rs "$(pwd)"; do
  if [ -n "$d" ] && [ -f "$d/Cargo.toml" ]; then
    REPO_DIR="$d"
    break
  fi
done

if [ -z "$REPO_DIR" ]; then
  echo "Error: Could not locate nginx-rtmp-v2-kubo repository. Set NGX_RTMP_RS_DIR=/path/to/repo." >&2
  exit 1
fi

echo "==> Updating $REPO_DIR from origin/main..."
cd "$REPO_DIR"
git fetch origin main
git reset --hard origin/main

[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
echo "==> Building release module..."
cargo build --release -p ngx-rtmp-ffi

MOD_DST="${NGX_RTMP_RS_MODULE:-/usr/local/nginx/modules/libngx_rtmp_rs.so}"
SVC_NAME="${NGX_RTMP_RS_SERVICE:-nginx-rtmp}"

echo "==> Installing $MOD_DST and restarting $SVC_NAME..."
systemctl stop "$SVC_NAME"
cp "$REPO_DIR/target/release/libngx_rtmp_rs.so" "$MOD_DST"
systemctl start "$SVC_NAME"
systemctl is-active "$SVC_NAME"
echo "==> Update complete!"
