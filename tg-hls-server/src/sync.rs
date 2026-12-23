use crate::db::{NodeDb, VideoRecord};
use crate::manifest::LoadedVideo;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;

#[derive(Debug, Serialize, Deserialize)]
pub struct SyncChangesResponse {
    pub node_id: String,
    pub latest_seq: i64,
    pub records: Vec<VideoRecord>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SyncPushRequest {
    pub records: Vec<VideoRecord>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SyncPushResponse {
    pub applied: usize,
    pub latest_seq: i64,
}

#[derive(Clone)]
pub struct SyncManager {
    pub node_id: String,
    pub peers: Vec<String>,
    pub sync_token: Option<String>,
    client: Client,
    db: Arc<NodeDb>,
    videos: Arc<RwLock<HashMap<String, LoadedVideo>>>,
    skip_subs: HashSet<String>,
}

impl SyncManager {
    pub fn new(
        node_id: String,
        peers: Vec<String>,
        sync_token: Option<String>,
        db: Arc<NodeDb>,
        videos: Arc<RwLock<HashMap<String, LoadedVideo>>>,
        skip_subs: HashSet<String>,
    ) -> Result<Self, String> {
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|e| format!("Failed to build sync HTTP client: {e}"))?;

        let cleaned: Vec<String> = peers
            .into_iter()
            .map(|p| p.trim().trim_end_matches('/').to_string())
            .filter(|p| !p.is_empty())
            .collect();

        Ok(Self {
            node_id,
            peers: cleaned,
            sync_token: sync_token.filter(|s| !s.trim().is_empty()),
            client,
            db,
            videos,
            skip_subs,
        })
    }

    /// Merges incoming records via LWW, updates SQLite + live in-memory map, returns count applied.
    pub async fn apply_records(&self, records: Vec<VideoRecord>) -> Result<Vec<VideoRecord>, String> {
        let mut applied = Vec::new();
        for rec in records {
            if let Some(stored) = self.db.upsert_lww(&rec)? {
                let mut map = self.videos.write().await;
                if stored.deleted {
                    map.remove(&stored.id);
                } else if let Ok(loaded) = crate::manifest::load_tg_manifest_str(&stored.manifest_json, &self.skip_subs) {
                    map.insert(stored.id.clone(), loaded);
                }
                applied.push(stored);
            }
        }
        Ok(applied)
    }

    /// Best-effort immediate push of updated record(s) to all configured peers.
    pub async fn broadcast_records(&self, records: Vec<VideoRecord>) {
        if self.peers.is_empty() || records.is_empty() {
            return;
        }
        let body = SyncPushRequest { records };
        for peer in &self.peers {
            let url = format!("{peer}/api/sync/push");
            let mut req = self.client.post(&url).json(&body);
            if let Some(tok) = &self.sync_token {
                req = req.header("x-sync-token", tok);
            }
            if let Err(e) = req.send().await {
                eprintln!("[SYNC] Push to {peer} skipped (peer offline?): {e}");
            }
        }
    }

    /// Pulls missed delta changes from every reachable peer (self-heals offline nodes on reconnect).
    pub async fn sync_once(&self) -> usize {
        let mut total_applied = 0usize;
        for peer in &self.peers {
            let last_seq = self.db.peer_last_seq(peer).unwrap_or(0);
            let url = format!("{peer}/api/sync/changes?since={last_seq}");
            let mut req = self.client.get(&url);
            if let Some(tok) = &self.sync_token {
                req = req.header("x-sync-token", tok);
            }
            let resp = match req.send().await {
                Ok(r) if r.status().is_success() => r,
                _ => continue, // Peer offline — skip silently until it returns.
            };
            let Ok(payload) = resp.json::<SyncChangesResponse>().await else {
                continue;
            };
            if payload.node_id == self.node_id {
                continue;
            }
            if !payload.records.is_empty() {
                let count = payload.records.len();
                match self.apply_records(payload.records).await {
                    Ok(applied) => {
                        total_applied += applied.len();
                        if !applied.is_empty() {
                            println!(
                                "[SYNC] Pulled {count} change(s) from {} (applied {})",
                                payload.node_id,
                                applied.len()
                            );
                        }
                        let _ = self.db.set_peer_last_seq(peer, payload.latest_seq);
                    }
                    Err(e) => eprintln!("[SYNC] Failed applying records from {peer}: {e}"),
                }
            } else if payload.latest_seq > last_seq {
                let _ = self.db.set_peer_last_seq(peer, payload.latest_seq);
            }
        }
        total_applied
    }

    pub fn spawn_background_loop(&self, interval_secs: u64) {
        if self.peers.is_empty() {
            return;
        }
        let mgr = self.clone();
        let interval = Duration::from_secs(interval_secs.max(2));
        tokio::spawn(async move {
            // Immediate first catch-up on boot.
            mgr.sync_once().await;
            loop {
                tokio::time::sleep(interval).await;
                mgr.sync_once().await;
            }
        });
    }
}
