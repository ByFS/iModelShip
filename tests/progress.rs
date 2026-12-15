use ims::transfer::progress::parse_progress2;

fn assert_progress(line: &str, bytes: u64, percent: f32) {
    let p = parse_progress2(line).expect("should parse a progress2 line");
    assert_eq!(p.bytes, bytes, "bytes mismatch for {line:?}");
    assert!(
        (p.percent - percent).abs() < 1e-6,
        "percent mismatch for {line:?}: got {}",
        p.percent
    );
}

#[test]
fn parses_plain_progress2_line() {
    assert_progress("  123,456,789  42%  88.00MB/s   0:00:08", 123_456_789, 0.42);
}

#[test]
fn parses_carriage_return_prefixed_line() {
    assert_progress(
        "\r  123,456,789  42%  88.00MB/s   0:00:08",
        123_456_789,
        0.42,
    );
}

#[test]
fn parses_ansi_escaped_line() {
    assert_progress(
        "\u{1b}[2K\r\u{1b}[32m  123,456,789  42%  88.00MB/s   0:00:08\u{1b}[0m",
        123_456_789,
        0.42,
    );
}

#[test]
fn ignores_irrelevant_lines() {
    assert!(parse_progress2("sending incremental file list").is_none());
    assert!(parse_progress2("").is_none());
    assert!(parse_progress2("   ").is_none());
}

#[test]
fn ignores_line_without_two_numeric_tokens() {
    assert!(parse_progress2("total size is 123,456,789  speedup is 4.20").is_none());
}
