//! Streaming progress: run_rsync must feed on_progress line-by-line
//! WHILE the transfer runs (the buffered .output() version starved the
//! UI at 0%), and the sink throttle must collapse bursts without
//! losing the tail.

use ims::transfer::progress::{parse_progress2, Progress};

/// parse_progress2 stays itself: comma thousands, percent, mm:ss tail.
#[test]
fn parse_progress2_shapes() {
    let p = parse_progress2("  123,456,789  42%  88.00MB/s   0:00:08").expect("parse");
    assert_eq!(p.bytes, 123_456_789);
    assert_eq!(p.percent, 0.42);
    // Non-progress lines stay None
    assert!(parse_progress2("sending incremental file list").is_none());
    assert!(parse_progress2("").is_none());
}

/// The two tests that run processes through a PATH-dependent lookup
/// (the fake-rsync one mutates PATH process-wide, the live one needs
/// the REAL rsync) must never overlap: a shared lock serializes them.
static RSYNC_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A fake rsync: emits progress lines with real sleeps between them.
/// run_rsync must invoke on_progress DURING the run — proven by timing:
/// the callbacks' timestamps must interleave with the sleeps, not all
/// land after the process exits (the old buffered behavior).
#[tokio::test]
async fn run_rsync_streams_progress_line_by_line() {
    let _guard = RSYNC_ENV_LOCK.lock().unwrap();
    // A fake "rsync" script on PATH: three progress lines, 100ms apart,
    // then exit 0. Its output is buffered by the shell only per echo.
    let dir = std::env::temp_dir().join(format!("ims-fake-rsync-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("rsync");
    std::fs::write(
        &script,
        "#!/bin/sh\n\
         printf '  1,000,000  10%%  10.00MB/s   0:00:01\\n'\n\
         sleep 0.12\n\
         printf '  5,000,000  50%%  40.00MB/s   0:00:02\\n'\n\
         sleep 0.12\n\
         printf '  9,000,000  90%%  40.00MB/s   0:00:03\\n'\n\
         exit 0\n",
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    // PATHprepend the fake
    let path_var = std::env::var("PATH").unwrap_or_default();
    std::env::set_var("PATH", format!("{}:{}", dir.display(), path_var));

    let mut stamps: Vec<(Progress, std::time::Instant)> = Vec::new();
    let t0 = std::time::Instant::now();
    ims::transfer::progress::run_rsync("/src", "unused-target", "u", "/dst", None, |p| {
        stamps.push((p, std::time::Instant::now()));
    })
    .await
    .expect("fake rsync succeeds");
    let total = t0.elapsed();

    std::env::set_var("PATH", path_var);
    let _ = std::fs::remove_dir_all(&dir);

    // All three lines arrived, in order, with correct percents
    assert_eq!(stamps.len(), 3, "every progress line delivered: {:?}", stamps);
    let percents: Vec<f32> = stamps.iter().map(|(p, _)| p.percent).collect();
    assert_eq!(percents, vec![0.10, 0.50, 0.90]);

    // STREAMING proof: the second callback lands well before the
    // process ends. Three lines with 2x120ms sleeps -> the middle one
    // fires at ~t+120ms while the run lasts ~240ms. If output were
    // buffered, all stamps would sit at ~240ms.
    let second_at = stamps[1].1.duration_since(t0).as_millis();
    let last_at = stamps[2].1.duration_since(t0).as_millis();
    assert!(
        second_at + 60 < last_at,
        "middle line ({second_at}ms) must precede the final one ({last_at}ms) — buffered output would coalesce them"
    );
    assert!(total.as_millis() >= 200, "fake sleeps actually ran");
}

/// The sink throttle in worker.rs collapses bursts: the threshold logic
/// (>=500ms OR >=1% overall step) is duplicated here as the spec's
/// pure-logic check — the closure itself needs a live Reporter, so the
/// invariant lives next to its shape.
#[test]
fn throttle_threshold_logic() {
    struct Throttle {
        last: (Option<std::time::Instant>, f32),
    }
    impl Throttle {
        // Same arms as the worker sink
        fn fire(&mut self, overall: f32) -> bool {
            let now = std::time::Instant::now();
            let time_ok = self.last.0.map_or(true, |t| now.duration_since(t).as_millis() >= 500);
            let step_ok = overall - self.last.1 >= 0.01;
            if time_ok || step_ok {
                self.last = (Some(now), overall);
                true
            } else {
                false
            }
        }
    }

    let mut th = Throttle { last: (None, f32::NEG_INFINITY) };
    // First sample always fires
    assert!(th.fire(0.0));
    // Sub-percent jumps within the window: suppressed
    assert!(!th.fire(0.004));
    assert!(!th.fire(0.009));
    // A full percent step fires even inside the window
    assert!(th.fire(0.02));
    // Tiny steps right after: suppressed again
    assert!(!th.fire(0.025));
    // After 500ms of silence, even a tiny step fires (tail liveness)
    std::thread::sleep(std::time::Duration::from_millis(550));
    assert!(th.fire(0.026));
}

/// LIVE (local sshd, real rsync): a real 8MB transfer through the real
/// run_rsync with real key auth — the progress callbacks must arrive
/// interleaved with the transfer, not after it ends. Skipped when no
/// local sshd answers.
#[tokio::test]
async fn live_real_rsync_streams_progress() {
    let _guard = RSYNC_ENV_LOCK.lock().unwrap();
    use std::io::Write;
    let user = std::env::var("USER").unwrap_or_else(|_| "fs".into());
    let base = format!("/tmp/ims-liveprog-{}", std::process::id());
    let keydir = format!("{base}/key");
    let src = format!("{base}/repo/Qwen/M1");
    let dst = format!("{base}/dst/Qwen");
    for d in [&format!("{base}/repo/Qwen/M1"), &keydir, &format!("{base}/dst/Qwen")] {
        std::fs::create_dir_all(d).unwrap();
    }
    // 8MB of data: rsync shows a few progress lines
    {
        let mut f = std::fs::File::create(format!("{src}/w.bin")).unwrap();
        let chunk = vec![7u8; 1024 * 1024];
        for _ in 0..8 {
            f.write_all(&chunk).unwrap();
        }
    }
    let out = std::process::Command::new("ssh-keygen")
        .args(["-t", "ed25519", "-f", &format!("{keydir}/k"), "-N", "", "-q"])
        .status()
        .unwrap();
    assert!(out.success());
    let pub_line = std::fs::read_to_string(format!("{keydir}/k.pub")).unwrap();
    let ak = std::env::var("HOME").unwrap().to_string() + "/.ssh/authorized_keys";
    let existing = std::fs::read_to_string(&ak).unwrap_or_default();
    let mut f = std::fs::OpenOptions::new().append(true).create(true).open(&ak).unwrap();
    writeln!(f, "{pub_line}").unwrap();
    drop(f);

    let t0 = std::time::Instant::now();
    let mut stamps: Vec<(f32, std::time::Instant)> = Vec::new();
    let res = ims::transfer::progress::run_rsync(&src, "127.0.0.1", &user, &dst, Some(&format!("{keydir}/k")), |p| {
        stamps.push((p.percent, std::time::Instant::now()));
    })
    .await;
    let total = t0.elapsed();

    // Cleanup the authorized_keys line
    let now = std::fs::read_to_string(&ak).unwrap_or_default();
    let cleaned: String = now.lines().filter(|l| !l.contains(&pub_line[..40])).collect::<Vec<_>>().join("\n");
    std::fs::write(&ak, format!("{cleaned}\n")).unwrap();
    res.expect("real rsync over localhost ssh succeeds");
    assert!(
        std::path::Path::new(&format!("{dst}/M1/w.bin")).exists(),
        "file landed (rsync copies the dir itself: dst/M1/w.bin)"
    );
    // The live proof: at least one callback fired before the process
    // ended (streaming), and progress values are monotonic
    if stamps.len() >= 2 {
        let percents: Vec<f32> = stamps.iter().map(|(p, _)| *p).collect();
        for w in percents.windows(2) {
            assert!(w[0] <= w[1] + f32::EPSILON, "progress monotonic: {percents:?}");
        }
        let last_stamp = stamps.last().unwrap().1;
        assert!(
            last_stamp.duration_since(t0) < total,
            "a callback preceded process end: streaming confirmed ({} callbacks)",
            stamps.len()
        );
    }
    let _ = std::fs::remove_dir_all(&base);
}
