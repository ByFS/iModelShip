//! The executor abstraction for the agent worker: the five lifecycle phases
//! a claimed task goes through. `RealExecutor` performs them over SSH to the
//! target and a local rsync from the model repository; tests inject fakes
//! to observe ordering and cleanup behaviour.

use std::future::Future;
use std::pin::Pin;

use crate::agent::client::Claimed;
use crate::agent::config::AgentConfig;
use crate::icheck::verify::VerifyReport;
use crate::embedded::{ICHECK_AARCH64, ICHECK_X86_64};
use crate::state::ModelInfo;
use crate::transfer::progress::run_rsync;

/// Everything one task execution needs: the dispatcher's claim plus the
/// agent's own local configuration. The target password travels only
/// inside the claim (over the token-guarded channel); the model repo
/// root, target root and keyless identity come from `AgentConfig` and
/// die with this struct.
#[derive(Clone)]
pub struct ExecContext {
    pub task_id: i64,
    pub target_ip: String,
    pub target_user: String,
    pub target_pass: Option<String>,
    pub keyless: bool,
    /// Keyless private key path on this machine (`IMS_IDENTITY`)
    pub identity: Option<String>,
    /// Model repository root on this machine (`IMS_MODEL_ROOT`)
    pub model_root: String,
    /// Destination root on the target machine
    pub target_root: String,
    pub icheck_x86_64: &'static [u8],
    pub icheck_aarch64: &'static [u8],
}

impl ExecContext {
    /// Build the context from the claim plus the agent's local config:
    /// the dispatcher ships only task and target credentials, every
    /// path and identity is this machine's own. One exception: a
    /// task-level `target_root` from the claim overrides the local
    /// `IMS_TARGET_ROOT` default — the submitter pinned where this one
    /// task must land.
    pub fn from_claim(claim: &Claimed, cfg: &AgentConfig) -> ExecContext {
        ExecContext {
            task_id: claim.id,
            target_ip: claim.ip.clone(),
            target_user: claim.user.clone(),
            target_pass: claim.pass.clone(),
            keyless: claim.keyless,
            identity: cfg.identity.clone(),
            model_root: cfg.model_root.clone(),
            target_root: claim
                .target_root
                .clone()
                .unwrap_or_else(|| cfg.target_root.clone()),
            icheck_x86_64: ICHECK_X86_64,
            icheck_aarch64: ICHECK_AARCH64,
        }
    }
}

/// The five phases of one task. Every method is object-safe and returns a
/// boxed future so tests can substitute fakes.
pub trait TaskExecutor: Send + Sync {
    /// Prove both SSH legs open (source for rsync, target for the key)
    fn connect(&self, ctx: &ExecContext)
        -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;

    /// Install the ephemeral key on the target and stage the private half
    /// on the source
    fn install_key(
        &self,
        ctx: &ExecContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;

    /// rsync one model from source to target, streaming progress
    fn transfer(
        &self,
        ctx: &ExecContext,
        model: &ModelInfo,
        on_progress: ProgressSink,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;

    /// Run the embedded icheck against one transferred model
    fn verify(
        &self,
        ctx: &ExecContext,
        model: &ModelInfo,
    ) -> Pin<Box<dyn Future<Output = Result<VerifyReport, String>> + Send>>;

    /// Remove the ephemeral key from the target and the private key from
    /// the source; best-effort, never fails the task
    fn remove_key(
        &self,
        ctx: &ExecContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;
}

/// A `Send` progress callback: (percent, bytes_per_second)
pub type ProgressSink = Box<dyn FnMut(f32, u64) + Send + 'static>;

/// The production executor: every phase is real SSH work.
pub struct RealExecutor;

impl TaskExecutor for RealExecutor {
    fn connect(
        &self,
        ctx: &ExecContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> {
        let ctx = ctx.clone();
        Box::pin(async move {
            // The model repository is on this machine: the only leg to
            // prove is the target, where the ephemeral key is installed.
            // Keyless tasks authenticate with the configured identity.
            let _target = connect_target(&ctx).await?;
            Ok(())
        })
    }

    fn install_key(
        &self,
        ctx: &ExecContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> {
        let ctx = ctx.clone();
        Box::pin(async move {
            let key = crate::exec::ssh::generate_ephemeral_key(ctx.task_id)
                .map_err(|e| e.to_string())?;

            // Inject the public key into the target's authorized_keys.
            let target = connect_target(&ctx).await?;
            target
                .install_key(&key.authorized_keys_line)
                .await
                .map_err(|e| e.to_string())?;

            // Stage the private key on the local disk so rsync's remote
            // shell can authenticate this machine to the target without
            // a password. ssh REJECTS private keys that are readable by
            // others, so the mode is forced to 0600 — fs::write alone
            // inherits the process umask (0644 under the common 022),
            // which would make every keyless-less transfer fail with
            // "UNPROTECTED PRIVATE KEY FILE".
            let path = source_key_path(ctx.task_id);
            std::fs::write(&path, key.private_pem.as_bytes())
                .map_err(|e| format!("cannot stage ephemeral key locally: {e}"))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                    .map_err(|e| format!("cannot chmod staged key: {e}"))?;
            }
            Ok(())
        })
    }

    fn transfer(
        &self,
        ctx: &ExecContext,
        model: &ModelInfo,
        on_progress: ProgressSink,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> {
        let ctx = ctx.clone();
        let model = model.clone();
        let mut on_progress = on_progress;
        Box::pin(async move {
            // Trailing slash on the source: rsync then copies the model
            // directory's CONTENTS into the destination instead of
            // nesting the directory itself inside it (src "M1" -> dst
            // ".../M1" without the slash would land files in
            // ".../M1/M1/"). The destination is exactly where the model
            // lives on the target — same shape on both ends.
            let src = format!("{}/", path_for_model(ctx.model_root.trim_end_matches('/'), &model));
            let dst = path_for_model(ctx.target_root.trim_end_matches('/'), &model);
            let key_path = source_key_path(ctx.task_id);

            // rsync only creates the LAST path component of the
            // destination; on a fresh target the platform/author
            // parents above the model dir do not exist and rsync dies
            // with "mkdir failed: No such file or directory". The
            // management leg (ephemeral key or keyless identity — the
            // same one every other phase uses) prepares the parent
            // chain first.
            let parent = match dst.rfind('/') {
                Some(i) => &dst[..i],
                None => "/",
            };
            let ssh = connect_target(&ctx).await?;
            let (code, _, stderr) = ssh
                .exec(&format!("mkdir -p {}", crate::exec::ssh::shell_escape(parent)))
                .await
                .map_err(|e| e.to_string())?;
            if code != 0 {
                return Err(format!("cannot prepare target dir {parent:?}: {stderr}"));
            }

            // rsync runs right here: the repository is local, the data
            // plane goes this machine -> target directly, never through
            // the dispatcher. The sink derives the transfer speed from
            // consecutive progress bytes: (bytes_now - bytes_then) /
            // elapsed seconds, bytes/s the report carries
            let mut last: Option<(std::time::Instant, u64)> = None;
            run_rsync(
                &src,
                &ctx.target_ip,
                &ctx.target_user,
                &dst,
                Some(&key_path),
                move |p| {
                    let speed = match last {
                        Some((t, b)) => {
                            let dt = t.elapsed().as_secs_f64();
                            if dt > 0.0 && p.bytes >= b {
                                ((p.bytes - b) as f64 / dt) as u64
                            } else {
                                0
                            }
                        }
                        None => 0,
                    };
                    last = Some((std::time::Instant::now(), p.bytes));
                    on_progress(p.percent, speed);
                },
            )
            .await
            .map_err(|e| e.to_string())
        })
    }

    fn verify(
        &self,
        ctx: &ExecContext,
        model: &ModelInfo,
    ) -> Pin<Box<dyn Future<Output = Result<VerifyReport, String>> + Send>> {
        let ctx = ctx.clone();
        let model = model.clone();
        Box::pin(async move {
            let target = connect_target(&ctx).await?;
            let arch = crate::icheck::verify::Arch::detect(&target)
                .await
                .map_err(|e| e.to_string())?;
            let bin = match arch {
                crate::icheck::verify::Arch::X86_64 => ctx.icheck_x86_64,
                crate::icheck::verify::Arch::Aarch64 => ctx.icheck_aarch64,
            };
            if bin.is_empty() {
                return Err(format!(
                    "embedded icheck binary for {} is missing (rebuild with it in embedded/)",
                    arch.as_str()
                ));
            }
            let model_path = path_for_model(ctx.target_root.trim_end_matches('/'), &model);
            crate::icheck::verify::verify_model(&target, ctx.task_id, &model_path, arch, bin)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn remove_key(
        &self,
        ctx: &ExecContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> {
        let ctx = ctx.clone();
        Box::pin(async move {
            // Remove the public key line from the target.
            if let Ok(target) = connect_target(&ctx).await {
                let _ = target
                    .remove_key(&format!("ims-task-{}", ctx.task_id))
                    .await;
            }
            // Remove the staged private key from the local disk.
            let _ = std::fs::remove_file(source_key_path(ctx.task_id));
            Ok(())
        })
    }
}

fn source_key_path(task_id: i64) -> String {
    format!("/tmp/ims-key-{task_id}")
}

/// Model directory under `root`, platform-aware: three-level
/// repositories place models at root/platform/author/name (platform
/// from the catalog, e.g. HuggingFace/ModelScope); an empty platform
/// is the two-level layout and falls back to root/author/name, exactly
/// the pre-platform path. Every path-facing consumer (transfer src and
/// dst, verify target) funnels through this one helper so the layouts
/// can never drift apart.
pub fn path_for_model(root: &str, m: &ModelInfo) -> String {
    let root = root.trim_end_matches('/');
    if m.platform.is_empty() {
        format!("{root}/{}/{}", m.author, m.name)
    } else {
        format!("{root}/{}/{}/{}", m.platform, m.author, m.name)
    }
}

/// Connect to the target machine using the configured identity when the
/// task is keyless, otherwise using the claim's target password.
async fn connect_target(ctx: &ExecContext) -> Result<crate::exec::ssh::Ssh, String> {
    if ctx.keyless {
        let identity = ctx
            .identity
            .as_deref()
            .ok_or_else(|| "keyless login requires IMS_IDENTITY to be set".to_string())?;
        crate::exec::ssh::Ssh::connect_with_key(&ctx.target_ip, &ctx.target_user, identity)
            .await
            .map_err(|e| e.to_string())
    } else {
        crate::exec::ssh::Ssh::connect(&ctx.target_ip, &ctx.target_user, ctx.target_pass.as_deref())
            .await
            .map_err(|e| e.to_string())
    }
}
