# FreeStream

Zero-cost distributed HLS video streaming stack built in Rust + Telegram storage + GitHub Pages.

## Structure
- docs/ — Static GitHub Pages web player (hls.js, multi-node health checks, mid-video failover, search, language filter, watchlist, continue watching)
- 	g-hls-server/ — Multi-node Rust (xum) streaming proxy with bundled SQLite (usqlite) + offline-first LWW delta sync (runs on PC or Android Termux; see [TERMUX.md](tg-hls-server/TERMUX.md))
- 	g-hls-uploader/ — Fully automated Rust pipeline: track separator (extract), adaptive multi-quality encoder (encode), adaptive 10s -> 5s -> 2s HLS chunker (chunk), parallel multi-bot Telegram uploader (upload), pipeline, and watch inbox mode

## Quick Start
1. Copy 	g-hls-uploader/.env.example to .env and fill in your Telegram bot token(s) + channel ID(s). **Never commit .env.**
2. Run a node on each phone/PC following [tg-hls-server/TERMUX.md](tg-hls-server/TERMUX.md).
3. Update docs/nodes.json with your nodes' HTTPS URLs (Cloudflare Tunnel / Tailscale Funnel).
