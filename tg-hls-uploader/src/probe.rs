use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Deserialize)]
pub struct FfprobeOutput {
    #[serde(default)]
    pub format: FfprobeFormat,
    #[serde(default)]
    pub streams: Vec<FfprobeStream>,
}

#[derive(Debug, Default, Deserialize)]
pub struct FfprobeFormat {
    pub duration: Option<String>,
    pub size: Option<String>,
    pub format_name: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct FfprobeStream {
    pub index: usize,
    pub codec_type: Option<String>,
    pub codec_name: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub avg_frame_rate: Option<String>,
    pub r_frame_rate: Option<String>,
    pub channels: Option<u32>,
    pub sample_rate: Option<String>,
    pub bit_rate: Option<String>,
    #[serde(default)]
    pub disposition: StreamDisposition,
    #[serde(default)]
    pub tags: HashMap<String, String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct StreamDisposition {
    #[serde(default)]
    pub default: u8,
    #[serde(default)]
    pub forced: u8,
    #[serde(default)]
    pub attached_pic: u8,
}

#[derive(Debug, Clone, Serialize)]
pub struct MediaInfo {
    pub input: String,
    pub format_name: String,
    pub duration_secs: f64,
    pub size_bytes: u64,
    pub videos: Vec<VideoTrack>,
    pub audios: Vec<AudioTrack>,
    pub subtitles: Vec<SubtitleTrack>,
}

#[derive(Debug, Clone, Serialize)]
pub struct VideoTrack {
    pub stream_index: usize,
    pub codec: String,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub bit_rate: Option<u64>,
    pub default: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct AudioTrack {
    pub stream_index: usize,
    pub codec: String,
    pub language: String,
    pub title: Option<String>,
    pub channels: Option<u32>,
    pub sample_rate: Option<u32>,
    pub bit_rate: Option<u64>,
    pub default: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct SubtitleTrack {
    pub stream_index: usize,
    pub codec: String,
    pub language: String,
    pub title: Option<String>,
    pub default: bool,
    pub forced: bool,
    pub is_bitmap: bool,
}

pub fn resolve_tool(name: &str) -> PathBuf {
    let exe_name = if cfg!(windows) && !name.ends_with(".exe") {
        format!("{name}.exe")
    } else {
        name.to_string()
    };

    if let Some(path_var) = env::var_os("PATH") {
        // Split manually and trim stray quotes so broken Windows PATH entries
        // (e.g. `C:\Program Files\nodejs"`) do not hide later directories.
        let raw = path_var.to_string_lossy();
        let sep = if cfg!(windows) { ';' } else { ':' };
        for entry in raw.split(sep) {
            let cleaned = entry.trim().trim_matches('"');
            if cleaned.is_empty() {
                continue;
            }
            let candidate = Path::new(cleaned).join(&exe_name);
            if candidate.is_file() {
                return candidate;
            }
        }
    }

    PathBuf::from(name)
}

pub fn probe_media(input: &Path) -> Result<MediaInfo, String> {
    let ffprobe = resolve_tool("ffprobe");
    let output = Command::new(&ffprobe)
        .args([
            "-v",
            "quiet",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(input)
        .output()
        .map_err(|e| format!("Failed to run ffprobe (is it installed and in PATH?): {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("ffprobe failed with {}: {}", output.status, stderr.trim()));
    }

    let parsed: FfprobeOutput = serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("Failed to parse ffprobe JSON output: {e}"))?;

    let mut videos = Vec::new();
    let mut audios = Vec::new();
    let mut subtitles = Vec::new();

    for stream in parsed.streams {
        let codec_type = stream.codec_type.as_deref().unwrap_or("");
        let codec = stream.codec_name.unwrap_or_else(|| "unknown".to_string());

        match codec_type {
            "video" => {
                // Skip embedded cover art / thumbnails so we only keep real video streams.
                if stream.disposition.attached_pic == 1 {
                    continue;
                }
                let fps = parse_fps(stream.avg_frame_rate.as_deref())
                    .or_else(|| parse_fps(stream.r_frame_rate.as_deref()))
                    .unwrap_or(24.0);
                videos.push(VideoTrack {
                    stream_index: stream.index,
                    codec,
                    width: stream.width.unwrap_or(0),
                    height: stream.height.unwrap_or(0),
                    fps,
                    bit_rate: stream.bit_rate.and_then(|s| s.parse().ok()),
                    default: stream.disposition.default == 1,
                });
            }
            "audio" => {
                audios.push(AudioTrack {
                    stream_index: stream.index,
                    codec,
                    language: get_tag_ci(&stream.tags, "language")
                        .map(|s| normalize_lang(&s))
                        .unwrap_or_else(|| "und".to_string()),
                    title: get_tag_ci(&stream.tags, "title").filter(|s| !s.trim().is_empty()),
                    channels: stream.channels,
                    sample_rate: stream.sample_rate.and_then(|s| s.parse().ok()),
                    bit_rate: stream.bit_rate.and_then(|s| s.parse().ok()),
                    default: stream.disposition.default == 1,
                });
            }
            "subtitle" => {
                let is_bitmap = is_bitmap_subtitle(&codec);
                subtitles.push(SubtitleTrack {
                    stream_index: stream.index,
                    codec,
                    language: get_tag_ci(&stream.tags, "language")
                        .map(|s| normalize_lang(&s))
                        .unwrap_or_else(|| "und".to_string()),
                    title: get_tag_ci(&stream.tags, "title").filter(|s| !s.trim().is_empty()),
                    default: stream.disposition.default == 1,
                    forced: stream.disposition.forced == 1,
                    is_bitmap,
                });
            }
            _ => {}
        }
    }

    Ok(MediaInfo {
        input: input.to_string_lossy().to_string(),
        format_name: parsed.format.format_name.unwrap_or_default(),
        duration_secs: parsed
            .format
            .duration
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.0),
        size_bytes: parsed
            .format
            .size
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0),
        videos,
        audios,
        subtitles,
    })
}

pub fn parse_fps(raw: Option<&str>) -> Option<f64> {
    let s = raw?.trim();
    if let Some((num, den)) = s.split_once('/') {
        let n: f64 = num.parse().ok()?;
        let d: f64 = den.parse().ok()?;
        if d > 0.0 && n > 0.0 {
            return Some(n / d);
        }
        return None;
    }
    let val: f64 = s.parse().ok()?;
    if val > 0.0 { Some(val) } else { None }
}

pub fn is_bitmap_subtitle(codec: &str) -> bool {
    matches!(
        codec.to_ascii_lowercase().as_str(),
        "hdmv_pgs_subtitle" | "dvd_subtitle" | "dvb_subtitle" | "xsub" | "pgssub" | "vobsub"
    )
}

fn get_tag_ci(tags: &HashMap<String, String>, key: &str) -> Option<String> {
    tags.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.clone())
}

pub fn normalize_lang(raw: &str) -> String {
    let cleaned = sanitize_slug(raw);
    if cleaned.is_empty() {
        "und".to_string()
    } else {
        cleaned
    }
}

pub fn sanitize_slug(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_underscore = false;

    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_underscore = false;
        } else if !prev_underscore && !out.is_empty() {
            out.push('_');
            prev_underscore = true;
        }
    }

    out.trim_matches('_').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_unsafe_names() {
        assert_eq!(sanitize_slug("Hindi (5.1) / Atmos!"), "hindi_5_1_atmos");
        assert_eq!(sanitize_slug("  ENG  "), "eng");
        assert_eq!(sanitize_slug("???"), "");
    }

    #[test]
    fn parses_rational_fps() {
        let fps = parse_fps(Some("24000/1001")).unwrap();
        assert!((fps - 23.976).abs() < 0.01);
        assert_eq!(parse_fps(Some("25/1")), Some(25.0));
        assert_eq!(parse_fps(Some("0/0")), None);
    }

    #[test]
    fn detects_bitmap_subtitles() {
        assert!(is_bitmap_subtitle("hdmv_pgs_subtitle"));
        assert!(is_bitmap_subtitle("dvd_subtitle"));
        assert!(!is_bitmap_subtitle("subrip"));
        assert!(!is_bitmap_subtitle("ass"));
        assert!(!is_bitmap_subtitle("webvtt"));
        assert!(!is_bitmap_subtitle("mov_text"));
    }
}
