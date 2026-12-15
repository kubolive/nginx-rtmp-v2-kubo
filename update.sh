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

NGX_BIN="${NGINX_BIN:-$(command -v nginx || echo /usr/local/nginx/sbin/nginx)}"
SVC_NAME="${NGX_RTMP_RS_SERVICE:-}"
if [ -z "$SVC_NAME" ]; then
  if systemctl list-unit-files nginx-rtmp.service >/dev/null 2>&1 && systemctl list-unit-files nginx-rtmp.service | grep -q nginx-rtmp; then
    SVC_NAME="nginx-rtmp"
  else
    SVC_NAME="nginx"
  fi
fi

SLOT_DIR="${NGX_SLOT_DIR:-/var/lib/nginx-rtmp-rs/slots}"
mkdir -p "$SLOT_DIR"

echo "==> [Slot Active] Current service '$SVC_NAME' remains online while building..."
echo "==> Updating $REPO_DIR from origin/main..."
cd "$REPO_DIR"
git fetch origin main
git reset --hard origin/main

[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"

NGX_V_OUT="$("$NGX_BIN" -V 2>&1 || true)"
CONF_ARGS="$(printf '%s\n' "$NGX_V_OUT" | sed -n 's/^configure arguments: //p' | head -n1)"
NGX_VER="$(printf '%s\n' "$NGX_V_OUT" | sed -n 's/^nginx version: nginx\/\([0-9.]*\).*/\1/p' | head -n1)"

if printf '%s' "$CONF_ARGS" | grep -q -- '--add-module='; then
  echo "==> Detected static NGINX build (--add-module=). Staging new binary in standby slot..."
  SRC_DIR="${NGINX_SRC_DIR:-}"
  for d in "$SRC_DIR" "/usr/local/src/nginx-$NGX_VER" "/opt/nginx-$NGX_VER" "/root/nginx-$NGX_VER"; do
    if [ -n "$d" ] && [ -x "$d/configure" ]; then
      SRC_DIR="$d"
      break
    fi
  done

  if [ -z "$SRC_DIR" ] && [ -n "$NGX_VER" ]; then
    echo "==> Downloading nginx-$NGX_VER source to /usr/local/src/..."
    mkdir -p /usr/local/src
    curl -fsSL "https://nginx.org/download/nginx-${NGX_VER}.tar.gz" -o "/tmp/nginx-${NGX_VER}.tar.gz"
    tar -xzf "/tmp/nginx-${NGX_VER}.tar.gz" -C /usr/local/src
    rm -f "/tmp/nginx-${NGX_VER}.tar.gz"
    SRC_DIR="/usr/local/src/nginx-${NGX_VER}"
  fi

  if [ -z "$SRC_DIR" ] || [ ! -x "$SRC_DIR/configure" ]; then
    echo "Error: Could not find NGINX source directory. Set NGINX_SRC_DIR=/path/to/nginx-src." >&2
    exit 1
  fi

  echo "==> Rebuilding NGINX static binary in $SRC_DIR (live slot untouched)..."
  cd "$SRC_DIR"
  eval "./configure $CONF_ARGS"
  make -j"$(nproc 2>/dev/null || echo 2)"

  NEW_BIN="$SRC_DIR/objs/nginx"
  echo "==> Validating new binary configuration ($NEW_BIN -t)..."
  "$NEW_BIN" -t

  cp -f "$NGX_BIN" "$SLOT_DIR/nginx.slot_prev"
  install -m 755 "$NEW_BIN" "$SLOT_DIR/nginx.slot_next"

  echo "==> Switching active slot to new static binary..."
  systemctl stop "$SVC_NAME"
  install -m 755 "$SLOT_DIR/nginx.slot_next" "${NGX_BIN}.tmp"
  mv -f "${NGX_BIN}.tmp" "$NGX_BIN"
  if ! systemctl start "$SVC_NAME" || ! sleep 2 || ! systemctl is-active --quiet "$SVC_NAME"; then
    echo "Error: New slot failed health check! Rolling back to previous slot..." >&2
    install -m 755 "$SLOT_DIR/nginx.slot_prev" "${NGX_BIN}.tmp"
    mv -f "${NGX_BIN}.tmp" "$NGX_BIN"
    systemctl start "$SVC_NAME" || true
    exit 1
  fi
  echo "==> Static A/B slot update complete!"
else
  echo "==> Building release dynamic module (.so) while live slot remains online..."
  cargo build --release -p ngx-rtmp-ffi

  MOD_DST="${NGX_RTMP_RS_MODULE:-/usr/local/nginx/modules/libngx_rtmp_rs.so}"
  [ -f "$MOD_DST" ] && cp -f "$MOD_DST" "$SLOT_DIR/libngx_rtmp_rs.so.slot_prev"
  cp -f "$REPO_DIR/target/release/libngx_rtmp_rs.so" "$SLOT_DIR/libngx_rtmp_rs.so.slot_next"

  echo "==> Switching active slot to new .so module and restarting $SVC_NAME..."
  systemctl stop "$SVC_NAME"
  cp -f "$SLOT_DIR/libngx_rtmp_rs.so.slot_next" "${MOD_DST}.tmp"
  mv -f "${MOD_DST}.tmp" "$MOD_DST"
  if ! systemctl start "$SVC_NAME" || ! sleep 2 || ! systemctl is-active --quiet "$SVC_NAME"; then
    echo "Error: New slot failed health check! Rolling back to previous .so slot..." >&2
    if [ -f "$SLOT_DIR/libngx_rtmp_rs.so.slot_prev" ]; then
      cp -f "$SLOT_DIR/libngx_rtmp_rs.so.slot_prev" "${MOD_DST}.tmp"
      mv -f "${MOD_DST}.tmp" "$MOD_DST"
      systemctl start "$SVC_NAME" || true
    fi
    exit 1
  fi
  echo "==> Dynamic A/B slot update complete!"
fi
