//! CLI tests for `wincap record`: argument validation and early errors.
//! They never touch a real window and do not need an installed ffmpeg.

use std::process::{Command, Output};

fn wincap() -> Command {
    Command::new(env!("CARGO_BIN_EXE_wincap"))
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

#[test]
fn record_unknown_window_fails_with_message() {
    // Any existing file passes the ffmpeg lookup; the window lookup must fail first.
    let fake_ffmpeg = std::env::current_exe().unwrap();
    let out = wincap()
        .args(["record", "wincap-нет-такого-окна-7f3a9c", "-d", "1"])
        .env("WINCAP_FFMPEG", &fake_ffmpeg)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("не найдено"),
        "stderr: {}",
        stderr(&out)
    );
}

#[test]
fn record_rejects_zero_fps() {
    let out = wincap()
        .args(["record", "x", "--fps", "0"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(stderr(&out).contains("fps"), "stderr: {}", stderr(&out));
}

#[test]
fn record_rejects_non_positive_duration() {
    for d in ["0", "-1", "NaN", "abc"] {
        let out = wincap()
            .args(["record", "x", &format!("--duration={d}")])
            .output()
            .unwrap();
        assert!(!out.status.success(), "duration {d} must be rejected");
        assert!(
            stderr(&out).contains("duration"),
            "duration {d}, stderr: {}",
            stderr(&out)
        );
    }
}

#[test]
fn record_help_mentions_audio() {
    let out = wincap().args(["record", "--help"]).output().unwrap();
    assert!(out.status.success());
    let help = String::from_utf8_lossy(&out.stdout);
    assert!(help.contains("--audio"), "help: {help}");
    assert!(help.contains("звук"), "help: {help}");
}

#[test]
fn audio_flag_parses() {
    let fake_ffmpeg = std::env::current_exe().unwrap();
    let out = wincap()
        .args([
            "record",
            "wincap-нет-такого-окна-7f3a9c",
            "--audio",
            "-d",
            "1",
        ])
        .env("WINCAP_FFMPEG", &fake_ffmpeg)
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = stderr(&out);
    // The window lookup fails, not argument parsing.
    assert!(err.contains("не найдено"), "stderr: {err}");
    assert!(!err.contains("unexpected argument"), "stderr: {err}");
}

#[test]
fn record_without_ffmpeg_shows_hint() {
    let out = wincap()
        .args(["record", "x", "-d", "1"])
        .env("PATH", "")
        .env("WINCAP_FFMPEG", "Z:/wincap/нет/ffmpeg.exe")
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.contains("ffmpeg не найден"), "stderr: {err}");
    assert!(err.contains("WINCAP_FFMPEG"), "stderr: {err}");
}
