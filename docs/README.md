# FreeStream Web (GitHub Pages)

Static HTML/CSS/JS streaming site with `hls.js`, multi-node health checks, automatic mid-movie failover, search, language filter, watchlist, and continue watching (`localStorage`).

## Deploy Free on GitHub Pages
1. Create a public GitHub repo (e.g. `freestream-web`).
2. Copy `index.html`, `style.css`, `app.js`, and `nodes.json` into the repo root.
3. Put your phone nodes' HTTPS URLs in `nodes.json` (from Cloudflare Tunnel / Tailscale Funnel).
4. Enable **Settings → Pages → Deploy from branch (`main` / `/root`)**.
5. Open `https://<your-username>.github.io/freestream-web/`.

## Adding More Nodes (Phone #8, #9, ...)
Just append the new node's HTTPS URL to `nodes.json` (or click the **node pill** in the top-right corner to add it immediately in your browser).
