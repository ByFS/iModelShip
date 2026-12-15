//! The `--probe-ssh` diagnostic: run the exact production SSH path
//! (russh TCP connect -> password/key auth -> channel exec 'uname -m')
//! against one target and print every step. Field use: when a transfer
//! dies on "no exit status" while OpenSSH's own client works on the same
//! host+credentials, this probe shows which step diverges.
//!
//! Not part of the normal agent loop: `maybe_run` returns None unless
//! the first argument is `--probe-ssh`, so systemd units are unaffected.

use crate::exec::ssh::Ssh;

/// Usage printed when --probe-ssh gets the wrong arguments
const PROBE_USAGE: &str = "usage: ims-agent --probe-ssh HOST USER [--pass ENV_VAR_NAME] [--key KEY_PATH] [--cmd COMMAND] [--full]";

/// Parse `--probe-ssh HOST USER [--pass ENV_VAR_NAME] [--key KEY_PATH] [--cmd COMMAND] [--full]`
/// from the raw argv. Errors are usage strings for the caller to print.
fn parse_args(args: &[String]) -> Result<Option<ProbeSpec>, String> {
    // args[0] is the binary name; look for --probe-ssh anywhere
    let Some(pos) = args.iter().position(|a| a == "--probe-ssh") else {
        return Ok(None);
    };
    let rest = &args[pos + 1..];
    if rest.len() < 2 {
        return Err(PROBE_USAGE.to_string());
    }
    let mut spec = ProbeSpec {
        host: rest[0].clone(),
        user: rest[1].clone(),
        pass: None,
        key: None,
        cmd: "uname -m".to_string(),
        full: false,
    };
    let mut i = 2;
    while i < rest.len() {
        match rest[i].as_str() {
            "--pass" => {
                let Some(name) = rest.get(i + 1) else {
                    return Err(PROBE_USAGE.to_string());
                };
                // Read now, not later: the environment may change while
                // the probe sleeps between steps
                let Some(v) = std::env::var(name).ok().filter(|v| !v.is_empty()) else {
                    return Err(format!("environment variable {name} is empty or unset"));
                };
                spec.pass = Some(v);
                i += 2;
            }
            "--key" => {
                let Some(k) = rest.get(i + 1) else {
                    return Err(PROBE_USAGE.to_string());
                };
                spec.key = Some(k.clone());
                i += 2;
            }
            "--cmd" => {
                let Some(c) = rest.get(i + 1) else {
                    return Err(PROBE_USAGE.to_string());
                };
                spec.cmd = c.clone();
                i += 2;
            }
            "--full" => {
                // Also run the production key-injection pair
                // (install_key then remove_key) after the plain exec
                spec.full = true;
                i += 1;
            }
            other => return Err(format!("unknown probe argument {other:?}\n{PROBE_USAGE}")),
        }
    }
    Ok(Some(spec))
}

/// What one probe run targets
struct ProbeSpec {
    host: String,
    user: String,
    pass: Option<String>,
    key: Option<String>,
    cmd: String,
    /// Also exercise the production key injection (install_key +
    /// remove_key under the ims-task-0 marker) after the plain exec
    full: bool,
}

/// Run the probe if `--probe-ssh` is present; returns the process exit
/// code when the probe ran (None = not a probe invocation, continue as
/// the agent). Every step prints so the output can be pasted as-is.
pub async fn maybe_run(args: &[String]) -> anyhow::Result<Option<i32>> {
    let Some(spec) = parse_args(args).map_err(|e| anyhow::anyhow!("{e}"))? else {
        return Ok(None);
    };

    println!("ims-agent SSH probe — the exact production russh path");
    println!(
        "target: {}@{} (command: {:?})",
        spec.user, spec.host, spec.cmd
    );

    let t0 = std::time::Instant::now();
    println!("[1/3] connecting (russh client, same config as transfers)...");
    let ssh = match &spec.key {
        Some(path) => {
            println!("      auth: publickey via {path}");
            Ssh::connect_with_key(&spec.host, &spec.user, path).await
        }
        None => {
            println!(
                "      auth: password ({} characters)",
                spec.pass.as_ref().map(|p| p.len()).unwrap_or(0)
            );
            let pass = match &spec.pass {
                Some(p) => Some(p.as_str()),
                None => {
                    eprintln!(
                        "probe failed: no password. Pass --pass ENV_VAR_NAME or --key KEY_PATH"
                    );
                    return Ok(Some(2));
                }
            };
            Ssh::connect(&spec.host, &spec.user, pass).await
        }
    };
    let ssh = match ssh {
        Ok(s) => {
            println!("      connected + authenticated in {:?}", t0.elapsed());
            s
        }
        Err(e) => {
            eprintln!("      FAILED: {e}");
            return Ok(Some(1));
        }
    };

    println!("[2/3] opening channel and running {:?}...", spec.cmd);
    let t1 = std::time::Instant::now();
    let exec_code = match ssh.exec(&spec.cmd).await {
        Ok((code, stdout, stderr)) => {
            println!(
                "      exec finished in {:?}, exit code {code}",
                t1.elapsed()
            );
            println!("[3/3] output:");
            if !stdout.trim().is_empty() {
                println!("      stdout: {}", stdout.trim());
            }
            if !stderr.trim().is_empty() {
                println!("      stderr: {}", stderr.trim());
            }
            code
        }
        Err(e) => {
            eprintln!("      exec FAILED: {e}");
            eprintln!(
                "probe reproduced the failure — the diagnostics above tell where the channel broke"
            );
            return Ok(Some(1));
        }
    };

    // --full: the production key-injection pair, the exact connect-phase
    // steps a task runs. Marker ims-task-0 identifies probe rows; the
    // remove always runs so the target's authorized_keys is left clean.
    if !spec.full {
        println!("probe OK — the plain exec path works against this target");
        return Ok(Some(if exec_code == 0 { 0 } else { exec_code }));
    }
    println!("[full] generating ephemeral key (task marker ims-task-0)...");
    let key = match crate::exec::ssh::generate_ephemeral_key(0) {
        Ok(k) => k,
        Err(e) => {
            eprintln!("      keygen FAILED: {e}");
            return Ok(Some(1));
        }
    };
    println!(
        "      key generated ({}-byte public line)",
        key.authorized_keys_line.len()
    );

    println!("[full] install_key: injecting into authorized_keys on the target...");
    let t2 = std::time::Instant::now();
    if let Err(e) = ssh.install_key(&key.authorized_keys_line).await {
        eprintln!("      install_key FAILED: {e}");
        eprintln!("probe reproduced the failure inside the key-injection channel");
        // The failure may be post-injection (e.g. the channel died after
        // the remote script ran) — best-effort remove so the target is
        // left clean, and warn either way
        if ssh.remove_key(&key.marker).await.is_ok() {
            eprintln!("      cleanup: probe line removed, target left clean");
        } else {
            eprintln!(
                "      the probe line may remain in authorized_keys — remove it manually (marker: {})",
                key.marker
            );
        }
        return Ok(Some(1));
    }
    println!("      injected in {:?}", t2.elapsed());

    println!("[full] remove_key: cleaning the probe line back out...");
    let t3 = std::time::Instant::now();
    match ssh.remove_key(&key.marker).await {
        Ok(()) => {
            println!("      removed in {:?} (target left clean)", t3.elapsed());
            println!(
                "probe --full OK — connect, exec AND key injection all work against this target"
            );
            Ok(Some(if exec_code == 0 { 0 } else { exec_code }))
        }
        Err(e) => {
            eprintln!("      remove_key FAILED: {e}");
            eprintln!(
                "the probe line may remain in authorized_keys — remove it manually (marker: {})",
                key.marker
            );
            Ok(Some(1))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(rest: &[&str]) -> Vec<String> {
        std::iter::once("ims-agent".to_string())
            .chain(rest.iter().map(|s| s.to_string()))
            .collect()
    }

    #[test]
    fn not_a_probe_returns_none() {
        assert!(parse_args(&argv(&["--validate-config"])).unwrap().is_none());
        assert!(parse_args(&argv(&[])).unwrap().is_none());
    }

    #[test]
    fn minimal_probe_parses_host_user() {
        let spec = parse_args(&argv(&["--probe-ssh", "192.0.2.20", "root"]))
            .unwrap()
            .expect("spec");
        assert_eq!(spec.host, "192.0.2.20");
        assert_eq!(spec.user, "root");
        assert_eq!(
            spec.cmd, "uname -m",
            "default command is the production one"
        );
        assert!(!spec.full, "plain probe does not touch authorized_keys");
        assert!(spec.pass.is_none());
        assert!(spec.key.is_none());
    }

    #[test]
    fn full_flag_parses_and_combines() {
        let spec = parse_args(&argv(&["--probe-ssh", "h", "u", "--full"]))
            .unwrap()
            .expect("spec");
        assert!(spec.full, "--full requests the injection sequence");
        // And it combines with the other flags in any order
        std::env::set_var("IMS_TEST_PROBE_PW_FULL", "pw");
        let spec = parse_args(&argv(&[
            "--probe-ssh",
            "h",
            "u",
            "--full",
            "--pass",
            "IMS_TEST_PROBE_PW_FULL",
            "--cmd",
            "id",
        ]))
        .unwrap()
        .expect("spec");
        assert!(spec.full);
        assert_eq!(spec.cmd, "id");
        assert_eq!(spec.pass.as_deref(), Some("pw"));
        std::env::remove_var("IMS_TEST_PROBE_PW_FULL");
    }

    #[test]
    fn flags_parse_in_any_position() {
        std::env::set_var("IMS_TEST_PROBE_PW", "swordfish");
        let spec = parse_args(&argv(&[
            "--probe-ssh",
            "h",
            "u",
            "--cmd",
            "id",
            "--pass",
            "IMS_TEST_PROBE_PW",
        ]))
        .unwrap()
        .expect("spec");
        assert_eq!(spec.cmd, "id");
        assert_eq!(spec.pass.as_deref(), Some("swordfish"));
        std::env::remove_var("IMS_TEST_PROBE_PW");
    }

    #[test]
    fn missing_host_is_a_usage_error() {
        assert!(parse_args(&argv(&["--probe-ssh"])).is_err());
        assert!(parse_args(&argv(&["--probe-ssh", "only-host"])).is_err());
    }

    #[test]
    fn unknown_flag_is_a_usage_error() {
        assert!(parse_args(&argv(&["--probe-ssh", "h", "u", "--wat"])).is_err());
    }

    #[test]
    fn missing_pass_env_is_rejected() {
        assert!(parse_args(&argv(&[
            "--probe-ssh",
            "h",
            "u",
            "--pass",
            "IMS_DEFINITELY_UNSET_XYZ"
        ]))
        .is_err());
    }
}
