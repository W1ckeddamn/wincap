use wincap::windows::{WindowInfo, filter_windows};

fn win(hwnd: isize, process: &str, title: &str) -> WindowInfo {
    WindowInfo {
        hwnd,
        pid: hwnd as u32,
        process: process.to_string(),
        title: title.to_string(),
        width: 800,
        height: 600,
        minimized: false,
    }
}

fn sample() -> Vec<WindowInfo> {
    vec![
        win(1, "notepad.exe", "Блокнот — a.txt"),
        win(2, "chrome.exe", "Google Chrome"),
    ]
}

#[test]
fn filter_matches_title_case_insensitive() {
    let all = sample();
    let found = filter_windows(&all, "БЛОКНОТ");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].hwnd, 1);
}

#[test]
fn filter_matches_process_name() {
    let all = sample();
    let found = filter_windows(&all, "CHROME");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].hwnd, 2);
}

#[test]
fn filter_empty_returns_all() {
    let all = sample();
    assert_eq!(filter_windows(&all, "").len(), 2);
}

#[test]
fn filter_no_match_returns_empty() {
    let all = sample();
    assert!(filter_windows(&all, "nonexistent").is_empty());
}
