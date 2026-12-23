use crate::probe::{resolve_tool, sanitize_slug, MediaInfo};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractionManifest {
    pub version: u32,
    pub source_file: String,
    pub format_name: String,
    pub duration_secs: f64,
    pub source_size_bytes: u64,
    pub video: Option<ExtractedVideo>,
    pub audio: Vec<ExtractedAudio>,
    pub subtitles: Vec<ExtractedSubtitle>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractedVideo {
    pub stream_index: usize,
    pub codec: String,
    pub width: u32,
    pub height: u32,
    pub file: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractedAudio {
    pub stream_index: usize,
    pub language: String,
    pub title: Option<String>,
    pub codec: String,
    pub channels: Option<u32>,
    pub sample_rate: Option<u32>,
    pub bit_rate: Option<u64>,
    pub default: bool,
    pub file: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractedSubtitle {
    pub stream_index: usize,
    pub language: String,
    pub title: Option<String>,
    pub source_codec: String,
    pub output_format: String,
    pub is_bitmap: bool,
    pub default: bool,
    pub forced: bool,
    pub file: String,
    pub size_bytes: u64,
}

struct PlannedOutput {
    rel_path: String,
    abs_path: PathBuf,
}

pub fn extract_tracks(
    input: &Path,
    out_dir: &Path,
    media: &MediaInfo,
) -> Result<ExtractionManifest, String> {
    let video_dir = out_dir.join("video");
    let audio_dir = out_dir.join("audio");
    let subs_dir = out_dir.join("subs");

    fs::create_dir_all(&video_dir)
        .map_err(|e| format!("Failed to create {}: {e}", video_dir.display()))?;
    fs::create_dir_all(&audio_dir)
        .map_err(|e| format!("Failed to create {}: {e}", audio_dir.display()))?;
    fs::create_dir_all(&subs_dir)
        .map_err(|e| format!("Failed to create {}: {e}", subs_dir.display()))?;

    let ffmpeg = resolve_tool("ffmpeg");
    let mut cmd = Command::new(&ffmpeg);
    cmd.args(["-y", "-hide_banner", "-loglevel", "error", "-stats"])
        .arg("-i")
        .arg(input);

    // Pick the default video stream, falling back to the first one.
    let chosen_video = media
        .videos
        .iter()
        .find(|v| v.default)
        .or_else(|| media.videos.first());

    let planned_video = chosen_video.map(|v| {
        let ext = video_container_ext(&v.codec);
        let rel = format!("video/video.{ext}");
        let abs = out_dir.join(&rel);
        cmd.args([
            "-map",
            &format!("0:{}", v.stream_index),
            "-an",
            "-sn",
            "-dn",
            "-c:v",
            "copy",
        ]);
        if ext == "mp4" {
            cmd.args(["-movflags", "+faststart"]);
        }
        cmd.arg(&abs);
        (v, PlannedOutput { rel_path: rel, abs_path: abs })
    });

    // Extract every audio track with stream copy (zero quality loss).
    let mut planned_audios = Vec::with_capacity(media.audios.len());
    for (idx, a) in media.audios.iter().enumerate() {
        let ext = audio_container_ext(&a.codec);
        let label = track_label(idx, &a.language, a.title.as_deref());
        let rel = format!("audio/{label}.{ext}");
        let abs = out_dir.join(&rel);
        cmd.args([
            "-map",
            &format!("0:{}", a.stream_index),
            "-vn",
            "-sn",
            "-dn",
            "-c:a",
            "copy",
        ]);
        cmd.arg(&abs);
        planned_audios.push((a, PlannedOutput { rel_path: rel, abs_path: abs }));
    }

    // Extract text subtitles as WebVTT (.vtt); keep bitmap subtitles in .mks.
    let mut planned_subs = Vec::with_capacity(media.subtitles.len());
    for (idx, s) in media.subtitles.iter().enumerate() {
        let label = track_label(idx, &s.language, s.title.as_deref());
        let forced_suffix = if s.forced { "_forced" } else { "" };
        let (ext, out_format, codec_arg) = if s.is_bitmap {
            ("mks", "mks_bitmap", "copy")
        } else {
            ("vtt", "webvtt", "webvtt")
        };
        let rel = format!("subs/{label}{forced_suffix}.{ext}");
        let abs = out_dir.join(&rel);
        cmd.args([
            "-map",
            &format!("0:{}", s.stream_index),
            "-vn",
            "-an",
            "-dn",
            "-c:s",
            codec_arg,
        ]);
        cmd.arg(&abs);
        planned_subs.push((
            s,
            out_format,
            PlannedOutput {
                rel_path: rel,
                abs_path: abs,
            },
        ));
    }

    if planned_video.is_none() && planned_audios.is_empty() && planned_subs.is_empty() {
        return Err("No video, audio, or subtitle streams found in input file.".to_string());
    }

    // Single-pass ffmpeg execution reads the input file only once.
    let status = cmd
        .status()
        .map_err(|e| format!("Failed to run ffmpeg (is it installed and in PATH?): {e}"))?;

    if !status.success() {
        return Err(format!("ffmpeg failed with exit code: {status}"));
    }

    let video = planned_video.map(|(v, out)| ExtractedVideo {
        stream_index: v.stream_index,
        codec: v.codec.clone(),
        width: v.width,
        height: v.height,
        file: out.rel_path,
        size_bytes: file_size(&out.abs_path),
    });

    let audio = planned_audios
        .into_iter()
        .map(|(a, out)| ExtractedAudio {
            stream_index: a.stream_index,
            language: a.language.clone(),
            title: a.title.clone(),
            codec: a.codec.clone(),
            channels: a.channels,
            sample_rate: a.sample_rate,
            bit_rate: a.bit_rate,
            default: a.default,
            file: out.rel_path,
            size_bytes: file_size(&out.abs_path),
        })
        .collect();

    let subtitles = planned_subs
        .into_iter()
        .map(|(s, out_format, out)| ExtractedSubtitle {
            stream_index: s.stream_index,
            language: s.language.clone(),
            title: s.title.clone(),
            source_codec: s.codec.clone(),
            output_format: out_format.to_string(),
            is_bitmap: s.is_bitmap,
            default: s.default,
            forced: s.forced,
            file: out.rel_path,
            size_bytes: file_size(&out.abs_path),
        })
        .collect();

    let manifest = ExtractionManifest {
        version: 1,
        source_file: input
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| input.to_string_lossy().to_string()),
        format_name: media.format_name.clone(),
        duration_secs: media.duration_secs,
        source_size_bytes: media.size_bytes,
        video,
        audio,
        subtitles,
    };

    let manifest_path = out_dir.join("tracks.json");
    let json = serde_json::to_string_pretty(&manifest)
        .map_err(|e| format!("Failed to serialize tracks.json: {e}"))?;
    fs::write(&manifest_path, json)
        .map_err(|e| format!("Failed to write {}: {e}", manifest_path.display()))?;

    Ok(manifest)
}

pub fn video_container_ext(codec: &str) -> &'static str {
    match codec.to_ascii_lowercase().as_str() {
        "h264" | "hevc" | "av1" => "mp4",
        _ => "mkv",
    }
}

pub fn audio_container_ext(codec: &str) -> &'static str {
    match codec.to_ascii_lowercase().as_str() {
        "aac" => "m4a",
        "mp3" => "mp3",
        "opus" => "opus",
        "vorbis" => "ogg",
        "flac" => "flac",
        "ac3" => "ac3",
        "eac3" => "eac3",
        _ => "mka",
    }
}

fn track_label(idx: usize, language: &str, title: Option<&str>) -> String {
    let base = format!("{:02}_{}", idx + 1, language);
    match title {
        Some(t) => {
            let slug = sanitize_slug(t);
            if slug.is_empty() || slug == language {
                base
            } else {
                let short: String = slug.chars().take(32).collect();
                format!("{base}_{}", short.trim_end_matches('_'))
            }
        }
        None => base,
    }
}

fn file_size(path: &Path) -> u64 {
    fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_safe_containers() {
        assert_eq!(video_container_ext("h264"), "mp4");
        assert_eq!(video_container_ext("vp9"), "mkv");
        assert_eq!(audio_container_ext("aac"), "m4a");
        assert_eq!(audio_container_ext("opus"), "opus");
        assert_eq!(audio_container_ext("dts"), "mka");
    }

    #[test]
    fn formats_unique_track_labels() {
        assert_eq!(track_label(0, "hin", Some("Hindi 5.1")), "01_hin_hindi_5_1");
        assert_eq!(track_label(1, "eng", Some("eng")), "02_eng");
        assert_eq!(track_label(2, "und", None), "03_und");
    }
}
