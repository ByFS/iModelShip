//! Shared application state: the SQLite store, the task runner, runtime
//! config, the agent-reported model catalog cache, and a seed broadcast
//! receiver used to open per-connection SSE streams via `resubscribe()`.

use std::sync::{Arc, Mutex};

use tokio::sync::broadcast;

use crate::config::Config;
use crate::queue::runner::{Event, Runner};
use crate::store::db::Sqlite;
use axum_extra::extract::cookie::Key;

/// One model as exposed by `GET /api/models` and reported by agents.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ModelInfo {
    pub author: String,
    pub name: String,
    pub size_bytes: u64,
    pub files: u64,
    pub anchored: bool,
    /// The first-level directory under the repository root this model
    /// lives in ("HuggingFace" / "ModelScope" for three-level layouts;
    /// equal to the author for two-level ones; the archive directory
    /// shows its own name, unfiltered). Display-only — the tree stays
    /// author/model two-level. Empty when an older agent reports without
    /// the field (serde default keeps old payloads parsing).
    #[serde(default)]
    pub platform: String,
}

impl ModelInfo {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "author": self.author,
            "name": self.name,
            "size_bytes": self.size_bytes,
            "files": self.files,
            "anchored": self.anchored,
            "platform": self.platform,
        })
    }
}

/// One agent's reported catalog plus source reachability
#[derive(Debug, Clone, Default)]
pub struct CatalogEntry {
    pub models: Vec<ModelInfo>,
    pub source_ok: bool,
    pub updated_at: i64,
    /// Insert order tiebreaker for same-second catalog pushes
    pub insert_seq: u64,
}

/// Per-agent catalog cache, refreshed by each agent's
/// `POST /api/agent/catalog`. Agents that never reported stay absent;
/// `/api/models` serves the merged view so per-network agents no longer
/// overwrite each other (C13)
#[derive(Debug, Clone, Default)]
pub struct CatalogCache {
    pub entries: std::collections::HashMap<String, CatalogEntry>,
    /// Monotonic insert counter: breaks updated_at ties (same-second
    /// reports) deterministically in favor of the later insert
    insert_seq: std::cell::Cell<u64>,
}

impl CatalogCache {
    /// Next monotonic insert counter value for a catalog push
    pub fn next_insert_seq(&self) -> u64 {
        let n = self.insert_seq.get() + 1;
        self.insert_seq.set(n);
        n
    }

    /// Merge every agent's catalog: (author, name) rows dedupe, a name
    /// clash resolves to the newest report (insert_seq breaks same-second
    /// ties), and anchored ORs across agents so a model verifiable from
    /// any network stays verifiable.
    pub fn merged(&self) -> Vec<ModelInfo> {
        let mut best: std::collections::HashMap<(String, String, String), (i64, u64, ModelInfo)> =
            std::collections::HashMap::new();
        for entry in self.entries.values() {
            for m in &entry.models {
                let key = (m.platform.clone(), m.author.clone(), m.name.clone());
                let newer = match best.get(&key) {
                    Some((seen_at, seen_seq, _)) => {
                        entry.updated_at > *seen_at
                            || (entry.updated_at == *seen_at && entry.insert_seq > *seen_seq)
                    }
                    None => true,
                };
                if newer {
                    best.insert(key, (entry.updated_at, entry.insert_seq, m.clone()));
                }
            }
        }
        let mut out: Vec<ModelInfo> = best.into_values().map(|(_, _, m)| m).collect();
        out.sort_by(|a, b| a.author.cmp(&b.author).then(a.name.cmp(&b.name)));
        out
    }
}


/// The authenticated agent identity for one request, injected by the
/// agent-token middleware. Handlers trust this, never the self-reported
/// `x-ims-agent-id` header.
#[derive(Debug, Clone)]
pub struct AgentIdentity(pub String);

/// State shared by every axum handler, cloned cheaply by the router.
pub struct AppState {
    pub db: Arc<Mutex<Sqlite>>,
    pub runner: Arc<Runner>,
    pub cfg: Config,
    /// Seed receiver kept alive so the broadcast channel never loses its
    /// last subscriber. Handlers call `rx.resubscribe()` for a fresh stream.
    pub rx: broadcast::Receiver<Event>,
    /// Per-agent model catalogs keyed by agent id
    pub catalog: Arc<Mutex<CatalogCache>>,
    /// Auth cache for registry credentials: token sha256 hex ->
    /// (token row id, bound agent id). The revoke endpoint evicts its own
    /// entry so revocation is immediate even after a cache hit.
    pub token_cache: Arc<Mutex<std::collections::HashMap<String, (i64, String)>>>,
    /// Key used to sign the session cookie.
    pub cookie_key: Key,
}

impl AppState {
    pub fn new(db: Arc<Mutex<Sqlite>>, runner: Arc<Runner>, cfg: Config) -> Self {
        let rx = runner.subscribe();
        AppState {
            db,
            runner,
            cfg,
            rx,
            catalog: Arc::new(Mutex::new(CatalogCache::default())),
            token_cache: Arc::new(Mutex::new(std::collections::HashMap::new())),
            cookie_key: Key::generate(),
        }
    }
}


impl Clone for AppState {
    fn clone(&self) -> Self {
        AppState {
            db: self.db.clone(),
            runner: self.runner.clone(),
            cfg: self.cfg.clone(),
            rx: self.rx.resubscribe(),
            catalog: self.catalog.clone(),
            token_cache: self.token_cache.clone(),
            cookie_key: self.cookie_key.clone(),
        }
    }
}

/// Let the `PrivateCookieJar` extractor pull the signing key from state.
impl axum::extract::FromRef<AppState> for Key {
    fn from_ref(state: &AppState) -> Self {
        state.cookie_key.clone()
    }
}
