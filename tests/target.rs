use wincap::target::{TargetError, resolve_target};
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
