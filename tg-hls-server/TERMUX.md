# Running a FreeStream Node on Android (Termux)

Each Android phone runs one `tg-hls-server` replica with SQLite (`node.db`), shared bot config (`.env`), and an outbound HTTPS tunnel (no port forwarding needed, works on Jio/Airtel 4G/5G/Wi-Fi).

## 1. Install Dependencies in Termux
```bash
pkg update -y && pkg upgrade -y
pkg install -y rust clang pkg-config cloudflared termux-api
```

## 2. Copy `tg-hls-server` Source + `.env` & Build
```bash
cd ~/tg-hls-server
cargo build --release
```

## 3. Keep Phone Awake & Run Node
```bash
termux-wake-lock
./target/release/tg-hls-server \
  --node-id phone1 \
  --db ~/freestream/node1.db \
  --env ~/freestream/.env \
  --peers "https://phone2.trycloudflare.com,https://phone3.trycloudflare.com" \
  --sync-token "CHANGE_ME_STRONG_SECRET" \
  --sync-secs 10 \
  --cache-mb 256 \
  --bind 127.0.0.1:8080
```

## 4. Expose Free HTTPS URL (for GitHub Pages)
In a second Termux session:
```bash
cloudflared tunnel --url http://127.0.0.1:8080
```
Copy the `https://<random>.trycloudflare.com` URL into `tg-hls-web/nodes.json` (and into other phones' `--peers`).

*(Tip: Disable Android Battery Optimization for Termux so Android does not kill the background node. To get permanent HTTPS URLs that don't change on restart, use a free Cloudflare Named Tunnel or Tailscale Funnel.)*

## 5. Adding Phone #8, #9, #10 Later
Just install on the new phone with `--node-id phone8` and point `--peers` at any 1–2 existing online nodes — its empty `node8.db` will automatically pull the entire movie catalog within seconds!
