//! Dispatcher HTTP client for ims-agent: claim work, send reports, push the
//! source catalog. Thin wrapper around hyper's legacy client with the
//! Bearer token applied to every request.
//!
//! Errors are `ClientError`: the worker loop retries `Transport` forever
//! (network transients), but escalates on `Unauthorized` (revoked
//! credential — exit after a run of them) and `Conflict` (cancelled task
//! — drop it after key cleanup).

use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::header::{AUTHORIZATION, CONTENT_TYPE};
use hyper::{Method, Request, StatusCode, Uri};
use hyper_util::client::legacy::Client as HttpClient;
use hyper_util::rt::TokioExecutor;
use serde::{Deserialize, Serialize};

use crate::queue::dispatch::Report;
use crate::state::ModelInfo;

/// What went wrong talking to the dispatcher
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientError {
    /// Connection refused, timeout, DNS, malformed response body: retry
    /// on the next poll, the dispatcher may just be restarting
    Transport(String),
    /// HTTP 401: the presented credential is revoked or unknown. A run of
    /// these means the agent should stop, not spin
    Unauthorized,
    /// HTTP 409: the task is done/cancelled (C7) — cleanup and drop it
    Conflict(String),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::Transport(m) => write!(f, "{m}"),
            ClientError::Unauthorized => write!(f, "dispatcher rejected the credential (401)"),
            ClientError::Conflict(m) => write!(f, "{m}"),
        }
    }
}

/// Map an HTTP status to `Unauthorized`/`Conflict`/`Transport` so callers
/// can match without string parsing. `what` names the call for the message.
fn map_status(what: &str, code: StatusCode) -> ClientError {
    match code {
        StatusCode::UNAUTHORIZED => ClientError::Unauthorized,
        StatusCode::CONFLICT => ClientError::Conflict(format!("{what} conflicted (cancelled)")),
        c => ClientError::Transport(format!("{what} failed: dispatcher returned {c}")),
    }
}

/// One claimed task, as returned by `POST /api/agent/claim`.
///
/// The payload carries only what the dispatcher alone knows. The model
/// repo root and keyless identity are the agent's own configuration
/// (`AgentConfig`): the repo directory always lives on the machine
/// running the agent, so the dispatcher never ships repository or
/// identity credentials. `target_root` is the one exception — a
/// submitter may pin a task-level landing root; `None` means the
/// agent's own `IMS_TARGET_ROOT` default applies. It deserializes as
/// missing too, so an older dispatcher's claim still parses.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Claimed {
    pub id: i64,
    pub generation: i64,
    pub models: Vec<ClaimedModel>,
    pub ip: String,
    pub user: String,
    /// Target password, present unless the task was submitted keyless
    pub pass: Option<String>,
    pub keyless: bool,
    /// Task-level landing root override; missing/None = local default
    #[serde(default)]
    pub target_root: Option<String>,
}

/// Model entry inside a claim
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaimedModel {
    pub author: String,
    pub name: String,
    /// Repository platform (three-level layout path component); empty =
    /// two-level layout, paths fall back to root/author/name. Missing in
    /// older dispatcher payloads (serde default) for the same reason.
    #[serde(default)]
    pub platform: String,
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
        let uri: Uri = base
            .parse()
            .map_err(|e| format!("dispatcher URL {base:?} is invalid: {e}"))?;
        if uri.scheme().is_none() || uri.host().is_none() {
            return Err(format!(
                "dispatcher URL {base:?} must be absolute (scheme + host)"
            ));
        }
        Ok(Client {
            http: HttpClient::builder(TokioExecutor::new()).build_http::<Full<Bytes>>(),
            base: uri,
            token: token.to_string(),
            agent_id: agent_id.to_string(),
        })
    }
    /// `POST /api/agent/claim`: `Ok(None)` on 204 (no work), the task on
    /// 200. 401 maps to `Unauthorized` so the worker can count a run of
    /// rejections and stop instead of spinning on a revoked credential
    pub async fn claim(&self) -> Result<Option<Claimed>, ClientError> {
        let status_body = self
            .request_json("/api/agent/claim", serde_json::json!({}))
            .await?;
        match status_body.0 {
            StatusCode::OK => {
                let task: Claimed = serde_json::from_str(&status_body.1).map_err(|e| {
                    ClientError::Transport(format!("claim response is not valid JSON: {e}"))
                })?;
                Ok(Some(task))
            }
            StatusCode::NO_CONTENT => Ok(None),
            code => Err(map_status("claim", code)),
        }
    }

    /// `POST /api/agent/tasks/{id}/report`. 200 -> Ok (applied or deduped
    /// stale report); 409 -> `Conflict` so the worker stops and cleans up
    /// — only a done/cancelled task answers 409 (C7); 401 -> `Unauthorized`
    pub async fn report(&self, id: i64, rep: &Report) -> Result<(), ClientError> {
        let (code, _) = self
            .request_json(
                &format!("/api/agent/tasks/{id}/report"),
                serde_json::to_value(rep).unwrap_or(serde_json::Value::Null),
            )
            .await?;
        match code {
            StatusCode::OK => Ok(()),
            code => Err(map_status(&format!("report on task {id}"), code)),
        }
    }

    /// `POST /api/agent/catalog`: push the enumerated source models
    pub async fn push_catalog(
        &self,
        models: &[ModelInfo],
        source_ok: bool,
    ) -> Result<(), ClientError> {
        let body = serde_json::json!({
            "models": models,
            "source_ok": source_ok,
        });
        let (code, _) = self.request_json("/api/agent/catalog", body).await?;
        if code.is_success() {
            Ok(())
        } else {
            Err(map_status("catalog push", code))
        }
    }

    /// POST `body` as JSON to `path`, returning `(status, response body)`.
    /// Connection-level failures surface as `Transport`.
    async fn request_json(
        &self,
        path: &str,
        body: serde_json::Value,
    ) -> Result<(StatusCode, String), ClientError> {
        let uri = join_uri(&self.base, path)?;
        let req = Request::builder()
            .method(Method::POST)
            .uri(uri)
            .header(CONTENT_TYPE, "application/json")
            .header(AUTHORIZATION, format!("Bearer {}", self.token))
            .header("x-ims-agent-id", &self.agent_id)
            .body(Full::from(Bytes::from(body.to_string())))
            .map_err(|e| ClientError::Transport(format!("request build failed: {e}")))?;

        let resp = self
            .http
            .request(req)
            .await
            .map_err(|e| ClientError::Transport(format!("dispatcher unreachable: {e}")))?;
        let status = resp.status();
        let bytes = BodyExt::collect(resp.into_body())
            .await
            .map_err(|e| ClientError::Transport(format!("response read failed: {e}")))?
            .to_bytes();
        Ok((status, String::from_utf8_lossy(&bytes).into_owned()))
    }
}

/// Append `path` to the base URI, keeping scheme + authority
fn join_uri(base: &Uri, path: &str) -> Result<Uri, ClientError> {
    let scheme = base
        .scheme()
        .ok_or_else(|| ClientError::Transport("base URL has no scheme".to_string()))?;
    let authority = base
        .authority()
        .ok_or_else(|| ClientError::Transport("base URL has no authority".to_string()))?;
    let s = format!("{scheme}://{authority}{path}");
    s.parse()
        .map_err(|e| ClientError::Transport(format!("built invalid URI {s:?}: {e}")))
}
