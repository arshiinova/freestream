use crate::chunk::{chunk_all, ChunkOptions};
use crate::encode::{encode_qualities, EncodeOptions, EncoderKind, QualityPreset};
use crate::extract::extract_tracks;
use crate::probe::{probe_media, resolve_tool, sanitize_slug};
use crate::telegram::{load_bot_configs, BotPool};
use crate::upload::{run_upload, UploadOptions};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub struct PipelineConfig {
    pub work_dir: PathBuf,
    pub publish_dir: Option<PathBuf>,
    pub env_path: PathBuf,
    pub qualities: Vec<QualityPreset>,
    pub auto_qualities: bool,
    pub base_seg_secs: u32,
    pub max_mb: f64,
    pub encoder_pref: Option<EncoderKind>,
    pub duration_limit_secs: Option<f64>,
    pub delay_ms: u64,
    pub cleanup: bool,
    pub skip_upload: bool,
    pub api_base: String,
}

const WATERMARK_SUB_MAX_BYTES: u64 = 1024;
const WATERMARK_KEYWORDS: &[&str] = &["filmyfly", "vegamovies", "mkvcinemas", "hdhub4u", "bollyflix", "moviesmod"];

pub async fn run_pipeline(input: &Path, cfg: &PipelineConfig, custom_title: Option<String>) -> Result<(), String> {
    if !input.is_file() {
        return Err(format!("Input file not found: {}", input.display()));
    }

    let raw_stem = input
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "video".to_string());
    let video_id = sanitize_slug(&raw_stem);
    let video_id = if video_id.is_empty() { "video".to_string() } else { video_id };
    let title = custom_title.unwrap_or(raw_stem);

    let job_dir = cfg.work_dir.join(&video_id);
    let extracted_dir = job_dir.join("extracted");
    let qualities_dir = job_dir.join("qualities");
    let hls_dir = job_dir.join("hls");

    println!("\n============================================================");
    println!("PIPELINE START: {} (id: {})", input.display(), video_id);
    println!("============================================================");

    // 1. Probe & Extract
    println!("\n[1/6] Extracting video, audio, and subtitles...");
    let media = probe_media(input)?;
    let extracted = extract_tracks(input, &extracted_dir, &media)?;

    // 2. Smart Watermark Subtitle Filter
    let skip_subs = detect_watermark_subs(&extracted);
    if !skip_subs.is_empty() {
        println!("[FILTER] Auto-skipping watermark/tiny subtitle(s): {:?}", skip_subs);
    }

    // 3. Auto Poster Thumbnail
    println!("\n[2/6] Generating poster.jpg...");
    let poster_path = job_dir.join("poster.jpg");
    if let Err(e) = extract_poster(input, media.duration_secs, &poster_path) {
        eprintln!("  [WARN] Poster generation skipped: {e}");
    } else {
        println!("  [POSTER] {}", poster_path.display());
    }

    // 4. Multi-Quality Encode (auto-shrinks keyframes 10s -> 5s -> 2s if > max_mb)
    println!("\n[3/6] Encoding qualities...");
    let _ = encode_qualities(&EncodeOptions {
        extracted_dir: extracted_dir.clone(),
        out_dir: qualities_dir.clone(),
        qualities: cfg.qualities.clone(),
        auto_qualities: cfg.auto_qualities,
        segment_secs: cfg.base_seg_secs,
        max_chunk_mb: cfg.max_mb,
        encoder_pref: cfg.encoder_pref,
        duration_limit_secs: cfg.duration_limit_secs,
        skip_existing: true,
    })?;

    // 5. Adaptive HLS Chunking (auto re-chunks 10s -> 5s -> 2s if any chunk > max_mb)
    println!("\n[4/6] Chunking HLS (adaptive {}s -> 5s -> 2s, cap {:.1} MB)...", cfg.base_seg_secs, cfg.max_mb);
    let hls_manifest = chunk_all(&ChunkOptions {
        extracted_dir: extracted_dir.clone(),
        qualities_dir: qualities_dir.clone(),
        out_dir: hls_dir.clone(),
        segment_secs: cfg.base_seg_secs,
        max_chunk_mb: cfg.max_mb,
        duration_limit_secs: cfg.duration_limit_secs,
    })?;

    if !hls_manifest.oversized_chunks.is_empty() {
        return Err(format!(
            "Aborted upload: {} chunk(s) still exceed {:.1} MB even after shrinking segment duration.",
            hls_manifest.oversized_chunks.len(),
            cfg.max_mb
        ));
    }

    // 6. Parallel Telegram Upload + Publish
    if cfg.skip_upload {
        println!("\n[5/6] Skipping Telegram upload (--skip-upload).");
    } else {
        println!("\n[5/6] Uploading to Telegram via parallel bot workers...");
        let bots = load_bot_configs(&cfg.env_path)?;
        let pool = BotPool::new(bots, cfg.api_base.clone(), Duration::from_millis(cfg.delay_ms))?;
        let summary = run_upload(
            &UploadOptions {
                hls_dir: hls_dir.clone(),
                video_id: Some(video_id.clone()),
                title: Some(title.clone()),
                delay_ms: cfg.delay_ms,
                max_mb: cfg.max_mb,
                skip_subs,
                dry_run: false,
            },
            Some(&pool),
        )
        .await?;
        println!(
            "  [UPLOADED] {} new | {} resumed | {} total",
            summary.uploaded_now, summary.skipped_resumed, summary.total_items
        );

        if let Some(pub_dir) = &cfg.publish_dir {
            fs::create_dir_all(pub_dir)
                .map_err(|e| format!("Failed to create publish dir {}: {e}", pub_dir.display()))?;
            let dst_manifest = pub_dir.join(format!("{video_id}.tg_manifest.json"));
            fs::copy(hls_dir.join("tg_manifest.json"), &dst_manifest)
                .map_err(|e| format!("Failed to publish manifest: {e}"))?;
            let dst_catalog = pub_dir.join(format!("{video_id}.catalog_entry.json"));
            let _ = fs::copy(hls_dir.join("catalog_entry.json"), &dst_catalog);
            if poster_path.is_file() {
                let _ = fs::copy(&poster_path, pub_dir.join(format!("{video_id}.jpg")));
            }
            println!("  [PUBLISHED] {} (live server auto-reload ready!)", dst_manifest.display());
        }
    }

    // 7. Optional Temp Cleanup (NEVER touches the original source movie!)
    if cfg.cleanup && !cfg.skip_upload {
        println!("\n[6/6] Cleaning temporary job files (source movie untouched)...");
        let _ = fs::remove_dir_all(&extracted_dir);
        let _ = fs::remove_dir_all(&qualities_dir);
        let _ = fs::remove_dir_all(&hls_dir);
        println!("  [CLEANED] {}", job_dir.display());
    } else {
        println!("\n[6/6] Done! Temp files kept in {}", job_dir.display());
    }

    Ok(())
}

pub async fn watch_inbox(inbox_dir: &Path, cfg: &PipelineConfig, poll_secs: u64) -> Result<(), String> {
    fs::create_dir_all(inbox_dir)
        .map_err(|e| format!("Failed to create inbox dir {}: {e}", inbox_dir.display()))?;
    let done_marker_dir = cfg.work_dir.join("_done");
    fs::create_dir_all(&done_marker_dir)
        .map_err(|e| format!("Failed to create done marker dir: {e}"))?;

    println!(
        "Watching inbox: {} (poll {}s | drop .mkv/.mp4/.mov/.webm to auto-ingest)",
        inbox_dir.display(),
        poll_secs
    );

    loop {
        let mut candidates = Vec::new();
        if let Ok(rd) = fs::read_dir(inbox_dir) {
            for entry in rd.flatten() {
                let path = entry.path();
                if path.is_file() && is_video_file(&path) {
                    candidates.push(path);
                }
            }
        }
        candidates.sort();

        for path in candidates {
            let marker_name = format!(
                "{}.done",
                sanitize_slug(
                    path.file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("video")
                )
            );
            let marker = done_marker_dir.join(marker_name);
            if marker.is_file() {
                continue;
            }

            // Wait until file size stabilizes (avoid reading a half-copied movie).
            let sz1 = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            tokio::time::sleep(Duration::from_secs(2)).await;
            let sz2 = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            if sz1 == 0 || sz1 != sz2 {
                println!("  [WAIT] Still copying: {}", path.display());
                continue;
            }

            match run_pipeline(&path, cfg, None).await {
                Ok(()) => {
                    let _ = fs::write(&marker, "ok\n");
                }
                Err(e) => {
                    eprintln!("  [PIPELINE ERROR] {}: {e}", path.display());
                }
            }
        }

        tokio::time::sleep(Duration::from_secs(poll_secs.max(2))).await;
    }
}

pub fn detect_watermark_subs(extracted: &crate::extract::ExtractionManifest) -> HashSet<String> {
    let mut skip = HashSet::new();
    for s in &extracted.subtitles {
        if s.is_bitmap {
            continue;
        }
        let id = Path::new(&s.file)
            .file_stem()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let lower_title = s.title.as_deref().unwrap_or("").to_ascii_lowercase();
        let lower_id = id.to_ascii_lowercase();
        let is_watermark_name = WATERMARK_KEYWORDS
            .iter()
            .any(|kw| lower_title.contains(kw) || lower_id.contains(kw));
        let is_tiny = s.size_bytes < WATERMARK_SUB_MAX_BYTES;
        if is_watermark_name || (is_tiny && s.forced) {
            skip.insert(id);
        }
    }
    skip
}

fn extract_poster(input: &Path, duration_secs: f64, out_path: &Path) -> Result<(), String> {
    let seek_secs = if duration_secs > 30.0 {
        (duration_secs * 0.10).min(60.0)
    } else {
        (duration_secs * 0.30).max(0.0)
    };
    let ffmpeg = resolve_tool("ffmpeg");
    let status = Command::new(&ffmpeg)
        .args(["-y", "-hide_banner", "-loglevel", "error"])
        .args(["-ss", &format!("{seek_secs:.1}")])
        .arg("-i")
        .arg(input)
        .args(["-frames:v", "1", "-vf", "scale=1280:-2", "-q:v", "3"])
        .arg(out_path)
        .status()
        .map_err(|e| format!("Failed to run ffmpeg poster extract: {e}"))?;
    if !status.success() {
        return Err(format!("ffmpeg poster failed with {status}"));
    }
    Ok(())
}

fn is_video_file(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(ext.as_str(), "mkv" | "mp4" | "mov" | "webm" | "avi" | "m4v")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extract::{ExtractedSubtitle, ExtractionManifest};

    #[test]
    fn auto_detects_watermark_and_tiny_forced_subs() {
        let ex = ExtractionManifest {
            version: 1,
            source_file: "Movie.mkv".into(),
            format_name: "matroska".into(),
            duration_secs: 600.0,
            source_size_bytes: 1000,
            video: None,
            audio: vec![],
            subtitles: vec![
                ExtractedSubtitle {
                    stream_index: 1,
                    language: "eng".into(),
                    title: Some("English".into()),
                    source_codec: "subrip".into(),
                    output_format: "webvtt".into(),
                    is_bitmap: false,
                    default: false,
                    forced: false,
                    file: "subs/01_eng_english.vtt".into(),
                    size_bytes: 150_000,
                },
                ExtractedSubtitle {
                    stream_index: 2,
                    language: "eng".into(),
                    title: Some("FilmyFly-Eng".into()),
                    source_codec: "subrip".into(),
                    output_format: "webvtt".into(),
                    is_bitmap: false,
                    default: true,
                    forced: true,
                    file: "subs/02_eng_filmyfly_eng_forced.vtt".into(),
                    size_bytes: 188,
                },
            ],
        };

        let skipped = detect_watermark_subs(&ex);
        assert!(skipped.contains("02_eng_filmyfly_eng_forced"));
        assert!(!skipped.contains("01_eng_english"));
    }
}
