//! The executor abstraction for the agent worker: the five lifecycle phases
//! a claimed task goes through. `RealExecutor` performs them over SSH;
//! tests inject fakes to observe ordering and cleanup behaviour.

use std::future::Future;
use std::pin::Pin;

use crate::agent::client::Claimed;
use crate::icheck::verify::VerifyReport;
use crate::embedded::{ICHECK_AARCH64, ICHECK_X86_64};
use crate::state::ModelInfo;
use crate::transfer::progress::run_rsync;

/// Everything one task execution needs, rebuilt from the claim payload.
/// The target password travels only inside the claim (over the
/// token-guarded channel) and dies with this struct.
#[derive(Clone)]
pub struct ExecContext {
    pub task_id: i64,
    pub target_ip: String,
    pub target_user: String,
    pub target_pass: Option<String>,
    pub keyless: bool,
    pub identity: Option<String>,
    pub source_host: String,
    pub source_user: String,
    pub source_pass: Option<String>,
    pub model_root: String,
    pub target_root: String,
    pub icheck_x86_64: &'static [u8],
    pub icheck_aarch64: &'static [u8],
}

impl ExecContext {
    /// Build the context from a claim plus nothing else: every field the
    /// phases need is either in the claim or a build-time embedded binary.
    pub fn from_claim(claim: &Claimed) -> ExecContext {
        ExecContext {
            task_id: claim.id,
            target_ip: claim.ip.clone(),
            target_user: claim.user.clone(),
            target_pass: claim.pass.clone(),
            keyless: claim.keyless,
            identity: claim.identity.clone(),
            source_host: claim.source_host.clone(),
            source_user: claim.source_user.clone(),
            source_pass: claim.source_pass.clone(),
            model_root: claim.model_root.clone(),
            target_root: claim.target_root.clone(),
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
            // Source node: where rsync will run.
            let _source = crate::exec::ssh::Ssh::connect(
                &ctx.source_host,
                &ctx.source_user,
                ctx.source_pass.as_deref(),
            )
            .await
            .map_err(|e| e.to_string())?;
            // Target machine: where the ephemeral key is installed. Keyless
            // tasks authenticate with the configured identity.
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

            // Drop the private key on the source node so its rsync can
            // authenticate to the target without a password.
            let source = crate::exec::ssh::Ssh::connect(
                &ctx.source_host,
                &ctx.source_user,
                ctx.source_pass.as_deref(),
            )
            .await
            .map_err(|e| e.to_string())?;
            source
                .write_file(&source_key_path(ctx.task_id), key.private_pem.as_bytes(), 0o600)
                .await
                .map_err(|e| e.to_string())?;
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
            let source = crate::exec::ssh::Ssh::connect(
                &ctx.source_host,
                &ctx.source_user,
                ctx.source_pass.as_deref(),
            )
            .await
            .map_err(|e| e.to_string())?;
            let src = format!(
                "{}/{}/{}",
                ctx.model_root.trim_end_matches('/'),
                model.author,
                model.name
            );
            let dst = format!(
                "{}/{}/{}",
                ctx.target_root.trim_end_matches('/'),
                model.author,
                model.name
            );
            let key_path = source_key_path(ctx.task_id);
            run_rsync(
                &source,
                &src,
                &ctx.target_ip,
                &ctx.target_user,
                &dst,
                Some(&key_path),
                move |p| on_progress(p.percent, 0),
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
            let model_path = format!(
                "{}/{}/{}",
                ctx.target_root.trim_end_matches('/'),
                model.author,
                model.name
            );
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
            // Remove the private key from the source.
            if let Ok(source) = crate::exec::ssh::Ssh::connect(
                &ctx.source_host,
                &ctx.source_user,
                ctx.source_pass.as_deref(),
            )
            .await
            {
                let _ = source
                    .exec(&format!("rm -f {}", source_key_path(ctx.task_id)))
                    .await;
            }
            Ok(())
        })
    }
}

fn source_key_path(task_id: i64) -> String {
    format!("/tmp/ims-key-{task_id}")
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
