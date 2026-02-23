use ims::exec::ssh::{inject_line, remove_line};

#[test]
fn inject_line_appends_and_is_idempotent() {
    let lines = vec!["existing-key AAA".to_string()];
    let out1 = inject_line(&lines, "ssh-ed25519 BBB marker # ims-task-7");
    assert_eq!(out1.len(), 2, "new key line is appended");
    assert_eq!(out1[1], "ssh-ed25519 BBB marker # ims-task-7");

    let out2 = inject_line(&out1, "ssh-ed25519 BBB marker # ims-task-7");
    assert_eq!(out2.len(), 2, "idempotent: no duplicate line on re-inject");
    assert_eq!(out2, out1);
}

#[test]
fn inject_line_keeps_existing_lines_order() {
    let lines = vec![
        "a-key".to_string(),
        "b-key".to_string(),
    ];
    let out = inject_line(&lines, "c-key # ims-task-1");
    assert_eq!(out[0], "a-key");
    assert_eq!(out[1], "b-key");
    assert_eq!(out[2], "c-key # ims-task-1");
}

#[test]
fn remove_line_removes_only_matching_marker() {
    let lines = vec![
        "ssh-ed25519 BBB other # ims-task-8".to_string(),
        "ssh-ed25519 AAA marker # ims-task-7".to_string(),
        "ssh-ed25519 CCC other # ims-task-9".to_string(),
    ];
    let out = remove_line(&lines, "ims-task-7");
    assert_eq!(
        out,
        vec![
            "ssh-ed25519 BBB other # ims-task-8".to_string(),
            "ssh-ed25519 CCC other # ims-task-9".to_string(),
        ]
    );
}

#[test]
fn remove_line_leaves_lines_untouched_when_marker_absent() {
    let lines = vec![
        "ssh-ed25519 BBB other # ims-task-8".to_string(),
        "plain-line".to_string(),
    ];
    let out = remove_line(&lines, "ims-task-7");
    assert_eq!(out, lines);
}

#[test]
fn remove_line_does_not_match_marker_in_key_body() {
    // The marker must only match the trailing `# <marker>` comment, not an
    // occurrence of the string inside the key material itself.
    let lines = vec![
        "ssh-ed25519 ims-task-7-in-body foo".to_string(),
        "ssh-ed25519 AAA marker # ims-task-7".to_string(),
    ];
    let out = remove_line(&lines, "ims-task-7");
    assert_eq!(out, vec!["ssh-ed25519 ims-task-7-in-body foo".to_string()]);
}

// ---- Atomic single-exec authorized_keys update (C8) ----

use ims::exec::ssh::{build_keys_update, KeyOp};

#[test]
fn keys_update_script_adds_key_atomically() {
    let script = build_keys_update(&KeyOp::Add("ssh-ed25519 BBB marker # ims-task-7"));
    assert!(script.contains("flock"), "script holds a lock: {script}");
    assert!(script.contains("mv"), "script replaces via atomic mv: {script}");
    // The key material travels base64-encoded inside the one exec
    assert!(!script.contains("ssh-ed25519 BBB"), "key must not appear raw: {script}");
    assert!(script.contains("base64 -d"), "payload decoded inside the exec: {script}");
}

#[test]
fn keys_update_script_add_is_idempotent() {
    // Same op twice -> identical script; the remote grep makes re-add a no-op
    let s1 = build_keys_update(&KeyOp::Add("ssh-ed25519 BBB marker # ims-task-7"));
    let s2 = build_keys_update(&KeyOp::Add("ssh-ed25519 BBB marker # ims-task-7"));
    assert_eq!(s1, s2);
    assert!(s1.contains("grep"), "re-add is guarded by a presence check: {s1}");
}

#[test]
fn keys_update_script_remove_targets_marker_only() {
    let script = build_keys_update(&KeyOp::Remove("ims-task-7"));
    assert!(script.contains("flock"), "script holds a lock: {script}");
    assert!(script.contains("mv"), "script replaces via atomic mv: {script}");
    // The awk program compares the text AFTER the first '#', so the marker
    // matches only as a trailing comment, never as a substring of key body
    assert!(script.contains("index($0, \"#\")"), "marker is anchored to the trailing comment: {script}");
    assert!(script.contains("-v m='ims-task-7'"), "marker travels as a quoted awk variable: {script}");
}

#[test]
fn keys_update_script_preserves_other_lines_on_add() {
    let script = build_keys_update(&KeyOp::Add("ssh-ed25519 BBB marker # ims-task-7"));
    // cat the existing file back in (with a newline guard), append only the
    // new key when absent
    assert!(script.contains("cat"), "existing content is carried over: {script}");
}

#[test]
fn keys_update_script_handles_missing_file() {
    let script = build_keys_update(&KeyOp::Add("ssh-ed25519 BBB marker # ims-task-7"));
    assert!(
        script.contains("touch") || script.contains("2>/dev/null") || script.contains("|| true"),
        "a missing authorized_keys must not abort the update: {script}"
    );
}
