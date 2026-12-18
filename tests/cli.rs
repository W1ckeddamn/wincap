//! CLI tests for `wincap record` (argument validation, early errors) and `wincap doctor`.
//! They never touch a real window; the `doctor` tests that need a real ffmpeg skip without one.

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
    assert!(
        stderr(&out).contains("допустимо от 1 до 240"),
        "our own validation is in Russian: {}",
        stderr(&out)
    );
}

#[test]
fn record_rejects_crf_out_of_range() {
    let out = wincap()
        .args(["record", "x", "--crf", "52"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("допустимо от 0 до 51"),
        "stderr: {}",
        stderr(&out)
    );
}

#[test]
fn list_into_a_closed_pipe_exits_quietly() {
    use std::process::Stdio;
    for filter in [None, Some("wincap-нет-такого-окна-7f3a9c")] {
        let mut cmd = wincap();
        cmd.arg("list").args(filter);
        let mut child = cmd
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // The reader goes away before `list` prints anything (like `wincap list | head -0`).
        drop(child.stdout.take());
        let out = child.wait_with_output().unwrap();
        let err = stderr(&out);
        assert!(
            out.status.success(),
            "filter {filter:?}: {:?}, stderr: {err}",
            out.status
        );
        assert!(!err.contains("panicked"), "stderr: {err}");
    }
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

#[test]
fn audio_refuses_a_container_that_cannot_take_the_sound() {
    let fake_ffmpeg = std::env::current_exe().unwrap();
    for out_name in ["x.webm", "x"] {
        let out = wincap()
            .args([
                "record",
                "wincap-нет-такого-окна-7f3a9c",
                "--audio",
                "-o",
                out_name,
            ])
            .env("WINCAP_FFMPEG", &fake_ffmpeg)
            .output()
            .unwrap();
        assert!(!out.status.success());
        let err = stderr(&out);
        // Refused before the window lookup, with one Russian line.
        assert!(
            err.contains(".mp4, .mov, .mkv или .m4v"),
            "{out_name}: {err}"
        );
        assert!(!err.contains("не найдено"), "{out_name}: {err}");
        assert_eq!(err.trim().lines().count(), 1, "{out_name}: {err}");
        assert!(!std::path::Path::new(out_name).exists());
    }
    // Without --audio any name is fine (the window lookup fails instead).
    let out = wincap()
        .args(["record", "wincap-нет-такого-окна-7f3a9c", "-o", "x.webm"])
        .env("WINCAP_FFMPEG", &fake_ffmpeg)
        .output()
        .unwrap();
    assert!(stderr(&out).contains("не найдено"), "{}", stderr(&out));
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

/// `doctor` tests that need a real ffmpeg; prints a clear line when it is missing.
fn have_ffmpeg() -> bool {
    match wincap::encode::find_ffmpeg() {
        Ok(_) => true,
        Err(e) => {
            eprintln!("SKIPPED: ffmpeg не найден ({e})");
            false
        }
    }
}

#[test]
fn doctor_help_mentions_codec() {
    let out = wincap().args(["doctor", "--help"]).output().unwrap();
    assert!(out.status.success());
    let text = stdout(&out);
    assert!(text.contains("--codec"), "{text}");
    assert!(text.contains("Проверить окружение"), "{text}");
}

#[test]
fn doctor_fails_on_unknown_codec() {
    if !have_ffmpeg() {
        return;
    }
    let out = wincap()
        .args(["doctor", "--codec", "definitely_not_a_codec"])
        .output()
        .unwrap();
    let text = stdout(&out);
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert!(
        text.lines()
            .any(|l| l.starts_with("[FAIL] кодек: definitely_not_a_codec")),
        "{text}"
    );
    assert!(text.contains("Итог: есть проблемы"), "{text}");
}

#[test]
fn doctor_passes_with_default_codec() {
    if !have_ffmpeg() {
        return;
    }
    let out = wincap().arg("doctor").output().unwrap();
    let text = stdout(&out);
    assert_eq!(out.status.code(), Some(0), "{text}");
    assert!(text.contains("[ OK ] ffmpeg: "), "{text}");
    assert!(text.contains("[ OK ] кодек: libx264"), "{text}");
    assert!(!text.contains("[FAIL]"), "{text}");
}

#[test]
fn doctor_reports_missing_ffmpeg_from_env() {
    let out = wincap()
        .arg("doctor")
        .env("WINCAP_FFMPEG", r"C:\nope\ffmpeg.exe")
        .output()
        .unwrap();
    let text = stdout(&out);
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert!(
        text.lines()
            .any(|l| l.starts_with("[FAIL] ffmpeg:") && l.contains(r"«C:\nope\ffmpeg.exe»")),
        "{text}"
    );
    assert!(text.contains("[SKIP] кодек: libx264"), "{text}");
}

#[test]
fn record_help_lists_capture_modes() {
    let out = wincap().args(["record", "--help"]).output().unwrap();
    let help = String::from_utf8_lossy(&out.stdout).into_owned();
    for mode in ["wgc", "gdi", "dxgi"] {
        assert!(help.contains(mode), "help lacks {mode}: {help}");
    }
    assert!(help.contains("--capture"), "{help}");
}

#[test]
fn capture_flag_rejects_an_unknown_mode() {
    let out = wincap()
        .args(["record", "x", "--capture", "magic"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.contains("magic") && err.contains("wgc"), "{err}");
}

#[test]
fn capture_flag_accepts_every_mode() {
    // The window does not exist, so each run must get past argument parsing and fail on the
    // window lookup, not on the flag.
    let fake_ffmpeg = std::env::current_exe().unwrap();
    for mode in ["wgc", "gdi", "dxgi"] {
        let out = wincap()
            .args(["record", "wincap-нет-такого-окна-7f3a9c", "--capture", mode])
            .env("WINCAP_FFMPEG", &fake_ffmpeg)
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(
            stderr(&out).contains("не найдено"),
            "{mode}: {}",
            stderr(&out)
        );
    }
}

#[test]
fn list_json_is_an_array_of_window_objects() {
    let out = wincap().args(["list", "--json"]).output().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    let arr = v.as_array().expect("an array");
    for w in arr {
        for key in [
            "hwnd",
            "pid",
            "process",
            "title",
            "width",
            "height",
            "minimized",
        ] {
            assert!(w.get(key).is_some(), "missing {key} in {w}");
        }
        assert!(w["minimized"].is_boolean() && w["pid"].is_u64());
    }
}

#[test]
fn list_json_without_matches_is_an_empty_array_not_a_sentence() {
    let out = wincap()
        .args(["list", "--json", "wincap-нет-такого-окна-7f3a9c"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "[]");
}

#[test]
fn doctor_json_reports_failures_and_keeps_the_exit_code() {
    let out = wincap()
        .args(["doctor", "--json"])
        .env("WINCAP_FFMPEG", "Z:\\нет\\ffmpeg.exe")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(v["ok"], false);
    let checks = v["checks"].as_array().unwrap();
    assert!(
        checks
            .iter()
            .any(|c| c["status"] == "fail" && c["name"] == "ffmpeg")
    );
    // A failing check carries a hint; the ordering of keys is stable.
    let ffmpeg = checks.iter().find(|c| c["name"] == "ffmpeg").unwrap();
    assert!(ffmpeg["hint"].is_string(), "{ffmpeg}");
    assert_eq!(
        ffmpeg.as_object().unwrap().keys().collect::<Vec<_>>(),
        ["name", "status", "detail", "hint"]
    );
}

#[test]
fn split_cannot_be_combined_with_audio_yet() {
    let out = wincap()
        .args(["record", "x", "--audio", "--split", "30m"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("--split"), "{}", stderr(&out));
}

#[test]
fn split_below_the_minimum_is_rejected_by_the_parser() {
    let out = wincap()
        .args(["record", "x", "--split", "2s"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(stderr(&out).contains("не меньше"), "{}", stderr(&out));
}
