use std::time::Duration;
use wincap::target::{TargetError, resolve_target, resolve_waiting};
use wincap::windows::WindowInfo;

fn win(hwnd: isize, pid: u32, process: &str, title: &str, width: u32, height: u32) -> WindowInfo {
    WindowInfo {
        hwnd,
        pid,
        process: process.to_string(),
        title: title.to_string(),
        width,
        height,
        minimized: false,
    }
}

#[test]
fn numeric_spec_matches_pid() {
    let all = vec![
        win(100, 4242, "notepad.exe", "Блокнот", 800, 600),
        win(200, 7, "chrome.exe", "Google Chrome", 800, 600),
    ];
    let found = resolve_target(&all, "4242").unwrap();
    assert_eq!(found.hwnd, 100);
}

#[test]
fn numeric_spec_falls_back_to_title() {
    let all = vec![
        win(1, 9, "game.exe", "2048", 800, 600),
        win(2, 10, "chrome.exe", "Google Chrome", 800, 600),
    ];
    let found = resolve_target(&all, "2048").unwrap();
    assert_eq!(found.hwnd, 1);
}

#[test]
fn pid_match_preferred_over_title() {
    let all = vec![
        win(1, 1, "a.exe", "4242", 800, 600),
        win(2, 4242, "b.exe", "Other", 800, 600),
    ];
    let found = resolve_target(&all, "4242").unwrap();
    assert_eq!(found.hwnd, 2);
}

#[test]
fn same_pid_with_several_windows_picks_largest() {
    let all = vec![
        win(10, 4242, "app.exe", "Tool palette", 300, 200),
        win(11, 4242, "app.exe", "Main window", 1600, 900),
        win(12, 4242, "app.exe", "Dialog", 500, 400),
        win(13, 7, "other.exe", "Huge other", 3840, 2160),
    ];
    let found = resolve_target(&all, "4242").unwrap();
    assert_eq!(found.hwnd, 11);
}

#[test]
fn multiple_matches_pick_largest() {
    let all = vec![
        win(1, 1, "chrome.exe", "Chrome small", 800, 600),
        win(2, 2, "chrome.exe", "Chrome big", 1920, 1080),
    ];
    let found = resolve_target(&all, "chrome").unwrap();
    assert_eq!(found.hwnd, 2);
}

#[test]
fn tie_breaks_by_lowest_hwnd() {
    let all = vec![
        win(50, 1, "code.exe", "Code", 1000, 700),
        win(20, 2, "code.exe", "Code", 1000, 700),
    ];
    let found = resolve_target(&all, "code").unwrap();
    assert_eq!(found.hwnd, 20);
}

#[test]
fn unicode_and_empty_title_do_not_panic() {
    let all = vec![
        win(1, 1, "game.exe", "🎮 Игра", 800, 600),
        win(2, 2, "other.exe", "", 800, 600),
    ];
    let found = resolve_target(&all, "игра").unwrap();
    assert_eq!(found.hwnd, 1);
    let found = resolve_target(&all, "🎮").unwrap();
    assert_eq!(found.hwnd, 1);
    assert_eq!(
        resolve_target(&all, "   "),
        Err(TargetError::NotFound("   ".to_string()))
    );
}

#[test]
fn no_match_is_not_found() {
    let all = vec![win(1, 1, "notepad.exe", "Блокнот", 800, 600)];
    assert_eq!(
        resolve_target(&all, "nonexistent"),
        Err(TargetError::NotFound("nonexistent".to_string()))
    );
}

#[test]
fn not_found_message_is_russian() {
    let err = TargetError::NotFound("abc".to_string());
    assert!(err.to_string().contains("не найдено"));
}

#[test]
fn largest_area_wins_not_largest_width() {
    // The widest window is not the largest one: area decides.
    let all = vec![
        win(1, 1, "app.exe", "App wide strip", 3000, 100),
        win(2, 2, "app.exe", "App main", 1200, 900),
        win(3, 3, "app.exe", "App tall strip", 100, 2000),
    ];
    assert_eq!(resolve_target(&all, "app").unwrap().hwnd, 2);
}

#[test]
fn empty_spec_is_not_found() {
    let all = vec![win(1, 1, "notepad.exe", "Блокнот", 800, 600)];
    assert_eq!(
        resolve_target(&all, ""),
        Err(TargetError::NotFound(String::new()))
    );
}

const POLL: Duration = Duration::from_millis(500);

#[test]
fn waiting_finds_a_window_that_appears_later() {
    let mut calls = 0;
    let mut slept = Duration::ZERO;
    let mut announced = 0;
    let found = resolve_waiting(
        "игра",
        Some(Duration::from_secs(10)),
        POLL,
        || {
            calls += 1;
            if calls < 4 {
                vec![]
            } else {
                vec![win(5, 1, "g.exe", "Моя игра", 800, 600)]
            }
        },
        |d| slept += d,
        || announced += 1,
    )
    .unwrap();
    assert_eq!(found.hwnd, 5);
    assert_eq!(calls, 4);
    assert_eq!(slept, POLL * 3);
    assert_eq!(announced, 1, "the waiting notice is printed once");
}

#[test]
fn waiting_gives_up_after_the_limit_without_overshooting_it() {
    let mut slept = Duration::ZERO;
    let err = resolve_waiting(
        "нет",
        Some(Duration::from_millis(1200)),
        POLL,
        Vec::new,
        |d| slept += d,
        || {},
    )
    .unwrap_err();
    assert_eq!(err, TargetError::NotFound("нет".into()));
    assert_eq!(slept, Duration::from_millis(1200));
}

#[test]
fn without_wait_there_is_exactly_one_attempt_and_no_notice() {
    let mut calls = 0;
    let mut announced = 0;
    let r = resolve_waiting(
        "x",
        None,
        POLL,
        || {
            calls += 1;
            vec![]
        },
        |_| panic!("must not sleep"),
        || announced += 1,
    );
    assert!(r.is_err());
    assert_eq!((calls, announced), (1, 0));
}

#[test]
fn an_empty_name_is_not_worth_waiting_for() {
    let mut calls = 0;
    let r = resolve_waiting(
        "  ",
        Some(Duration::from_secs(60)),
        POLL,
        || {
            calls += 1;
            vec![]
        },
        |_| panic!("must not sleep"),
        || {},
    );
    assert!(r.is_err());
    assert_eq!(calls, 1);
}
