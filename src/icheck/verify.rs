//! iCheck verify integration: exit-code judgment, report parsing, and
//! embedded-binary push + execution on the target.

use serde::Deserialize;

use crate::exec::ssh::{shell_escape, Ssh, SshError};

/// Final verdict of a verify run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyResult {
    Pass,
    Fail,
}

/// A parsed `icheck verify` report.
#[derive(Debug, Clone, PartialEq)]
pub struct VerifyReport {
    pub files: u64,
    pub passed: u64,
    pub failed: u64,
    pub added: u64,
    pub result: VerifyResult,
    pub lines: Vec<String>,
}

/// Map an `icheck verify` exit code to a verdict.
///
/// 0 = pass, 1 = set-level diff, 2 = content hash mismatch, 3 = tool/data
/// fault. Only 0 is a pass; every other code fails the verification.
pub fn judge(exit_code: i32) -> VerifyResult {
    match exit_code {
        0 => VerifyResult::Pass,
        _ => VerifyResult::Fail,
    }
}

#[derive(Debug, Deserialize)]
struct RawReport {
    files: u64,
    passed: u64,
    failed: u64,
    #[serde(default)]
    added: u64,
    #[serde(default)]
    result: Option<String>,
    #[serde(default)]
    lines: Vec<String>,
}

/// Parse an `icheck verify --json` report. The `result` field is optional:
/// when absent it derives from the `failed` count.
pub fn parse_json(s: &str) -> Result<VerifyReport, serde_json::Error> {
    let raw: RawReport = serde_json::from_str(s)?;
    let result = match raw.result.as_deref() {
        Some("pass") => VerifyResult::Pass,
        Some("fail") => VerifyResult::Fail,
        _ => {
            if raw.failed == 0 {
                VerifyResult::Pass
            } else {
                VerifyResult::Fail
            }
        }
    };
    Ok(VerifyReport {
        files: raw.files,
        passed: raw.passed,
        failed: raw.failed,
        added: raw.added,
        result,
        lines: raw.lines,
    })
}

/// Parse the *human-readable* `icheck verify` output (the current format,
/// since iCheck has no `--json` yet). Extracts the `Files:`/`Passed:`/
/// `Failed:`/`Added:` summary lines, the `Result:` line, and every
/// `[PASS]`/`[FAIL]`/`[MISSING]`/`[ADDED]`/`[UNREADABLE]` per-file line.
pub fn parse_human_report(s: &str) -> VerifyReport {
    let mut files = 0u64;
    let mut passed = 0u64;
    let mut failed = 0u64;
    let mut added = 0u64;
    let mut result = VerifyResult::Fail;
    let mut lines = Vec::new();

    for line in s.lines() {
        let t = line.trim();
        if let Some(v) = t.strip_prefix("Files:") {
            files = v.trim().parse().unwrap_or(0);
        } else if let Some(v) = t.strip_prefix("Passed:") {
            passed = v.trim().parse().unwrap_or(0);
        } else if let Some(v) = t.strip_prefix("Failed:") {
            failed = v.trim().parse().unwrap_or(0);
        } else if let Some(v) = t.strip_prefix("Added:") {
            added = v.trim().parse().unwrap_or(0);
        } else if let Some(v) = t.strip_prefix("Result:") {
            result = if v.trim() == "PASS" {
                VerifyResult::Pass
            } else {
                VerifyResult::Fail
            };
        } else if t.starts_with("[PASS]")
            || t.starts_with("[FAIL]")
            || t.starts_with("[MISSING]")
            || t.starts_with("[ADDED]")
            || t.starts_with("[UNREADABLE]")
        {
            lines.push(t.to_string());
        }
    }

    VerifyReport {
        files,
        passed,
        failed,
        added,
        result,
        lines,
    }
}

/// Target CPU architecture, used to pick the embedded icheck binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arch {
    X86_64,
    Aarch64,
}

impl Arch {
    pub fn as_str(&self) -> &'static str {
        match self {
            Arch::X86_64 => "x86_64",
            Arch::Aarch64 => "aarch64",
        }
    }

    /// Detect the target's architecture by running `uname -m` over SSH.
    pub async fn detect(
        ssh: &crate::exec::ssh::Ssh,
    ) -> Result<Arch, crate::exec::ssh::SshError> {
        let (code, stdout, stderr) = ssh.exec("uname -m").await?;
        if code != 0 {
            return Err(crate::exec::ssh::SshError::Channel(stderr));
        }
        match stdout.trim() {
            "x86_64" | "amd64" => Ok(Arch::X86_64),
            "aarch64" | "arm64" => Ok(Arch::Aarch64),
            other => Err(crate::exec::ssh::SshError::Channel(format!(
                "unsupported architecture: {other}"
            ))),
        }
    }

    /// The embedded-binary file name for this architecture.
    pub fn binary_name(&self) -> &'static str {
        match self {
            Arch::X86_64 => "icheck-x86_64",
            Arch::Aarch64 => "icheck-aarch64",
        }
    }
}

/// Push the embedded icheck binary for `arch` to the target's `/tmp`,
/// run `icheck verify <path>`, parse the human-readable report, then delete
/// the binary. Returns the report; a non-zero exit is a `Fail` verdict, not
/// an `Err`, so the runner can record the outcome.
pub async fn verify_model(
    ssh: &Ssh,
    task_id: i64,
    model_path: &str,
    arch: Arch,
    icheck_bin: &[u8],
) -> Result<VerifyReport, SshError> {
    let _ = arch; // architecture is carried in `icheck_bin` (already selected)
    let bin_path = format!("/tmp/icheck-{task_id}");
    ssh.write_file(&bin_path, icheck_bin, 0o755).await?;
    let exec_result = ssh
        .exec(&format!("{} verify {}", bin_path, shell_escape(model_path)))
        .await;
    // Best-effort cleanup: never leave the binary behind.
    let _ = ssh.exec(&format!("rm -f {}", bin_path)).await;
    let (code, stdout, stderr) = exec_result?;
    let mut report = parse_human_report(&stdout);
    if report.result == VerifyResult::Pass && judge(code) == VerifyResult::Fail {
        report.result = VerifyResult::Fail;
    }
    if report.failed == 0 && report.files == 0 && !stderr.is_empty() {
        // Tool fault (exit 3): surface the stderr as a synthetic line.
        report.lines.push(format!("[ERROR] {}", stderr.trim()));
    }
    Ok(report)
}
