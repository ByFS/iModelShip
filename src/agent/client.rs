//! Dispatcher HTTP client for ims-agent: claim work, send reports, push the
//! source catalog. Thin wrapper around hyper's legacy client with the
//! Bearer token applied to every request.
//!
//! Errors are `String`s: the agent worker logs them and retries on the next
//! poll, so structured error types would only feed a match arm that
//! converts back to text.

use hyper::body::Bytes;
use hyper::header::{AUTHORIZATION, CONTENT_TYPE};
use hyper::{Method, Request, StatusCode, Uri};
use hyper_util::client::legacy::Client as HttpClient;
use hyper_util::rt::TokioExecutor;
use serde::{Deserialize, Serialize};
use http_body_util::{BodyExt, Full};

use crate::queue::dispatch::Report;
use crate::state::ModelInfo;

/// One claimed task, as returned by `POST /api/agent/claim`
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Claimed {
    pub id: i64,
    pub generation: i64,
    pub models: Vec<ClaimedModel>,
    pub ip: String,
    pub user: String,
    /// Target password, present unless the dispatcher was configured
    /// keyless for this task
    pub pass: Option<String>,
    pub keyless: bool,
    /// SSH private key path for the source leg, when configured
    pub identity: Option<String>,
    pub source_host: String,
    pub source_user: String,
    pub source_pass: Option<String>,
    pub model_root: String,
    pub target_root: String,
}

/// Model entry inside a claim
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaimedModel {
    pub author: String,
    pub name: String,
    pub size_bytes: u64,
    pub files: u64,
    pub anchored: bool,
    pub verify: bool,
}

/// HTTP client bound to one dispatcher, token, and agent identity
#[derive(Clone)]
pub struct Client {
    http: HttpClient<hyper_util::client::legacy::connect::HttpConnector, Full<Bytes>>,
    base: Uri,
    token: String,
    agent_id: String,
}

impl Client {
    /// Build a client for `base` (scheme://host[:port]) presenting `agent_id`
    /// on every request via the `x-ims-agent-id` header. Fails when the
    /// base is not a parseable absolute URI.
    pub fn new(base: &str, token: &str, agent_id: &str) -> Result<Client, String> {
        let uri: Uri = base.parse().map_err(|e| format!("dispatcher URL {base:?} is invalid: {e}"))?;
        if uri.scheme().is_none() || uri.host().is_none() {
            return Err(format!("dispatcher URL {base:?} must be absolute (scheme + host)"));
        }
        Ok(Client {
            http: HttpClient::builder(TokioExecutor::new()).build_http::<Full<Bytes>>(),
            base: uri,
            token: token.to_string(),
            agent_id: agent_id.to_string(),
        })
    }
    /// `POST /api/agent/claim`: `Ok(None)` on 204 (no work), the task on 200
    pub async fn claim(&self) -> Result<Option<Claimed>, String> {
        let status_body = self
            .request_json("/api/agent/claim", serde_json::json!({}))
            .await?;
        match status_body.0 {
            StatusCode::OK => {
                let task: Claimed = serde_json::from_str(&status_body.1)
                    .map_err(|e| format!("claim response is not valid JSON: {e}"))?;
                Ok(Some(task))
            }
            StatusCode::NO_CONTENT => Ok(None),
            code => Err(format!("claim failed: dispatcher returned {code}")),
        }
    }

    /// `POST /api/agent/tasks/{id}/report`. 200 -> Ok (applied or deduped
    /// stale report); 409 -> Err so the worker stops and cleans up — only
    /// a done/cancelled task answers 409 (C7).
    pub async fn report(&self, id: i64, rep: &Report) -> Result<(), String> {
        let (code, _) = self
            .request_json(&format!("/api/agent/tasks/{id}/report"), serde_json::to_value(rep).unwrap_or(serde_json::Value::Null))
            .await?;
        match code {
            StatusCode::OK => Ok(()),
            StatusCode::CONFLICT => Err(format!("report on task {id} conflicted (cancelled)")),
            c => Err(format!("report on task {id} failed: dispatcher returned {c}")),
        }
    }

    /// `POST /api/agent/catalog`: push the enumerated source models
    pub async fn push_catalog(&self, models: &[ModelInfo], source_ok: bool) -> Result<(), String> {
        let body = serde_json::json!({
            "models": models,
            "source_ok": source_ok,
        });
        let (code, _) = self.request_json("/api/agent/catalog", body).await?;
        if code.is_success() {
            Ok(())
        } else {
            Err(format!("catalog push failed: dispatcher returned {code}"))
        }
    }

    /// POST `body` as JSON to `path`, returning `(status, response body)`.
    /// Transport errors (connection refused, timeout) surface as Err.
    async fn request_json(&self, path: &str, body: serde_json::Value) -> Result<(StatusCode, String), String> {
        let uri = join_uri(&self.base, path)?;
        let req = Request::builder()
            .method(Method::POST)
            .uri(uri)
            .header(CONTENT_TYPE, "application/json")
            .header(AUTHORIZATION, format!("Bearer {}", self.token))
            .header("x-ims-agent-id", &self.agent_id)
            .body(Full::from(Bytes::from(body.to_string())))
            .map_err(|e| format!("request build failed: {e}"))?;

        let resp = self
            .http
            .request(req)
            .await
            .map_err(|e| format!("dispatcher unreachable: {e}"))?;
        let status = resp.status();
        let bytes = BodyExt::collect(resp.into_body())
            .await
            .map_err(|e| format!("response read failed: {e}"))?
            .to_bytes();
        Ok((status, String::from_utf8_lossy(&bytes).into_owned()))
    }
}

/// Append `path` to the base URI, keeping scheme + authority
fn join_uri(base: &Uri, path: &str) -> Result<Uri, String> {
    let scheme = base.scheme().ok_or_else(|| "base URL has no scheme".to_string())?;
    let authority = base.authority().ok_or_else(|| "base URL has no authority".to_string())?;
    let s = format!("{scheme}://{authority}{path}");
    s.parse().map_err(|e| format!("built invalid URI {s:?}: {e}"))
}

