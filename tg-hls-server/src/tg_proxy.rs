use reqwest::{Client, StatusCode};
use serde::Deserialize;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;

#[derive(Debug, Clone)]
pub struct BotConfig {
    pub index: usize,
    pub token: String,
}

#[derive(Debug, Deserialize)]
struct TgResponse<T> {
    ok: bool,
    result: Option<T>,
    description: Option<String>,
    parameters: Option<TgErrorParams>,
}

#[derive(Debug, Deserialize)]
struct TgErrorParams {
    retry_after: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct TgGetFileResult {
    file_path: Option<String>,
}

struct CachedPath {
    file_path: String,
    expires_at: Instant,
}

/// Fetches Telegram Bot API file bytes server-side so bot tokens never leak to clients.
pub struct TgProxyClient {
    client: Client,
    api_base: String,
    bots: HashMap<usize, String>,
    // Telegram file_path links expire after ~1 hour; cache for 45 minutes.
    path_cache: RwLock<HashMap<(usize, String), CachedPath>>,
}

impl TgProxyClient {
    pub fn new(bots: Vec<BotConfig>, api_base: String) -> Result<Self, String> {
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|e| format!("Failed to build HTTP client: {e}"))?;

        let map = bots.into_iter().map(|b| (b.index, b.token)).collect();
        Ok(Self {
            client,
            api_base: api_base.trim_end_matches('/').to_string(),
            bots: map,
            path_cache: RwLock::new(HashMap::new()),
        })
    }

    pub fn has_bot(&self, index: usize) -> bool {
        self.bots.contains_key(&index)
    }

    pub async fn download_file(&self, bot_index: usize, file_id: &str) -> Result<Vec<u8>, String> {
        let token = self
            .bots
            .get(&bot_index)
            .ok_or_else(|| format!("Bot #{bot_index} is not configured on this server."))?;

        let file_path = self.resolve_file_path(bot_index, token, file_id).await?;
        let download_url = format!("{}/file/bot{token}/{file_path}", self.api_base);

        let resp = self
            .client
            .get(&download_url)
            .send()
            .await
            .map_err(|e| format!("Telegram file download failed: {}", redact(&e.to_string(), token)))?;

        if resp.status() == StatusCode::NOT_FOUND {
            // Cached file_path may have expired early; invalidate and retry once.
            self.path_cache
                .write()
                .await
                .remove(&(bot_index, file_id.to_string()));
            let refreshed = self.resolve_file_path(bot_index, token, file_id).await?;
            let retry_url = format!("{}/file/bot{token}/{refreshed}", self.api_base);
            let retry_resp = self
                .client
                .get(&retry_url)
                .send()
                .await
                .map_err(|e| format!("Telegram retry download failed: {}", redact(&e.to_string(), token)))?;
            if !retry_resp.status().is_success() {
                return Err(format!("Telegram file HTTP {}", retry_resp.status().as_u16()));
            }
            return retry_resp
                .bytes()
                .await
                .map(|b| b.to_vec())
                .map_err(|e| format!("Telegram read failed: {}", redact(&e.to_string(), token)));
        }

        if !resp.status().is_success() {
            return Err(format!("Telegram file HTTP {}", resp.status().as_u16()));
        }

        resp.bytes()
            .await
            .map(|b| b.to_vec())
            .map_err(|e| format!("Telegram read failed: {}", redact(&e.to_string(), token)))
    }

    async fn resolve_file_path(
        &self,
        bot_index: usize,
        token: &str,
        file_id: &str,
    ) -> Result<String, String> {
        let key = (bot_index, file_id.to_string());
        if let Some(entry) = self.path_cache.read().await.get(&key) {
            if Instant::now() < entry.expires_at {
                return Ok(entry.file_path.clone());
            }
        }

        let url = format!("{}/bot{token}/getFile", self.api_base);
        for attempt in 0..3u32 {
            let resp = self
                .client
                .post(&url)
                .json(&serde_json::json!({ "file_id": file_id }))
                .send()
                .await
                .map_err(|e| format!("getFile failed: {}", redact(&e.to_string(), token)))?;

            let status = resp.status();
            let body = resp
                .text()
                .await
                .map_err(|e| format!("getFile read failed: {}", redact(&e.to_string(), token)))?;

            let parsed: TgResponse<TgGetFileResult> = serde_json::from_str(&body)
                .map_err(|e| format!("Bad getFile JSON (HTTP {}): {e}", status.as_u16()))?;

            if parsed.ok {
                let fp = parsed
                    .result
                    .and_then(|r| r.file_path)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "getFile returned empty file_path".to_string())?;
                self.path_cache.write().await.insert(
                    key,
                    CachedPath {
                        file_path: fp.clone(),
                        expires_at: Instant::now() + Duration::from_secs(45 * 60),
                    },
                );
                return Ok(fp);
            }

            if status == StatusCode::TOO_MANY_REQUESTS && attempt < 2 {
                let wait = parsed
                    .parameters
                    .and_then(|p| p.retry_after)
                    .unwrap_or(2)
                    .min(10);
                tokio::time::sleep(Duration::from_secs(wait)).await;
                continue;
            }

            let desc = parsed
                .description
                .map(|d| redact(&d, token))
                .unwrap_or_else(|| "unknown error".to_string());
            return Err(format!("getFile error: {desc}"));
        }

        Err("getFile exhausted retries".to_string())
    }
}

pub fn redact(text: &str, token: &str) -> String {
    if token.is_empty() {
        return text.to_string();
    }
    text.replace(token, "[REDACTED]")
}

pub fn load_bot_configs_optional(env_path: &Path) -> Result<Vec<BotConfig>, String> {
    let mut vars = HashMap::new();
    if env_path.is_file() {
        let content = fs::read_to_string(env_path)
            .map_err(|e| format!("Failed to read {}: {e}", env_path.display()))?;
        for line in content.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if let Some((k, v)) = trimmed.split_once('=') {
                vars.insert(
                    k.trim().to_string(),
                    v.trim().trim_matches('"').trim_matches('\'').to_string(),
                );
            }
        }
    }

    let get = |k: &str| -> Option<String> {
        std::env::var(k)
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| vars.get(k).cloned().filter(|s| !s.trim().is_empty()))
    };

    if let Some(raw) = get("BOTS") {
        let mut out = Vec::new();
        for entry in raw.split(',') {
            let trimmed = entry.trim();
            if trimmed.is_empty() {
                continue;
            }
            let (token, _) = trimmed
                .rsplit_once(':')
                .ok_or_else(|| format!("Invalid BOTS entry: {trimmed}"))?;
            out.push(BotConfig {
                index: out.len(),
                token: token.trim().to_string(),
            });
        }
        return Ok(out);
    }

    if let Some(token) = get("BOT_TOKEN") {
        return Ok(vec![BotConfig { index: 0, token }]);
    }

    Ok(Vec::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn caches_get_file_path_and_downloads_bytes() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let get_file_hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = get_file_hits.clone();

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("/");

                let (ctype, body): (&str, Vec<u8>) = if path.contains("/getFile") {
                    hits_srv.fetch_add(1, Ordering::SeqCst);
                    (
                        "application/json",
                        br#"{"ok":true,"result":{"file_path":"documents/seg.ts"}}"#.to_vec(),
                    )
                } else if path.contains("/file/bot") {
                    ("video/mp2t", b"TS_BYTES_OK".to_vec())
                } else {
                    ("application/json", br#"{"ok":false}"#.to_vec())
                };

                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(&body).await;
                let _ = stream.shutdown().await;
            }
        });

        let proxy = TgProxyClient::new(
            vec![BotConfig { index: 0, token: "111:SECRET".into() }],
            format!("http://{addr}"),
        )
        .unwrap();

        let b1 = proxy.download_file(0, "FID_1").await.unwrap();
        let b2 = proxy.download_file(0, "FID_1").await.unwrap();
        assert_eq!(b1, b"TS_BYTES_OK");
        assert_eq!(b2, b"TS_BYTES_OK");
        // Second download reused cached file_path so getFile was called only once.
        assert_eq!(get_file_hits.load(Ordering::SeqCst), 1);

        server.abort();
    }
}
