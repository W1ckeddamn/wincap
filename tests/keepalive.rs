use wincap::keepalive::{Action, decide};

#[test]
fn decide_restores_when_minimized_and_active() {
    assert_eq!(decide(true, false), Action::Restore);
}

#[test]
fn decide_ignores_when_paused() {
    assert_eq!(decide(true, true), Action::Ignore);
}

#[test]
fn decide_ignores_non_minimize_events() {
    assert_eq!(decide(false, false), Action::Ignore);
    assert_eq!(decide(false, true), Action::Ignore);
}
