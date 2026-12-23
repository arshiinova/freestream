use crate::extract::ExtractionManifest;
use crate::probe::{probe_media, resolve_tool};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncoderKind {
    Nvenc,
    Qsv,
    Amf,
    Libx264,
}

impl EncoderKind {
    pub fn ffmpeg_name(self) -> &'static str {
        match self {
            EncoderKind::Nvenc => "h264_nvenc",
            EncoderKind::Qsv => "h264_qsv",
            EncoderKind::Amf => "h264_amf",
            EncoderKind::Libx264 => "libx264",
        }
    }

    pub fn parse_preference(raw: &str) -> Result<Option<Self>, String> {
        match raw.to_ascii_lowercase().as_str() {
            "auto" => Ok(None),
            "nvenc" | "h264_nvenc" => Ok(Some(EncoderKind::Nvenc)),
            "qsv" | "h264_qsv" => Ok(Some(EncoderKind::Qsv)),
            "amf" | "h264_amf" => Ok(Some(EncoderKind::Amf)),
            "cpu" | "x264" | "libx264" => Ok(Some(EncoderKind::Libx264)),
            other => Err(format!(
                "Unknown encoder '{other}'. Use: auto, nvenc, qsv, amf, cpu"
            )),
        }
    }
}

#[derive(Debug, Clone)]
pub struct QualityPreset {
    pub name: &'static str,
    pub height: u32,
    pub min_source_width: u32,
    pub bitrate_kbps: u32,
    pub maxrate_kbps: u32,
    pub bufsize_kbps: u32,
}

pub fn preset_by_name(name: &str) -> Result<QualityPreset, String> {
    match name.trim().to_ascii_lowercase().as_str() {
        "2160p" | "4k" => Ok(QualityPreset {
            name: "2160p",
            height: 2160,
            min_source_width: 3840,
            bitrate_kbps: 14_000,
            maxrate_kbps: 18_000,
            bufsize_kbps: 36_000,
        }),
        "1440p" | "2k" => Ok(QualityPreset {
            name: "1440p",
            height: 1440,
            min_source_width: 2560,
            bitrate_kbps: 8_000,
            maxrate_kbps: 11_000,
            bufsize_kbps: 22_000,
        }),
        "1080p" => Ok(QualityPreset {
            name: "1080p",
            height: 1080,
            min_source_width: 1920,
            bitrate_kbps: 4_500,
            maxrate_kbps: 6_000,
            bufsize_kbps: 12_000,
        }),
        "720p" => Ok(QualityPreset {
            name: "720p",
            height: 720,
            min_source_width: 1280,
            bitrate_kbps: 2_500,
            maxrate_kbps: 3_500,
            bufsize_kbps: 7_000,
        }),
        "480p" => Ok(QualityPreset {
            name: "480p",
            height: 480,
            min_source_width: 854,
            bitrate_kbps: 1_200,
            maxrate_kbps: 1_800,
            bufsize_kbps: 3_600,
        }),
        "360p" => Ok(QualityPreset {
            name: "360p",
            height: 360,
            min_source_width: 0,
            bitrate_kbps: 700,
            maxrate_kbps: 1_000,
            bufsize_kbps: 2_000,
        }),
        other => Err(format!(
            "Unknown quality '{other}'. Supported: auto, 2160p/4k, 1440p/2k, 1080p, 720p, 480p, 360p"
        )),
    }
}

/// Automatically picks every quality <= source resolution (including ultrawide 4K/8K via width check).
/// Caps at 2160p for H.264 compatibility (8K exceeds H.264 hardware encoder width limits).
pub fn auto_qualities_for_source(src_width: u32, src_height: u32) -> Vec<QualityPreset> {
    let all = ["2160p", "1440p", "1080p", "720p", "480p", "360p"];
    let mut selected = Vec::new();
    for name in all {
        let p = preset_by_name(name).unwrap();
        let fits_height = src_height == 0 || src_height >= p.height;
        let fits_width = src_width > 0 && src_width >= p.min_source_width;
        if fits_height || fits_width {
            selected.push(p);
        }
    }
    if selected.is_empty() {
        selected.push(preset_by_name("360p").unwrap());
    }
    selected
}

/// Picks the largest aligned segment duration (10s -> 5s -> 2s) keeping peak chunk size under `max_chunk_mb`.
pub fn recommended_segment_secs(base_seg: u32, maxrate_kbps: u32, max_chunk_mb: f64) -> u32 {
    let max_bytes = max_chunk_mb * 1024.0 * 1024.0;
    // Leave 10% container/spike headroom so real chunks stay safely under the cap.
    let safe_bytes = max_bytes * 0.90;
    let bytes_per_sec = (maxrate_kbps as f64 * 1000.0) / 8.0;

    let candidates: Vec<u32> = if base_seg >= 10 {
        vec![base_seg, 5, 2]
    } else if base_seg >= 5 {
        vec![base_seg, 2]
    } else {
        vec![base_seg.max(1)]
    };

    for seg in candidates {
        if bytes_per_sec * (seg as f64) <= safe_bytes {
            return seg;
        }
    }
    2
}

fn default_seg_field() -> u32 {
    10
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QualitiesManifest {
    pub version: u32,
    pub source_video: String,
    pub encoder: String,
    pub segment_secs: u32,
    pub duration_limit_secs: Option<f64>,
    pub fps: f64,
    pub qualities: Vec<EncodedQuality>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EncodedQuality {
    pub name: String,
    pub file: String,
    pub width: u32,
    pub height: u32,
    pub bitrate_bps: u64,
    pub maxrate_bps: u64,
    #[serde(default = "default_seg_field")]
    pub segment_secs: u32,
    pub duration_secs: f64,
    pub size_bytes: u64,
}

pub struct EncodeOptions {
    pub extracted_dir: PathBuf,
    pub out_dir: PathBuf,
    pub qualities: Vec<QualityPreset>,
    pub auto_qualities: bool,
    pub segment_secs: u32,
    pub max_chunk_mb: f64,
    pub encoder_pref: Option<EncoderKind>,
    pub duration_limit_secs: Option<f64>,
    pub skip_existing: bool,
}

pub fn encode_qualities(opts: &EncodeOptions) -> Result<QualitiesManifest, String> {
    let tracks_path = opts.extracted_dir.join("tracks.json");
    let raw = fs::read_to_string(&tracks_path)
        .map_err(|e| format!("Failed to read {}: {e}", tracks_path.display()))?;
    let tracks: ExtractionManifest = serde_json::from_str(&raw)
        .map_err(|e| format!("Failed to parse {}: {e}", tracks_path.display()))?;

    let video_meta = tracks
        .video
        .ok_or_else(|| "No video track listed in tracks.json".to_string())?;
    let input_video = opts.extracted_dir.join(&video_meta.file);
    if !input_video.is_file() {
        return Err(format!("Source video not found: {}", input_video.display()));
    }

    let probed = probe_media(&input_video)?;
    let src_video = probed
        .videos
        .first()
        .ok_or_else(|| "No video stream found in extracted video file".to_string())?;

    let encoder = match opts.encoder_pref {
        Some(kind) => {
            if !probe_encoder(kind) {
                return Err(format!(
                    "Requested encoder '{}' is not working on this system.",
                    kind.ffmpeg_name()
                ));
            }
            kind
        }
        None => detect_encoder(),
    };

    let preset_list = if opts.auto_qualities {
        if src_video.width >= 7680 || src_video.height >= 4320 {
            println!("Note: 8K source detected; capping H.264 ladder at 4K (2160p) for encoder/device compatibility.");
        }
        auto_qualities_for_source(src_video.width, src_video.height)
    } else {
        opts.qualities.clone()
    };

    // Estimate source bitrate so we don't inflate compressed sources.
    let source_bitrate_kbps = if let Some(b) = src_video.bit_rate {
        (b / 1000) as u32
    } else if probed.duration_secs > 1.0 && probed.size_bytes > 0 {
        ((probed.size_bytes as f64 * 8.0) / probed.duration_secs / 1000.0) as u32
    } else {
        0
    };

    fs::create_dir_all(&opts.out_dir)
        .map_err(|e| format!("Failed to create {}: {e}", opts.out_dir.display()))?;

    println!(
        "Source: {}x{} ({}, {:.3} fps, ~{} kbps) | Encoder: {} | Base seg: {}s | Max chunk: {:.1} MB",
        src_video.width,
        src_video.height,
        src_video.codec,
        src_video.fps,
        source_bitrate_kbps,
        encoder.ffmpeg_name(),
        opts.segment_secs,
        opts.max_chunk_mb
    );
    if let Some(lim) = opts.duration_limit_secs {
        println!("Test slice limit: first {lim:.1}s");
    }

    let mut encoded = Vec::new();
    for preset in &preset_list {
        let fits_source = (src_video.height > 0 && src_video.height >= preset.height)
            || (src_video.width > 0 && src_video.width >= preset.min_source_width);
        if !fits_source && preset_list.len() > 1 {
            println!(
                "  [SKIP] {} (source {}x{} is smaller)",
                preset.name, src_video.width, src_video.height
            );
            continue;
        }

        // Prevent bitrate bloat while respecting preset minimums.
        let mut eff_bitrate = preset.bitrate_kbps;
        let mut eff_maxrate = preset.maxrate_kbps;
        if source_bitrate_kbps > 300 {
            let cap = ((source_bitrate_kbps as f64) * 1.15).round() as u32;
            if cap < eff_bitrate {
                eff_bitrate = cap.max(400);
                eff_maxrate = ((eff_bitrate as f64) * 1.35).round() as u32;
            }
        }
        let eff_bufsize = eff_maxrate * 2;
        let seg_secs = recommended_segment_secs(opts.segment_secs, eff_maxrate, opts.max_chunk_mb);
        let gop = ((src_video.fps * seg_secs as f64).round() as u32).max(1);

        let filename = format!("{}.mp4", preset.name);
        let out_path = opts.out_dir.join(&filename);
        let target_height = if src_video.height > 0 {
            preset.height.min(src_video.height)
        } else {
            preset.height
        };
        // Ensure even height for H.264.
        let target_height = target_height - (target_height % 2);

        if opts.skip_existing && out_path.is_file() {
            println!("  [REUSE] {} (already exists, seg={}s)", filename, seg_secs);
        } else {
            let note = if seg_secs < opts.segment_secs {
                format!(" [auto-shrunk seg {}s -> {}s to stay <= {:.0} MB]", opts.segment_secs, seg_secs, opts.max_chunk_mb)
            } else {
                String::new()
            };
            println!(
                "  [ENCODE] {} (h={}p, target={}k, max={}k, seg={}s){}...",
                preset.name, target_height, eff_bitrate, eff_maxrate, seg_secs, note
            );
            let run_preset = QualityPreset {
                name: preset.name,
                height: target_height,
                min_source_width: preset.min_source_width,
                bitrate_kbps: eff_bitrate,
                maxrate_kbps: eff_maxrate,
                bufsize_kbps: eff_bufsize,
            };
            run_ffmpeg_encode(
                &input_video,
                &out_path,
                &run_preset,
                encoder,
                seg_secs,
                gop,
                opts.duration_limit_secs,
            )?;
        }

        let out_probe = probe_media(&out_path)?;
        let out_v = out_probe
            .videos
            .first()
            .ok_or_else(|| format!("Encoded file has no video stream: {}", out_path.display()))?;
        let size_bytes = fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0);

        encoded.push(EncodedQuality {
            name: preset.name.to_string(),
            file: filename,
            width: out_v.width,
            height: out_v.height,
            bitrate_bps: eff_bitrate as u64 * 1000,
            maxrate_bps: eff_maxrate as u64 * 1000,
            segment_secs: seg_secs,
            duration_secs: out_probe.duration_secs,
            size_bytes,
        });
    }

    if encoded.is_empty() {
        return Err("No qualities were encoded.".to_string());
    }

    let manifest = QualitiesManifest {
        version: 1,
        source_video: video_meta.file,
        encoder: encoder.ffmpeg_name().to_string(),
        segment_secs: opts.segment_secs,
        duration_limit_secs: opts.duration_limit_secs,
        fps: src_video.fps,
        qualities: encoded,
    };

    let manifest_path = opts.out_dir.join("qualities.json");
    let json = serde_json::to_string_pretty(&manifest)
        .map_err(|e| format!("Failed to serialize qualities.json: {e}"))?;
    fs::write(&manifest_path, json)
        .map_err(|e| format!("Failed to write {}: {e}", manifest_path.display()))?;

    Ok(manifest)
}

fn run_ffmpeg_encode(
    input: &Path,
    output: &Path,
    preset: &QualityPreset,
    encoder: EncoderKind,
    seg_secs: u32,
    gop: u32,
    duration_limit_secs: Option<f64>,
) -> Result<(), String> {
    let ffmpeg = resolve_tool("ffmpeg");
    let mut cmd = Command::new(&ffmpeg);
    cmd.args(["-y", "-hide_banner", "-loglevel", "error", "-stats"])
        .arg("-i")
        .arg(input);

    if let Some(lim) = duration_limit_secs {
        cmd.args(["-t", &format!("{lim:.3}")]);
    }

    let pix_fmt = match encoder {
        EncoderKind::Qsv => "nv12",
        _ => "yuv420p",
    };
    let vf = format!("scale=-2:{},format={pix_fmt}", preset.height);
    let keyframe_expr = format!("expr:gte(t,n_forced*{seg_secs})");
    let gop_str = gop.to_string();
    let bitrate_str = format!("{}k", preset.bitrate_kbps);
    let maxrate_str = format!("{}k", preset.maxrate_kbps);
    let bufsize_str = format!("{}k", preset.bufsize_kbps);

    cmd.args(["-an", "-sn", "-dn", "-vf", &vf]);
    cmd.args(["-c:v", encoder.ffmpeg_name()]);

    match encoder {
        EncoderKind::Qsv => {
            cmd.args([
                "-preset", "veryfast",
                "-forced_idr", "1",
                "-look_ahead", "0",
                "-g", &gop_str,
                "-keyint_min", &gop_str,
                "-b:v", &bitrate_str,
                "-maxrate", &maxrate_str,
                "-bufsize", &bufsize_str,
                "-profile:v", "high",
            ]);
        }
        EncoderKind::Nvenc => {
            cmd.args([
                "-preset", "p4",
                "-rc", "vbr",
                "-forced-idr", "1",
                "-no-scenecut", "1",
                "-g", &gop_str,
                "-keyint_min", &gop_str,
                "-b:v", &bitrate_str,
                "-maxrate", &maxrate_str,
                "-bufsize", &bufsize_str,
                "-profile:v", "high",
            ]);
        }
        EncoderKind::Amf => {
            cmd.args([
                "-quality", "speed",
                "-g", &gop_str,
                "-b:v", &bitrate_str,
                "-maxrate", &maxrate_str,
                "-bufsize", &bufsize_str,
                "-profile:v", "high",
            ]);
        }
        EncoderKind::Libx264 => {
            cmd.args([
                "-preset", "veryfast",
                "-sc_threshold", "0",
                "-g", &gop_str,
                "-keyint_min", &gop_str,
                "-b:v", &bitrate_str,
                "-maxrate", &maxrate_str,
                "-bufsize", &bufsize_str,
                "-profile:v", "high",
            ]);
        }
    }

    cmd.args(["-force_key_frames", &keyframe_expr, "-movflags", "+faststart"])
        .arg(output);

    let status = cmd
        .status()
        .map_err(|e| format!("Failed to run ffmpeg for {}: {e}", preset.name))?;
    if !status.success() {
        return Err(format!(
            "ffmpeg encode failed for {} with {}",
            preset.name, status
        ));
    }

    Ok(())
}

pub fn detect_encoder() -> EncoderKind {
    for candidate in [EncoderKind::Nvenc, EncoderKind::Qsv, EncoderKind::Amf] {
        if probe_encoder(candidate) {
            return candidate;
        }
    }
    EncoderKind::Libx264
}

fn probe_encoder(kind: EncoderKind) -> bool {
    let ffmpeg = resolve_tool("ffmpeg");
    let status = Command::new(&ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=1:size=320x240:rate=24",
            "-frames:v",
            "2",
            "-c:v",
            kind.ffmpeg_name(),
            "-f",
            "null",
            "-",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    matches!(status, Ok(s) if s.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_encoder_preferences() {
        assert_eq!(EncoderKind::parse_preference("auto").unwrap(), None);
        assert_eq!(
            EncoderKind::parse_preference("qsv").unwrap(),
            Some(EncoderKind::Qsv)
        );
        assert_eq!(
            EncoderKind::parse_preference("cpu").unwrap(),
            Some(EncoderKind::Libx264)
        );
        assert!(EncoderKind::parse_preference("bogus").is_err());
    }

    #[test]
    fn auto_picks_all_qualities_including_ultrawide_4k_and_8k() {
        let names_4k_wide: Vec<_> = auto_qualities_for_source(3840, 1608)
            .into_iter()
            .map(|p| p.name)
            .collect();
        assert_eq!(
            names_4k_wide,
            vec!["2160p", "1440p", "1080p", "720p", "480p", "360p"]
        );

        let names_8k: Vec<_> = auto_qualities_for_source(7680, 4320)
            .into_iter()
            .map(|p| p.name)
            .collect();
        assert_eq!(
            names_8k,
            vec!["2160p", "1440p", "1080p", "720p", "480p", "360p"]
        );

        let names_720p: Vec<_> = auto_qualities_for_source(1280, 720)
            .into_iter()
            .map(|p| p.name)
            .collect();
        assert_eq!(names_720p, vec!["720p", "480p", "360p"]);
    }

    #[test]
    fn shrinks_segment_duration_when_bitrate_exceeds_18mb_per_10s() {
        assert_eq!(recommended_segment_secs(10, 6_000, 18.0), 10); // ~7.5 MB
        assert_eq!(recommended_segment_secs(10, 18_000, 18.0), 5); // ~22.5 MB -> 5s (~11.2 MB)
        assert_eq!(recommended_segment_secs(10, 40_000, 18.0), 2); // ~50 MB -> 2s (~10 MB)
    }
}
