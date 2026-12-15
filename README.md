# nginx-rtmp-v2-kubo

High-performance Rust rewrite of `nginx-rtmp-module` (`ngx_rtmp_rs_module`), built as a drop-in NGINX module (`CORE` module) with zero-copy media fan-out, multi-protocol packaging, DRM/ClearKey rotation, MKV/IDX DVR, Play Token authentication, and an embedded Flussonic-inspired Web Control Panel.

---

## Features

- **RTMP / E-RTMP Ingest (`0.0.0.0:1935`)**:
  - H.264, H.265 (HEVC), AV1, VP9 + AAC/Opus/MP3.
  - B-frame pyramid DTS/PTS normalizer (`PTS >= DTS` guaranteed).
  - Configurable RTMP connection & media idle watchdog (`connect_timeout_ms`, `idle_timeout_ms`) that drops dead/stalled sockets.
- **Multi-Protocol Live Delivery**:
  - **HTTP-FLV**: Chunked low-latency FLV fan-out (`/{app}/{stream}.flv`).
  - **Traditional HLS (MPEG-TS)**: 188-byte PAT/PMT/PES muxer with Annex-B SPS/PPS + ADTS AAC, dynamic `#EXT-X-TARGETDURATION`, and configurable sequential (`seg_N.ts`) or timestamp (`{ms}.ts`) naming.
  - **Low-Latency HLS (LL-HLS / fMP4)**: ISO BMFF `init.mp4` + `moof`/`mdat` partial segments (`.partN.m4s`), blocking playlist reload (`_HLS_msn`, `_HLS_part`).
  - **Adaptive Bitrate (ABR)**: Automatic multi-rendition grouping (`_4k`, `_uhd`, `_1080p`, `_fhd`, `_high`, `_720p`, `_hd`, `_mid`, `_480p`, `_sd`, `_low`, `_360p`, `_240p`, `_source`, `_orig`) into `master.m3u8` / `master_ll.m3u8`.
  - **MPEG-DASH**: Dynamic MPD with `<SegmentTimeline>`, multi-Period ClearKey `cenc` (AES-128-CTR) + key rotation (`POST /{app}/{stream}/clearkey`).
- **DRM & Key Security**:
  - HLS & LL-HLS `AES-128-CBC` with timestamp-based `.key` files (`{ms}.key`), `RamOnly` or `DiskFile` storage, and HMAC-signed key URIs with millisecond TTL.
  - DASH ClearKey `cenc` rotation (`Fragments Per Key` or manual rotate) with multi-Period MPD generation.
- **Play Link Token Auth**:
  - SHA-256 expiring tokens supporting both `?token=<tok>&exp=<ts>` and path-based `/{app}/{token}/{exp}/{stream}/{ext}`.
  - Optional format locking (`hls`, `llhls`, `dash`, `flv`, `dvr`, `timeshift`) and client IP binding.
- **DVR & Timeshift**:
  - Hourly `.mkv` + compact `.idx` recording with primary path, fast SSD/RAM disk cache (`cache_dir`), and automatic 2nd backup mirror (`backup_dir`) with read fallback.
  - Instant VOD catchup (`/dvr/{app}/{stream}/index_{start}_{stop}.m3u8`) and live timeshift (`/timeshift/{app}/{stream}/index_{offset_sec}.m3u8`).
- **Embedded Web Control Panel (`/panel`)**:
  - Real-time 1s SSE telemetry (bitrate, FPS, GOP health, B-frame delay, active FLV & HLS viewers), DVR range builder, DRM/Token/CORS/ACL/Watchdog settings, and NGINX `nginx -t` / `SIGHUP` reload.

---

## Screenshots

| Live Streams & Telemetry | DVR & Storage |
|---|---|
| ![Streams Panel](docs/panel-streams.png) | ![DVR Panel](docs/panel-dvr.png) |

---

## Build & Installation

### Prerequisites

- Linux (x86_64/arm64), Rust toolchain (`rustc` + `cargo`), `gcc`/`clang`, NGINX source or NGINX `1.25.x` binary.

### Option A: Build with NGINX `./configure`

**Dynamic module (`--add-dynamic-module`):**
```bash
git clone https://github.com/kubolive/nginx-rtmp-v2-kubo.git
cd nginx-1.25.3
./configure --add-dynamic-module=../nginx-rtmp-v2-kubo
make modules
cp objs/ngx_rtmp_rs_module.so /usr/local/nginx/modules/
```

**Static module (`--add-module`):**
```bash
./configure --add-module=../nginx-rtmp-v2-kubo
make -j$(nproc)
make install
```

### Option B: Standalone `cargo build` (Dynamic `.so`)

If your NGINX already supports `load_module` (e.g. NGINX 1.25.3):
```bash
cd nginx-rtmp-v2-kubo
cargo build --release -p ngx-rtmp-ffi
cp target/release/libngx_rtmp_rs.so /usr/local/nginx/modules/libngx_rtmp_rs.so
```

---

## `nginx.conf` Configuration

Add the module and directives at the **top level (`main` context)** of `nginx.conf`:

```nginx
worker_processes 1;
load_module /usr/local/nginx/modules/libngx_rtmp_rs.so;

rtmp_rs_rtmp_port 0.0.0.0:1935;
rtmp_rs_web_port  127.0.0.1:8090;
rtmp_rs_data_dir  /var/lib/ngx-rtmp-rs;
```

> Make sure `rtmp_rs_data_dir` is writable by the NGINX worker user (e.g. `chown -R nobody:nogroup /var/lib/ngx-rtmp-rs`).

Inside your `server { ... }` block (HTTP or HTTPS), reverse-proxy the control plane & streaming routes to `127.0.0.1:8090`:

```nginx
server {
    listen 8081 ssl;
    server_name stream.example.com;

    location ~ ^/(panel|api/v1|hls|dash|dvr|timeshift|archive|keys)(/|$) {
        proxy_pass http://127.0.0.1:8090;
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header X-Forwarded-For $remote_addr;
        proxy_set_header Connection "";
        proxy_buffering off;
        proxy_request_buffering off;
        proxy_read_timeout 3600s;
    }

    # Path-based Play Token URLs: /{app}/{token}/{exp}/{stream}/{ext}
    location ~ ^/[^/]+/[0-9a-fA-F]+/[0-9]+/[^/]+/(index\.m3u8|master\.m3u8|master_ll\.m3u8|manifest\.mpd|hls|llhls|dash|flv|init\.mp4|dash_init.*\.mp4|clearkey|.*\.ts|.*\.m4s|.*\.flv)$ {
        proxy_pass http://127.0.0.1:8090;
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header X-Forwarded-For $remote_addr;
        proxy_set_header Connection "";
        proxy_buffering off;
        proxy_request_buffering off;
    }

    # Unified /{app}/{stream}/... & /{app}/{stream}.flv
    location ~ ^/[^/]+/[^/]+/(index\.m3u8|master\.m3u8|master_ll\.m3u8|manifest\.mpd|init\.mp4|dash_init.*\.mp4|clearkey|.*\.ts|.*\.m4s)$ {
        proxy_pass http://127.0.0.1:8090;
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header X-Forwarded-For $remote_addr;
        proxy_set_header Connection "";
        proxy_buffering off;
        proxy_request_buffering off;
    }

    location ~ ^/[^/]+/(.+/)?[^/]+\.flv$ {
        proxy_pass http://127.0.0.1:8090;
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header X-Forwarded-For $remote_addr;
        proxy_set_header Connection "";
        proxy_buffering off;
    }
}
```

### Main Directives

| Directive | Default | Description |
|---|---|---|
| `rtmp_rs_rtmp_port` | `0.0.0.0:1935` | RTMP / E-RTMP listen address |
| `rtmp_rs_web_port` | `127.0.0.1:8090` | HTTP control plane & media delivery address |
| `rtmp_rs_data_dir` | `/var/lib/ngx-rtmp-rs` | Persistent directory for configs (`*.json`), `auth.json`, keys, and default DVR storage |

---

## Streaming & Playback URLs

Push RTMP stream to:
```
rtmp://<host>:1935/<app>/<stream>
```
*(Example: `rtmp://stream.example.com:1935/live/ch1`)*

| Format | URL |
|---|---|
| **HLS (MPEG-TS)** | `https://<host>:8081/{app}/{stream}/index.m3u8` |
| **LL-HLS (fMP4)** | `https://<host>:8081/{app}/{stream}/master_ll.m3u8` |
| **ABR Master** | `https://<host>:8081/{app}/{base}/master.m3u8` |
| **MPEG-DASH** | `https://<host>:8081/{app}/{stream}/manifest.mpd` |
| **DASH ClearKey License** | `POST https://<host>:8081/{app}/{stream}/clearkey` |
| **HTTP-FLV** | `https://<host>:8081/{app}/{stream}.flv` |
| **DVR Catchup VOD** | `https://<host>:8081/dvr/{app}/{stream}/index_{start}_{stop}.m3u8` |
| **Timeshift Live** | `https://<host>:8081/timeshift/{app}/{stream}/index_{offset_sec}.m3u8` |

---

## Play Token Authentication

When **Play Link Token Auth** is enabled, all playlists, manifests, segments (`.ts`, `.m4s`, `init.mp4`), `clearkey`, and `.flv` endpoints require a valid SHA-256 token.

### Formula

```text
raw = "<secret_key>:<stream_id>:<exp>"
if lock_format: raw += ":<ext>"       # ext: hls | llhls | dash | flv | dvr | timeshift
if bind_ip:     raw += ":<client_ip>"
token = sha256_hex(raw)               # full 64-char hex or 32-char prefix
```
`<stream_id>` can be either `<stream>` (e.g. `ch1`) or `<app>/<stream>` (e.g. `live/ch1`).

### Supported URL Styles

1. **Query string:**
   `/{app}/{stream}/index.m3u8?token=<token>&exp=<unix_ts>`
   *(Manifests/playlists automatically append `?token=&exp=` to child segment URLs.)*
2. **Path-based:**
   `/{app}/{token}/{exp}/{stream}/{ext}`
   *(e.g. `/live/<token>/<exp>/ch1/index.m3u8` or `/live/<token>/<exp>/ch1/hls`)*

### PHP Example

```php
function makePlayUrl(
    string $baseUrl,
    string $secretKey,
    string $app,
    string $streamId,
    string $ext = 'hls',
    int $ttlSec = 3600,
    bool $lockFormat = true,
    ?string $clientIp = null,
    bool $pathStyle = false
): string {
    $exp = time() + $ttlSec;
    $raw = "{$secretKey}:{$streamId}:{$exp}";
    if ($lockFormat) $raw .= ":{$ext}";
    if ($clientIp)   $raw .= ":{$clientIp}";
    $token = hash('sha256', $raw);

    $file = ['hls' => 'index.m3u8', 'llhls' => 'master_ll.m3u8', 'dash' => 'manifest.mpd', 'flv' => 'flv'][$ext] ?? 'index.m3u8';
    if ($pathStyle) return "{$baseUrl}/{$app}/{$token}/{$exp}/{$streamId}/{$file}";
    if ($ext === 'flv') return "{$baseUrl}/{$app}/{$streamId}.flv?token={$token}&exp={$exp}";
    return "{$baseUrl}/{$app}/{$streamId}/{$file}?token={$token}&exp={$exp}";
}
```

---

## REST API & SSE Reference

All `/api/v1/*` endpoints (except `/api/v1/setup/status`, `/api/v1/setup`, `/api/v1/login`, `/api/v1/logout`) require an authenticated `kr_session` cookie.

| Method | Endpoint | Description |
|---|---|---|
| `GET` | `/api/v1/setup/status` | Check whether initial admin user exists |
| `POST` | `/api/v1/setup` | Create initial admin `{ "username", "password" }` (one-time) |
| `POST` | `/api/v1/login` | Sign in `{ "username", "password" }` (sets `kr_session` cookie) |
| `POST` | `/api/v1/logout` | Destroy current session |
| `POST` | `/api/v1/account` | Update credentials `{ "current_username", "current_password", "new_username", "new_password" }` |
| `GET` | `/api/v1/stats` | Overview KPIs + active streams telemetry |
| `GET` | `/api/v1/stats/sse` | 1-second Server-Sent Events telemetry stream |
| `GET` | `/api/v1/streams` | List active RTMP/E-RTMP publishers |
| `POST` | `/api/v1/streams/kick` | Disconnect publisher `{ "stream": "app/stream" }` |
| `GET` / `POST` | `/api/v1/dvr/config` | Configure `enabled`, `primary_dir`, `backup_dir`, `cache_dir`, `cache_max_mb`, `retention_hours`, `max_disk_gb`, `timeshift_window_gops` |
| `GET` / `POST` | `/api/v1/hls/config` | Configure `target_segment_ms`, `part_target_ms`, `window_size`, `time_based_naming` |
| `GET` / `POST` | `/api/v1/drm` | Configure HLS `AES-128`, DASH `clearkey_enabled`, `frags_per_key`, `key_ttl_ms`, `sign_key_uri`, `storage_mode` |
| `POST` | `/api/v1/drm/rotate` | Immediately rotate HLS & ClearKey keys |
| `GET` / `POST` | `/api/v1/token/config` | Configure Play Token `{ "enabled", "secret_key", "lock_format", "bind_ip" }` |
| `POST` | `/api/v1/token/sign` | Generate signed test URLs `{ "app", "stream", "format", "ttl_sec" }` |
| `GET` / `POST` | `/api/v1/cors/config` | Configure `allowed_origins` (empty = `*`) |
| `GET` / `POST` | `/api/v1/rtmp/config` | Configure `connect_timeout_ms`, `idle_timeout_ms` |
| `GET` / `POST` | `/api/v1/acl` | Manage per-stream publish/play ACL rules |
| `GET` | `/api/v1/nginx/logs` | Tail NGINX `error.log` |
| `POST` | `/api/v1/nginx/validate` | Run `nginx -t` |
| `POST` | `/api/v1/nginx/reload` | Send `SIGHUP` to NGINX master PID |
| `GET` | `/api/v1/system/update/check` | Check latest GitHub Release & changelog |
| `POST` | `/api/v1/system/update/apply` | Pull `origin/main`, rebuild `.so`, and restart service |
| `GET` | `/api/v1/system/update/status` | Poll OTA update progress and build log |

---

## OTA Updates

- **From Web Panel:** Open **RTMP Watchdog & Logs** → **Software Update (GitHub OTA)** to check for new GitHub releases, read the changelog, and click **Pull, Build & Update**.
- **From CLI:**
  ```bash
  curl -sSL https://raw.githubusercontent.com/kubolive/nginx-rtmp-v2-kubo/main/update.sh | bash
  ```

---

## Persistent Config Files (`rtmp_rs_data_dir`)

All settings are automatically persisted to JSON inside `rtmp_rs_data_dir` and survive restarts/upgrades:
- `auth.json` — plain JSON user list (`{ "users": [{ "username": "admin", "password": "..." }] }`)
- `dvr_config.json`, `hls_config.json`, `drm_config.json`, `rtmp_config.json`, `cors_config.json`, `play_token_config.json`, `acls.json`

---

## Running Tests

```bash
cargo test --workspace
```

---

## License

Copyright (C) 2026 **Kubo Network**

This program is free software: you can redistribute it and/or modify it under the terms of the [GNU Affero General Public License v3.0 (AGPL-3.0)](LICENSE) as published by the Free Software Foundation, either version 3 of the License, or (at your option) any later version.
