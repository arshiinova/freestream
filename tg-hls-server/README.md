# tg-hls-server (axum Streaming Backend + Embedded hls.js Player)

Single-binary Rust server with dynamic HLS playlists, byte-bounded LRU chunk cache, 45-min `getFile` path cache, zero bot-token exposure, and live `--catalog-dir` auto-reload.

## Live Auto-Reload Catalog Mode (Recommended)
```powershell
.\target\release\tg-hls-server.exe `
  --catalog-dir "D:\Eagle Lite\catalog" `
  --env "..\tg-hls-uploader\.env" `
  --cache-mb 256 `
  --bind 127.0.0.1:8080
```
Whenever `tg-hls-uploader pipeline` or `watch` publishes a new `<id>.tg_manifest.json` into `--catalog-dir`, the server detects and adds it live within 5 seconds without restart.

## Single Manifest / Local Test Modes
```powershell
.\target\release\tg-hls-server.exe --manifest "D:\Eagle Lite\test_60s\hls\tg_manifest.json" --env "..\tg-hls-uploader\.env"
.\target\release\tg-hls-server.exe --local-dir "D:\Eagle Lite\test_60s\hls" --skip-sub 02_eng_filmyfly_eng_forced
```
