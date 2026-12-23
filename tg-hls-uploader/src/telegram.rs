use reqwest::multipart::{Form, Part};
use reqwest::{Client, StatusCode};
use serde::Deserialize;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct BotConfig {
    pub index: usize,
    pub token: String,
    pub channel_id: String,
}

#[derive(Debug, Clone)]
pub struct UploadedFile {
    pub bot_index: usize,
    pub channel_id: String,
    pub file_id: String,
    pub message_id: i64,
    pub size_bytes: u64,
}

#[derive(Debug)]
pub enum UploadError {
    RateLimited { retry_after_secs: u64, message: String },
    Transient(String),
    Permanent(String),
}

#[derive(Debug, Deserialize)]
struct TgResponse<T> {
    ok: bool,
    result: Option<T>,
    error_code: Option<i64>,
    description: Option<String>,
    parameters: Option<TgErrorParams>,
}

#[derive(Debug, Deserialize)]
struct TgErrorParams {
    retry_after: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct TgMessage {
    message_id: i64,
    document: Option<TgFileMeta>,
    video: Option<TgFileMeta>,
    audio: Option<TgFileMeta>,
    animation: Option<TgFileMeta>,
}

#[derive(Debug, Deserialize)]
struct TgFileMeta {
    file_id: String,
    file_size: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct TgGetFileResult {
    file_path: Option<String>,
    file_size: Option<u64>,
}

#[derive(Clone)]
pub struct BotPool {
    client: Client,
    api_base: String,
    bots: Vec<BotConfig>,
    min_spacing: Duration,
}

impl BotPool {
    pub fn new(bots: Vec<BotConfig>, api_base: String, min_spacing: Duration) -> Result<Self, String> {
        if bots.is_empty() {
            return Err("No Telegram bots configured.".to_string());
        }
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(20))
            .timeout(Duration::from_secs(180))
            .build()
            .map_err(|e| format!("Failed to initialize HTTP client: {e}"))?;

        Ok(Self {
            client,
            api_base: api_base.trim_end_matches('/').to_string(),
            bots,
            min_spacing,
        })
    }

    pub fn configs(&self) -> Vec<&BotConfig> {
        self.bots.iter().collect()
    }

    pub fn min_spacing(&self) -> Duration {
        self.min_spacing
    }

    /// Sends a single document using a specific bot worker (for true parallel uploads).
    pub async fn send_document_on_bot(
        &self,
        worker_idx: usize,
        file_path: &Path,
        upload_name: &str,
        caption: &str,
    ) -> Result<UploadedFile, UploadError> {
        let bytes = tokio::fs::read(file_path)
            .await
            .map_err(|e| UploadError::Permanent(format!("Failed to read {}: {e}", file_path.display())))?;
        let local_size = bytes.len() as u64;
        self.send_document(worker_idx, bytes, upload_name, caption, local_size)
            .await
    }

    async fn send_document(
        &self,
        bot_idx: usize,
        bytes: Vec<u8>,
        upload_name: &str,
        caption: &str,
        local_size: u64,
    ) -> Result<UploadedFile, UploadError> {
        let cfg = &self.bots[bot_idx];
        let url = format!("{}/bot{}/sendDocument", self.api_base, cfg.token);

        let part = Part::bytes(bytes)
            .file_name(upload_name.to_string())
            .mime_str("application/octet-stream")
            .map_err(|e| UploadError::Permanent(format!("Invalid MIME type: {e}")))?;

        let form = Form::new()
            .text("chat_id", cfg.channel_id.clone())
            .text("caption", caption.to_string())
            .text("disable_notification", "true")
            .part("document", part);

        let resp = self
            .client
            .post(&url)
            .multipart(form)
            .send()
            .await
            .map_err(|e| UploadError::Transient(redact_token(&e.to_string(), &cfg.token)))?;

        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|e| UploadError::Transient(redact_token(&e.to_string(), &cfg.token)))?;

        if status == StatusCode::TOO_MANY_REQUESTS {
            let retry_after = parse_retry_after(&body).unwrap_or(5);
            return Err(UploadError::RateLimited {
                retry_after_secs: retry_after,
                message: "HTTP 429".to_string(),
            });
        }
        if status.is_server_error() {
            return Err(UploadError::Transient(format!(
                "HTTP {} {}",
                status.as_u16(),
                truncate_str(&redact_token(&body, &cfg.token), 180)
            )));
        }

        let parsed: TgResponse<TgMessage> = serde_json::from_str(&body).map_err(|e| {
            UploadError::Transient(format!(
                "Bad Telegram JSON response (HTTP {}): {e}",
                status.as_u16()
            ))
        })?;

        if !parsed.ok {
            let code = parsed.error_code.unwrap_or(status.as_u16() as i64);
            let desc = parsed
                .description
                .map(|d| redact_token(&d, &cfg.token))
                .unwrap_or_else(|| "unknown error".to_string());
            if code == 429 {
                let retry_after = parsed
                    .parameters
                    .and_then(|p| p.retry_after)
                    .unwrap_or(5);
                return Err(UploadError::RateLimited {
                    retry_after_secs: retry_after,
                    message: desc,
                });
            }
            if code >= 500 {
                return Err(UploadError::Transient(format!("TG {code}: {desc}")));
            }
            return Err(UploadError::Permanent(format!("TG {code}: {desc}")));
        }

        let msg = parsed
            .result
            .ok_or_else(|| UploadError::Transient("Missing result in sendDocument response".into()))?;

        let meta = extract_file_meta(&msg).ok_or_else(|| {
            UploadError::Permanent("No file_id returned by Telegram sendDocument".into())
        })?;

        Ok(UploadedFile {
            bot_index: cfg.index,
            channel_id: cfg.channel_id.clone(),
            file_id: meta.file_id,
            message_id: msg.message_id,
            size_bytes: meta.file_size.unwrap_or(local_size),
        })
    }

    pub async fn verify_get_file(&self, bot_index: usize, file_id: &str) -> Result<u64, String> {
        let cfg = self
            .bots
            .iter()
            .find(|b| b.index == bot_index)
            .ok_or_else(|| format!("Bot index {bot_index} not found for verification"))?;

        let url = format!("{}/bot{}/getFile", self.api_base, cfg.token);
        let resp = self
            .client
            .post(&url)
            .json(&serde_json::json!({ "file_id": file_id }))
            .send()
            .await
            .map_err(|e| format!("getFile request failed: {}", redact_token(&e.to_string(), &cfg.token)))?;

        let body = resp
            .text()
            .await
            .map_err(|e| format!("getFile body read failed: {}", redact_token(&e.to_string(), &cfg.token)))?;

        let parsed: TgResponse<TgGetFileResult> = serde_json::from_str(&body)
            .map_err(|e| format!("Invalid getFile JSON: {e}"))?;

        if !parsed.ok {
            let desc = parsed
                .description
                .map(|d| redact_token(&d, &cfg.token))
                .unwrap_or_else(|| "unknown error".to_string());
            return Err(format!("getFile failed: {desc}"));
        }

        let res = parsed
            .result
            .ok_or_else(|| "Missing result in getFile response".to_string())?;
        if res.file_path.as_deref().unwrap_or("").is_empty() {
            return Err("getFile returned empty file_path (file may exceed 20 MB limit)".to_string());
        }

        Ok(res.file_size.unwrap_or(0))
    }
}

fn extract_file_meta(msg: &TgMessage) -> Option<TgFileMeta> {
    msg.document
        .as_ref()
        .or(msg.video.as_ref())
        .or(msg.audio.as_ref())
        .or(msg.animation.as_ref())
        .map(|m| TgFileMeta {
            file_id: m.file_id.clone(),
            file_size: m.file_size,
        })
}

fn parse_retry_after(body: &str) -> Option<u64> {
    let val: serde_json::Value = serde_json::from_str(body).ok()?;
    val.get("parameters")?
        .get("retry_after")?
        .as_u64()
}

pub fn redact_token(text: &str, token: &str) -> String {
    if token.is_empty() {
        return text.to_string();
    }
    text.replace(token, "[REDACTED]")
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}...")
    } else {
        head
    }
}

pub fn load_bot_configs(env_path: &Path) -> Result<Vec<BotConfig>, String> {
    let file_vars = parse_env_file(env_path)?;
    let get = |k: &str| -> Option<String> {
        std::env::var(k)
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| file_vars.get(k).cloned().filter(|s| !s.trim().is_empty()))
    };

    if let Some(bots_raw) = get("BOTS") {
        return parse_bots_list(&bots_raw);
    }

    let token = get("BOT_TOKEN")
        .ok_or_else(|| "Missing BOTS or BOT_TOKEN (set in .env or environment).".to_string())?;
    let channel = get("CHANNEL_ID")
        .ok_or_else(|| "Missing CHANNEL_ID (set in .env or environment).".to_string())?;

    Ok(vec![BotConfig {
        index: 0,
        token,
        channel_id: channel,
    }])
}

pub fn parse_bots_list(raw: &str) -> Result<Vec<BotConfig>, String> {
    let mut out = Vec::new();
    for entry in raw.split(',') {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Format: <bot_id>:<bot_secret>:<channel_id> — split from the right so token colon is preserved.
        let (token, channel_id) = trimmed
            .rsplit_once(':')
            .ok_or_else(|| format!("Invalid BOTS entry (expected token:channel_id): {trimmed}"))?;
        let token = token.trim();
        let channel_id = channel_id.trim();
        if token.is_empty() || channel_id.is_empty() {
            return Err("Empty token or channel_id in BOTS entry.".to_string());
        }
        out.push(BotConfig {
            index: out.len(),
            token: token.to_string(),
            channel_id: channel_id.to_string(),
        });
    }

    if out.is_empty() {
        return Err("BOTS list is empty.".to_string());
    }
    Ok(out)
}

pub fn parse_env_file(path: &Path) -> Result<HashMap<String, String>, String> {
    let mut map = HashMap::new();
    if !path.is_file() {
        return Ok(map);
    }
    let content = fs::read_to_string(path)
        .map_err(|e| format!("Failed to read {}: {e}", path.display()))?;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            let key = k.trim().to_string();
            let val = v.trim().trim_matches('"').trim_matches('\'').to_string();
            map.insert(key, val);
        }
    }
    Ok(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_multiple_bots_preserving_token_colon() {
        let bots = parse_bots_list("123:AAA_tok:-1001, 456:BBB_tok:-1002").unwrap();
        assert_eq!(bots.len(), 2);
        assert_eq!(bots[0].token, "123:AAA_tok");
        assert_eq!(bots[0].channel_id, "-1001");
        assert_eq!(bots[1].index, 1);
        assert_eq!(bots[1].token, "456:BBB_tok");
        assert_eq!(bots[1].channel_id, "-1002");
    }

    #[test]
    fn redacts_secret_token() {
        let msg = "error sending to https://api.telegram.org/bot123:SECRET/sendDocument";
        assert_eq!(
            redact_token(msg, "123:SECRET"),
            "error sending to https://api.telegram.org/bot[REDACTED]/sendDocument"
        );
    }

    #[test]
    fn extracts_file_id_from_document_or_audio() {
        let doc_json = r#"{"message_id":10,"document":{"file_id":"DOC1","file_size":42}}"#;
        let msg: TgMessage = serde_json::from_str(doc_json).unwrap();
        let meta = extract_file_meta(&msg).unwrap();
        assert_eq!(meta.file_id, "DOC1");
        assert_eq!(meta.file_size, Some(42));

        let aud_json = r#"{"message_id":11,"audio":{"file_id":"AUD1","file_size":99}}"#;
        let msg2: TgMessage = serde_json::from_str(aud_json).unwrap();
        assert_eq!(extract_file_meta(&msg2).unwrap().file_id, "AUD1");
    }
}
