//! rsync invocation and progress parsing for the local data plane.
//!
//! `run_rsync` executes rsync on this machine (the model repository is
//! always local to the agent) so the data plane goes agent -> target
//! directly, never through the dispatcher. Progress lines are parsed
//! from the rsync stdout and forwarded through `on_progress`.

/// One parsed `--info=progress2` update.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Progress {
    pub bytes: u64,
    pub total: u64,
    pub percent: f32,
    /// rsync's own smoothed rate in bytes/s — the progress2 third
    /// column (`88.00MB/s`); None when the line carries no rate
    pub rate: Option<u64>,
}

/// Strip `\r` and ANSI CSI escape sequences from an rsync output line, then
/// return the whitespace-separated tokens.
fn clean_tokens(line: &str) -> Vec<String> {
    // Remove ANSI CSI sequences: ESC [ ... final-byte (0x40..0x7E).
    let mut cleaned = String::with_capacity(line.len());
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            i += 2;
            while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                i += 1;
            }
            if i < bytes.len() {
                i += 1; // consume the final byte
            }
        } else {
            cleaned.push(bytes[i] as char);
            i += 1;
        }
    }

    cleaned
        .split_whitespace()
        .map(str::to_string)
        .collect()
}

/// Parse rsync's human rate token (`512B/s`, `300.00kB/s`,
/// `88.00MB/s`, `1.20GB/s`, `0.50TB/s`) into bytes per second. rsync
/// uses DECIMAL units (1000), unlike the log formatter's 1024 — the
/// number must match what rsync itself displayed. Anything else (the
/// mm:ss tail, a missing column) is `None`.
fn parse_rate(tok: &str) -> Option<u64> {
    let t = tok.strip_suffix("/s")?;
    let (num, scale) = if let Some(v) = t.strip_suffix("TB") {
        (v, 1_000_000_000_000u64)
    } else if let Some(v) = t.strip_suffix("GB") {
        (v, 1_000_000_000u64)
    } else if let Some(v) = t.strip_suffix("MB") {
        (v, 1_000_000u64)
    } else if let Some(v) = t.strip_suffix("kB").or_else(|| t.strip_suffix("KB")) {
        (v, 1_000u64)
    } else {
        (t.strip_suffix('B')?, 1u64)
    };
    let value: f64 = num.parse().ok()?;
    Some((value * scale as f64) as u64)
}

/// Parse one rsync `--info=progress2` line, e.g.
/// `  123,456,789  42%  88.00MB/s   0:00:08`.
/// Returns `None` for lines that are not progress2 updates.
pub fn parse_progress2(line: &str) -> Option<Progress> {
    let tokens = clean_tokens(line);
    if tokens.len() < 2 {
        return None;
    }
    let bytes_str = tokens[0].replace(',', "");
    let pct_str = tokens[1].trim_end_matches('%');
    let bytes: u64 = bytes_str.parse().ok()?;
    let pct: f32 = pct_str.parse().ok()?;
    Some(Progress {
        bytes,
        total: 0,
        percent: pct / 100.0,
        rate: tokens.get(2).and_then(|t| parse_rate(t)),
    })
}

/// Run rsync locally to transfer `src` to `dst` on the target, feeding
/// each parsed progress2 line to `on_progress` AS IT ARRIVES — stdout is
/// piped and read line-by-line, never buffered to the end. rsync writes
/// progress2 updates with `\r` line endings to stdout; the exit status
/// (waited for after the stream ends) decides success, stderr is only
/// collected on failure.
///
/// The data plane is this machine -> target directly; rsync's `-e`
/// remote shell is `ssh <user>@<target>`. `identity` (a private key path
/// on this machine, staged per task) authenticates to the target; when
/// `None`, the default SSH identity is used.
///
/// Local arguments go as separate argv entries — no shell runs on this
/// side, so the source path never needs escaping. The destination is
/// passed raw inside rsync's own `host:path` syntax: rsync quotes the
/// remote-side argument itself, so pre-quoting it would become part of
/// the path (and relative, because it no longer starts with `/`).
pub async fn run_rsync(
    src: &str,
    target: &str,
    ssh_user: &str,
    dst: &str,
    identity: Option<&str>,
    mut on_progress: impl FnMut(Progress),
) -> Result<(), String> {
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, BufReader};

    let remote = format!("{ssh_user}@{target}:{dst}");
    let mut cmd = tokio::process::Command::new("rsync");
    cmd.arg("-aP")
        .arg("--info=progress2")
        .arg("--partial")
        .arg("-e");
    match identity {
        Some(id) => {
            cmd.arg(format!(
                "ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
                 -o BatchMode=yes -o PasswordAuthentication=no -i {id}"
            ));
        }
        None => {
            cmd.arg(
                "ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
                 -o BatchMode=yes -o PasswordAuthentication=no",
            );
        }
    }
    // `--` ends option parsing: only the source and remote destination
    // follow, so paths that start with `-` stay paths
    cmd.arg("--").arg(src).arg(&remote);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("cannot run rsync: {e} (is it installed?)"))?;

    // Read stdout while rsync runs: each progress2 update reaches
    // on_progress immediately, so a 525GB transfer shows real progress
    // instead of a buffered dump after it ends. rsync redraws the same
    // line with \r separators, so one buffer read may carry several
    // updates — every segment gets its own parse.
    let stdout = child.stdout.take().expect("stdout piped");
    let mut reader = BufReader::new(stdout);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let n = reader
            .read_until(b'\n', &mut buf)
            .await
            .map_err(|e| format!("rsync stdout read failed: {e}"))?;
        if n == 0 {
            break;
        }
        let chunk = String::from_utf8_lossy(&buf);
        for line in chunk.split(['\r', '\n']) {
            if let Some(p) = parse_progress2(line) {
                on_progress(p);
            }
        }
    }

    let out = child
        .wait_with_output()
        .await
        .map_err(|e| format!("rsync wait failed: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        return Err(format!("rsync failed ({}): {stderr}", out.status));
    }
    Ok(())
}
