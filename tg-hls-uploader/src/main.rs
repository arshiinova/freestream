mod chunk;
mod encode;
mod extract;
mod pipeline;
mod probe;
mod telegram;
mod upload;

use std::collections::HashSet;
use std::env;
use std::path::{Path, PathBuf};
use std::process;
use std::time::Duration;

#[tokio::main]
async fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help") {
        print_usage();
        return;
    }

    let result = match args[0].as_str() {
        "extract" => cmd_extract(&args[1..]),
        "encode" => cmd_encode(&args[1..]),
        "chunk" => cmd_chunk(&args[1..]),
        "upload" => cmd_upload(&args[1..]).await,
        "pipeline" => cmd_pipeline(&args[1..]).await,
        "watch" => cmd_watch(&args[1..]).await,
        _ => cmd_extract(&args),
    };

    if let Err(e) = result {
        eprintln!("Error: {e}");
        process::exit(1);
    }
}

fn cmd_extract(args: &[String]) -> Result<(), String> {
    let mut input: Option<PathBuf> = None;
    let mut out_dir: Option<PathBuf> = None;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_usage();
                return Ok(());
            }
            "-o" | "--out" => {
                i += 1;
                let val = args.get(i).ok_or("Missing path after --out")?;
                out_dir = Some(PathBuf::from(val));
            }
            other if other.starts_with('-') => {
                return Err(format!("Unknown flag: {other}"));
            }
            path => {
                if input.is_some() {
                    return Err(format!("Unexpected extra argument: {path}"));
                }
                input = Some(PathBuf::from(path));
            }
        }
        i += 1;
    }

    let input = input.ok_or("Missing input video path.")?;
    if !input.is_file() {
        return Err(format!("Input file not found: {}", input.display()));
    }
    let out_dir = out_dir.unwrap_or_else(|| default_out_dir(&input));

    println!("Probing: {}", input.display());
    let media = probe::probe_media(&input)?;
    println!(
        "Found: {} video | {} audio | {} subtitle | duration: {:.1}s",
        media.videos.len(),
        media.audios.len(),
        media.subtitles.len(),
        media.duration_secs
    );

    if media.videos.len() > 1 {
        println!("Note: multiple video streams found; extracting the default/first stream.");
    }

    println!("Extracting to: {}", out_dir.display());
    let manifest = extract::extract_tracks(&input, &out_dir, &media)?;

    println!("\nDone! Extracted tracks:");
    if let Some(v) = &manifest.video {
        println!(
            "  [VIDEO] {}x{} ({}) -> {} ({})",
            v.width,
            v.height,
            v.codec,
            v.file,
            format_bytes(v.size_bytes)
        );
    }
    for a in &manifest.audio {
        let def = if a.default { " [default]" } else { "" };
        let title = a
            .title
            .as_deref()
            .map(|t| format!(" \"{t}\""))
            .unwrap_or_default();
        println!(
            "  [AUDIO] {}{}{} ({}, {}ch) -> {} ({})",
            a.language,
            title,
            def,
            a.codec,
            a.channels.unwrap_or(0),
            a.file,
            format_bytes(a.size_bytes)
        );
    }
    for s in &manifest.subtitles {
        let def = if s.default { " [default]" } else { "" };
        let forced = if s.forced { " [forced]" } else { "" };
        let title = s
            .title
            .as_deref()
            .map(|t| format!(" \"{t}\""))
            .unwrap_or_default();
        let warn = if s.is_bitmap { " [bitmap - kept as .mks]" } else { "" };
        println!(
            "  [SUB]   {}{}{}{}{} ({} -> {}) -> {} ({})",
            s.language,
            title,
            def,
            forced,
            warn,
            s.source_codec,
            s.output_format,
            s.file,
            format_bytes(s.size_bytes)
        );
    }
    println!("  [META]  tracks.json");
    Ok(())
}

fn parse_qualities_arg(raw: &str) -> Result<(bool, Vec<encode::QualityPreset>), String> {
    if raw.trim().eq_ignore_ascii_case("auto") || raw.trim().eq_ignore_ascii_case("all") {
        return Ok((true, Vec::new()));
    }
    let mut qualities = Vec::new();
    for item in raw.split(',') {
        let trimmed = item.trim();
        if !trimmed.is_empty() {
            qualities.push(encode::preset_by_name(trimmed)?);
        }
    }
    if qualities.is_empty() {
        return Err("No valid qualities provided.".to_string());
    }
    Ok((false, qualities))
}

fn cmd_encode(args: &[String]) -> Result<(), String> {
    let mut extracted_dir: Option<PathBuf> = None;
    let mut out_dir: Option<PathBuf> = None;
    let mut qualities_arg = "auto".to_string();
    let mut seg_secs: u32 = 10;
    let mut max_mb: f64 = 18.0;
    let mut encoder_arg = "auto".to_string();
    let mut duration_limit: Option<f64> = None;
    let mut skip_existing = false;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_usage();
                return Ok(());
            }
            "-o" | "--out" => {
                i += 1;
                out_dir = Some(PathBuf::from(args.get(i).ok_or("Missing path after --out")?));
            }
            "-q" | "--qualities" => {
                i += 1;
                qualities_arg = args.get(i).ok_or("Missing list after --qualities")?.clone();
            }
            "--seg" => {
                i += 1;
                let v = args.get(i).ok_or("Missing seconds after --seg")?;
                seg_secs = v.parse().map_err(|_| format!("Invalid --seg value: {v}"))?;
                if seg_secs == 0 {
                    return Err("--seg must be >= 1".to_string());
                }
            }
            "--max-mb" => {
                i += 1;
                let v = args.get(i).ok_or("Missing value after --max-mb")?;
                max_mb = v.parse().map_err(|_| format!("Invalid --max-mb value: {v}"))?;
            }
            "--encoder" => {
                i += 1;
                encoder_arg = args.get(i).ok_or("Missing name after --encoder")?.clone();
            }
            "--duration" => {
                i += 1;
                let v = args.get(i).ok_or("Missing seconds after --duration")?;
                let d: f64 = v.parse().map_err(|_| format!("Invalid --duration value: {v}"))?;
                if d <= 0.0 {
                    return Err("--duration must be > 0".to_string());
                }
                duration_limit = Some(d);
            }
            "--skip-existing" => skip_existing = true,
            other if other.starts_with('-') => {
                return Err(format!("Unknown flag: {other}"));
            }
            dir => {
                if extracted_dir.is_some() {
                    return Err(format!("Unexpected extra argument: {dir}"));
                }
                extracted_dir = Some(PathBuf::from(dir));
            }
        }
        i += 1;
    }

    let extracted_dir = extracted_dir.ok_or("Missing <extracted_dir> path.")?;
    let out_dir = out_dir.unwrap_or_else(|| extracted_dir.join("qualities"));
    let encoder_pref = encode::EncoderKind::parse_preference(&encoder_arg)?;
    let (auto_qualities, qualities) = parse_qualities_arg(&qualities_arg)?;

    let manifest = encode::encode_qualities(&encode::EncodeOptions {
        extracted_dir,
        out_dir: out_dir.clone(),
        qualities,
        auto_qualities,
        segment_secs: seg_secs,
        max_chunk_mb: max_mb,
        encoder_pref,
        duration_limit_secs: duration_limit,
        skip_existing,
    })?;

    println!("\nDone! Encoded qualities in {}:", out_dir.display());
    for q in &manifest.qualities {
        println!(
            "  [QUALITY] {:<5} {}x{} | seg={}s | {:.1}s | {}",
            q.name,
            q.width,
            q.height,
            q.segment_secs,
            q.duration_secs,
            format_bytes(q.size_bytes)
        );
    }
    println!("  [META]    qualities.json (encoder: {})", manifest.encoder);
    Ok(())
}

fn cmd_chunk(args: &[String]) -> Result<(), String> {
    let mut extracted_dir: Option<PathBuf> = None;
    let mut qualities_dir: Option<PathBuf> = None;
    let mut out_dir: Option<PathBuf> = None;
    let mut seg_secs: u32 = 10;
    let mut max_chunk_mb: f64 = 18.0;
    let mut duration_limit: Option<f64> = None;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_usage();
                return Ok(());
            }
            "--qualities-dir" => {
                i += 1;
                qualities_dir = Some(PathBuf::from(
                    args.get(i).ok_or("Missing path after --qualities-dir")?,
                ));
            }
            "-o" | "--out" => {
                i += 1;
                out_dir = Some(PathBuf::from(args.get(i).ok_or("Missing path after --out")?));
            }
            "--seg" => {
                i += 1;
                let v = args.get(i).ok_or("Missing seconds after --seg")?;
                seg_secs = v.parse().map_err(|_| format!("Invalid --seg value: {v}"))?;
                if seg_secs == 0 {
                    return Err("--seg must be >= 1".to_string());
                }
            }
            "--max-mb" => {
                i += 1;
                let v = args.get(i).ok_or("Missing value after --max-mb")?;
                max_chunk_mb = v.parse().map_err(|_| format!("Invalid --max-mb value: {v}"))?;
                if max_chunk_mb <= 0.0 {
                    return Err("--max-mb must be > 0".to_string());
                }
            }
            "--duration" => {
                i += 1;
                let v = args.get(i).ok_or("Missing seconds after --duration")?;
                duration_limit = Some(
                    v.parse()
                        .map_err(|_| format!("Invalid --duration value: {v}"))?,
                );
            }
            other if other.starts_with('-') => {
                return Err(format!("Unknown flag: {other}"));
            }
            dir => {
                if extracted_dir.is_some() {
                    return Err(format!("Unexpected extra argument: {dir}"));
                }
                extracted_dir = Some(PathBuf::from(dir));
            }
        }
        i += 1;
    }

    let extracted_dir = extracted_dir.ok_or("Missing <extracted_dir> path.")?;
    let qualities_dir = qualities_dir.unwrap_or_else(|| extracted_dir.join("qualities"));
    let out_dir = out_dir.unwrap_or_else(|| extracted_dir.join("hls"));

    println!(
        "Chunking HLS (adaptive {}s -> 5s -> 2s, max {:.1} MB/chunk)...",
        seg_secs, max_chunk_mb
    );
    let manifest = chunk::chunk_all(&chunk::ChunkOptions {
        extracted_dir,
        qualities_dir,
        out_dir: out_dir.clone(),
        segment_secs: seg_secs,
        max_chunk_mb,
        duration_limit_secs: duration_limit,
    })?;

    println!("\nDone! HLS package in {}:", out_dir.display());
    for v in &manifest.video {
        println!(
            "  [VIDEO] {:<5} {}x{} | seg={}s | {} chunks | total {} | max chunk {}",
            v.name,
            v.width,
            v.height,
            v.segment_secs,
            v.chunk_count,
            format_bytes(v.total_bytes),
            format_bytes(v.max_chunk_bytes)
        );
    }
    for a in &manifest.audio {
        let tag = if a.transcoded_to_aac { " (AC3/non-AAC -> AAC)" } else { " (copy)" };
        println!(
            "  [AUDIO] {} ({}){} | {} chunks | total {} | max chunk {}",
            a.id,
            a.language,
            tag,
            a.chunk_count,
            format_bytes(a.total_bytes),
            format_bytes(a.max_chunk_bytes)
        );
    }
    for s in &manifest.subtitles {
        println!(
            "  [SUB]   {} ({}) -> {} ({})",
            s.id,
            s.language,
            s.playlist,
            format_bytes(s.size_bytes)
        );
    }
    println!("  [META]  master.m3u8 + hls_manifest.json");

    if !manifest.oversized_chunks.is_empty() {
        println!(
            "\nWARNING: {} chunk(s) exceeded {:.1} MB:",
            manifest.oversized_chunks.len(),
            max_chunk_mb
        );
        for f in &manifest.oversized_chunks {
            println!("  - {f}");
        }
    }
    Ok(())
}

async fn cmd_upload(args: &[String]) -> Result<(), String> {
    let mut hls_dir: Option<PathBuf> = None;
    let mut env_path = PathBuf::from(".env");
    let mut video_id: Option<String> = None;
    let mut title: Option<String> = None;
    let mut delay_ms: u64 = 1500;
    let mut max_mb: f64 = 18.0;
    let mut skip_subs: HashSet<String> = HashSet::new();
    let mut dry_run = false;
    let mut api_base = "https://api.telegram.org".to_string();
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_usage();
                return Ok(());
            }
            "--env" => {
                i += 1;
                env_path = PathBuf::from(args.get(i).ok_or("Missing path after --env")?);
            }
            "--video-id" => {
                i += 1;
                video_id = Some(args.get(i).ok_or("Missing id after --video-id")?.clone());
            }
            "--title" => {
                i += 1;
                title = Some(args.get(i).ok_or("Missing text after --title")?.clone());
            }
            "--delay-ms" => {
                i += 1;
                let v = args.get(i).ok_or("Missing ms after --delay-ms")?;
                delay_ms = v.parse().map_err(|_| format!("Invalid --delay-ms value: {v}"))?;
            }
            "--max-mb" => {
                i += 1;
                let v = args.get(i).ok_or("Missing value after --max-mb")?;
                max_mb = v.parse().map_err(|_| format!("Invalid --max-mb value: {v}"))?;
            }
            "--skip-sub" => {
                i += 1;
                let v = args.get(i).ok_or("Missing sub id after --skip-sub")?;
                skip_subs.insert(v.clone());
            }
            "--api-base" => {
                i += 1;
                api_base = args.get(i).ok_or("Missing URL after --api-base")?.clone();
            }
            "--dry-run" => dry_run = true,
            other if other.starts_with('-') => {
                return Err(format!("Unknown flag: {other}"));
            }
            dir => {
                if hls_dir.is_some() {
                    return Err(format!("Unexpected extra argument: {dir}"));
                }
                hls_dir = Some(PathBuf::from(dir));
            }
        }
        i += 1;
    }

    let hls_dir = hls_dir.ok_or("Missing <hls_dir> path.")?;
    let opts = upload::UploadOptions {
        hls_dir: hls_dir.clone(),
        video_id,
        title,
        delay_ms,
        max_mb,
        skip_subs,
        dry_run,
    };

    if dry_run {
        let _ = upload::run_upload(&opts, None).await?;
        return Ok(());
    }

    let bots = telegram::load_bot_configs(&env_path)?;
    println!("Loaded {} Telegram bot(s) from config.", bots.len());
    let pool = telegram::BotPool::new(bots, api_base, Duration::from_millis(delay_ms))?;
    let summary = upload::run_upload(&opts, Some(&pool)).await?;

    println!(
        "\nDone! Uploaded {} new | resumed {} skipped | total {} files ({})",
        summary.uploaded_now,
        summary.skipped_resumed,
        summary.total_items,
        format_bytes(summary.total_bytes)
    );
    println!("  [META] {}\\tg_manifest.json", hls_dir.display());
    println!("  [DB]   {}\\catalog_entry.json", hls_dir.display());
    if let Some(entry) = summary.catalog_entry {
        println!(
            "  [REF]  manifest msg_id={} (bot#{}, ch={})",
            entry.manifest.mid, entry.manifest.b, entry.manifest.ch
        );
    }
    Ok(())
}

fn parse_pipeline_common(args: &[String]) -> Result<(Option<PathBuf>, pipeline::PipelineConfig, Option<String>, u64), String> {
    let mut target: Option<PathBuf> = None;
    let mut work_dir = PathBuf::from("work");
    let mut publish_dir: Option<PathBuf> = None;
    let mut env_path = PathBuf::from(".env");
    let mut qualities_arg = "auto".to_string();
    let mut base_seg_secs: u32 = 10;
    let mut max_mb: f64 = 18.0;
    let mut encoder_arg = "auto".to_string();
    let mut duration_limit: Option<f64> = None;
    let mut delay_ms: u64 = 1500;
    let mut cleanup = false;
    let mut skip_upload = false;
    let mut title: Option<String> = None;
    let mut poll_secs: u64 = 5;
    let mut api_base = "https://api.telegram.org".to_string();
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_usage();
                process::exit(0);
            }
            "--work-dir" => {
                i += 1;
                work_dir = PathBuf::from(args.get(i).ok_or("Missing path after --work-dir")?);
            }
            "--publish-dir" => {
                i += 1;
                publish_dir = Some(PathBuf::from(args.get(i).ok_or("Missing path after --publish-dir")?));
            }
            "--env" => {
                i += 1;
                env_path = PathBuf::from(args.get(i).ok_or("Missing path after --env")?);
            }
            "-q" | "--qualities" => {
                i += 1;
                qualities_arg = args.get(i).ok_or("Missing value after --qualities")?.clone();
            }
            "--seg" => {
                i += 1;
                let v = args.get(i).ok_or("Missing seconds after --seg")?;
                base_seg_secs = v.parse().map_err(|_| format!("Invalid --seg: {v}"))?;
            }
            "--max-mb" => {
                i += 1;
                let v = args.get(i).ok_or("Missing value after --max-mb")?;
                max_mb = v.parse().map_err(|_| format!("Invalid --max-mb: {v}"))?;
            }
            "--encoder" => {
                i += 1;
                encoder_arg = args.get(i).ok_or("Missing encoder after --encoder")?.clone();
            }
            "--duration" => {
                i += 1;
                let v = args.get(i).ok_or("Missing seconds after --duration")?;
                duration_limit = Some(v.parse().map_err(|_| format!("Invalid --duration: {v}"))?);
            }
            "--delay-ms" => {
                i += 1;
                let v = args.get(i).ok_or("Missing ms after --delay-ms")?;
                delay_ms = v.parse().map_err(|_| format!("Invalid --delay-ms: {v}"))?;
            }
            "--poll-secs" => {
                i += 1;
                let v = args.get(i).ok_or("Missing seconds after --poll-secs")?;
                poll_secs = v.parse().map_err(|_| format!("Invalid --poll-secs: {v}"))?;
            }
            "--title" => {
                i += 1;
                title = Some(args.get(i).ok_or("Missing text after --title")?.clone());
            }
            "--api-base" => {
                i += 1;
                api_base = args.get(i).ok_or("Missing URL after --api-base")?.clone();
            }
            "--cleanup" => cleanup = true,
            "--skip-upload" => skip_upload = true,
            other if other.starts_with('-') => {
                return Err(format!("Unknown flag: {other}"));
            }
            p => {
                if target.is_some() {
                    return Err(format!("Unexpected extra argument: {p}"));
                }
                target = Some(PathBuf::from(p));
            }
        }
        i += 1;
    }

    let (auto_qualities, qualities) = parse_qualities_arg(&qualities_arg)?;
    let encoder_pref = encode::EncoderKind::parse_preference(&encoder_arg)?;

    Ok((
        target,
        pipeline::PipelineConfig {
            work_dir,
            publish_dir,
            env_path,
            qualities,
            auto_qualities,
            base_seg_secs,
            max_mb,
            encoder_pref,
            duration_limit_secs: duration_limit,
            delay_ms,
            cleanup,
            skip_upload,
            api_base,
        },
        title,
        poll_secs,
    ))
}

async fn cmd_pipeline(args: &[String]) -> Result<(), String> {
    let (target, cfg, title, _) = parse_pipeline_common(args)?;
    let input = target.ok_or("Missing <input_video> path.")?;
    pipeline::run_pipeline(&input, &cfg, title).await
}

async fn cmd_watch(args: &[String]) -> Result<(), String> {
    let (target, cfg, _, poll_secs) = parse_pipeline_common(args)?;
    let inbox = target.ok_or("Missing <inbox_dir> path.")?;
    pipeline::watch_inbox(&inbox, &cfg, poll_secs).await
}

fn default_out_dir(input: &Path) -> PathBuf {
    let stem = input
        .file_stem()
        .map(|s| probe::sanitize_slug(&s.to_string_lossy()))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "media".to_string());
    PathBuf::from("out").join(stem)
}

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;

    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.2} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn print_usage() {
    println!("tg-hls-uploader (Extract -> Adaptive Encode -> Adaptive HLS Chunk -> Parallel TG Upload)");
    println!("Usage:");
    println!("  tg-hls-uploader extract  <input_video> [-o <out_dir>]");
    println!("  tg-hls-uploader encode   <extracted_dir> [-o <dir>] [-q auto|2160p,1440p,1080p,720p,480p,360p]");
    println!("                           [--seg 10] [--max-mb 18] [--encoder auto|nvenc|qsv|amf|cpu]");
    println!("                           [--duration <secs>] [--skip-existing]");
    println!("  tg-hls-uploader chunk    <extracted_dir> [--qualities-dir <dir>] [-o <hls_dir>]");
    println!("                           [--seg 10] [--max-mb 18] [--duration <secs>]");
    println!("  tg-hls-uploader upload   <hls_dir> [--env .env] [--video-id <id>] [--title <title>]");
    println!("                           [--delay-ms 1500] [--max-mb 18] [--skip-sub <id>] [--dry-run]");
    println!("  tg-hls-uploader pipeline <input_video> [--work-dir work] [--publish-dir catalog]");
    println!("                           [-q auto] [--seg 10] [--max-mb 18] [--env .env]");
    println!("                           [--duration <secs>] [--skip-upload] [--cleanup]");
    println!("  tg-hls-uploader watch    <inbox_dir> [--work-dir work] [--publish-dir catalog]");
    println!("                           [-q auto] [--seg 10] [--max-mb 18] [--env .env] [--cleanup]");
    println!();
    println!("High-bitrate qualities auto-shrink segment size (10s -> 5s -> 2s) to stay <= --max-mb.");
}
