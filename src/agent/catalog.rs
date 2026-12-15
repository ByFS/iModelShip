//! Catalog enumeration: the agent lists the models on its source node and
//! pushes them to the dispatcher periodically, so the dispatcher's
//! catalog cache stays fresh without the dispatcher holding source
//! credentials.
//!
//! Two enumeration paths, chosen by `IMS_SOURCE_HOST`:
//! - unset: the agent runs on (or beside) the source node and walks the
//!   local filesystem directly — no SSH leg, no credentials
//! - set: a genuinely remote source node, scanned over SSH with the
//!   existing tab-separated script
//!
//! Both produce the same `ModelInfo` list. A directory counts as a model
//! when it holds at least one non-directory entry, so three-level
//! layouts (root/platform/author/model, e.g. HuggingFace and ModelScope
//! platform layers) enumerate fully while platform directories
//! themselves — pure subdirectory containers — are not reported.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::agent::client::Client;
use crate::agent::config::AgentConfig;
use crate::state::ModelInfo;

/// How often the agent re-enumerates and pushes the catalog.
const CATALOG_INTERVAL: Duration = Duration::from_secs(30);

/// The shell script run on the remote repository: walk from the root,
/// reporting every directory that directly holds a file (same model
/// criterion as the local walker), with author = parent dir, platform =
/// the first-level directory under the root, anchor probe, file count
/// and byte size. One exec, tab-separated output; pure container
/// directories are descended, not reported.
pub fn catalog_script(root: &str) -> String {
    let root = root.trim_end_matches('/');
    format!(
        r#"
walk() {{
  dir="$1"
  for entry in "$dir"/*/; do
    [ -d "$entry" ] || continue
    # Platform of this subtree: the caller's platform if we are already
    # inside one, else this entry's own name (the root's children ARE
    # the platform layer). Computed per entry — never assigned to the
    # caller's variable, which would leak to the next loop iteration.
    if [ -n "$2" ]; then
      sub_platform="$2"
    else
      sub_platform=$(basename "$entry")
    fi
    if find "$entry" -maxdepth 1 -type f 2>/dev/null | head -1 | grep -q .; then
      # This directory holds files directly: it is a model. Stats
      # exclude the same set icheck itself ignores: anchor bookkeeping
      # (.iCheck), VCS (.git), caches (.cache/__pycache__) and lock
      # files — otherwise anchoring a 3-file model counts its own
      # .iCheck contents as model files
      files=$(find "$entry" \
        \( -name .iCheck -o -name .git -o -name .cache -o -name __pycache__ \) -prune -o \
        -type f ! -name '*.lock' -print 2>/dev/null | wc -l)
      size=$(du -sb --exclude=.iCheck --exclude=.git --exclude=.cache \
        --exclude=__pycache__ --exclude='*.lock' "$entry" 2>/dev/null | cut -f1)
      anchor=0
      [ -f "$entry.iCheck/anchor/anchor_hash.json" ] && anchor=1
      a=$(basename "$(dirname "$entry")")
      m=$(basename "$entry")
      printf '%s\t%s\t%s\t%s\t%s\t%s\n' "$sub_platform" "$a" "$m" "$size" "$files" "$anchor"
    else
      # Pure container: descend with this subtree's platform
      walk "$entry" "$sub_platform"
    fi
  done
}}
walk "{root}" ""
"#
    )
}

/// Parse the tab-separated enumeration output into models. Malformed
/// lines are skipped; unparseable numbers become 0. Lines with five
/// fields come from an older script without the platform column and
/// keep an empty platform.
pub fn parse_catalog_output(out: &str) -> Vec<ModelInfo> {
    let mut models = Vec::new();
    for line in out.lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 5 {
            continue;
        }
        let (platform, author, name) = if parts.len() >= 6 {
            (
                parts[0].to_string(),
                parts[1].to_string(),
                parts[2].to_string(),
            )
        } else {
            (String::new(), parts[0].to_string(), parts[1].to_string())
        };
        let (size, files, anchored) = if parts.len() >= 6 {
            (
                parts[3].parse().unwrap_or(0),
                parts[4].parse().unwrap_or(0),
                parts[5] == "1",
            )
        } else {
            (
                parts[2].parse().unwrap_or(0),
                parts[3].parse().unwrap_or(0),
                parts[4] == "1",
            )
        };
        models.push(ModelInfo {
            author,
            name,
            size_bytes: size,
            files,
            anchored,
            platform,
        });
    }
    models
}

/// Enumerate the source node's models. `IMS_SOURCE_HOST` set -> SSH scan
/// of the remote node (round-trip capped at 5s so a wedged source cannot
/// stall the agent loop); unset -> walk the local `model_root` directly,
/// no SSH leg and no credentials.
pub async fn enumerate(cfg: &AgentConfig) -> Result<Vec<ModelInfo>, String> {
    match &cfg.source_host {
        Some(host) => enumerate_ssh(cfg, host).await,
        None => {
            // Local disk reads are blocking work: keep them off the
            // async loop; the agent's claim polling stays responsive
            let root = cfg.model_root.clone();
            tokio::task::spawn_blocking(move || enumerate_local(&root))
                .await
                .map_err(|e| format!("local enumeration task failed: {e}"))?
        }
    }
}

/// The SSH scan: run the tab-separated enumeration script on the remote
/// source node, then parse its output.
async fn enumerate_ssh(cfg: &AgentConfig, host: &str) -> Result<Vec<ModelInfo>, String> {
    let script = catalog_script(&cfg.model_root);
    let ssh = tokio::time::timeout(
        Duration::from_secs(5),
        crate::exec::ssh::Ssh::connect(host, &cfg.source_user, cfg.source_pass.as_deref()),
    )
    .await
    .map_err(|_| format!("source connect timed out: {host}"))?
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

/// Walk a local model root. A directory is a model when it directly holds
/// at least one non-directory entry; pure containers (only subdirectories)
/// descend instead. This enumerates both the flat author/model layout
/// the SSH script assumes and deeper platform/author/model layouts
/// (HuggingFace, ModelScope) without reporting the platform layers as
/// models. author = parent directory name, name = the model directory's
/// own name; platform = the first-level directory under the root the
/// model hangs from (equal to the author on flat layouts).
fn enumerate_local(root: &str) -> Result<Vec<ModelInfo>, String> {
    let root = Path::new(root);
    let mut models = Vec::new();
    // Directories still to consider: (path, depth from root, the
    // first-level directory name this subtree hangs from). Depth 0 is
    // the configured root itself, which is never a model and carries no
    // platform yet.
    let mut stack: Vec<(PathBuf, usize, String)> = vec![(root.to_path_buf(), 0, String::new())];
    while let Some((dir, depth, platform)) = stack.pop() {
        let entries = dir
            .read_dir()
            .map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
        // One pass over the entries: direct file content vs subdirectories
        let mut has_file = false;
        let mut subdirs = Vec::new();
        for entry in entries {
            let Ok(entry) = entry else { continue };
            let path = entry.path();
            if path.is_dir() {
                subdirs.push(path);
            } else {
                has_file = true;
            }
        }
        if depth > 0 && has_file {
            // Holds files: this directory is a model
            let author = dir
                .parent()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let name = dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let (size_bytes, files) = dir_stats(&dir);
            let anchored = dir.join(".iCheck/anchor/anchor_hash.json").is_file();
            models.push(ModelInfo {
                author,
                name,
                size_bytes,
                files,
                anchored,
                platform,
            });
        } else {
            // The root, or a pure container directory: descend. Depth-1
            // children set (or keep) the platform for their subtree —
            // for flat layouts the platform IS the author-level
            // directory, matching the definition "first-level dir name"
            for sub in subdirs {
                let sub_platform = if depth == 0 {
                    sub.file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default()
                } else {
                    platform.clone()
                };
                stack.push((sub, depth + 1, sub_platform));
            }
        }
    }
    // Deterministic order: the stack pops in reverse, tests and the UI
    // should not depend on readdir order
    models.sort_by(|a, b| (&a.author, &a.name).cmp(&(&b.author, &b.name)));
    Ok(models)
}

/// Directories excluded from model stats — the same set icheck itself
/// ignores: its own anchor bookkeeping, VCS, and caches must not inflate
/// a model's file count or byte size (anchoring a 3-file model counted
/// its .iCheck contents as model files, 3 became 6).
const EXCLUDED_DIRS: [&str; 4] = [".iCheck", ".git", ".cache", "__pycache__"];

fn excluded_dir(name: &std::ffi::OsStr) -> bool {
    let name = name.to_string_lossy();
    EXCLUDED_DIRS.iter().any(|d| *d == name.as_ref())
}

/// Recursive byte size and file count of a directory — the `du -sb` +
/// `find -type f | wc -l` pair the SSH script computes, with the same
/// exclusions (`.iCheck`/`.git`/`.cache`/`__pycache__` directories,
/// `*.lock` files). The model directory itself (depth 0) always counts,
/// matching the script, where `find` only ever prunes the model's
/// children.
fn dir_stats(dir: &Path) -> (u64, u64) {
    let mut size: u64 = 0;
    let mut files = 0;
    let walker = walkdir::WalkDir::new(dir).into_iter().filter_entry(|e| {
        if e.depth() == 0 {
            return true;
        }
        if e.file_type().is_dir() {
            !excluded_dir(e.file_name())
        } else {
            !e.file_name().to_string_lossy().ends_with(".lock")
        }
    });
    for entry in walker.filter_map(|e| e.ok()) {
        if let Ok(meta) = entry.metadata() {
            if meta.is_file() {
                size = size.saturating_add(meta.len());
                files += 1;
            }
        }
    }
    (size, files)
}

/// The periodic catalog loop: enumerate, push, sleep. Runs beside the task
/// worker in the agent binary; failures never stop the loop, they just
/// report `source_ok=false` so the UI shows the source as unreachable.
pub struct CatalogLoop;

/// How long a PUSH failure waits before retrying — but only until the
/// first successful push. The dispatcher commonly starts after the agent
/// (agent first, ims second); without this, a failed first push aligns
/// with the 30s period and the model tree stays blank for up to a full
/// period after the dispatcher is already up.
const RETRY_SECS_FAST: Duration = Duration::from_secs(2);

/// One cycle's failure, tagged by where it happened so the loop can
/// pick a retry cadence: only dispatcher-side (push) failures before the
/// first success retry fast — a dispatcher that is still starting is
/// worth polling; a local disk problem is not.
#[derive(Debug)]
pub enum CycleError {
    /// The local model root could not be enumerated
    Enumerate(String),
    /// The dispatcher rejected or never received the push
    Push(String),
}

impl std::fmt::Display for CycleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CycleError::Enumerate(m) | CycleError::Push(m) => write!(f, "{m}"),
        }
    }
}

impl CatalogLoop {
    /// Run one enumerate+push cycle. Returns the failure, if any, after
    /// pushing the state to the dispatcher. The catalog loop itself has
    /// no exit decision — the claim loop owns that — so callers only
    /// read the error to log it or to pick a retry cadence.
    pub async fn cycle(cfg: &Arc<AgentConfig>, client: &Arc<Client>) -> Result<(), CycleError> {
        match enumerate(cfg).await {
            Ok(models) => client
                .push_catalog(&models, true)
                .await
                .map_err(|e| CycleError::Push(e.to_string())),
            Err(e) => {
                // The agent holds no catalog memory: this pushes an empty
                // model list with source_ok=false, which overwrites the
                // dispatcher cache (it keeps updated_at fresh). Keeping
                // the last-good catalog is a dispatcher-side improvement.
                let _ = client.push_catalog(&[], false).await;
                Err(CycleError::Enumerate(e))
            }
        }
    }

    /// Loop forever: an immediate cycle at startup, then every interval.
    ///
    /// Until the FIRST successful push, a push-level failure retries on
    /// the fast cadence (the dispatcher may still be starting). After
    /// that first success every cycle — success or failure — follows the
    /// 30s period, so a down dispatcher never gets hammered.
    /// Enumeration failures always keep the slow cadence: they are local
    /// disk problems, and fast retries would just rescan for nothing.
    pub async fn run(cfg: Arc<AgentConfig>, client: Arc<Client>) -> ! {
        let mut pushed_once = false;
        loop {
            let fast = match Self::cycle(&cfg, &client).await {
                Ok(()) => {
                    pushed_once = true;
                    false
                }
                Err(e) => {
                    tracing::warn!("catalog cycle failed: {e}");
                    // Fast retries only while the dispatcher has never
                    // accepted a push from this run
                    matches!(e, CycleError::Push(_)) && !pushed_once
                }
            };
            tokio::time::sleep(if fast {
                RETRY_SECS_FAST
            } else {
                CATALOG_INTERVAL
            })
            .await;
        }
    }
}

#[cfg(test)]
mod dir_stats_tests {
    use super::*;
    use std::fs;

    /// The production miscount: anchoring a 3-file model created
    /// .iCheck bookkeeping that got counted as model files (3 became 6).
    /// Stats must exclude .iCheck/.git/.cache/__pycache__ directories
    /// and *.lock files, exactly like the SSH script.
    #[test]
    fn dir_stats_excludes_icheck_and_locks() {
        let base = std::env::temp_dir().join(format!("ims-dirstats-{}", std::process::id()));
        let model = base.join("M1");
        fs::create_dir_all(model.join(".iCheck/anchor")).unwrap();
        fs::create_dir_all(model.join(".git")).unwrap();
        fs::create_dir_all(model.join("__pycache__")).unwrap();
        fs::write(model.join("a.bin"), vec![0u8; 100]).unwrap();
        fs::write(model.join("b.bin"), vec![0u8; 200]).unwrap();
        fs::write(model.join("c.bin"), vec![0u8; 300]).unwrap();
        fs::write(model.join("leftover.lock"), vec![0u8; 400]).unwrap();
        fs::write(
            model.join(".iCheck/anchor/anchor_hash.json"),
            vec![0u8; 500],
        )
        .unwrap();
        fs::write(model.join(".git/config"), vec![0u8; 600]).unwrap();
        fs::write(model.join("__pycache__/m.cpython-313.pyc"), vec![0u8; 700]).unwrap();
        let (size, files) = dir_stats(&model);
        assert_eq!(files, 3, "only the model's own files count");
        assert_eq!(size, 600, "size excludes anchor/vcs/cache/lock bytes");
        let _ = fs::remove_dir_all(&base);
    }
}
