use ims::icheck::verify::{judge, parse_human_report, parse_json, VerifyResult};

#[test]
fn judge_maps_exit_codes() {
    assert!(matches!(judge(0), VerifyResult::Pass));
    assert!(matches!(judge(1), VerifyResult::Fail));
    assert!(matches!(judge(2), VerifyResult::Fail));
    assert!(matches!(judge(3), VerifyResult::Fail));
}

#[test]
fn parse_human_report_extracts_summary_and_lines() {
    let sample = "\
[PASS]  config.json
[FAIL]  model-00003-of-00012.safetensors
[ADDED] stray.bin

Files: 12
Passed: 11
Failed: 1
Added: 1

Result: FAIL
";
    let r = parse_human_report(sample);
    assert_eq!(r.files, 12);
    assert_eq!(r.passed, 11);
    assert_eq!(r.failed, 1);
    assert_eq!(r.added, 1);
    assert!(matches!(r.result, VerifyResult::Fail));
    assert_eq!(r.lines.len(), 3);
    assert!(r.lines.contains(&"[PASS]  config.json".to_string()));
    assert!(r
        .lines
        .contains(&"[FAIL]  model-00003-of-00012.safetensors".to_string()));
    assert!(r.lines.contains(&"[ADDED] stray.bin".to_string()));
}

#[test]
fn parse_human_report_passes_when_result_is_pass() {
    let sample = "[PASS]  a.bin\n\nFiles: 5\nPassed: 5\nFailed: 0\n\nResult: PASS\n";
    let r = parse_human_report(sample);
    assert!(matches!(r.result, VerifyResult::Pass));
    assert_eq!(r.passed, 5);
    assert_eq!(r.failed, 0);
}

#[test]
fn parse_json_extracts_summary_and_lines() {
    let sample = r#"{
        "files": 12,
        "passed": 11,
        "failed": 1,
        "added": 0,
        "result": "fail",
        "lines": [
            "[PASS]  config.json",
            "[FAIL]  model-00003-of-00012.safetensors"
        ]
    }"#;
    let r = parse_json(sample).expect("parse the minimal --json sample");
    assert_eq!(r.files, 12);
    assert_eq!(r.passed, 11);
    assert_eq!(r.failed, 1);
    assert_eq!(r.added, 0);
    assert!(matches!(r.result, VerifyResult::Fail));
    assert_eq!(r.lines.len(), 2);
    assert_eq!(r.lines[0], "[PASS]  config.json");
    assert_eq!(r.lines[1], "[FAIL]  model-00003-of-00012.safetensors");
}

#[test]
fn parse_json_derives_pass_when_no_failures() {
    let sample = r#"{
        "files": 5,
        "passed": 5,
        "failed": 0,
        "added": 1,
        "result": "pass",
        "lines": ["[PASS]  a.bin"]
    }"#;
    let r = parse_json(sample).unwrap();
    assert!(matches!(r.result, VerifyResult::Pass));
    assert_eq!(r.added, 1);
}

#[test]
fn parse_json_derives_result_from_failed_when_absent() {
    // A report without an explicit `result` field is still parseable: the
    // result derives from the failed count (0 -> pass, >0 -> fail).
    let sample = r#"{"files": 3, "passed": 2, "failed": 1}"#;
    let r = parse_json(sample).unwrap();
    assert!(matches!(r.result, VerifyResult::Fail));
    assert_eq!(r.files, 3);
    assert_eq!(r.passed, 2);
    assert_eq!(r.failed, 1);
    assert_eq!(r.added, 0);
    assert!(r.lines.is_empty());
}

#[test]
fn parse_json_rejects_non_json() {
    assert!(parse_json("not json at all").is_err());
    assert!(parse_json("").is_err());
}
