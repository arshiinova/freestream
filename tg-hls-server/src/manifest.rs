use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

/// Unified video record served by both local-HLS and Telegram-backed modes.
#[derive(Debug, Clone)]
pub struct LoadedVideo {
    pub id: String,
    pub title: String,
    pub mode: VideoMode,
    pub duration_secs: f64,
    pub segment_secs: u32,
    pub video: Vec<VideoTrack>,
    pub audio: Vec<AudioTrack>,
    pub subs: Vec<SubTrack>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoMode {
    Local,
    Telegram,
}

impl VideoMode {
    pub fn label(&self) -> &'static str {
        match self {
            VideoMode::Local => "local",
            VideoMode::Telegram => "telegram",
        }
    }
}

#[derive(Debug, Clone)]
pub struct VideoTrack {
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub bandwidth: u64,
    pub chunks: Vec<ChunkSource>,
}

#[derive(Debug, Clone)]
pub struct AudioTrack {
    pub id: String,
    pub language: String,
    pub name: String,
    pub default: bool,
    pub chunks: Vec<ChunkSource>,
}

#[derive(Debug, Clone)]
pub struct SubTrack {
    pub id: String,
    pub language: String,
    pub name: String,
    pub default: bool,
    pub forced: bool,
    pub source: FileSource,
}

#[derive(Debug, Clone)]
pub struct ChunkSource {
    pub index: usize,
    pub duration_secs: f64,
    pub source: FileSource,
}

#[derive(Debug, Clone)]
pub enum FileSource {
    LocalPath(PathBuf),
    Telegram { bot_index: usize, file_id: String },
}

#[derive(Debug, Serialize)]
pub struct VideoSummaryDto {
    pub id: String,
    pub title: String,
    pub mode: &'static str,
    pub duration_secs: f64,
    pub qualities: Vec<String>,
    pub languages: Vec<String>,
    pub subtitle_count: usize,
    pub master_url: String,
}

impl LoadedVideo {
    pub fn to_summary(&self) -> VideoSummaryDto {
        let mut languages: Vec<String> = self.audio.iter().map(|a| a.language.clone()).collect();
        languages.sort();
        languages.dedup();
        VideoSummaryDto {
            id: self.id.clone(),
            title: self.title.clone(),
            mode: self.mode.label(),
            duration_secs: self.duration_secs,
            qualities: self.video.iter().map(|v| v.name.clone()).collect(),
            languages,
            subtitle_count: self.subs.len(),
            master_url: format!("/stream/{}/master.m3u8", self.id),
        }
    }

    pub fn render_master_m3u8(&self) -> String {
        let mut out = String::from("#EXTM3U\n#EXT-X-VERSION:4\n#EXT-X-INDEPENDENT-SEGMENTS\n\n");
        let has_audio = !self.audio.is_empty();
        let has_subs = !self.subs.is_empty();

        if has_audio {
            let any_default = self.audio.iter().any(|a| a.default);
            for (i, a) in self.audio.iter().enumerate() {
                let is_def = if any_default { a.default } else { i == 0 };
                let name = escape_attr(&a.name);
                out.push_str(&format!(
                    "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"audio\",LANGUAGE=\"{}\",NAME=\"{name}\",DEFAULT={},AUTOSELECT=YES,URI=\"audio/{}/playlist.m3u8\"\n",
                    a.language,
                    if is_def { "YES" } else { "NO" },
                    a.id
                ));
            }
            out.push('\n');
        }

        if has_subs {
            for s in &self.subs {
                let name = escape_attr(&s.name);
                out.push_str(&format!(
                    "#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",LANGUAGE=\"{}\",NAME=\"{name}\",DEFAULT={},AUTOSELECT={},FORCED={},URI=\"subs/{}.m3u8\"\n",
                    s.language,
                    if s.default { "YES" } else { "NO" },
                    if s.default { "YES" } else { "NO" },
                    if s.forced { "YES" } else { "NO" },
                    s.id
                ));
            }
            out.push('\n');
        }

        for v in &self.video {
            let audio_bw = if has_audio { 192_000 } else { 0 };
            let mut attrs = format!(
                "BANDWIDTH={},RESOLUTION={}x{}",
                v.bandwidth + audio_bw,
                v.width,
                v.height
            );
            if has_audio {
                attrs.push_str(",AUDIO=\"audio\"");
            }
            if has_subs {
                attrs.push_str(",SUBTITLES=\"subs\"");
            }
            out.push_str(&format!(
                "#EXT-X-STREAM-INF:{attrs}\nvideo/{}/playlist.m3u8\n",
                v.name
            ));
        }

        out
    }

    pub fn render_chunk_playlist(&self, kind: &str, track_id: &str, chunks: &[ChunkSource]) -> String {
        let target = chunks
            .iter()
            .map(|c| c.duration_secs.ceil() as u64)
            .max()
            .unwrap_or(self.segment_secs as u64)
            .max(1);

        let mut out = format!(
            "#EXTM3U\n#EXT-X-VERSION:4\n#EXT-X-TARGETDURATION:{target}\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-INDEPENDENT-SEGMENTS\n"
        );
        for c in chunks {
            out.push_str(&format!(
                "#EXTINF:{:.6},\n/stream/{}/chunk/{kind}/{track_id}/{}.ts\n",
                c.duration_secs, self.id, c.index
            ));
        }
        out.push_str("#EXT-X-ENDLIST\n");
        out
    }

    pub fn render_subtitle_playlist(&self, sub_id: &str) -> String {
        let target = self.duration_secs.ceil().max(1.0) as u64;
        format!(
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:{target}\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:{:.3},\n{sub_id}.vtt\n#EXT-X-ENDLIST\n",
            self.duration_secs.max(1.0)
        )
    }
}

fn escape_attr(raw: &str) -> String {
    raw.replace('"', "'")
}

// --- JSON schemas emitted by tg-hls-uploader ---

#[derive(Debug, Deserialize)]
struct LocalHlsManifest {
    source_file: String,
    segment_secs: u32,
    duration_secs: f64,
    video: Vec<LocalVideoRendition>,
    audio: Vec<LocalAudioRendition>,
    subtitles: Vec<LocalSubtitleTrack>,
}

#[derive(Debug, Deserialize)]
struct LocalVideoRendition {
    name: String,
    width: u32,
    height: u32,
    bandwidth: u64,
    chunks: Vec<LocalSegment>,
}

#[derive(Debug, Deserialize)]
struct LocalAudioRendition {
    id: String,
    language: String,
    name: String,
    default: bool,
    chunks: Vec<LocalSegment>,
}

#[derive(Debug, Deserialize)]
struct LocalSubtitleTrack {
    id: String,
    language: String,
    name: String,
    default: bool,
    forced: bool,
    file: String,
}

#[derive(Debug, Deserialize)]
struct LocalSegment {
    index: usize,
    file: String,
    duration_secs: f64,
}

#[derive(Debug, Deserialize)]
struct TgManifest {
    id: String,
    title: String,
    duration_secs: f64,
    segment_secs: u32,
    video: Vec<TgVideoRendition>,
    audio: Vec<TgAudioRendition>,
    subs: Vec<TgSubtitleRef>,
}

#[derive(Debug, Deserialize)]
struct TgVideoRendition {
    name: String,
    width: u32,
    height: u32,
    bandwidth: u64,
    chunks: Vec<TgChunkRef>,
}

#[derive(Debug, Deserialize)]
struct TgAudioRendition {
    id: String,
    language: String,
    name: String,
    default: bool,
    chunks: Vec<TgChunkRef>,
}

#[derive(Debug, Deserialize)]
struct TgSubtitleRef {
    id: String,
    language: String,
    name: String,
    default: bool,
    forced: bool,
    b: usize,
    fid: String,
}

#[derive(Debug, Deserialize)]
struct TgChunkRef {
    i: usize,
    d: f64,
    b: usize,
    fid: String,
}

pub fn load_local_hls_dir(dir: &Path, skip_subs: &HashSet<String>) -> Result<LoadedVideo, String> {
    let manifest_path = dir.join("hls_manifest.json");
    let raw = fs::read_to_string(&manifest_path)
        .map_err(|e| format!("Failed to read {}: {e}", manifest_path.display()))?;
    let m: LocalHlsManifest = serde_json::from_str(&raw)
        .map_err(|e| format!("Failed to parse {}: {e}", manifest_path.display()))?;

    let id = slug_from_path(
        Path::new(&m.source_file)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("video"),
    );
    let title = Path::new(&m.source_file)
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| id.clone());

    let mut video: Vec<VideoTrack> = m
        .video
        .into_iter()
        .map(|v| VideoTrack {
            name: v.name,
            width: v.width,
            height: v.height,
            bandwidth: v.bandwidth,
            chunks: v
                .chunks
                .into_iter()
                .map(|c| ChunkSource {
                    index: c.index,
                    duration_secs: c.duration_secs,
                    source: FileSource::LocalPath(dir.join(c.file)),
                })
                .collect(),
        })
        .collect();
    video.sort_by(|a, b| b.height.cmp(&a.height));

    let audio = m
        .audio
        .into_iter()
        .map(|a| AudioTrack {
            id: a.id,
            language: a.language,
            name: a.name,
            default: a.default,
            chunks: a
                .chunks
                .into_iter()
                .map(|c| ChunkSource {
                    index: c.index,
                    duration_secs: c.duration_secs,
                    source: FileSource::LocalPath(dir.join(c.file)),
                })
                .collect(),
        })
        .collect();

    let subs = m
        .subtitles
        .into_iter()
        .filter(|s| !skip_subs.contains(&s.id))
        .map(|s| SubTrack {
            id: s.id,
            language: s.language,
            name: s.name,
            default: s.default,
            forced: s.forced,
            source: FileSource::LocalPath(dir.join(s.file)),
        })
        .collect();

    Ok(LoadedVideo {
        id,
        title,
        mode: VideoMode::Local,
        duration_secs: m.duration_secs,
        segment_secs: m.segment_secs,
        video,
        audio,
        subs,
    })
}

pub fn load_tg_manifest(path: &Path, skip_subs: &HashSet<String>) -> Result<LoadedVideo, String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("Failed to read {}: {e}", path.display()))?;
    load_tg_manifest_str(&raw, skip_subs)
}

pub fn load_tg_manifest_str(raw: &str, skip_subs: &HashSet<String>) -> Result<LoadedVideo, String> {
    let m: TgManifest = serde_json::from_str(raw)
        .map_err(|e| format!("Failed to parse Telegram manifest JSON: {e}"))?;

    let mut video: Vec<VideoTrack> = m
        .video
        .into_iter()
        .map(|v| VideoTrack {
            name: v.name,
            width: v.width,
            height: v.height,
            bandwidth: v.bandwidth,
            chunks: v
                .chunks
                .into_iter()
                .map(|c| ChunkSource {
                    index: c.i,
                    duration_secs: c.d,
                    source: FileSource::Telegram {
                        bot_index: c.b,
                        file_id: c.fid,
                    },
                })
                .collect(),
        })
        .collect();
    video.sort_by(|a, b| b.height.cmp(&a.height));

    let audio = m
        .audio
        .into_iter()
        .map(|a| AudioTrack {
            id: a.id,
            language: a.language,
            name: a.name,
            default: a.default,
            chunks: a
                .chunks
                .into_iter()
                .map(|c| ChunkSource {
                    index: c.i,
                    duration_secs: c.d,
                    source: FileSource::Telegram {
                        bot_index: c.b,
                        file_id: c.fid,
                    },
                })
                .collect(),
        })
        .collect();

    let subs = m
        .subs
        .into_iter()
        .filter(|s| !skip_subs.contains(&s.id))
        .map(|s| SubTrack {
            id: s.id,
            language: s.language,
            name: s.name,
            default: s.default,
            forced: s.forced,
            source: FileSource::Telegram {
                bot_index: s.b,
                file_id: s.fid,
            },
        })
        .collect();

    Ok(LoadedVideo {
        id: m.id,
        title: m.title,
        mode: VideoMode::Telegram,
        duration_secs: m.duration_secs,
        segment_secs: m.segment_secs,
        video,
        audio,
        subs,
    })
}

fn slug_from_path(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_us = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_us = false;
        } else if !prev_us && !out.is_empty() {
            out.push('_');
            prev_us = true;
        }
    }
    let clean = out.trim_matches('_').to_string();
    if clean.is_empty() { "video".to_string() } else { clean }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_master_and_chunk_playlists_with_absolute_stream_paths() {
        let vid = LoadedVideo {
            id: "demo".into(),
            title: "Demo".into(),
            mode: VideoMode::Telegram,
            duration_secs: 20.0,
            segment_secs: 10,
            video: vec![VideoTrack {
                name: "720p".into(),
                width: 1280,
                height: 720,
                bandwidth: 2_500_000,
                chunks: vec![
                    ChunkSource {
                        index: 0,
                        duration_secs: 10.0,
                        source: FileSource::Telegram { bot_index: 0, file_id: "F0".into() },
                    },
                    ChunkSource {
                        index: 1,
                        duration_secs: 10.0,
                        source: FileSource::Telegram { bot_index: 0, file_id: "F1".into() },
                    },
                ],
            }],
            audio: vec![AudioTrack {
                id: "hin".into(),
                language: "hin".into(),
                name: "Hindi".into(),
                default: true,
                chunks: vec![],
            }],
            subs: vec![SubTrack {
                id: "eng".into(),
                language: "eng".into(),
                name: "English".into(),
                default: false,
                forced: false,
                source: FileSource::Telegram { bot_index: 0, file_id: "S0".into() },
            }],
        };

        let master = vid.render_master_m3u8();
        assert!(master.contains("video/720p/playlist.m3u8"));
        assert!(master.contains("audio/hin/playlist.m3u8"));
        assert!(master.contains("subs/eng.m3u8"));

        let pl = vid.render_chunk_playlist("video", "720p", &vid.video[0].chunks);
        assert!(pl.contains("/stream/demo/chunk/video/720p/0.ts"));
        assert!(pl.contains("/stream/demo/chunk/video/720p/1.ts"));
        assert!(!pl.contains("F0"));
    }
}
