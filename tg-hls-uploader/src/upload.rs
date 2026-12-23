use crate::chunk::HlsManifest;
use crate::probe::sanitize_slug;
use crate::telegram::{BotPool, UploadError, UploadedFile};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;

pub struct UploadOptions {
    pub hls_dir: PathBuf,
    pub video_id: Option<String>,
    pub title: Option<String>,
    pub delay_ms: u64,
    pub max_mb: f64,
    pub skip_subs: HashSet<String>,
    pub dry_run: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct UploadState {
    pub video_id: String,
    pub items: BTreeMap<String, StateEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateEntry {
    pub b: usize,
    pub ch: String,
    pub fid: String,
    pub mid: i64,
    pub sz: u64,
    pub uploaded_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TgManifest {
    pub v: u32,
    pub id: String,
    pub title: String,
    pub duration_secs: f64,
    pub segment_secs: u32,
    pub bots: Vec<TgBotRef>,
    pub video: Vec<TgVideoRendition>,
    pub audio: Vec<TgAudioRendition>,
    pub subs: Vec<TgSubtitleRef>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TgBotRef {
    pub b: usize,
    pub ch: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TgVideoRendition {
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub bandwidth: u64,
    pub chunks: Vec<TgChunkRef>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TgAudioRendition {
    pub id: String,
    pub language: String,
    pub name: String,
    pub default: bool,
    pub codec: String,
    pub chunks: Vec<TgChunkRef>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TgSubtitleRef {
    pub id: String,
    pub language: String,
    pub name: String,
    pub default: bool,
    pub forced: bool,
    pub b: usize,
    pub ch: String,
    pub fid: String,
    pub mid: i64,
    pub sz: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TgChunkRef {
    pub i: usize,
    pub d: f64,
    pub sz: u64,
    pub b: usize,
    pub ch: String,
    pub fid: String,
    pub mid: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogEntry {
    pub id: String,
    pub title: String,
    pub duration_secs: f64,
    pub qualities: Vec<String>,
    pub languages: Vec<String>,
    pub manifest: TgFileRef,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TgFileRef {
    pub b: usize,
    pub ch: String,
    pub fid: String,
    pub mid: i64,
    pub sz: u64,
}

#[derive(Clone)]
struct UploadTask {
    key: String,
    abs_path: PathBuf,
    upload_name: String,
    caption: String,
    size_bytes: u64,
    attempts: u32,
}

pub struct UploadSummary {
    pub total_items: usize,
    pub uploaded_now: usize,
    pub skipped_resumed: usize,
    pub total_bytes: u64,
    pub catalog_entry: Option<CatalogEntry>,
}

pub async fn run_upload(opts: &UploadOptions, pool: Option<&BotPool>) -> Result<UploadSummary, String> {
    let manifest_path = opts.hls_dir.join("hls_manifest.json");
    let hls: HlsManifest = serde_json::from_str(
        &fs::read_to_string(&manifest_path)
            .map_err(|e| format!("Failed to read {}: {e}", manifest_path.display()))?,
    )
    .map_err(|e| format!("Failed to parse {}: {e}", manifest_path.display()))?;

    let video_id = opts.video_id.clone().unwrap_or_else(|| {
        let stem = Path::new(&hls.source_file)
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "video".to_string());
        let slug = sanitize_slug(&stem);
        if slug.is_empty() { "video".to_string() } else { slug }
    });
    let title = opts.title.clone().unwrap_or_else(|| video_id.clone());
    let max_bytes = (opts.max_mb * 1024.0 * 1024.0).round() as u64;

    let tasks = build_upload_tasks(&opts.hls_dir, &hls, &video_id, &opts.skip_subs)?;
    validate_tasks(&tasks, max_bytes)?;

    let total_bytes: u64 = tasks.iter().map(|t| t.size_bytes).sum();
    let state_path = opts.hls_dir.join("upload_state.json");
    let state = load_state(&state_path, &video_id)?;

    if opts.dry_run {
        let already = tasks.iter().filter(|t| state.items.contains_key(&t.key)).count();
        let remaining = tasks.len() - already;
        let est_secs_1bot = (remaining as f64) * (opts.delay_ms as f64 / 1000.0).max(2.0);
        println!(
            "DRY RUN OK: {} | {} files ({} already uploaded, {} pending) | total {:.2} MB",
            video_id,
            tasks.len(),
            already,
            remaining,
            total_bytes as f64 / (1024.0 * 1024.0)
        );
        println!(
            "  Estimated upload pacing (1 bot): ~{:.1} min (with 4-5 bots/channels: ~{:.1} min)",
            est_secs_1bot / 60.0,
            est_secs_1bot / 60.0 / 4.0
        );
        if !opts.skip_subs.is_empty() {
            println!("  Skipped subtitles: {:?}", opts.skip_subs);
        }
        return Ok(UploadSummary {
            total_items: tasks.len(),
            uploaded_now: 0,
            skipped_resumed: already,
            total_bytes,
            catalog_entry: None,
        });
    }

    let pool = pool.ok_or_else(|| "BotPool is required when not in --dry-run mode.".to_string())?;
    let total_tasks = tasks.len();
    let pending: Vec<UploadTask> = tasks
        .into_iter()
        .filter(|t| !state.items.contains_key(&t.key))
        .collect();
    let skipped_resumed = total_tasks - pending.len();
    let worker_count = pool.configs().len().min(pending.len().max(1));

    if !pending.is_empty() {
        println!(
            "Starting {} parallel bot worker(s) for {} pending file(s) ({} resumed/skipped)...",
            worker_count,
            pending.len(),
            skipped_resumed
        );
    }

    let queue = Arc::new(Mutex::new(VecDeque::from(pending)));
    let state_arc = Arc::new(Mutex::new(state));
    let fatal_err: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let done_count = Arc::new(AtomicUsize::new(skipped_resumed));
    let uploaded_count = Arc::new(AtomicUsize::new(0));
    let spacing = pool.min_spacing();

    // Spawn 1 concurrent worker per bot so all bots upload simultaneously!
    let mut handles = Vec::with_capacity(worker_count);
    for worker_idx in 0..worker_count {
        let pool_c = pool.clone();
        let queue_c = queue.clone();
        let state_c = state_arc.clone();
        let state_path_c = state_path.clone();
        let fatal_c = fatal_err.clone();
        let done_c = done_count.clone();
        let up_c = uploaded_count.clone();

        handles.push(tokio::spawn(async move {
            let mut last_sent: Option<Instant> = None;

            loop {
                if fatal_c.lock().await.is_some() {
                    break;
                }

                let task = {
                    let mut q = queue_c.lock().await;
                    q.pop_front()
                };
                let Some(mut task) = task else {
                    break;
                };

                if let Some(prev) = last_sent {
                    let elapsed = prev.elapsed();
                    if elapsed < spacing {
                        tokio::time::sleep(spacing - elapsed).await;
                    }
                }

                let t0 = Instant::now();
                match pool_c
                    .send_document_on_bot(worker_idx, &task.abs_path, &task.upload_name, &task.caption)
                    .await
                {
                    Ok(uploaded) => {
                        last_sent = Some(Instant::now());
                        {
                            let mut st = state_c.lock().await;
                            st.items.insert(task.key.clone(), state_entry_from(&uploaded));
                            if let Err(e) = save_state_atomic(&state_path_c, &st) {
                                *fatal_c.lock().await = Some(e);
                                break;
                            }
                        }
                        let done = done_c.fetch_add(1, Ordering::SeqCst) + 1;
                        up_c.fetch_add(1, Ordering::SeqCst);
                        println!(
                            "  [{done}/{total_tasks}] bot#{worker_idx} OK {} ({:.1} KB, {:.1}s)",
                            task.key,
                            task.size_bytes as f64 / 1024.0,
                            t0.elapsed().as_secs_f64()
                        );
                    }
                    Err(UploadError::RateLimited { retry_after_secs, message }) => {
                        eprintln!(
                            "  [429] bot#{worker_idx} cooling down {retry_after_secs}s ({message}); requeuing {}",
                            task.key
                        );
                        queue_c.lock().await.push_back(task);
                        tokio::time::sleep(Duration::from_secs(retry_after_secs.saturating_add(1))).await;
                    }
                    Err(UploadError::Transient(msg)) => {
                        task.attempts += 1;
                        if task.attempts >= 5 {
                            *fatal_c.lock().await = Some(format!(
                                "Upload failed after {} transient errors on {}: {msg}",
                                task.attempts, task.key
                            ));
                            break;
                        }
                        let backoff = 1u64 << task.attempts.min(4);
                        eprintln!(
                            "  [RETRY] bot#{worker_idx} {} ({msg}); sleeping {backoff}s...",
                            task.key
                        );
                        queue_c.lock().await.push_back(task);
                        tokio::time::sleep(Duration::from_secs(backoff)).await;
                    }
                    Err(UploadError::Permanent(msg)) => {
                        *fatal_c.lock().await = Some(format!(
                            "Permanent Telegram error on bot#{worker_idx} ({}): {msg}",
                            task.key
                        ));
                        break;
                    }
                }
            }
        }));
    }

    for h in handles {
        let _ = h.await;
    }

    if let Some(err) = fatal_err.lock().await.take() {
        return Err(err);
    }

    let uploaded_now = uploaded_count.load(Ordering::SeqCst);
    let mut state = state_arc.lock().await.clone();

    // Build streaming-ready tg_manifest.json (zero bot tokens included!).
    let tg_manifest = build_tg_manifest(&video_id, &title, &hls, pool, &state, &opts.skip_subs)?;
    let tg_manifest_path = opts.hls_dir.join("tg_manifest.json");
    let tg_manifest_json = serde_json::to_string_pretty(&tg_manifest)
        .map_err(|e| format!("Failed to serialize tg_manifest.json: {e}"))?;
    fs::write(&tg_manifest_path, &tg_manifest_json)
        .map_err(|e| format!("Failed to write {}: {e}", tg_manifest_path.display()))?;

    // Upload tg_manifest.json itself so DB stores only 1 tiny catalog record per video.
    let manifest_key = "__manifest__".to_string();
    let manifest_entry = if let Some(existing) = state.items.get(&manifest_key) {
        existing.clone()
    } else {
        println!("  [MANIFEST] Uploading tg_manifest.json...");
        let uploaded = upload_manifest_with_retry(
            pool,
            &tg_manifest_path,
            &format!("{video_id}_manifest.json"),
            &format!("{video_id} | manifest v1"),
        )
        .await?;
        let entry = state_entry_from(&uploaded);
        state.items.insert(manifest_key, entry.clone());
        save_state_atomic(&state_path, &state)?;
        entry
    };

    // Spot-check getFile on manifest + first video chunk (if present).
    println!("  [VERIFY] Spot-checking getFile on manifest...");
    pool.verify_get_file(manifest_entry.b, &manifest_entry.fid).await?;
    if let Some(first_chunk) = tg_manifest.video.first().and_then(|v| v.chunks.first()) {
        println!("  [VERIFY] Spot-checking getFile on first video chunk...");
        pool.verify_get_file(first_chunk.b, &first_chunk.fid).await?;
    }

    let mut languages: Vec<String> = tg_manifest.audio.iter().map(|a| a.language.clone()).collect();
    languages.sort();
    languages.dedup();

    let catalog = CatalogEntry {
        id: video_id,
        title,
        duration_secs: tg_manifest.duration_secs,
        qualities: tg_manifest.video.iter().map(|v| v.name.clone()).collect(),
        languages,
        manifest: TgFileRef {
            b: manifest_entry.b,
            ch: manifest_entry.ch,
            fid: manifest_entry.fid,
            mid: manifest_entry.mid,
            sz: manifest_entry.sz,
        },
    };

    let catalog_path = opts.hls_dir.join("catalog_entry.json");
    let catalog_json = serde_json::to_string_pretty(&catalog)
        .map_err(|e| format!("Failed to serialize catalog_entry.json: {e}"))?;
    fs::write(&catalog_path, catalog_json)
        .map_err(|e| format!("Failed to write {}: {e}", catalog_path.display()))?;

    Ok(UploadSummary {
        total_items: total_tasks,
        uploaded_now,
        skipped_resumed,
        total_bytes,
        catalog_entry: Some(catalog),
    })
}

async fn upload_manifest_with_retry(
    pool: &BotPool,
    path: &Path,
    upload_name: &str,
    caption: &str,
) -> Result<UploadedFile, String> {
    let n = pool.configs().len();
    for attempt in 0..(n * 3).max(5) {
        let bot_idx = attempt % n;
        match pool
            .send_document_on_bot(bot_idx, path, upload_name, caption)
            .await
        {
            Ok(up) => return Ok(up),
            Err(UploadError::RateLimited { retry_after_secs, .. }) => {
                tokio::time::sleep(Duration::from_secs(retry_after_secs.saturating_add(1))).await;
            }
            Err(UploadError::Transient(_)) => {
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            Err(UploadError::Permanent(msg)) => return Err(msg),
        }
    }
    Err("Exhausted attempts uploading tg_manifest.json".to_string())
}

fn build_upload_tasks(
    hls_dir: &Path,
    hls: &HlsManifest,
    video_id: &str,
    skip_subs: &HashSet<String>,
) -> Result<Vec<UploadTask>, String> {
    let mut tasks = Vec::new();

    for v in &hls.video {
        for ch in &v.chunks {
            let abs = hls_dir.join(&ch.file);
            tasks.push(UploadTask {
                key: ch.file.clone(),
                abs_path: abs,
                upload_name: format!("{video_id}_{}_{:05}.ts", v.name, ch.index),
                caption: format!("{video_id} | {} | #{:05}", v.name, ch.index),
                size_bytes: ch.size_bytes,
                attempts: 0,
            });
        }
    }

    for a in &hls.audio {
        for ch in &a.chunks {
            let abs = hls_dir.join(&ch.file);
            tasks.push(UploadTask {
                key: ch.file.clone(),
                abs_path: abs,
                upload_name: format!("{video_id}_aud_{}_{:05}.ts", sanitize_slug(&a.id), ch.index),
                caption: format!("{video_id} | audio:{} | #{:05}", a.language, ch.index),
                size_bytes: ch.size_bytes,
                attempts: 0,
            });
        }
    }

    for s in &hls.subtitles {
        if skip_subs.contains(&s.id) || skip_subs.contains(&s.file) {
            continue;
        }
        let abs = hls_dir.join(&s.file);
        tasks.push(UploadTask {
            key: s.file.clone(),
            abs_path: abs,
            upload_name: format!("{video_id}_sub_{}.vtt", sanitize_slug(&s.id)),
            caption: format!("{video_id} | sub:{}", s.language),
            size_bytes: s.size_bytes,
            attempts: 0,
        });
    }

    Ok(tasks)
}

fn validate_tasks(tasks: &[UploadTask], max_bytes: u64) -> Result<(), String> {
    if tasks.is_empty() {
        return Err("No chunks or subtitles found to upload.".to_string());
    }
    for t in tasks {
        if !t.abs_path.is_file() {
            return Err(format!("Missing file for upload: {}", t.abs_path.display()));
        }
        let actual_size = fs::metadata(&t.abs_path).map(|m| m.len()).unwrap_or(0);
        if actual_size > max_bytes {
            return Err(format!(
                "Chunk '{}' ({:.2} MB) exceeds Telegram limit guard ({:.2} MB).",
                t.key,
                actual_size as f64 / (1024.0 * 1024.0),
                max_bytes as f64 / (1024.0 * 1024.0)
            ));
        }
    }
    Ok(())
}

fn build_tg_manifest(
    video_id: &str,
    title: &str,
    hls: &HlsManifest,
    pool: &BotPool,
    state: &UploadState,
    skip_subs: &HashSet<String>,
) -> Result<TgManifest, String> {
    let bots = pool
        .configs()
        .into_iter()
        .map(|c| TgBotRef {
            b: c.index,
            ch: c.channel_id.clone(),
        })
        .collect();

    let mut video = Vec::with_capacity(hls.video.len());
    for v in &hls.video {
        let mut chunks = Vec::with_capacity(v.chunks.len());
        for ch in &v.chunks {
            let st = state
                .items
                .get(&ch.file)
                .ok_or_else(|| format!("Missing upload state for {}", ch.file))?;
            chunks.push(TgChunkRef {
                i: ch.index,
                d: ch.duration_secs,
                sz: st.sz,
                b: st.b,
                ch: st.ch.clone(),
                fid: st.fid.clone(),
                mid: st.mid,
            });
        }
        video.push(TgVideoRendition {
            name: v.name.clone(),
            width: v.width,
            height: v.height,
            bandwidth: v.bandwidth,
            chunks,
        });
    }

    let mut audio = Vec::with_capacity(hls.audio.len());
    for a in &hls.audio {
        let mut chunks = Vec::with_capacity(a.chunks.len());
        for ch in &a.chunks {
            let st = state
                .items
                .get(&ch.file)
                .ok_or_else(|| format!("Missing upload state for {}", ch.file))?;
            chunks.push(TgChunkRef {
                i: ch.index,
                d: ch.duration_secs,
                sz: st.sz,
                b: st.b,
                ch: st.ch.clone(),
                fid: st.fid.clone(),
                mid: st.mid,
            });
        }
        audio.push(TgAudioRendition {
            id: a.id.clone(),
            language: a.language.clone(),
            name: a.name.clone(),
            default: a.default,
            codec: a.codec.clone(),
            chunks,
        });
    }

    let mut subs = Vec::new();
    for s in &hls.subtitles {
        if skip_subs.contains(&s.id) || skip_subs.contains(&s.file) {
            continue;
        }
        let st = state
            .items
            .get(&s.file)
            .ok_or_else(|| format!("Missing upload state for {}", s.file))?;
        subs.push(TgSubtitleRef {
            id: s.id.clone(),
            language: s.language.clone(),
            name: s.name.clone(),
            default: s.default,
            forced: s.forced,
            b: st.b,
            ch: st.ch.clone(),
            fid: st.fid.clone(),
            mid: st.mid,
            sz: st.sz,
        });
    }

    Ok(TgManifest {
        v: 1,
        id: video_id.to_string(),
        title: title.to_string(),
        duration_secs: hls.duration_secs,
        segment_secs: hls.segment_secs,
        bots,
        video,
        audio,
        subs,
    })
}

fn load_state(path: &Path, video_id: &str) -> Result<UploadState, String> {
    if !path.is_file() {
        return Ok(UploadState {
            video_id: video_id.to_string(),
            items: BTreeMap::new(),
        });
    }
    let content = fs::read_to_string(path)
        .map_err(|e| format!("Failed to read {}: {e}", path.display()))?;
    let state: UploadState = serde_json::from_str(&content)
        .map_err(|e| format!("Failed to parse {}: {e}", path.display()))?;
    Ok(state)
}

fn save_state_atomic(path: &Path, state: &UploadState) -> Result<(), String> {
    let tmp = path.with_extension("json.tmp");
    let json = serde_json::to_string_pretty(state)
        .map_err(|e| format!("Failed to serialize upload state: {e}"))?;
    fs::write(&tmp, json).map_err(|e| format!("Failed to write {}: {e}", tmp.display()))?;
    fs::rename(&tmp, path).map_err(|e| format!("Failed to finalize {}: {e}", path.display()))?;
    Ok(())
}

fn state_entry_from(up: &UploadedFile) -> StateEntry {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs();
    StateEntry {
        b: up.bot_index,
        ch: up.channel_id.clone(),
        fid: up.file_id.clone(),
        mid: up.message_id,
        sz: up.size_bytes,
        uploaded_at: now,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunk::{HlsAudioRendition, HlsSegment, HlsSubtitleTrack, HlsVideoRendition};
    use crate::telegram::BotConfig;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn read_http_request(stream: &mut tokio::net::TcpStream) -> (String, String) {
        let mut buf = Vec::with_capacity(8192);
        let mut tmp = [0u8; 4096];
        let mut header_end = None;
        let mut content_len = 0usize;

        loop {
            let n = stream.read(&mut tmp).await.unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if header_end.is_none() {
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = Some(pos + 4);
                    let headers = String::from_utf8_lossy(&buf[..pos]);
                    for line in headers.lines() {
                        if line.to_ascii_lowercase().starts_with("content-length:") {
                            content_len = line
                                .split(':')
                                .nth(1)
                                .unwrap_or("0")
                                .trim()
                                .parse()
                                .unwrap_or(0);
                        }
                    }
                }
            }
            if let Some(end) = header_end {
                if buf.len() >= end + content_len {
                    break;
                }
            }
        }

        let head = String::from_utf8_lossy(&buf[..header_end.unwrap_or(buf.len())]).to_string();
        let path = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .unwrap_or("/")
            .to_string();
        (path, head)
    }

    #[tokio::test]
    async fn parallel_workers_handle_429_resume_and_verify_without_leaking_tokens() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let send_hits = Arc::new(AtomicUsize::new(0));
        let send_hits_srv = send_hits.clone();

        let server = tokio::spawn(async move {
            let next_mid = Arc::new(AtomicUsize::new(100));
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let send_hits_c = send_hits_srv.clone();
                let next_mid_c = next_mid.clone();
                tokio::spawn(async move {
                    let (path, _) = read_http_request(&mut stream).await;

                    let (status, json) = if path.contains("/sendDocument") {
                        let hit = send_hits_c.fetch_add(1, Ordering::SeqCst);
                        if hit == 1 {
                            (
                                "429 Too Many Requests",
                                r#"{"ok":false,"error_code":429,"description":"Too Many Requests","parameters":{"retry_after":1}}"#.to_string(),
                            )
                        } else {
                            let mid = next_mid_c.fetch_add(1, Ordering::SeqCst) + 1;
                            (
                                "200 OK",
                                format!(
                                    r#"{{"ok":true,"result":{{"message_id":{mid},"document":{{"file_id":"FID_{mid}","file_size":12}}}}}}"#
                                ),
                            )
                        }
                    } else if path.contains("/getFile") {
                        (
                            "200 OK",
                            r#"{"ok":true,"result":{"file_path":"documents/file.ts","file_size":12}}"#.to_string(),
                        )
                    } else {
                        ("404 Not Found", r#"{"ok":false}"#.to_string())
                    };

                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
                        json.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        let dir = std::env::temp_dir().join(format!("tg_upload_par_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("video/720p")).unwrap();
        fs::create_dir_all(dir.join("audio/hin")).unwrap();
        fs::create_dir_all(dir.join("subs")).unwrap();
        fs::write(dir.join("video/720p/seg_00000.ts"), b"video_chunk0").unwrap();
        fs::write(dir.join("audio/hin/seg_00000.ts"), b"audio_chunk0").unwrap();
        fs::write(dir.join("subs/eng.vtt"), b"WEBVTT\n\n").unwrap();

        let hls = HlsManifest {
            version: 1,
            source_file: "demo.mkv".into(),
            segment_secs: 10,
            max_chunk_bytes: 18 * 1024 * 1024,
            duration_secs: 10.0,
            master_playlist: "master.m3u8".into(),
            video: vec![HlsVideoRendition {
                name: "720p".into(),
                width: 1280,
                height: 720,
                bandwidth: 2_500_000,
                segment_secs: 10,
                playlist: "video/720p/playlist.m3u8".into(),
                chunk_count: 1,
                total_bytes: 12,
                max_chunk_bytes: 12,
                chunks: vec![HlsSegment {
                    index: 0,
                    file: "video/720p/seg_00000.ts".into(),
                    duration_secs: 10.0,
                    size_bytes: 12,
                }],
            }],
            audio: vec![HlsAudioRendition {
                id: "hin".into(),
                language: "hin".into(),
                name: "Hindi".into(),
                default: true,
                codec: "aac".into(),
                transcoded_to_aac: false,
                playlist: "audio/hin/playlist.m3u8".into(),
                chunk_count: 1,
                total_bytes: 12,
                max_chunk_bytes: 12,
                chunks: vec![HlsSegment {
                    index: 0,
                    file: "audio/hin/seg_00000.ts".into(),
                    duration_secs: 10.0,
                    size_bytes: 12,
                }],
            }],
            subtitles: vec![HlsSubtitleTrack {
                id: "eng".into(),
                language: "eng".into(),
                name: "English".into(),
                default: false,
                forced: false,
                file: "subs/eng.vtt".into(),
                playlist: "subs/eng.m3u8".into(),
                size_bytes: 8,
            }],
            oversized_chunks: vec![],
        };
        fs::write(
            dir.join("hls_manifest.json"),
            serde_json::to_string_pretty(&hls).unwrap(),
        )
        .unwrap();

        let secret = "123456:SUPER_SECRET_TOKEN";
        let pool = BotPool::new(
            vec![
                BotConfig { index: 0, token: secret.into(), channel_id: "-1001".into() },
                BotConfig { index: 1, token: "789:SECOND_SECRET".into(), channel_id: "-1002".into() },
                BotConfig { index: 2, token: "999:THIRD_SECRET".into(), channel_id: "-1003".into() },
            ],
            format!("http://{addr}"),
            Duration::from_millis(10),
        )
        .unwrap();

        let opts = UploadOptions {
            hls_dir: dir.clone(),
            video_id: Some("demo".into()),
            title: Some("Demo Movie".into()),
            delay_ms: 10,
            max_mb: 18.0,
            skip_subs: HashSet::new(),
            dry_run: false,
        };

        let s1 = run_upload(&opts, Some(&pool)).await.unwrap();
        assert_eq!(s1.uploaded_now, 3);
        assert_eq!(s1.skipped_resumed, 0);
        assert!(s1.catalog_entry.is_some());

        let tg_manifest_text = fs::read_to_string(dir.join("tg_manifest.json")).unwrap();
        let catalog_text = fs::read_to_string(dir.join("catalog_entry.json")).unwrap();
        assert!(!tg_manifest_text.contains(secret));
        assert!(!tg_manifest_text.contains("SECOND_SECRET"));
        assert!(!catalog_text.contains(secret));

        let hits_before_resume = send_hits.load(Ordering::SeqCst);
        let s2 = run_upload(&opts, Some(&pool)).await.unwrap();
        assert_eq!(s2.uploaded_now, 0);
        assert_eq!(s2.skipped_resumed, 3);
        assert_eq!(send_hits.load(Ordering::SeqCst), hits_before_resume);

        let _ = fs::remove_dir_all(&dir);
        server.abort();
    }
}
