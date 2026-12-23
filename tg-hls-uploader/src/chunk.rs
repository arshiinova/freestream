use crate::encode::QualitiesManifest;
use crate::extract::ExtractionManifest;
use crate::probe::resolve_tool;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn default_seg_secs() -> u32 {
    10
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HlsManifest {
    pub version: u32,
    pub source_file: String,
    pub segment_secs: u32,
    pub max_chunk_bytes: u64,
    pub duration_secs: f64,
    pub master_playlist: String,
    pub video: Vec<HlsVideoRendition>,
    pub audio: Vec<HlsAudioRendition>,
    pub subtitles: Vec<HlsSubtitleTrack>,
    pub oversized_chunks: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HlsVideoRendition {
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub bandwidth: u64,
    #[serde(default = "default_seg_secs")]
    pub segment_secs: u32,
    pub playlist: String,
    pub chunk_count: usize,
    pub total_bytes: u64,
    pub max_chunk_bytes: u64,
    pub chunks: Vec<HlsSegment>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HlsAudioRendition {
    pub id: String,
    pub language: String,
    pub name: String,
    pub default: bool,
    pub codec: String,
    pub transcoded_to_aac: bool,
    pub playlist: String,
    pub chunk_count: usize,
    pub total_bytes: u64,
    pub max_chunk_bytes: u64,
    pub chunks: Vec<HlsSegment>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HlsSubtitleTrack {
    pub id: String,
    pub language: String,
    pub name: String,
    pub default: bool,
    pub forced: bool,
    pub file: String,
    pub playlist: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HlsSegment {
    pub index: usize,
    pub file: String,
    pub duration_secs: f64,
    pub size_bytes: u64,
}

pub struct ChunkOptions {
    pub extracted_dir: PathBuf,
    pub qualities_dir: PathBuf,
    pub out_dir: PathBuf,
    pub segment_secs: u32,
    pub max_chunk_mb: f64,
    pub duration_limit_secs: Option<f64>,
}

/// Returns ordered fallback segment durations when chunks exceed the 18 MB Telegram cap.
pub fn segment_fallback_steps(initial_seg: u32) -> Vec<u32> {
    if initial_seg > 5 {
        vec![initial_seg, 5, 2]
    } else if initial_seg > 2 {
        vec![initial_seg, 2]
    } else {
        vec![initial_seg.max(1)]
    }
}

pub fn chunk_all(opts: &ChunkOptions) -> Result<HlsManifest, String> {
    let tracks_path = opts.extracted_dir.join("tracks.json");
    let tracks: ExtractionManifest = serde_json::from_str(
        &fs::read_to_string(&tracks_path)
            .map_err(|e| format!("Failed to read {}: {e}", tracks_path.display()))?,
    )
    .map_err(|e| format!("Failed to parse {}: {e}", tracks_path.display()))?;

    let qualities_path = opts.qualities_dir.join("qualities.json");
    let qualities: QualitiesManifest = serde_json::from_str(
        &fs::read_to_string(&qualities_path)
            .map_err(|e| format!("Failed to read {}: {e}", qualities_path.display()))?,
    )
    .map_err(|e| format!("Failed to parse {}: {e}", qualities_path.display()))?;

    let max_chunk_bytes = (opts.max_chunk_mb * 1024.0 * 1024.0).round() as u64;
    let duration_limit = opts.duration_limit_secs.or(qualities.duration_limit_secs);
    let mut oversized_chunks = Vec::new();

    fs::create_dir_all(&opts.out_dir)
        .map_err(|e| format!("Failed to create {}: {e}", opts.out_dir.display()))?;

    // 1. Chunk every encoded video quality using fast stream copy, auto-shrinking 10s -> 5s -> 2s if > max_chunk_mb.
    let mut video_renditions = Vec::new();
    for q in &qualities.qualities {
        let src_path = opts.qualities_dir.join(&q.file);
        if !src_path.is_file() {
            return Err(format!("Quality MP4 not found: {}", src_path.display()));
        }

        let rel_dir = format!("video/{}", q.name);
        let abs_dir = opts.out_dir.join(&rel_dir);
        let initial_seg = q.segment_secs.min(opts.segment_secs).max(1);
        let steps = segment_fallback_steps(initial_seg);

        let mut chosen_seg = initial_seg;
        let mut chosen_chunks = Vec::new();
        let mut chosen_total = 0u64;
        let mut chosen_max = 0u64;

        for (step_idx, &seg) in steps.iter().enumerate() {
            if abs_dir.exists() {
                let _ = fs::remove_dir_all(&abs_dir);
            }
            fs::create_dir_all(&abs_dir)
                .map_err(|e| format!("Failed to create {}: {e}", abs_dir.display()))?;

            println!(
                "  [CHUNK VIDEO] {} ({}x{}, seg={}s)...",
                q.name, q.width, q.height, seg
            );
            let playlist_abs = abs_dir.join("playlist.m3u8");
            let seg_pattern = abs_dir.join("seg_%05d.ts");
            run_hls_segment_video(&src_path, &playlist_abs, &seg_pattern, seg)?;

            let chunks = parse_hls_playlist(&playlist_abs, &abs_dir, &rel_dir)?;
            let mut local_oversized = Vec::new();
            let (total_bytes, max_bytes) =
                summarize_chunks(&chunks, max_chunk_bytes, &mut local_oversized);

            chosen_seg = seg;
            chosen_chunks = chunks;
            chosen_total = total_bytes;
            chosen_max = max_bytes;

            if local_oversized.is_empty() {
                break;
            }

            if step_idx + 1 < steps.len() {
                let next_seg = steps[step_idx + 1];
                println!(
                    "  [AUTO-SHRINK] {} had {} chunk(s) > {:.1} MB (max {:.2} MB); re-chunking {}s -> {}s!",
                    q.name,
                    local_oversized.len(),
                    opts.max_chunk_mb,
                    max_bytes as f64 / (1024.0 * 1024.0),
                    seg,
                    next_seg
                );
            } else {
                oversized_chunks.extend(local_oversized);
            }
        }

        video_renditions.push(HlsVideoRendition {
            name: q.name.clone(),
            width: q.width,
            height: q.height,
            bandwidth: q.maxrate_bps.max(q.bitrate_bps),
            segment_secs: chosen_seg,
            playlist: format!("{rel_dir}/playlist.m3u8"),
            chunk_count: chosen_chunks.len(),
            total_bytes: chosen_total,
            max_chunk_bytes: chosen_max,
            chunks: chosen_chunks,
        });
    }

    video_renditions.sort_by(|a, b| b.height.cmp(&a.height));

    // 2. Chunk every audio track once (shared across all video qualities).
    let mut audio_renditions = Vec::new();
    for (idx, a) in tracks.audio.iter().enumerate() {
        let src_path = opts.extracted_dir.join(&a.file);
        if !src_path.is_file() {
            return Err(format!("Audio file not found: {}", src_path.display()));
        }

        let id = Path::new(&a.file)
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| format!("{:02}_{}", idx + 1, a.language));
        let rel_dir = format!("audio/{id}");
        let abs_dir = opts.out_dir.join(&rel_dir);
        fs::create_dir_all(&abs_dir)
            .map_err(|e| format!("Failed to create {}: {e}", abs_dir.display()))?;

        let needs_aac_transcode = !a.codec.eq_ignore_ascii_case("aac");
        println!(
            "  [CHUNK AUDIO] {} ({} -> {})...",
            id,
            a.codec,
            if needs_aac_transcode { "aac 128k stereo" } else { "copy" }
        );

        let playlist_abs = abs_dir.join("playlist.m3u8");
        let seg_pattern = abs_dir.join("seg_%05d.ts");
        run_hls_segment_audio(
            &src_path,
            &playlist_abs,
            &seg_pattern,
            opts.segment_secs,
            needs_aac_transcode,
            duration_limit,
        )?;

        let chunks = parse_hls_playlist(&playlist_abs, &abs_dir, &rel_dir)?;
        let (total_bytes, max_bytes) =
            summarize_chunks(&chunks, max_chunk_bytes, &mut oversized_chunks);

        let display_name = a
            .title
            .clone()
            .unwrap_or_else(|| a.language.to_uppercase());
        audio_renditions.push(HlsAudioRendition {
            id,
            language: a.language.clone(),
            name: display_name,
            default: a.default,
            codec: if needs_aac_transcode {
                "aac".to_string()
            } else {
                a.codec.clone()
            },
            transcoded_to_aac: needs_aac_transcode,
            playlist: format!("{rel_dir}/playlist.m3u8"),
            chunk_count: chunks.len(),
            total_bytes,
            max_chunk_bytes: max_bytes,
            chunks,
        });
    }

    // 3. Copy text subtitles (.vtt) and generate VOD subtitle .m3u8 playlists.
    let effective_duration = duration_limit
        .or_else(|| {
            video_renditions
                .first()
                .map(|v| v.chunks.iter().map(|c| c.duration_secs).sum())
        })
        .unwrap_or(tracks.duration_secs);

    let mut sub_tracks = Vec::new();
    let subs_dir = opts.out_dir.join("subs");
    if !tracks.subtitles.is_empty() {
        fs::create_dir_all(&subs_dir)
            .map_err(|e| format!("Failed to create {}: {e}", subs_dir.display()))?;
    }

    for (idx, s) in tracks.subtitles.iter().enumerate() {
        if s.is_bitmap {
            println!("  [SKIP SUB] {} (bitmap subtitle not supported in WebVTT HLS)", s.file);
            continue;
        }
        let src_path = opts.extracted_dir.join(&s.file);
        if !src_path.is_file() {
            println!("  [SKIP SUB] {} (missing file)", s.file);
            continue;
        }

        let filename = Path::new(&s.file)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| format!("{:02}_{}.vtt", idx + 1, s.language));
        let id = Path::new(&filename)
            .file_stem()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| format!("{:02}_{}", idx + 1, s.language));

        let dst_vtt = subs_dir.join(&filename);
        fs::copy(&src_path, &dst_vtt)
            .map_err(|e| format!("Failed to copy subtitle {}: {e}", src_path.display()))?;
        let size_bytes = fs::metadata(&dst_vtt).map(|m| m.len()).unwrap_or(0);

        let sub_playlist_name = format!("{id}.m3u8");
        let sub_playlist_abs = subs_dir.join(&sub_playlist_name);
        let sub_playlist_body = build_subtitle_playlist(&filename, effective_duration);
        fs::write(&sub_playlist_abs, sub_playlist_body)
            .map_err(|e| format!("Failed to write {}: {e}", sub_playlist_abs.display()))?;

        sub_tracks.push(HlsSubtitleTrack {
            id,
            language: s.language.clone(),
            name: s.title.clone().unwrap_or_else(|| s.language.to_uppercase()),
            default: s.default,
            forced: s.forced,
            file: format!("subs/{filename}"),
            playlist: format!("subs/{sub_playlist_name}"),
            size_bytes,
        });
    }

    // 4. Write master.m3u8 and hls_manifest.json.
    let master_body = build_master_playlist(&video_renditions, &audio_renditions, &sub_tracks);
    let master_path = opts.out_dir.join("master.m3u8");
    fs::write(&master_path, master_body)
        .map_err(|e| format!("Failed to write {}: {e}", master_path.display()))?;

    let manifest = HlsManifest {
        version: 1,
        source_file: tracks.source_file,
        segment_secs: opts.segment_secs,
        max_chunk_bytes,
        duration_secs: effective_duration,
        master_playlist: "master.m3u8".to_string(),
        video: video_renditions,
        audio: audio_renditions,
        subtitles: sub_tracks,
        oversized_chunks,
    };

    let manifest_path = opts.out_dir.join("hls_manifest.json");
    let json = serde_json::to_string_pretty(&manifest)
        .map_err(|e| format!("Failed to serialize hls_manifest.json: {e}"))?;
    fs::write(&manifest_path, json)
        .map_err(|e| format!("Failed to write {}: {e}", manifest_path.display()))?;

    Ok(manifest)
}

fn run_hls_segment_video(
    input: &Path,
    playlist: &Path,
    seg_pattern: &Path,
    seg_secs: u32,
) -> Result<(), String> {
    let ffmpeg = resolve_tool("ffmpeg");
    let status = Command::new(&ffmpeg)
        .args(["-y", "-hide_banner", "-loglevel", "error"])
        .arg("-i")
        .arg(input)
        .args([
            "-map", "0:v:0",
            "-an", "-sn", "-dn",
            "-c:v", "copy",
            "-f", "hls",
            "-hls_time", &seg_secs.to_string(),
            "-hls_list_size", "0",
            "-hls_playlist_type", "vod",
            "-hls_flags", "independent_segments",
            "-hls_segment_type", "mpegts",
            "-hls_segment_filename",
        ])
        .arg(seg_pattern)
        .arg(playlist)
        .status()
        .map_err(|e| format!("Failed to run ffmpeg HLS video segmentation: {e}"))?;

    if !status.success() {
        return Err(format!("ffmpeg video HLS failed with {status}"));
    }
    Ok(())
}

fn run_hls_segment_audio(
    input: &Path,
    playlist: &Path,
    seg_pattern: &Path,
    seg_secs: u32,
    transcode_to_aac: bool,
    duration_limit_secs: Option<f64>,
) -> Result<(), String> {
    let ffmpeg = resolve_tool("ffmpeg");
    let mut cmd = Command::new(&ffmpeg);
    cmd.args(["-y", "-hide_banner", "-loglevel", "error"])
        .arg("-i")
        .arg(input);

    if let Some(lim) = duration_limit_secs {
        cmd.args(["-t", &format!("{lim:.3}")]);
    }

    cmd.args(["-map", "0:a:0", "-vn", "-sn", "-dn"]);
    if transcode_to_aac {
        cmd.args(["-c:a", "aac", "-ac", "2", "-b:a", "128k", "-ar", "48000"]);
    } else {
        cmd.args(["-c:a", "copy"]);
    }

    cmd.args([
        "-f", "hls",
        "-hls_time", &seg_secs.to_string(),
        "-hls_list_size", "0",
        "-hls_playlist_type", "vod",
        "-hls_flags", "independent_segments",
        "-hls_segment_type", "mpegts",
        "-hls_segment_filename",
    ])
    .arg(seg_pattern)
    .arg(playlist);

    let status = cmd
        .status()
        .map_err(|e| format!("Failed to run ffmpeg HLS audio segmentation: {e}"))?;

    if !status.success() {
        return Err(format!("ffmpeg audio HLS failed with {status}"));
    }
    Ok(())
}

fn parse_hls_playlist(
    playlist_path: &Path,
    seg_dir: &Path,
    rel_dir: &str,
) -> Result<Vec<HlsSegment>, String> {
    let content = fs::read_to_string(playlist_path)
        .map_err(|e| format!("Failed to read {}: {e}", playlist_path.display()))?;

    let mut segments = Vec::new();
    let mut pending_dur: Option<f64> = None;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if let Some(rest) = line.strip_prefix("#EXTINF:") {
            let num = rest.split(',').next().unwrap_or("0").trim();
            pending_dur = num.parse::<f64>().ok();
        } else if !line.is_empty() && !line.starts_with('#') {
            let size_bytes = fs::metadata(seg_dir.join(line))
                .map(|m| m.len())
                .unwrap_or(0);
            segments.push(HlsSegment {
                index: segments.len(),
                file: format!("{rel_dir}/{line}"),
                duration_secs: pending_dur.take().unwrap_or(0.0),
                size_bytes,
            });
        }
    }

    Ok(segments)
}

fn summarize_chunks(
    chunks: &[HlsSegment],
    max_allowed_bytes: u64,
    oversized: &mut Vec<String>,
) -> (u64, u64) {
    let mut total = 0u64;
    let mut max_seen = 0u64;
    for ch in chunks {
        total += ch.size_bytes;
        if ch.size_bytes > max_seen {
            max_seen = ch.size_bytes;
        }
        if ch.size_bytes > max_allowed_bytes {
            oversized.push(ch.file.clone());
        }
    }
    (total, max_seen)
}

pub fn build_subtitle_playlist(vtt_filename: &str, duration_secs: f64) -> String {
    let target = duration_secs.ceil().max(1.0) as u64;
    format!(
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:{target}\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:{duration_secs:.3},\n{vtt_filename}\n#EXT-X-ENDLIST\n"
    )
}

pub fn build_master_playlist(
    videos: &[HlsVideoRendition],
    audios: &[HlsAudioRendition],
    subs: &[HlsSubtitleTrack],
) -> String {
    let mut out = String::from("#EXTM3U\n#EXT-X-VERSION:4\n#EXT-X-INDEPENDENT-SEGMENTS\n\n");

    let has_audio = !audios.is_empty();
    let has_subs = !subs.is_empty();

    if has_audio {
        let any_default = audios.iter().any(|a| a.default);
        for (i, a) in audios.iter().enumerate() {
            let is_def = if any_default { a.default } else { i == 0 };
            let name = escape_m3u8_attr(&a.name);
            out.push_str(&format!(
                "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"audio\",LANGUAGE=\"{}\",NAME=\"{name}\",DEFAULT={},AUTOSELECT=YES,URI=\"{}\"\n",
                a.language,
                if is_def { "YES" } else { "NO" },
                a.playlist
            ));
        }
        out.push('\n');
    }

    if has_subs {
        for s in subs {
            let name = escape_m3u8_attr(&s.name);
            out.push_str(&format!(
                "#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",LANGUAGE=\"{}\",NAME=\"{name}\",DEFAULT={},AUTOSELECT={},FORCED={},URI=\"{}\"\n",
                s.language,
                if s.default { "YES" } else { "NO" },
                if s.default { "YES" } else { "NO" },
                if s.forced { "YES" } else { "NO" },
                s.playlist
            ));
        }
        out.push('\n');
    }

    for v in videos {
        let audio_bw = if has_audio { 192_000 } else { 0 };
        let bw = v.bandwidth + audio_bw;
        let mut attrs = format!("BANDWIDTH={bw},RESOLUTION={}x{}", v.width, v.height);
        if has_audio {
            attrs.push_str(",AUDIO=\"audio\"");
        }
        if has_subs {
            attrs.push_str(",SUBTITLES=\"subs\"");
        }
        out.push_str(&format!("#EXT-X-STREAM-INF:{attrs}\n{}\n", v.playlist));
    }

    out
}

fn escape_m3u8_attr(raw: &str) -> String {
    raw.replace('"', "'")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_fallback_segment_steps() {
        assert_eq!(segment_fallback_steps(10), vec![10, 5, 2]);
        assert_eq!(segment_fallback_steps(5), vec![5, 2]);
        assert_eq!(segment_fallback_steps(2), vec![2]);
    }

    #[test]
    fn builds_valid_master_playlist() {
        let videos = vec![HlsVideoRendition {
            name: "720p".into(),
            width: 1280,
            height: 720,
            bandwidth: 2_500_000,
            segment_secs: 10,
            playlist: "video/720p/playlist.m3u8".into(),
            chunk_count: 6,
            total_bytes: 1000,
            max_chunk_bytes: 200,
            chunks: vec![],
        }];
        let audios = vec![HlsAudioRendition {
            id: "01_hin".into(),
            language: "hin".into(),
            name: "Hindi".into(),
            default: true,
            codec: "aac".into(),
            transcoded_to_aac: false,
            playlist: "audio/01_hin/playlist.m3u8".into(),
            chunk_count: 6,
            total_bytes: 100,
            max_chunk_bytes: 20,
            chunks: vec![],
        }];
        let subs = vec![HlsSubtitleTrack {
            id: "01_eng".into(),
            language: "eng".into(),
            name: "English".into(),
            default: false,
            forced: false,
            file: "subs/01_eng.vtt".into(),
            playlist: "subs/01_eng.m3u8".into(),
            size_bytes: 50,
        }];

        let m3u8 = build_master_playlist(&videos, &audios, &subs);
        assert!(m3u8.contains("#EXTM3U"));
        assert!(m3u8.contains("TYPE=AUDIO"));
        assert!(m3u8.contains("TYPE=SUBTITLES"));
        assert!(m3u8.contains("RESOLUTION=1280x720"));
        assert!(m3u8.contains("video/720p/playlist.m3u8"));
    }

    #[test]
    fn builds_valid_subtitle_playlist() {
        let p = build_subtitle_playlist("01_eng.vtt", 60.2);
        assert!(p.contains("#EXT-X-TARGETDURATION:61"));
        assert!(p.contains("#EXTINF:60.200,"));
        assert!(p.contains("01_eng.vtt"));
        assert!(p.contains("#EXT-X-ENDLIST"));
    }
}
