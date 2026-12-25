//! Pluggable persistence for [`crate::Polite`]: saved [`FetchSettings`] and
//! gzipped cached HTTP responses.
//!
//! Two built-in implementations are provided:
//! - [`MemoryStore`]: process-local in-memory storage (default for tests or ephemeral tools).
//! - [`FileStore`]: directory-backed storage (`settings.json` + `pages/<hash>.cache`).
//!
//! Applications backed by a database (such as PostgreSQL) implement [`Store`] directly.

use crate::polite::FetchSettings;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, RwLock};

/// Heap-allocated, `Send` future returned by [`Store`] methods so the trait is object-safe.
pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

/// One saved HTTP response; `body` is gzipped UTF-8 text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredFetch {
    pub final_url: String,
    pub content_type: String,
    pub etag: Option<String>,
    pub modified: Option<String>,
    /// Gzipped UTF-8 body bytes.
    pub body: Vec<u8>,
    /// Unix timestamp (seconds) when fetched.
    pub fetched: i64,
}

/// Summary counts and byte sizes of stored responses.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreStats {
    pub answers: u64,
    pub unzipped_bytes: u64,
    pub stored_bytes: u64,
    pub oldest: Option<i64>,
}

/// Storage backend for [`crate::Polite`].
pub trait Store: Send + Sync + 'static {
    /// Load saved settings (`None` means use current/default settings).
    fn settings(&self) -> BoxFuture<'_, Result<Option<FetchSettings>, String>> {
        Box::pin(async { Ok(None) })
    }

    /// Save settings (pass `None` to clear saved settings).
    fn set_settings<'a>(&'a self, _settings: Option<&'a FetchSettings>) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    /// Read a saved response by URL.
    fn get<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<Option<StoredFetch>, String>>;

    /// Save a response (`size` is the uncompressed UTF-8 byte length).
    fn put<'a>(&'a self, url: &'a str, entry: &'a StoredFetch, size: usize) -> BoxFuture<'a, Result<(), String>>;

    /// Delete responses with `fetched < before` (Unix seconds); returns the number deleted.
    fn prune(&self, before: i64) -> BoxFuture<'_, Result<u64, String>>;

    /// Summary counts and byte sizes of stored responses.
    fn stats(&self) -> BoxFuture<'_, Result<StoreStats, String>> {
        Box::pin(async { Ok(StoreStats::default()) })
    }
}

/// In-memory [`Store`] implementation.
#[derive(Default)]
pub struct MemoryStore {
    settings: RwLock<Option<FetchSettings>>,
    entries: Mutex<HashMap<String, (StoredFetch, usize)>>,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Store for MemoryStore {
    fn settings(&self) -> BoxFuture<'_, Result<Option<FetchSettings>, String>> {
        let out = self.settings.read().map(|s| s.clone()).map_err(|_| "memory store lock poisoned".to_string());
        Box::pin(async move { out })
    }

    fn set_settings<'a>(&'a self, settings: Option<&'a FetchSettings>) -> BoxFuture<'a, Result<(), String>> {
        let out = self
            .settings
            .write()
            .map(|mut w| *w = settings.cloned())
            .map_err(|_| "memory store lock poisoned".to_string());
        Box::pin(async move { out })
    }

    fn get<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<Option<StoredFetch>, String>> {
        let out = self
            .entries
            .lock()
            .map(|m| m.get(url).map(|(entry, _)| entry.clone()))
            .map_err(|_| "memory store lock poisoned".to_string());
        Box::pin(async move { out })
    }

    fn put<'a>(&'a self, url: &'a str, entry: &'a StoredFetch, size: usize) -> BoxFuture<'a, Result<(), String>> {
        let out = self
            .entries
            .lock()
            .map(|mut m| {
                m.insert(url.to_string(), (entry.clone(), size));
            })
            .map_err(|_| "memory store lock poisoned".to_string());
        Box::pin(async move { out })
    }

    fn prune(&self, before: i64) -> BoxFuture<'_, Result<u64, String>> {
        let out = self
            .entries
            .lock()
            .map(|mut m| {
                let len = m.len();
                m.retain(|_, (entry, _)| entry.fetched >= before);
                (len - m.len()) as u64
            })
            .map_err(|_| "memory store lock poisoned".to_string());
        Box::pin(async move { out })
    }

    fn stats(&self) -> BoxFuture<'_, Result<StoreStats, String>> {
        let out = self
            .entries
            .lock()
            .map(|m| {
                let mut st = StoreStats::default();
                for (entry, size) in m.values() {
                    st.answers += 1;
                    st.unzipped_bytes += *size as u64;
                    st.stored_bytes += entry.body.len() as u64;
                    st.oldest = Some(st.oldest.map_or(entry.fetched, |o| o.min(entry.fetched)));
                }
                st
            })
            .map_err(|_| "memory store lock poisoned".to_string());
        Box::pin(async move { out })
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct FileMeta {
    url: String,
    final_url: String,
    content_type: String,
    etag: Option<String>,
    modified: Option<String>,
    fetched: i64,
    size: usize,
}

/// Directory-backed [`Store`] implementation (`settings.json` + `pages/<hash>.cache`).
pub struct FileStore {
    dir: PathBuf,
    pages_dir: PathBuf,
    lock: Mutex<()>,
    tmp_seq: AtomicU64,
}

/// Deterministic 128-bit FNV-1a hash (two 64-bit passes with distinct offsets),
/// formatted as 32 lowercase hex characters.
fn url_hash(url: &str) -> String {
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0x8422_2325_cbf2_9ce4;
    for &b in url.as_bytes() {
        h1 ^= b as u64;
        h1 = h1.wrapping_mul(PRIME);
        h2 = h2.wrapping_mul(PRIME);
        h2 ^= b as u64;
    }
    format!("{h1:016x}{h2:016x}")
}

fn read_page_file(path: &Path) -> Result<(FileMeta, Vec<u8>), String> {
    let raw = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let Some(nl) = raw.iter().position(|&b| b == b'\n') else {
        return Err(format!("corrupt cache file {}", path.display()));
    };
    let meta: FileMeta = serde_json::from_slice(&raw[..nl]).map_err(|e| format!("parse {}: {e}", path.display()))?;
    Ok((meta, raw[nl + 1..].to_vec()))
}

fn read_page_meta(path: &Path) -> Result<(FileMeta, u64), String> {
    let raw = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let Some(nl) = raw.iter().position(|&b| b == b'\n') else {
        return Err(format!("corrupt cache file {}", path.display()));
    };
    let meta: FileMeta = serde_json::from_slice(&raw[..nl]).map_err(|e| format!("parse {}: {e}", path.display()))?;
    let body_len = (raw.len() - nl - 1) as u64;
    Ok((meta, body_len))
}

impl FileStore {
    /// Open or create a file store rooted at `dir`.
    pub fn new(dir: impl Into<PathBuf>) -> Result<Self, String> {
        let dir = dir.into();
        let pages_dir = dir.join("pages");
        fs::create_dir_all(&pages_dir).map_err(|e| format!("create {}: {e}", pages_dir.display()))?;
        Ok(FileStore { dir, pages_dir, lock: Mutex::new(()), tmp_seq: AtomicU64::new(0) })
    }

    fn settings_path(&self) -> PathBuf {
        self.dir.join("settings.json")
    }

    fn page_path(&self, url: &str) -> PathBuf {
        self.pages_dir.join(format!("{}.cache", url_hash(url)))
    }

    fn write_atomic(&self, target: &Path, bytes: &[u8]) -> Result<(), String> {
        let seq = self.tmp_seq.fetch_add(1, Ordering::Relaxed);
        let name = target.file_name().and_then(|n| n.to_str()).unwrap_or("file");
        let tmp = target.with_file_name(format!("{name}.{seq}.tmp"));
        fs::write(&tmp, bytes).map_err(|e| format!("write {}: {e}", tmp.display()))?;
        if let Err(e) = fs::rename(&tmp, target) {
            let _ = fs::remove_file(&tmp);
            return Err(format!("rename {} -> {}: {e}", tmp.display(), target.display()));
        }
        Ok(())
    }
}

impl Store for FileStore {
    fn settings(&self) -> BoxFuture<'_, Result<Option<FetchSettings>, String>> {
        let path = self.settings_path();
        let out = (|| {
            let _guard = self.lock.lock().map_err(|_| "file store lock poisoned".to_string())?;
            if !path.exists() {
                return Ok(None);
            }
            let raw = fs::read(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
            let s: FetchSettings = serde_json::from_slice(&raw).map_err(|e| format!("parse {}: {e}", path.display()))?;
            Ok(Some(s))
        })();
        Box::pin(async move { out })
    }

    fn set_settings<'a>(&'a self, settings: Option<&'a FetchSettings>) -> BoxFuture<'a, Result<(), String>> {
        let path = self.settings_path();
        let out = (|| {
            let _guard = self.lock.lock().map_err(|_| "file store lock poisoned".to_string())?;
            match settings {
                None => match fs::remove_file(&path) {
                    Ok(()) => Ok(()),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    Err(e) => Err(format!("remove {}: {e}", path.display())),
                },
                Some(s) => {
                    let bytes = serde_json::to_vec(s).map_err(|e| format!("encode settings: {e}"))?;
                    self.write_atomic(&path, &bytes)
                }
            }
        })();
        Box::pin(async move { out })
    }

    fn get<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<Option<StoredFetch>, String>> {
        let path = self.page_path(url);
        let url = url.to_string();
        let out = (|| {
            let _guard = self.lock.lock().map_err(|_| "file store lock poisoned".to_string())?;
            if !path.exists() {
                return Ok(None);
            }
            let (meta, body) = match read_page_file(&path) {
                Ok(v) => v,
                Err(_) => return Ok(None),
            };
            if meta.url != url {
                return Ok(None);
            }
            Ok(Some(StoredFetch {
                final_url: meta.final_url,
                content_type: meta.content_type,
                etag: meta.etag,
                modified: meta.modified,
                body,
                fetched: meta.fetched,
            }))
        })();
        Box::pin(async move { out })
    }

    fn put<'a>(&'a self, url: &'a str, entry: &'a StoredFetch, size: usize) -> BoxFuture<'a, Result<(), String>> {
        let path = self.page_path(url);
        let meta = FileMeta {
            url: url.to_string(),
            final_url: entry.final_url.clone(),
            content_type: entry.content_type.clone(),
            etag: entry.etag.clone(),
            modified: entry.modified.clone(),
            fetched: entry.fetched,
            size,
        };
        let body = entry.body.clone();
        let out = (|| {
            let _guard = self.lock.lock().map_err(|_| "file store lock poisoned".to_string())?;
            let mut bytes = serde_json::to_vec(&meta).map_err(|e| format!("encode meta: {e}"))?;
            bytes.push(b'\n');
            bytes.extend_from_slice(&body);
            self.write_atomic(&path, &bytes)
        })();
        Box::pin(async move { out })
    }

    fn prune(&self, before: i64) -> BoxFuture<'_, Result<u64, String>> {
        let out = (|| {
            let _guard = self.lock.lock().map_err(|_| "file store lock poisoned".to_string())?;
            let mut removed = 0u64;
            let entries = fs::read_dir(&self.pages_dir).map_err(|e| format!("read_dir {}: {e}", self.pages_dir.display()))?;
            for dir_entry in entries.flatten() {
                let path = dir_entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("cache") {
                    continue;
                }
                if let Ok((meta, _)) = read_page_meta(&path)
                    && meta.fetched < before
                    && fs::remove_file(&path).is_ok()
                {
                    removed += 1;
                }
            }
            Ok(removed)
        })();
        Box::pin(async move { out })
    }

    fn stats(&self) -> BoxFuture<'_, Result<StoreStats, String>> {
        let out = (|| {
            let _guard = self.lock.lock().map_err(|_| "file store lock poisoned".to_string())?;
            let mut st = StoreStats::default();
            let entries = fs::read_dir(&self.pages_dir).map_err(|e| format!("read_dir {}: {e}", self.pages_dir.display()))?;
            for dir_entry in entries.flatten() {
                let path = dir_entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("cache") {
                    continue;
                }
                if let Ok((meta, body_len)) = read_page_meta(&path) {
                    st.answers += 1;
                    st.unzipped_bytes += meta.size as u64;
                    st.stored_bytes += body_len;
                    st.oldest = Some(st.oldest.map_or(meta.fetched, |o| o.min(meta.fetched)));
                }
            }
            Ok(st)
        })();
        Box::pin(async move { out })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(fetched: i64, body: &[u8]) -> StoredFetch {
        StoredFetch {
            final_url: "https://a.example/f".into(),
            content_type: "text/html".into(),
            etag: Some("\"v1\"".into()),
            modified: None,
            body: body.to_vec(),
            fetched,
        }
    }

    async fn exercise(store: &dyn Store) {
        assert_eq!(store.settings().await.unwrap(), None);
        let s = FetchSettings { log: "summary".into(), ..Default::default() };
        store.set_settings(Some(&s)).await.unwrap();
        assert_eq!(store.settings().await.unwrap(), Some(s));
        store.set_settings(None).await.unwrap();
        assert_eq!(store.settings().await.unwrap(), None);

        store.put("https://a.example/f", &sample(100, b"abc"), 10).await.unwrap();
        store.put("https://b.example/g", &sample(5_000, b"defg"), 20).await.unwrap();
        let got = store.get("https://a.example/f").await.unwrap().unwrap();
        assert_eq!(got.etag.as_deref(), Some("\"v1\""));
        assert_eq!(got.body, b"abc");

        store.put("https://a.example/f", &sample(200, b"xy"), 12).await.unwrap();
        assert_eq!(store.get("https://a.example/f").await.unwrap().unwrap().fetched, 200);
        assert_eq!(
            store.stats().await.unwrap(),
            StoreStats { answers: 2, unzipped_bytes: 32, stored_bytes: 6, oldest: Some(200) }
        );

        assert_eq!(store.prune(1_000).await.unwrap(), 1);
        assert!(store.get("https://a.example/f").await.unwrap().is_none());
        assert_eq!(
            store.stats().await.unwrap(),
            StoreStats { answers: 1, unzipped_bytes: 20, stored_bytes: 4, oldest: Some(5_000) }
        );
    }

    #[tokio::test]
    async fn memory_store_round_trip() {
        let store = MemoryStore::new();
        exercise(&store).await;
    }

    #[tokio::test]
    async fn file_store_round_trip() {
        let seq = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("gentle-crawl-store-{}-{seq}", std::process::id()));
        let store = FileStore::new(&dir).unwrap();
        exercise(&store).await;
        let _ = fs::remove_dir_all(&dir);
    }
}
