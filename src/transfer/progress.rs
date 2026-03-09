//! rsync `--info=progress2` output parsing and transfer driving.
//!
//! `run_rsync` executes rsync on the *source* host (via the existing SSH
//! session to that host) so the data plane goes source -> target directly,
//! never through the dispatcher. Progress lines are parsed from the rsync
//! stdout and forwarded through `on_progress`.

use crate::exec::ssh::{shell_escape, Ssh, SshError};

/// One parsed `--info=progress2` update.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Progress {
    pub bytes: u64,
    pub total: u64,
    pub percent: f32,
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
    })
}

/// Run rsync on the source host to transfer `src` to `dst`, feeding each
/// parsed progress2 line to `on_progress`.
///
/// The data plane is source -> target directly; rsync's `-e` remote shell is
/// `ssh <user>@<target>`. `identity` (a private key path on the source node)
/// authenticates the source to the target; when `None`, the source's default
/// SSH identity is used.
pub async fn run_rsync(
    ssh: &Ssh,
    src: &str,
    target: &str,
    ssh_user: &str,
    dst: &str,
    identity: Option<&str>,
    mut on_progress: impl FnMut(Progress),
) -> Result<(), SshError> {
    let remote = format!("{ssh_user}@{target}:{}", shell_escape(dst));
    let rsh = match identity {
        Some(id) => format!(
            "ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -i {}",
            shell_escape(id)
        ),
        None => "ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null".to_string(),
    };
    let cmd = format!(
        "rsync -aP --info=progress2 --partial -e '{}' '{}' '{}'",
        rsh,
        shell_escape(src),
        remote
    );
    let (code, stdout, stderr) = ssh.exec(&cmd).await?;
    for line in stdout.lines() {
        if let Some(p) = parse_progress2(line) {
            on_progress(p);
        }
    }
    if code != 0 {
        return Err(SshError::Channel(stderr));
    }
    Ok(())
}
