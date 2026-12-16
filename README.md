# nginx-rtmp-v2-kubo

[![Release](https://img.shields.io/github/v/release/kubolive/nginx-rtmp-v2-kubo)](https://github.com/kubolive/nginx-rtmp-v2-kubo/releases)
[![License: MPL-2.0](https://img.shields.io/badge/License-MPL--2.0-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.75%2B-orange.svg)](https://www.rust-lang.org/)
[![Wiki](https://img.shields.io/badge/Docs-Wiki-green.svg)](https://github.com/kubolive/nginx-rtmp-v2-kubo/wiki)

High-performance pure-Rust rewrite of `nginx-rtmp-module` (`ngx_rtmp_rs_module`), built as a drop-in NGINX module (`NGX_CORE_MODULE`) with zero-copy media fan-out, multi-protocol packaging, pure-Rust RTMP/RTMPS Relay (Pull & Push), DRM/ClearKey rotation, MKV/IDX DVR, Play Token authentication, A/B Slot OTA updates, and a lightweight embedded Web Control Panel.

> **Full Documentation:** See the [**Project Wiki**](https://github.com/kubolive/nginx-rtmp-v2-kubo/wiki) for detailed guides on installation, directives, streaming URLs, Relay, DRM/Play Token, OTA updates, and REST APIs.

---

## Features

- **RTMP / E-RTMP Ingest (`0.0.0.0:1935`)**: H.264, H.265 (HEVC), AV1, VP9 + AAC, Opus, MP3, and **AC-3 / E-AC-3 passthrough**, B-frame DTS/PTS normalizer, and connection/idle watchdog.
- **Multi-Protocol Live Delivery**:
  - **HTTP-FLV** (`/{app}/{stream}.flv`)
  - **HLS (MPEG-TS)** (`/{app}/{stream}/index.m3u8`)
  - **HLS (Standard fMP4)** (`/{app}/{stream}/playlist.m3u8`) — Opus (`dOps`), AC-3 (`dac3`), E-AC-3 (`dec3`)
  - **LL-HLS (fMP4)** (`/{app}/{stream}/master_ll.m3u8`)
  - **MPEG-DASH (ClearKey `cenc`)** (`/{app}/{stream}/manifest.mpd`)
  - **ABR Master** (`/{app}/{base}/master.m3u8`) with live FPS, bitrate, and resolution
- **Pure-Rust RTMP & RTMPS Relay (Pull & Push)**: Pull remote `rtmp://` / `rtmps://` sources into local pipelines and restream local streams to external RTMP/RTMPS targets (YouTube, Facebook Live) with auto-reconnect (no external `ffmpeg` needed).
- **DRM & Play Token**: HLS/LL-HLS `AES-128` & `SAMPLE-AES-CBCS`, DASH `ClearKey` rotation, HMAC-SHA256 expiring tokens (`?token=&exp=` or path-based), CORS, and per-stream ACL.
- **DVR & Timeshift**: Hourly `.mkv` + `.idx` recording with SSD/RAM cache, backup mirror fallback, instant VOD catchup, and live timeshift.
- **Embedded Web Control Panel (`/panel`)**: Self-hosted Vanilla HTML5/CSS/JS + FontAwesome (~61 KB minified UI), 1s SSE telemetry, hash routing (`#/streams`, `#/relay`, etc.), and NGINX `nginx -t` / `SIGHUP` reload.
- **A/B Slot OTA Updates**: Supports both static (`--add-module=`) and dynamic (`load_module`) builds with automatic `nginx -t` validation and rollback.

---

## Screenshots

| Live Streams & Telemetry | DVR & Storage |
|---|---|
| ![Streams Panel](docs/panel-streams.png) | ![DVR Panel](docs/panel-dvr.png) |

---

## Quick Start

```bash
git clone https://github.com/kubolive/nginx-rtmp-v2-kubo.git
cd nginx-rtmp-v2-kubo
cargo build --release -p ngx-rtmp-ffi
cp target/release/libngx_rtmp_rs.so /usr/local/nginx/modules/libngx_rtmp_rs.so
```

Or build directly with NGINX `./configure`:
```bash
./configure --add-module=/path/to/nginx-rtmp-v2-kubo
make -j$(nproc) && make install
```

Add to `nginx.conf` (top-level `main` context):
```nginx
worker_processes auto;
load_module /usr/local/nginx/modules/libngx_rtmp_rs.so; # omit for --add-module=

rtmp_rs_rtmp_port 0.0.0.0:1935;
rtmp_rs_web_port  127.0.0.1:8090;
rtmp_rs_data_dir  /var/lib/ngx-rtmp-rs;
```

---

## Documentation (Wiki)

| Topic | Wiki Page |
|---|---|
| Build & Installation (`--add-module=`, `--add-dynamic-module=`, `.so`) | [**Installation**](https://github.com/kubolive/nginx-rtmp-v2-kubo/wiki/Installation) |
| NGINX Directives & Migration from `arut/nginx-rtmp-module` | [**Directives & Migration**](https://github.com/kubolive/nginx-rtmp-v2-kubo/wiki/Directives) |
| Ingest & Playback URLs (FLV, HLS, LL-HLS, DASH, ABR, DVR) | [**Protocols & Playback**](https://github.com/kubolive/nginx-rtmp-v2-kubo/wiki/Protocols-and-Playback) |
| RTMP Relay (Pull & Push / Restream) | [**Relay (Pull & Push)**](https://github.com/kubolive/nginx-rtmp-v2-kubo/wiki/Relay-Pull-Push) |
| DRM, ClearKey Rotation, Play Token (PHP example), CORS & ACL | [**DRM & Play Token**](https://github.com/kubolive/nginx-rtmp-v2-kubo/wiki/DRM-and-Play-Token) |
| OTA Updates (A/B Slots & Auto-Rollback) | [**OTA Updates**](https://github.com/kubolive/nginx-rtmp-v2-kubo/wiki/OTA-Updates) |
| Complete `/api/v1/*` Reference | [**REST API Reference**](https://github.com/kubolive/nginx-rtmp-v2-kubo/wiki/REST-API) |

---

## Running Tests

```bash
cargo test --workspace
```

---

## License

Copyright (C) 2026 **Kubo Network**

This Source Code Form is subject to the terms of the [Mozilla Public License, v. 2.0 (MPL-2.0)](LICENSE). If a copy of the MPL was not distributed with this file, you can obtain one at https://mozilla.org/MPL/2.0/.

**Commercial License:** Enterprises may freely use `nginx-rtmp-v2-kubo` alongside proprietary/closed-source applications under `MPL-2.0`. However, any modifications to the covered source files themselves must remain under `MPL-2.0`. Need a commercial license to modify and distribute covered files in closed-source form? Please contact **Kubo Network** at [kubolivechannel@gmail.com](mailto:kubolivechannel@gmail.com).
