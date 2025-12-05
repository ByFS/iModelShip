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
}

impl ModelInfo {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "author": self.author,
            "name": self.name,
            "size_bytes": self.size_bytes,
            "files": self.files,
            "anchored": self.anchored,
        })
    }
}

/// Agent-reported model catalog plus source reachability, refreshed by
/// `POST /api/agent/catalog`. Empty (or stale) until an agent reports (C13).
#[derive(Debug, Clone, Default)]
pub struct CatalogCache {
    pub models: Vec<ModelInfo>,
    pub source_ok: bool,
    pub updated_at: i64,
}


/// State shared by every axum handler, cloned cheaply by the router.
pub struct AppState {
    pub db: Arc<Mutex<Sqlite>>,
    pub runner: Arc<Runner>,
    pub cfg: Config,
    /// Seed receiver kept alive so the broadcast channel never loses its
    /// last subscriber. Handlers call `rx.resubscribe()` for a fresh stream.
    pub rx: broadcast::Receiver<Event>,
    /// Last catalog reported by an agent; empty until then.
    pub catalog: Arc<Mutex<CatalogCache>>,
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
