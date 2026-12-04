//! Catalog enumeration: the agent lists the models on its source node over
//! SSH and pushes them to the dispatcher periodically, so the dispatcher's
//! catalog cache stays fresh without ever holding source credentials.

use std::sync::Arc;
use std::time::Duration;

use crate::agent::client::Client;
use crate::agent::config::AgentConfig;
use crate::state::ModelInfo;

/// How often the agent re-enumerates and pushes the catalog.
const CATALOG_INTERVAL: Duration = Duration::from_secs(30);

/// The shell script run on the source node: list author dirs, then per
/// author the model dirs, probing the anchor marker, file count and byte
/// size. One exec, tab-separated output.
pub fn catalog_script(root: &str) -> String {
    let root = root.trim_end_matches('/');
    format!(
        r#"
for author in "{root}"/*/; do
  a=$(basename "$author")
  for model in "$author"*/; do
    m=$(basename "$model")
    anchor=0
    [ -f "$model.iCheck/anchor/anchor_hash.json" ] && anchor=1
    files=$(find "$model" -type f 2>/dev/null | wc -l)
    size=$(du -sb "$model" 2>/dev/null | cut -f1)
    printf '%s\t%s\t%s\t%s\t%s\n' "$a" "$m" "$size" "$files" "$anchor"
  done
done
"#
    )
}

/// Parse the tab-separated enumeration output into models. Malformed lines
/// are skipped; unparseable numbers become 0.
pub fn parse_catalog_output(out: &str) -> Vec<ModelInfo> {
    let mut models = Vec::new();
    for line in out.lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 5 {
            continue;
        }
        models.push(ModelInfo {
            author: parts[0].to_string(),
            name: parts[1].to_string(),
            size_bytes: parts[2].parse().unwrap_or(0),
            files: parts[3].parse().unwrap_or(0),
            anchored: parts[4] == "1",
        });
    }
    models
}

/// Enumerate the source node's models over SSH. The whole round-trip is
/// capped at 5s so a wedged source cannot stall the agent loop.
pub async fn enumerate(cfg: &AgentConfig) -> Result<Vec<ModelInfo>, String> {
    let script = catalog_script(&cfg.model_root);
    let ssh = tokio::time::timeout(
        Duration::from_secs(5),
        crate::exec::ssh::Ssh::connect(
            &cfg.source_host,
            &cfg.source_user,
            cfg.source_pass.as_deref(),
        ),
    )
    .await
    .map_err(|_| format!("source connect timed out: {}", cfg.source_host))?
    .map_err(|e| e.to_string())?;

    let (code, stdout, stderr) = tokio::time::timeout(Duration::from_secs(5), ssh.exec(&script))
        .await
        .map_err(|_| "source enumeration timed out".to_string())?
        .map_err(|e| e.to_string())?;
    if code != 0 {
        return Err(stderr);
    }
    Ok(parse_catalog_output(&stdout))
}

/// The periodic catalog loop: enumerate, push, sleep. Runs beside the task
/// worker in the agent binary; failures never stop the loop, they just
/// report `source_ok=false` so the UI shows the source as unreachable.
pub struct CatalogLoop;

impl CatalogLoop {
    /// Run one enumerate+push cycle. Returns the enumeration error, if
    /// any, after pushing the state to the dispatcher. A push failure
    /// (transport or auth) is text here: the catalog loop has no exit
    /// decision, the claim loop owns that.
    pub async fn cycle(cfg: &Arc<AgentConfig>, client: &Arc<Client>) -> Result<(), String> {
        match enumerate(cfg).await {
            Ok(models) => client
                .push_catalog(&models, true)
                .await
                .map_err(|e| e.to_string()),
            Err(e) => {
                // The agent holds no catalog memory: this pushes an empty
                // model list with source_ok=false, which overwrites the
                // dispatcher cache (it keeps updated_at fresh). Keeping
                // the last-good catalog is a dispatcher-side improvement.
                let _ = client.push_catalog(&[], false).await;
                Err(e)
            }
        }
    }

    /// Loop forever: an immediate cycle at startup, then every interval.
    pub async fn run(cfg: Arc<AgentConfig>, client: Arc<Client>) -> ! {
        loop {
            if let Err(e) = Self::cycle(&cfg, &client).await {
                tracing::warn!("catalog cycle failed: {e}");
            }
            tokio::time::sleep(CATALOG_INTERVAL).await;
        }
    }
}
