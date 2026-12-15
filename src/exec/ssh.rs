//! russh-based SSH client: password auth, command exec, ephemeral
//! public-key generation/injection, and remote file push.
//!
//! The pure script builder (`build_keys_update`) and line-manipulation
//! helpers (`inject_line` / `remove_line`) are separated from the
//! network-facing `Ssh` type so they can be unit-tested without a live SSH
//! server (see `tests/key_inject.rs`).

use std::sync::Arc;

use russh::client::{self, Handle};
use russh::keys::PublicKeyOrCertificate;
use russh::ChannelMsg;
use russh_keys as _; // keep the russh-keys crate linked for key generation
use thiserror::Error;

/// Errors surfaced by the SSH layer. Error text may contain SSH diagnostics
/// but never the plaintext password.
#[derive(Debug, Error)]
pub enum SshError {
    #[error("ssh error: {0}")]
    Ssh(#[from] russh::Error),
    #[error("ssh io: {0}")]
    Io(#[from] std::io::Error),
    #[error("authentication failed: {0}")]
    Auth(String),
    #[error("ssh channel: {0}")]
    Channel(String),
}

pub type Result<T> = std::result::Result<T, SshError>;

/// An ephemeral Ed25519 keypair held in memory for the lifetime of one
/// dispatch task, plus the marker used to clean it up afterwards.
pub struct EphemeralKey {
    /// The `ssh-ed25519 AAAA... # ims-task-<id>` line to append.
    pub authorized_keys_line: String,
    /// The `# ims-task-<id>` marker used to remove the line later.
    pub marker: String,
    /// The private key in OpenSSH PEM form (in memory only; written to the
    /// source node for the data-plane leg and never to the dispatcher disk).
    pub private_pem: String,
}

/// Generate an ephemeral Ed25519 keypair for the data-plane leg (source ->
/// target rsync over SSH). Only the public key line and the private key
/// (PEM, in memory) are produced; nothing touches disk on the dispatcher.
pub fn generate_ephemeral_key(task_id: i64) -> std::result::Result<EphemeralKey, SshError> {
    use rand::rngs::OsRng;
    use russh_keys::ssh_key::{Algorithm, LineEnding, PrivateKey};

    let private = PrivateKey::random(&mut OsRng, Algorithm::Ed25519)
        .map_err(|e| SshError::Channel(format!("keygen: {e}")))?;
    let pubkey = private
        .public_key()
        .to_openssh()
        .map_err(|e| SshError::Channel(format!("pubkey encode: {e}")))?;
    let private_pem = private
        .to_openssh(LineEnding::LF)
        .map_err(|e| SshError::Channel(format!("private key encode: {e}")))?
        .to_string();
    let marker = format!("ims-task-{task_id}");
    let authorized_keys_line = format!("{pubkey} # {marker}");
    Ok(EphemeralKey {
        authorized_keys_line,
        marker,
        private_pem,
    })
}

struct Client;

impl client::Handler for Client {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        _server_public_key: &PublicKeyOrCertificate,
    ) -> std::result::Result<bool, Self::Error> {
        // Accept any host key on first connect. The dispatcher runs inside a
        // trusted internal network; strict host-key pinning is out of scope
        // for the MVP (see spec: no host inventory).
        Ok(true)
    }
}

/// A live SSH session to a host.
pub struct Ssh {
    session: Handle<Client>,
    host: String,
    user: String,
}

impl Ssh {
    /// Connect and authenticate. Returns `Err` on failure without panicking;
    /// the error carries SSH diagnostics but never the plaintext password.
    pub async fn connect(host: &str, user: &str, pass: Option<&str>) -> Result<Ssh> {
        let config = Arc::new(client::Config::default());
        let mut session = client::connect(config, (host, 22), Client).await?;

        let auth = match pass {
            Some(p) => session.authenticate_password(user, p).await?,
            None => session.authenticate_none(user).await?,
        };

        if !auth.success() {
            return Err(SshError::Auth(format!(
                "password auth failed for {user}@{host}"
            )));
        }

        Ok(Ssh {
            session,
            host: host.to_string(),
            user: user.to_string(),
        })
    }

    /// Connect and authenticate using an OpenSSH-format private key read
    /// from `key_path` on the dispatcher disk. For RSA keys the best hash
    /// algorithm supported by the server is negotiated; other key types
    /// ignore the hash hint.
    pub async fn connect_with_key(host: &str, user: &str, key_path: &str) -> Result<Ssh> {
        let config = Arc::new(client::Config::default());
        let mut session = client::connect(config, (host, 22), Client).await?;

        let key = russh::keys::load_secret_key(key_path, None)
            .map_err(|e| SshError::Auth(format!("failed to load key {key_path}: {e}")))?;
        let key = russh::keys::PrivateKeyWithHashAlg::new(
            Arc::new(key),
            session.best_supported_rsa_hash().await?.flatten(),
        );

        let auth = session.authenticate_publickey(user, key).await?;
        if !auth.success() {
            return Err(SshError::Auth(format!(
                "publickey auth failed for {user}@{host}"
            )));
        }

        Ok(Ssh {
            session,
            host: host.to_string(),
            user: user.to_string(),
        })
    }

    /// Run a command and return (exit_code, stdout, stderr).
    ///
    /// Two guarantees on the read loop:
    /// 1. Eof never terminates it — the exit status may arrive after the
    ///    Eof (russh does not reorder and some sshd paths send
    ///    exit-status post-eof), so the loop reads until Close or the
    ///    channel ends.
    /// 2. No single message may take longer than `MSG_TIMEOUT` — a wedged
    ///    sshd that stopped sending anything fails fast instead of
    ///    hanging the task until the lease expires.
    ///
    /// The no-exit-status error carries the channel's dying words: which
    /// terminator arrived, whether any ExitStatus ever came, and how much
    /// data made it through.
    pub async fn exec(&self, cmd: &str) -> Result<(i32, String, String)> {
        let mut channel = self.session.channel_open_session().await?;
        channel.exec(true, cmd).await?;

        let mut sink = ChannelSink::new();
        loop {
            let msg = tokio::time::timeout(MSG_TIMEOUT, channel.wait()).await;
            match msg {
                Err(_) => {
                    let diag = format!(
                        "no channel message for {}s (wedged sshd?): stdout={} bytes, stderr={} bytes, cmd={:?}",
                        MSG_TIMEOUT.as_secs(),
                        sink.stdout.len(),
                        sink.stderr.len(),
                        forensics_cmd(cmd)
                    );
                    tracing::debug!("ssh channel diagnostics: {diag}");
                    return Err(SshError::Channel(diag));
                }
                Ok(None) => break,
                Ok(Some(m)) => {
                    if sink.feed(m) {
                        break;
                    }
                }
            }
        }

        let Some(exit) = sink.exit else {
            let diag = format!(
                "no exit status: channel ended by {}, stdout={} bytes, stderr={} bytes, cmd={:?}",
                sink.terminator,
                sink.stdout.len(),
                sink.stderr.len(),
                forensics_cmd(cmd)
            );
            tracing::debug!("ssh channel diagnostics: {diag}");
            return Err(SshError::Channel(diag));
        };
        Ok((
            exit as i32,
            String::from_utf8_lossy(&sink.stdout).into_owned(),
            String::from_utf8_lossy(&sink.stderr).into_owned(),
        ))
    }

    /// Install an ephemeral public key into the target user's
    /// `~/.ssh/authorized_keys` (creating the directory/file as needed).
    /// Idempotent: an identical line already present is not duplicated.
    pub async fn install_key(&self, pubkey: &str) -> Result<()> {
        self.exec_keys_update(&KeyOp::Add(pubkey)).await
    }

    /// Remove a previously installed key, matched by its trailing `# <marker>`
    /// comment. Leaves every other line untouched.
    pub async fn remove_key(&self, marker: &str) -> Result<()> {
        self.exec_keys_update(&KeyOp::Remove(marker)).await
    }

    /// Run the single-exec authorized_keys update script on the target.
    async fn exec_keys_update(&self, op: &KeyOp<'_>) -> Result<()> {
        let (code, _, stderr) = self.exec(&build_keys_update(op)).await?;
        if code != 0 {
            return Err(SshError::Channel(stderr));
        }
        Ok(())
    }

    /// Push raw bytes to a remote path by piping base64 through the
    /// shell, one chunk per exec. `path` is created (parent dirs
    /// included) and written atomically enough for the MVP (tmp file +
    /// mv). Used for the embedded icheck binary — at ~3.5MB a single
    /// inlined exec command blew the SSH packet size (sshd logs
    /// "Bad packet length" and drops the connection, the channel then
    /// reports "no exit status"). Chunks land in `<path>.tmp`, the final
    /// exec decodes into `<path>.b64d`, chmods, moves it into place and
    /// removes the tmp file. A failed attempt leaves `.tmp` residue,
    /// which the next attempt truncates with its first chunk (`>`).
    pub async fn write_file(&self, path: &str, data: &[u8], mode: u32) -> Result<()> {
        let p = shell_escape(path);
        let chunks = chunk_base64(data, MAX_EXEC_PAYLOAD);
        for (i, chunk) in chunks.iter().enumerate() {
            let cmd = if i == 0 {
                // First chunk creates the temp file and its parent chain.
                // `p` is already one quoted token; `.tmp` concatenates
                // after the closing quote, still inside the same word.
                format!("mkdir -p \"$(dirname {p})\" && printf '%s' '{chunk}' > {p}.tmp")
            } else {
                format!("printf '%s' '{chunk}' >> {p}.tmp")
            };
            let (code, _, stderr) = self.exec(&cmd).await?;
            if code != 0 {
                return Err(SshError::Channel(stderr));
            }
        }
        let (code, _, stderr) = self
            .exec(&format!(
                "base64 -d {p}.tmp > {p}.b64d && chmod {mode:o} {p}.b64d && mv {p}.b64d {p} && rm -f {p}.tmp"
            ))
            .await?;
        if code != 0 {
            return Err(SshError::Channel(stderr));
        }
        Ok(())
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn user(&self) -> &str {
        &self.user
    }
}

/// How long a single channel message may take to arrive. A healthy but
/// slow command streams SOMETHING (progress data, at worst Eof) far
/// under this; a wedged sshd sends nothing — the timeout turns that
/// hang into a fast, diagnosable error instead of waiting for the task
/// lease to expire.
const MSG_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// The exec read loop as a pure state machine: feed it channel
/// messages, ask whether the channel ended. Extracted so the message
/// ordering invariants (Eof does not end the loop; ExitStatus may
/// arrive after Eof; only Close or end-of-stream does) are unit-test
/// over synthetic sequences without a live SSH server.
struct ChannelSink {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    exit: Option<u32>,
    terminator: &'static str,
}

impl ChannelSink {
    fn new() -> ChannelSink {
        ChannelSink {
            stdout: Vec::new(),
            stderr: Vec::new(),
            exit: None,
            terminator: "channel.wait returned None",
        }
    }

    /// Feed one channel message. Returns true when the channel has ended
    /// and no further messages should be read.
    fn feed(&mut self, msg: ChannelMsg) -> bool {
        match msg {
            ChannelMsg::Data { data } => {
                self.stdout.extend_from_slice(&data);
                false
            }
            ChannelMsg::ExtendedData { data, .. } => {
                self.stderr.extend_from_slice(&data);
                false
            }
            ChannelMsg::ExitStatus { exit_status } => {
                self.exit = Some(exit_status);
                // Keep waiting: Eof usually follows, then Close
                false
            }
            ChannelMsg::Eof => {
                // Eof only means "no more data". The exit status can
                // arrive AFTER it, so keep reading until the channel
                // actually closes.
                self.terminator = "Eof";
                false
            }
            ChannelMsg::Close => {
                self.terminator = "Close";
                true
            }
            _ => false,
        }
    }
}

/// Extract the `# <marker>` comment from a key line, if present.
fn marker_for(line: &str) -> Option<String> {
    let i = line.find('#')?;
    Some(line[i + 1..].trim().to_string())
}

fn base64(data: &[u8]) -> String {
    const ALPHA: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | (b[2] as u32);
        out.push(ALPHA[(n >> 18) as usize & 63] as char);
        out.push(ALPHA[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            ALPHA[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHA[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// Quote a string as one complete single-quoted shell argument.
///
/// The returned token includes the surrounding quotes, so `;`, `$()`,
/// backticks and whitespace all stay literal. An embedded single quote
/// is emitted as `'\''` (close, escaped quote, reopen), which keeps the
/// argument intact instead of terminating it early. Callers must use
/// the result as a whole token; wrapping it in more quotes is wrong.
pub fn shell_escape(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// One exec command must stay far under Linux's MAX_ARG_STRLEN (128KB
/// per argument) and OpenSSH's PACKET_MAX_SIZE (256KB per packet):
/// base64 payload chunks are capped at 60KB, so the wrapped shell
/// command stays ~61KB worst case
const MAX_EXEC_PAYLOAD: usize = 60 * 1024;

/// Split a base64-encoded payload into chunks of at most `chunk_bytes`
/// ASCII characters. The base64 alphabet is pure ASCII (bytes == chars)
/// and shell-safe, so the chunks rejoin into the exact original
/// encoding. Empty input yields one empty chunk, so a zero-byte file is
/// still created on the remote end.
pub fn chunk_base64(data: &[u8], chunk_bytes: usize) -> Vec<String> {
    let encoded = base64(data);
    if encoded.is_empty() {
        return vec![String::new()];
    }
    encoded
        .as_bytes()
        .chunks(chunk_bytes)
        .map(|c| String::from_utf8(c.to_vec()).expect("base64 output is ASCII"))
        .collect()
}

/// Truncate a command for channel diagnostics: at most 256 characters,
/// with an explicit total-length marker beyond that. Keeps every error
/// string far under the report/serialization limits even when the
/// command itself is tens of kilobytes (or megabytes, as the original
/// base64-inlined write_file produced).
fn forensics_cmd(cmd: &str) -> String {
    const KEEP: usize = 256;
    if cmd.len() <= KEEP {
        return cmd.to_string();
    }
    let mut end = KEEP;
    while !cmd.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...(total {} bytes)", &cmd[..end], cmd.len())
}

/// Append `pubkey` to `lines`, skipping it if it is already present
/// (idempotent). Returns the new list.
pub fn inject_line(lines: &[String], pubkey: &str) -> Vec<String> {
    if lines.iter().any(|l| l == pubkey) {
        return lines.to_vec();
    }
    let mut out = lines.to_vec();
    out.push(pubkey.to_string());
    out
}

/// Remove the line whose trailing `# <marker>` comment equals `marker`.
/// A marker appearing elsewhere in a line (e.g. inside key material) does
/// not match. Returns the new list.
pub fn remove_line(lines: &[String], marker: &str) -> Vec<String> {
    lines
        .iter()
        .filter(|l| marker_for(l).as_deref() != Some(marker))
        .cloned()
        .collect()
}

/// One authorized_keys mutation, run remotely as a single locked exec.
#[derive(Debug, Clone)]
pub enum KeyOp<'a> {
    /// Append this exact key line when it is not already present
    Add(&'a str),
    /// Drop the line whose trailing `# <marker>` comment equals the marker
    Remove(&'a str),
}

/// Build the single-exec authorized_keys update script: take an flock on a
/// lock file, read the current keys, apply the op idempotently, and swap
/// the file into place with an atomic `mv` (C8: the old two-trip
/// read-then-write raced concurrent installs into lost updates).
///
/// POSIX-only: the remote login shell may be dash/busybox ash, so no
/// process substitution and no bashisms. The lock file is never unlinked:
/// unlinking lets a third writer create a fresh inode and take the new
/// lock while a second writer still waits on the old one (C8 race).
pub fn build_keys_update(op: &KeyOp) -> String {
    // Paths carry their own double quotes and are interpolated bare:
    // "$HOME" must expand in the remote shell, so it cannot sit inside
    // single quotes (the original form created a literal "$HOME" dir).
    let key_dir = "\"$HOME\"/.ssh";
    let keys = "\"$HOME\"/.ssh/authorized_keys";
    let tmp = "\"$HOME\"/.ssh/authorized_keys.tmp";
    let tmp2 = "\"$HOME\"/.ssh/authorized_keys.tmp2";
    let lock = "\"$HOME\"/.ssh/authorized_keys.lock";
    let payload = match op {
        KeyOp::Add(key) => base64(format!("{key}\n").as_bytes()),
        KeyOp::Remove(_) => String::new(),
    };
    // The Remove filter matches the trailing `# <marker>` comment only: awk
    // splits on the FIRST '#' and compares the trimmed comment, so a marker
    // string inside key material never matches. The Add branch guards the
    // final newline with `tail -c1`: a keys file without one must not have
    // its last line glued to the injected key (POSIX-only: no process
    // substitution, dash and busybox ash must both parse the script).
    let apply = match op {
        KeyOp::Add(_) => format!(
            "printf '%s' {payload} | base64 -d > {tmp} && \
             ( grep -qxFf {tmp} {keys} 2>/dev/null \
               && cp {keys} {tmp2} \
               || {{ cat {keys} 2>/dev/null; \
                    [ -n \"$(tail -c1 {keys} 2>/dev/null)\" ] && echo; \
                    cat {tmp}; }} > {tmp2} )"
        ),
        KeyOp::Remove(marker) => format!(
            "awk -v m='{marker}' \
             'index($0, \"#\") {{ c = substr($0, index($0, \"#\") + 1); gsub(/^[ \\t]+|[ \\t]+$/, \"\", c); if (c == m) next }} \
             {{ print }}' {keys} 2>/dev/null > {tmp} || true"
        ),
    };
    // Add builds its result in tmp2 (payload rides in tmp); Remove filters
    // straight into tmp. Each op swaps its own result file into place.
    let result_file = match op {
        KeyOp::Add(_) => tmp2,
        KeyOp::Remove(_) => tmp,
    };

    format!(
        "mkdir -p {key_dir} && touch {keys} && \
         exec 9>{lock} && flock 9 && \
         {apply} && mv {result_file} {keys}"
    )
}

#[cfg(test)]
mod channel_sink_tests {
    use super::*;
    use russh::ChannelMsg;

    fn data(b: &[u8]) -> ChannelMsg {
        ChannelMsg::Data {
            data: b.to_vec().into(),
        }
    }

    fn extended(b: &[u8]) -> ChannelMsg {
        ChannelMsg::ExtendedData {
            data: b.to_vec().into(),
            ext: 1,
        }
    }

    fn exit_status(code: u32) -> ChannelMsg {
        ChannelMsg::ExitStatus { exit_status: code }
    }

    fn eof() -> ChannelMsg {
        ChannelMsg::Eof
    }

    fn close() -> ChannelMsg {
        ChannelMsg::Close
    }

    /// The exact production race that caused "no exit status"
    /// (fixed in f880c87): Eof arrives BEFORE ExitStatus. The sink must
    /// keep reading after Eof and still capture the exit status.
    #[test]
    fn exit_status_after_eof_is_kept() {
        let mut sink = ChannelSink::new();
        assert!(!sink.feed(eof()), "Eof does not end the loop");
        assert!(!sink.feed(exit_status(0)), "exit-status after Eof is kept");
        assert!(sink.feed(close()), "Close ends the loop");
        assert_eq!(sink.exit, Some(0));
        assert_eq!(sink.terminator, "Close");
    }

    /// The ordinary order (data, status, eof, close) stays intact.
    #[test]
    fn normal_order_still_works() {
        let mut sink = ChannelSink::new();
        assert!(!sink.feed(data(b"hello")));
        assert!(!sink.feed(exit_status(0)));
        assert!(
            !sink.feed(eof()),
            "Eof after ExitStatus still does not end it"
        );
        assert!(sink.feed(close()));
        assert_eq!(sink.stdout, b"hello".to_vec());
        assert_eq!(sink.exit, Some(0));
    }

    /// The production failure shape: Eof, then the stream ends with no
    /// ExitStatus at all — the diagnostics must name the terminator.
    #[test]
    fn eof_without_exit_remembers_terminator() {
        let mut sink = ChannelSink::new();
        assert!(!sink.feed(data(b"some")));
        assert!(!sink.feed(eof()));
        // (the real loop breaks when wait() returns None here)
        assert_eq!(sink.exit, None);
        assert_eq!(sink.terminator, "Eof", "diagnostics name the terminator");
        assert_eq!(sink.stdout, b"some".to_vec());
    }

    /// stderr accumulates separately; a non-zero exit is passed through.
    #[test]
    fn stderr_and_nonzero_exit() {
        let mut sink = ChannelSink::new();
        assert!(!sink.feed(extended(b"warn")));
        assert_eq!(sink.stderr, b"warn".to_vec());
        assert!(!sink.feed(exit_status(3)));
        assert!(sink.feed(close()));
        assert_eq!(sink.exit, Some(3));
    }

    /// The base64 chunker: every chunk stays under the exec-command
    /// budget and the chunks rejoin into the exact original encoding —
    /// byte-level reassembly for a >4MB payload, the shape of the
    /// embedded icheck binary that broke production.
    #[test]
    fn chunk_base64_reassembles_large_payload() {
        // 4MB + 123456 bytes of distinct bytes: any reordering, loss or
        // duplication breaks the reassembly check
        let mut data = vec![0u8; 4 * 1024 * 1024 + 123_456];
        for (i, b) in data.iter_mut().enumerate() {
            *b = ((i * 31 + 7) % 251) as u8;
        }
        let chunks = chunk_base64(&data, 60 * 1024);
        assert!(chunks.len() > 1, "payload must span several exec commands");
        for c in &chunks {
            assert!(
                c.len() <= 60 * 1024,
                "every chunk stays under the exec budget: {} bytes",
                c.len()
            );
        }
        assert_eq!(
            chunks.concat(),
            base64(&data),
            "chunks rejoin to the exact encoding"
        );
    }

    /// Empty payload: one empty chunk, so write_file still creates an
    /// empty remote file through the same chunked path.
    #[test]
    fn chunk_base64_empty_payload() {
        assert_eq!(chunk_base64(b"", 60 * 1024), vec![String::new()]);
    }

    /// Forensics truncation: long commands keep a 256-char head plus an
    /// explicit total marker, so no channel error string can inline a
    /// megabyte of command text (the source of the 4.6MB report bodies
    /// that 413'd the dispatcher).
    #[test]
    fn forensics_cmd_truncates_long_commands() {
        let long = "x".repeat(500_000);
        let out = forensics_cmd(&long);
        assert!(out.starts_with(&"x".repeat(256)), "head survives");
        assert!(
            out.contains("(total 500000 bytes)"),
            "total marker present: {out}"
        );
        assert!(out.len() < 300, "head + marker only: {} bytes", out.len());
        assert_eq!(
            forensics_cmd("short cmd"),
            "short cmd",
            "short commands pass through"
        );
    }

    /// `shell_escape` returns exactly one single-quoted token: hostile
    /// shell syntax stays inside it, and an embedded quote is escaped
    /// with the close/escape/reopen idiom.
    #[test]
    fn shell_escape_quotes_hostile_arguments() {
        assert_eq!(shell_escape("plain"), "'plain'");
        assert_eq!(shell_escape("/data/my model"), "'/data/my model'");
        assert_eq!(shell_escape("it's"), "'it'\\''s'");
        for hostile in [
            "x; rm -rf /",
            "$(touch /tmp/pwned)",
            "`id`",
            "a && b",
            "x | y",
            "line\nbreak",
        ] {
            let quoted = shell_escape(hostile);
            assert_eq!(
                quoted
                    .strip_prefix('\'')
                    .unwrap()
                    .strip_suffix('\'')
                    .unwrap(),
                hostile,
                "no metacharacter escapes the quotes: {quoted}"
            );
        }
    }

    /// End-to-end against a real shell: the quoted token reaches printf
    /// byte-for-byte, so `;`, `$()` and backticks never execute.
    #[test]
    fn shell_escape_round_trips_through_sh() {
        use std::process::Command;
        let cases = [
            "plain/path",
            "/data/my model",
            "x; echo pwned",
            "$(echo pwned)",
            "`echo pwned`",
            "a && echo pwned",
            "a | cat",
            "it's",
            "line\nbreak",
        ];
        for s in cases {
            let cmd = format!("printf %s {}", shell_escape(s));
            let out = Command::new("sh")
                .arg("-c")
                .arg(&cmd)
                .output()
                .expect("run sh");
            assert!(out.status.success(), "{s:?} failed: {cmd}");
            assert_eq!(
                out.stdout,
                s.as_bytes(),
                "argument reached the shell literally: {cmd}"
            );
        }
    }
}
