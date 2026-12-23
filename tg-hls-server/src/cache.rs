use std::collections::{HashMap, VecDeque};
use tokio::sync::RwLock;

/// Simple byte-bounded LRU cache for immutable HLS chunks and subtitle files.
pub struct ByteLruCache {
    max_bytes: usize,
    inner: RwLock<CacheInner>,
}

struct CacheInner {
    used_bytes: usize,
    entries: HashMap<String, Vec<u8>>,
    order: VecDeque<String>,
}

impl ByteLruCache {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            inner: RwLock::new(CacheInner {
                used_bytes: 0,
                entries: HashMap::new(),
                order: VecDeque::new(),
            }),
        }
    }

    pub async fn get(&self, key: &str) -> Option<Vec<u8>> {
        let mut inner = self.inner.write().await;
        let data = inner.entries.get(key)?.clone();
        if let Some(pos) = inner.order.iter().position(|k| k == key) {
            inner.order.remove(pos);
        }
        inner.order.push_back(key.to_string());
        Some(data)
    }

    pub async fn insert(&self, key: String, value: Vec<u8>) {
        if self.max_bytes == 0 || value.len() > self.max_bytes {
            return;
        }
        let mut inner = self.inner.write().await;
        if let Some(old) = inner.entries.remove(&key) {
            inner.used_bytes = inner.used_bytes.saturating_sub(old.len());
            if let Some(pos) = inner.order.iter().position(|k| k == &key) {
                inner.order.remove(pos);
            }
        }
        while inner.used_bytes + value.len() > self.max_bytes {
            if let Some(evicted_key) = inner.order.pop_front() {
                if let Some(evicted) = inner.entries.remove(&evicted_key) {
                    inner.used_bytes = inner.used_bytes.saturating_sub(evicted.len());
                }
            } else {
                break;
            }
        }
        inner.used_bytes += value.len();
        inner.order.push_back(key.clone());
        inner.entries.insert(key, value);
    }

    pub async fn stats(&self) -> (usize, usize, usize) {
        let inner = self.inner.read().await;
        (inner.entries.len(), inner.used_bytes, self.max_bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn evicts_least_recently_used_entry() {
        let cache = ByteLruCache::new(10);
        cache.insert("a".into(), vec![1; 4]).await;
        cache.insert("b".into(), vec![2; 4]).await;
        // Touch "a" so "b" becomes LRU.
        assert!(cache.get("a").await.is_some());
        cache.insert("c".into(), vec![3; 4]).await;

        assert!(cache.get("a").await.is_some());
        assert!(cache.get("b").await.is_none());
        assert!(cache.get("c").await.is_some());
        let (count, used, max) = cache.stats().await;
        assert_eq!((count, used, max), (2, 8, 10));
    }
}
