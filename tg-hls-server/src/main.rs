mod cache;
mod db;
mod manifest;
mod sync;
mod tg_proxy;

use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{delete, get, options, post};
use axum::{Json, Router};
use cache::ByteLruCache;
use db::{now_ms, NodeDb, VideoRecord};
use manifest::{
    load_local_hls_dir, load_tg_manifest_str, ChunkSource, FileSource, LoadedVideo, VideoMode,
};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::env;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::Arc;
use std::time::Duration;
use sync::{SyncChangesResponse, SyncManager, SyncPushRequest, SyncPushResponse};
use tg_proxy::{load_bot_configs_optional, TgProxyClient};
use tokio::sync::RwLock;

const PLAYER_HTML: &str = include_str!("../public/index.html");
const IMMUTABLE_CACHE: &str = "public, max-age=31536000, immutable";
const M3U8_CONTENT_TYPE: &str = "application/vnd.apple.mpegurl; charset=utf-8";

#[derive(Clone)]
struct AppState {
    node_id: String,
    db: Arc<NodeDb>,
    sync: Arc<SyncManager>,
    videos: Arc<RwLock<HashMap<String, LoadedVideo>>>,
    cache: Arc<ByteLruCache>,
    tg: Option<Arc<TgProxyClient>>,
    skip_subs: HashSet<String>,
}

struct CliConfig {
    node_id: String,
    db_path: PathBuf,
    peers: Vec<String>,
    sync_secs: u64,
    sync_token: Option<String>,
    bind: String,
    local_dirs: Vec<PathBuf>,
    manifest_files: Vec<PathBuf>,
    catalog_dir: Option<PathBuf>,
    env_path: PathBuf,
    cache_mb: usize,
    skip_subs: HashSet<String>,
    api_base: String,
}

#[derive(Deserialize)]
struct SinceQuery {
    since: Option<i64>,
}

#[tokio::main]
async fn main() {
    let cfg = match parse_args() {
        Ok(Some(c)) => c,
        Ok(None) => return,
        Err(e) => {
            eprintln!("Error: {e}\n");
            print_usage();
            process::exit(1);
        }
    };

    let db = match NodeDb::open(&cfg.db_path) {
        Ok(d) => Arc::new(d),
        Err(e) => {
            eprintln!("Error: {e}");
            process::exit(1);
        }
    };

    // Load previously replicated movies from SQLite on boot (offline-safe!).
    let mut videos = HashMap::new();
    match db.list_active() {
        Ok(rows) => {
            for r in rows {
                if let Ok(v) = load_tg_manifest_str(&r.manifest_json, &cfg.skip_subs) {
                    videos.insert(v.id.clone(), v);
                }
            }
            if !videos.is_empty() {
                println!(
                    "Restored {} movie(s) from SQLite DB ({})",
                    videos.len(),
                    cfg.db_path.display()
                );
            }
        }
        Err(e) => eprintln!("[DB WARN] Failed reading existing DB records: {e}"),
    }

    // Load local HLS dirs (dev/test mode).
    for dir in &cfg.local_dirs {
        match load_local_hls_dir(dir, &cfg.skip_subs) {
            Ok(v) => {
                println!("Loaded [LOCAL] {} ({})", v.id, v.title);
                videos.insert(v.id.clone(), v);
            }
            Err(e) => {
                eprintln!("Error loading local HLS dir {}: {e}", dir.display());
                process::exit(1);
            }
        }
    }

    // Import explicit --manifest files into SQLite so they replicate to peers!
    for path in &cfg.manifest_files {
        if let Err(e) = import_manifest_file_into_db(&db, path, &cfg.node_id, &cfg.skip_subs, &mut videos) {
            eprintln!("Error loading manifest {}: {e}", path.display());
            process::exit(1);
        }
    }

    // Import --catalog-dir manifests into SQLite.
    if let Some(cat_dir) = &cfg.catalog_dir {
        let _ = std::fs::create_dir_all(cat_dir);
        for path in scan_manifest_paths(cat_dir) {
            if let Err(e) = import_manifest_file_into_db(&db, &path, &cfg.node_id, &cfg.skip_subs, &mut videos) {
                eprintln!("[CATALOG WARN] Skipping {}: {e}", path.display());
            }
        }
    }

    let bots = match load_bot_configs_optional(&cfg.env_path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("Error reading bot config: {e}");
            process::exit(1);
        }
    };
    let tg = if !bots.is_empty() {
        match TgProxyClient::new(bots, cfg.api_base.clone()) {
            Ok(p) => Some(Arc::new(p)),
            Err(e) => {
                eprintln!("Error initializing Telegram proxy: {e}");
                process::exit(1);
            }
        }
    } else {
        if videos.values().any(|v| matches!(v.mode, VideoMode::Telegram)) {
            eprintln!("Error: Telegram video(s) loaded, but no BOTS/BOT_TOKEN found in .env.");
            process::exit(1);
        }
        None
    };

    let sync_token = cfg
        .sync_token
        .clone()
        .or_else(|| std::env::var("SYNC_TOKEN").ok().filter(|s| !s.trim().is_empty()));

    let videos_arc = Arc::new(RwLock::new(videos));
    let sync = match SyncManager::new(
        cfg.node_id.clone(),
        cfg.peers.clone(),
        sync_token,
        db.clone(),
        videos_arc.clone(),
        cfg.skip_subs.clone(),
    ) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            eprintln!("Error initializing sync manager: {e}");
            process::exit(1);
        }
    };

    // Start background peer delta-sync loop (pull updates from online peers).
    sync.spawn_background_loop(cfg.sync_secs);

    // Live auto-reload watcher for --catalog-dir (imports into SQLite + broadcasts to peers!).
    if let Some(cat_dir) = cfg.catalog_dir.clone() {
        let db_bg = db.clone();
        let sync_bg = sync.clone();
        let videos_bg = videos_arc.clone();
        let skip_bg = cfg.skip_subs.clone();
        let node_id_bg = cfg.node_id.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(5)).await;
                for path in scan_manifest_paths(&cat_dir) {
                    let Ok(raw) = std::fs::read_to_string(&path) else {
                        continue;
                    };
                    let Ok(loaded) = load_tg_manifest_str(&raw, &skip_bg) else {
                        continue;
                    };
                    if db_bg.get_record(&loaded.id).ok().flatten().is_some() {
                        continue;
                    }
                    let rec = record_from_loaded(&loaded, raw, &node_id_bg);
                    if let Ok(Some(stored)) = db_bg.upsert_lww(&rec) {
                        println!(
                            "[AUTO-RELOAD] Imported & broadcasting: {} ({})",
                            stored.id, stored.title
                        );
                        videos_bg.write().await.insert(loaded.id.clone(), loaded);
                        sync_bg.broadcast_records(vec![stored]).await;
                    }
                }
            }
        });
    }

    let state = AppState {
        node_id: cfg.node_id.clone(),
        db,
        sync,
        videos: videos_arc,
        cache: Arc::new(ByteLruCache::new(cfg.cache_mb * 1024 * 1024)),
        tg,
        skip_subs: cfg.skip_subs,
    };

    let app = build_router(state);
    let addr: SocketAddr = match cfg.bind.parse() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("Invalid --bind address '{}': {e}", cfg.bind);
            process::exit(1);
        }
    };

    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("Failed to bind {addr}: {e}");
            process::exit(1);
        }
    };

    println!(
        "\nFreeStream Node '{}' running -> http://{addr}\nDB: {} | Peers: {} | Cache: {} MB LRU",
        cfg.node_id,
        cfg.db_path.display(),
        cfg.peers.len(),
        cfg.cache_mb
    );
    if let Some(cat_dir) = &cfg.catalog_dir {
        println!("Auto-reload watching catalog dir: {}", cat_dir.display());
    }
    if let Err(e) = axum::serve(listener, app).await {
        eprintln!("Server error: {e}");
        process::exit(1);
    }
}

fn import_manifest_file_into_db(
    db: &NodeDb,
    path: &Path,
    node_id: &str,
    skip_subs: &HashSet<String>,
    videos: &mut HashMap<String, LoadedVideo>,
) -> Result<(), String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("Failed to read {}: {e}", path.display()))?;
    let loaded = load_tg_manifest_str(&raw, skip_subs)?;
    // Only write a fresh LWW row if not already present in SQLite (keeps original updated_at stable).
    if db.get_record(&loaded.id)?.is_none() {
        let rec = record_from_loaded(&loaded, raw, node_id);
        let _ = db.upsert_lww(&rec)?;
    }
    println!(
        "Loaded [TELEGRAM] {} ({}, {} qualities, {} audio, {} subs)",
        loaded.id,
        loaded.title,
        loaded.video.len(),
        loaded.audio.len(),
        loaded.subs.len()
    );
    videos.insert(loaded.id.clone(), loaded);
    Ok(())
}

fn record_from_loaded(v: &LoadedVideo, manifest_json: String, origin_node: &str) -> VideoRecord {
    let mut languages: Vec<String> = v.audio.iter().map(|a| a.language.clone()).collect();
    languages.sort();
    languages.dedup();
    VideoRecord {
        id: v.id.clone(),
        title: v.title.clone(),
        duration_secs: v.duration_secs,
        qualities: v.video.iter().map(|q| q.name.clone()).collect(),
        languages,
        manifest_json,
        updated_at_ms: now_ms(),
        origin_node: origin_node.to_string(),
        deleted: false,
        sync_seq: 0,
    }
}

fn scan_manifest_paths(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else {
        return found;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name.ends_with(".tg_manifest.json") || name == "tg_manifest.json" {
            found.push(path);
        }
    }
    found.sort();
    found
}

fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/", get(index_handler))
        .route("/api/health", get(health_handler).options(cors_preflight))
        .route(
            "/api/videos",
            get(videos_handler)
                .post(create_video_handler)
                .options(cors_preflight),
        )
        .route(
            "/api/videos/:id",
            delete(delete_video_handler).options(cors_preflight),
        )
        .route(
            "/api/sync/changes",
            get(sync_changes_handler).options(cors_preflight),
        )
        .route(
            "/api/sync/push",
            post(sync_push_handler).options(cors_preflight),
        )
        .route("/stream/:id/master.m3u8", get(master_m3u8_handler))
        .route(
            "/stream/:id/video/:quality/playlist.m3u8",
            get(video_playlist_handler),
        )
        .route(
            "/stream/:id/audio/:audio_id/playlist.m3u8",
            get(audio_playlist_handler),
        )
        .route("/stream/:id/subs/:sub_file", get(subs_handler))
        .route("/stream/:id/chunk/:kind/:track/:idx_ts", get(chunk_handler))
        .route("/api/*any", options(cors_preflight))
        .with_state(state)
}

fn authorize_sync(state: &AppState, headers: &HeaderMap) -> bool {
    let Some(expected) = &state.sync.sync_token else {
        return true;
    };
    headers
        .get("x-sync-token")
        .and_then(|v| v.to_str().ok())
        .map(|got| got == expected)
        .unwrap_or(false)
}

fn add_cors(resp: &mut Response) {
    let h = resp.headers_mut();
    h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    h.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, DELETE, OPTIONS"),
    );
    h.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Content-Type, X-Sync-Token"),
    );
}

async fn cors_preflight() -> Response {
    let mut resp = StatusCode::NO_CONTENT.into_response();
    add_cors(&mut resp);
    resp
}

async fn index_handler() -> Html<&'static str> {
    Html(PLAYER_HTML)
}

async fn health_handler(State(state): State<AppState>) -> Response {
    let (entries, used, max) = state.cache.stats().await;
    let video_count = state.videos.read().await.len();
    let db_count = state.db.active_count().unwrap_or(0);
    let seq = state.db.current_seq().unwrap_or(0);
    let mut resp = Json(serde_json::json!({
        "ok": true,
        "node_id": state.node_id,
        "videos": video_count,
        "db_videos": db_count,
        "sync_seq": seq,
        "peers": state.sync.peers.len(),
        "cache_entries": entries,
        "cache_used_bytes": used,
        "cache_max_bytes": max
    }))
    .into_response();
    add_cors(&mut resp);
    resp
}

async fn videos_handler(State(state): State<AppState>) -> Response {
    let map = state.videos.read().await;
    let mut list: Vec<_> = map.values().map(|v| v.to_summary()).collect();
    list.sort_by(|a, b| a.title.cmp(&b.title));
    let mut resp = Json(list).into_response();
    add_cors(&mut resp);
    resp
}

/// Accepts a raw `tg_manifest.json` body, saves to SQLite, loads live, and broadcasts to peers.
async fn create_video_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if !authorize_sync(&state, &headers) {
        let mut r = (StatusCode::UNAUTHORIZED, "Invalid X-Sync-Token").into_response();
        add_cors(&mut r);
        return r;
    }

    let loaded = match load_tg_manifest_str(&body, &state.skip_subs) {
        Ok(v) => v,
        Err(e) => {
            let mut r = (StatusCode::BAD_REQUEST, e).into_response();
            add_cors(&mut r);
            return r;
        }
    };

    let rec = record_from_loaded(&loaded, body, &state.node_id);
    let stored = match state.db.upsert_lww(&rec) {
        Ok(Some(s)) => s,
        Ok(None) => {
            let mut r = (StatusCode::CONFLICT, "Newer record already exists").into_response();
            add_cors(&mut r);
            return r;
        }
        Err(e) => {
            let mut r = (StatusCode::INTERNAL_SERVER_ERROR, e).into_response();
            add_cors(&mut r);
            return r;
        }
    };

    let summary = loaded.to_summary();
    state.videos.write().await.insert(loaded.id.clone(), loaded);

    // Best-effort instant broadcast to online peers (offline peers catch up later via delta pull).
    let sync_bg = state.sync.clone();
    let stored_bg = stored.clone();
    tokio::spawn(async move {
        sync_bg.broadcast_records(vec![stored_bg]).await;
    });

    let mut resp = (StatusCode::CREATED, Json(summary)).into_response();
    add_cors(&mut resp);
    resp
}

async fn delete_video_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !authorize_sync(&state, &headers) {
        let mut r = (StatusCode::UNAUTHORIZED, "Invalid X-Sync-Token").into_response();
        add_cors(&mut r);
        return r;
    }

    match state.db.mark_deleted(&id, &state.node_id) {
        Ok(Some(tombstone)) => {
            state.videos.write().await.remove(&id);
            let sync_bg = state.sync.clone();
            tokio::spawn(async move {
                sync_bg.broadcast_records(vec![tombstone]).await;
            });
            let mut r = StatusCode::NO_CONTENT.into_response();
            add_cors(&mut r);
            r
        }
        Ok(None) => {
            let mut r = (StatusCode::NOT_FOUND, "Video not found").into_response();
            add_cors(&mut r);
            r
        }
        Err(e) => {
            let mut r = (StatusCode::INTERNAL_SERVER_ERROR, e).into_response();
            add_cors(&mut r);
            r
        }
    }
}

async fn sync_changes_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<SinceQuery>,
) -> Response {
    if !authorize_sync(&state, &headers) {
        let mut r = (StatusCode::UNAUTHORIZED, "Invalid X-Sync-Token").into_response();
        add_cors(&mut r);
        return r;
    }
    let since = q.since.unwrap_or(0);
    let records = match state.db.changes_since(since, 500) {
        Ok(r) => r,
        Err(e) => {
            let mut r = (StatusCode::INTERNAL_SERVER_ERROR, e).into_response();
            add_cors(&mut r);
            return r;
        }
    };
    let latest_seq = state.db.current_seq().unwrap_or(since);
    let mut resp = Json(SyncChangesResponse {
        node_id: state.node_id.clone(),
        latest_seq,
        records,
    })
    .into_response();
    add_cors(&mut resp);
    resp
}

async fn sync_push_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<SyncPushRequest>,
) -> Response {
    if !authorize_sync(&state, &headers) {
        let mut r = (StatusCode::UNAUTHORIZED, "Invalid X-Sync-Token").into_response();
        add_cors(&mut r);
        return r;
    }
    let applied = match state.sync.apply_records(payload.records).await {
        Ok(a) => a.len(),
        Err(e) => {
            let mut r = (StatusCode::INTERNAL_SERVER_ERROR, e).into_response();
            add_cors(&mut r);
            return r;
        }
    };
    let latest_seq = state.db.current_seq().unwrap_or(0);
    let mut resp = Json(SyncPushResponse { applied, latest_seq }).into_response();
    add_cors(&mut resp);
    resp
}

async fn master_m3u8_handler(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let map = state.videos.read().await;
    let Some(video) = map.get(&id) else {
        return (StatusCode::NOT_FOUND, "Video not found").into_response();
    };
    text_response(video.render_master_m3u8(), M3U8_CONTENT_TYPE, "no-cache")
}

async fn video_playlist_handler(
    State(state): State<AppState>,
    AxumPath((id, quality)): AxumPath<(String, String)>,
) -> Response {
    let map = state.videos.read().await;
    let Some(video) = map.get(&id) else {
        return (StatusCode::NOT_FOUND, "Video not found").into_response();
    };
    let Some(track) = video.video.iter().find(|v| v.name == quality) else {
        return (StatusCode::NOT_FOUND, "Quality not found").into_response();
    };
    text_response(
        video.render_chunk_playlist("video", &track.name, &track.chunks),
        M3U8_CONTENT_TYPE,
        "no-cache",
    )
}

async fn audio_playlist_handler(
    State(state): State<AppState>,
    AxumPath((id, audio_id)): AxumPath<(String, String)>,
) -> Response {
    let map = state.videos.read().await;
    let Some(video) = map.get(&id) else {
        return (StatusCode::NOT_FOUND, "Video not found").into_response();
    };
    let Some(track) = video.audio.iter().find(|a| a.id == audio_id) else {
        return (StatusCode::NOT_FOUND, "Audio track not found").into_response();
    };
    text_response(
        video.render_chunk_playlist("audio", &track.id, &track.chunks),
        M3U8_CONTENT_TYPE,
        "no-cache",
    )
}

async fn subs_handler(
    State(state): State<AppState>,
    AxumPath((id, sub_file)): AxumPath<(String, String)>,
) -> Response {
    let (playlist_opt, source_opt) = {
        let map = state.videos.read().await;
        let Some(video) = map.get(&id) else {
            return (StatusCode::NOT_FOUND, "Video not found").into_response();
        };

        if let Some(sub_id) = sub_file.strip_suffix(".m3u8") {
            if video.subs.iter().any(|s| s.id == sub_id) {
                (Some(video.render_subtitle_playlist(sub_id)), None)
            } else {
                return (StatusCode::NOT_FOUND, "Subtitle not found").into_response();
            }
        } else if let Some(sub_id) = sub_file.strip_suffix(".vtt") {
            let Some(sub) = video.subs.iter().find(|s| s.id == sub_id) else {
                return (StatusCode::NOT_FOUND, "Subtitle not found").into_response();
            };
            (None, Some((sub_id.to_string(), sub.source.clone())))
        } else {
            return (StatusCode::NOT_FOUND, "Unsupported subtitle resource").into_response();
        }
    };

    if let Some(pl) = playlist_opt {
        return text_response(pl, M3U8_CONTENT_TYPE, "no-cache");
    }

    let (sub_id, source) = source_opt.unwrap();
    let cache_key = format!("sub:{id}:{sub_id}");
    match fetch_bytes(&state, &cache_key, &source).await {
        Ok((bytes, hit)) => bytes_response(
            bytes,
            "text/vtt; charset=utf-8",
            IMMUTABLE_CACHE,
            if hit { "HIT" } else { "MISS" },
        ),
        Err(e) => (StatusCode::BAD_GATEWAY, e).into_response(),
    }
}

async fn chunk_handler(
    State(state): State<AppState>,
    AxumPath((id, kind, track, idx_ts)): AxumPath<(String, String, String, String)>,
) -> Response {
    let Some(idx_str) = idx_ts.strip_suffix(".ts") else {
        return (StatusCode::BAD_REQUEST, "Expected .ts segment").into_response();
    };
    let Ok(index) = idx_str.parse::<usize>() else {
        return (StatusCode::BAD_REQUEST, "Invalid segment index").into_response();
    };

    let source: FileSource = {
        let map = state.videos.read().await;
        let Some(video) = map.get(&id) else {
            return (StatusCode::NOT_FOUND, "Video not found").into_response();
        };

        let chunk: Option<&ChunkSource> = match kind.as_str() {
            "video" => video
                .video
                .iter()
                .find(|v| v.name == track)
                .and_then(|v| v.chunks.iter().find(|c| c.index == index)),
            "audio" => video
                .audio
                .iter()
                .find(|a| a.id == track)
                .and_then(|a| a.chunks.iter().find(|c| c.index == index)),
            _ => None,
        };

        let Some(chunk) = chunk else {
            return (StatusCode::NOT_FOUND, "Segment not found").into_response();
        };
        chunk.source.clone()
    };

    let cache_key = format!("ch:{id}:{kind}:{track}:{index}");
    match fetch_bytes(&state, &cache_key, &source).await {
        Ok((bytes, hit)) => bytes_response(
            bytes,
            "video/mp2t",
            IMMUTABLE_CACHE,
            if hit { "HIT" } else { "MISS" },
        ),
        Err(e) => (StatusCode::BAD_GATEWAY, e).into_response(),
    }
}

async fn fetch_bytes(state: &AppState, cache_key: &str, src: &FileSource) -> Result<(Vec<u8>, bool), String> {
    if let Some(hit) = state.cache.get(cache_key).await {
        return Ok((hit, true));
    }

    let bytes = match src {
        FileSource::LocalPath(path) => tokio::fs::read(path)
            .await
            .map_err(|e| format!("Failed to read local segment {}: {e}", path.display()))?,
        FileSource::Telegram { bot_index, file_id } => {
            let tg = state
                .tg
                .as_ref()
                .ok_or_else(|| "Telegram proxy is not initialized".to_string())?;
            tg.download_file(*bot_index, file_id).await?
        }
    };

    state.cache.insert(cache_key.to_string(), bytes.clone()).await;
    Ok((bytes, false))
}

fn text_response(body: String, content_type: &'static str, cache_control: &'static str) -> Response {
    let mut resp = body.into_response();
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static(cache_control));
    add_cors(&mut resp);
    resp
}

fn bytes_response(
    body: Vec<u8>,
    content_type: &'static str,
    cache_control: &'static str,
    cache_status: &'static str,
) -> Response {
    let mut resp = body.into_response();
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static(cache_control));
    resp.headers_mut()
        .insert("x-cache", HeaderValue::from_static(cache_status));
    add_cors(&mut resp);
    resp
}

fn parse_args() -> Result<Option<CliConfig>, String> {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() {
        return Err("Provide --db, --catalog-dir, --manifest, or --local-dir.".to_string());
    }

    let mut node_id = format!("node_{}", std::process::id());
    let mut db_path = PathBuf::from("node.db");
    let mut peers = Vec::new();
    let mut sync_secs: u64 = 10;
    let mut sync_token: Option<String> = None;
    let mut bind = "127.0.0.1:8080".to_string();
    let mut local_dirs = Vec::new();
    let mut manifest_files = Vec::new();
    let mut catalog_dir = None;
    let mut env_path = PathBuf::from(".env");
    let mut cache_mb: usize = 128;
    let mut skip_subs = HashSet::new();
    let mut api_base = "https://api.telegram.org".to_string();
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_usage();
                return Ok(None);
            }
            "--node-id" => {
                i += 1;
                node_id = args.get(i).ok_or("Missing id after --node-id")?.clone();
            }
            "--db" => {
                i += 1;
                db_path = PathBuf::from(args.get(i).ok_or("Missing path after --db")?);
            }
            "--peers" => {
                i += 1;
                let raw = args.get(i).ok_or("Missing URLs after --peers")?;
                for p in raw.split(',') {
                    let t = p.trim();
                    if !t.is_empty() {
                        peers.push(t.to_string());
                    }
                }
            }
            "--sync-secs" => {
                i += 1;
                let v = args.get(i).ok_or("Missing seconds after --sync-secs")?;
                sync_secs = v.parse().map_err(|_| format!("Invalid --sync-secs: {v}"))?;
            }
            "--sync-token" => {
                i += 1;
                sync_token = Some(args.get(i).ok_or("Missing token after --sync-token")?.clone());
            }
            "--bind" => {
                i += 1;
                bind = args.get(i).ok_or("Missing addr after --bind")?.clone();
            }
            "--local-dir" => {
                i += 1;
                local_dirs.push(PathBuf::from(args.get(i).ok_or("Missing path after --local-dir")?));
            }
            "--manifest" => {
                i += 1;
                manifest_files.push(PathBuf::from(args.get(i).ok_or("Missing path after --manifest")?));
            }
            "--catalog-dir" => {
                i += 1;
                catalog_dir = Some(PathBuf::from(args.get(i).ok_or("Missing path after --catalog-dir")?));
            }
            "--env" => {
                i += 1;
                env_path = PathBuf::from(args.get(i).ok_or("Missing path after --env")?);
            }
            "--cache-mb" => {
                i += 1;
                let v = args.get(i).ok_or("Missing number after --cache-mb")?;
                cache_mb = v.parse().map_err(|_| format!("Invalid --cache-mb: {v}"))?;
            }
            "--skip-sub" => {
                i += 1;
                skip_subs.insert(args.get(i).ok_or("Missing id after --skip-sub")?.clone());
            }
            "--api-base" => {
                i += 1;
                api_base = args.get(i).ok_or("Missing URL after --api-base")?.clone();
            }
            other => {
                return Err(format!("Unknown argument: {other}"));
            }
        }
        i += 1;
    }

    Ok(Some(CliConfig {
        node_id,
        db_path,
        peers,
        sync_secs,
        sync_token,
        bind,
        local_dirs,
        manifest_files,
        catalog_dir,
        env_path,
        cache_mb,
        skip_subs,
        api_base,
    }))
}

fn print_usage() {
    println!("tg-hls-server (Multi-Node SQLite Replica + Telegram HLS Proxy)");
    println!("Usage:");
    println!("  tg-hls-server --node-id phone1 --db node1.db --env .env");
    println!("                [--peers https://n2...,https://n3...] [--sync-secs 10]");
    println!("                [--sync-token <secret>] [--catalog-dir <dir>] [--cache-mb 256]");
    println!("                [--bind 0.0.0.0:8080]");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_manifest(id: &str, title: &str) -> String {
        serde_json::json!({
            "id": id,
            "title": title,
            "duration_secs": 10.0,
            "segment_secs": 10,
            "video": [{
                "name": "720p",
                "width": 1280,
                "height": 720,
                "bandwidth": 2500000,
                "chunks": [{ "i": 0, "d": 10.0, "b": 0, "fid": format!("FID_{id}") }]
            }],
            "audio": [],
            "subs": []
        })
        .to_string()
    }

    async fn spawn_test_node(node_id: &str, peers: Vec<String>, token: Option<String>) -> (SocketAddr, AppState, tokio::task::JoinHandle<()>) {
        let db = Arc::new(NodeDb::open_in_memory().unwrap());
        let videos = Arc::new(RwLock::new(HashMap::new()));
        let sync = Arc::new(
            SyncManager::new(
                node_id.into(),
                peers,
                token,
                db.clone(),
                videos.clone(),
                HashSet::new(),
            )
            .unwrap(),
        );
        let state = AppState {
            node_id: node_id.into(),
            db,
            sync,
            videos,
            cache: Arc::new(ByteLruCache::new(1024 * 1024)),
            tg: None,
            skip_subs: HashSet::new(),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = build_router(state.clone());
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (addr, state, handle)
    }

    #[tokio::test]
    async fn three_node_offline_write_and_reconnect_delta_sync() {
        let tok = Some("SYNC_SECRET_123".to_string());
        let (addr1, st1, h1) = spawn_test_node("node1", vec![], tok.clone()).await;
        let (addr2, st2, h2) = spawn_test_node("node2", vec![], tok.clone()).await;
        let (addr3, st3, h3) = spawn_test_node("node3", vec![], tok.clone()).await;

        let base1 = format!("http://{addr1}");
        let base2 = format!("http://{addr2}");
        let base3 = format!("http://{addr3}");

        // Wire peers directly via SyncManager instances (node3 stays "offline" initially by not syncing yet).
        let sync1 = SyncManager::new("node1".into(), vec![base2.clone()], tok.clone(), st1.db.clone(), st1.videos.clone(), HashSet::new()).unwrap();
        let sync2 = SyncManager::new("node2".into(), vec![base1.clone(), base3.clone()], tok.clone(), st2.db.clone(), st2.videos.clone(), HashSet::new()).unwrap();
        let sync3 = SyncManager::new("node3".into(), vec![base1.clone(), base2.clone()], tok.clone(), st3.db.clone(), st3.videos.clone(), HashSet::new()).unwrap();

        let client = reqwest::Client::new();

        // Auth gate check: missing token must be rejected.
        let unauth = client.post(format!("{base1}/api/videos")).body(mk_manifest("m1", "Bad")).send().await.unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // Save Movie A on node1 while node3 is offline.
        let res_a = client
            .post(format!("{base1}/api/videos"))
            .header("x-sync-token", "SYNC_SECRET_123")
            .body(mk_manifest("movie_a", "Movie A"))
            .send()
            .await
            .unwrap();
        assert_eq!(res_a.status(), StatusCode::CREATED);

        // Save Movie B on isolated node3 while offline.
        let res_b = client
            .post(format!("{base3}/api/videos"))
            .header("x-sync-token", "SYNC_SECRET_123")
            .body(mk_manifest("movie_b", "Movie B"))
            .send()
            .await
            .unwrap();
        assert_eq!(res_b.status(), StatusCode::CREATED);

        // Node2 pulls from node1 and node3; node3 comes back online and pulls from node1/node2; node1 pulls from node2 (transitive!).
        sync2.sync_once().await;
        sync3.sync_once().await;
        sync1.sync_once().await;

        for (name, st) in [("node1", &st1), ("node2", &st2), ("node3", &st3)] {
            let map = st.videos.read().await;
            assert!(map.contains_key("movie_a"), "{name} missing movie_a");
            assert!(map.contains_key("movie_b"), "{name} missing movie_b");
            assert_eq!(st.db.active_count().unwrap(), 2, "{name} DB count mismatch");
        }

        h1.abort();
        h2.abort();
        h3.abort();
    }
}
