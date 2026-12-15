//! The unauthorized-exit decision for the claim loop: three consecutive
//! 401s stop the agent; anything else keeps it polling. Pure-function
//! tests over `UnauthorizedExit::record` — no HTTP, no dispatcher.

use ims::agent::client::ClientError;
use ims::agent::worker::UnauthorizedExit;

/// Transport errors count for nothing: two 401s, a network blip, and a
/// third 401 still trips the exit — the blip is not evidence the
/// credential works again.
#[test]
fn three_unauthorized_in_a_row_exit() {
    let mut d = UnauthorizedExit::default();
    assert!(!d.record(Some(&ClientError::Unauthorized)));
    assert_eq!(d.consecutive(), 1);
    assert!(!d.record(Some(&ClientError::Unauthorized)));
    assert_eq!(d.consecutive(), 2);
    assert!(d.record(Some(&ClientError::Unauthorized)));
    assert_eq!(d.consecutive(), 3, "the third consecutive 401 exits");
}

/// A transport error between 401s keeps the count: a blip while the
/// credential is revoked does not restart the clock.
#[test]
fn transport_error_keeps_the_count() {
    let mut d = UnauthorizedExit::default();
    d.record(Some(&ClientError::Unauthorized));
    d.record(Some(&ClientError::Unauthorized));
    let blip = ClientError::Transport("dispatcher unreachable: conn refused".into());
    assert!(!d.record(Some(&blip)));
    assert_eq!(
        d.consecutive(),
        2,
        "a transport error neither counts nor clears"
    );
    assert!(
        d.record(Some(&ClientError::Unauthorized)),
        "third 401 still exits"
    );
}

/// A conflict on the claim path (impossible today, defensive shape) is
/// not a rejection: it neither counts nor clears.
#[test]
fn conflict_keeps_the_count() {
    let mut d = UnauthorizedExit::default();
    d.record(Some(&ClientError::Unauthorized));
    let conflict = ClientError::Conflict("claim conflicted".into());
    assert!(!d.record(Some(&conflict)));
    assert_eq!(d.consecutive(), 1);
}

/// Any successful claim — work or 204 — clears the run: the credential
/// demonstrably still works.
#[test]
fn successful_claim_clears_the_count() {
    let mut d = UnauthorizedExit::default();
    d.record(Some(&ClientError::Unauthorized));
    d.record(Some(&ClientError::Unauthorized));
    assert!(!d.record(None), "success never trips the exit");
    assert_eq!(d.consecutive(), 0);
    assert!(!d.record(Some(&ClientError::Unauthorized)));
    assert_eq!(d.consecutive(), 1, "count starts over from zero");
}

/// The exit message tells the operator where to fix the credential.
#[test]
fn exit_message_names_the_fix() {
    let msg = ims::agent::worker::UNAUTHORIZED_EXIT_MSG;
    assert!(msg.contains("节点管理"), "points at the UI page: {msg}");
    assert!(
        msg.contains("ims-agent.env"),
        "points at the env file: {msg}"
    );
}
