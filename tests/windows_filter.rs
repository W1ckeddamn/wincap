use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use wincap::windows::{WindowInfo, filter_windows, list_windows, windows_json};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, GetMessageW, GetWindowPlacement, IsIconic,
    IsZoomed, MSG, PostThreadMessageW, SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE, SetWindowPlacement,
    ShowWindow, TranslateMessage, WINDOWPLACEMENT, WM_QUIT, WPF_RESTORETOMAXIMIZED,
    WS_EX_NOACTIVATE, WS_OVERLAPPEDWINDOW,
};
use windows::core::{HSTRING, w};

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

// ---------- list sizes of a real window created by the test (never a window of the user) ----------

struct TestWindow {
    hwnd: isize,
    thread_id: u32,
    thread: Option<thread::JoinHandle<()>>,
}

impl TestWindow {
    fn new(title: &str) -> TestWindow {
        let (tx, rx) = mpsc::channel();
        let title = HSTRING::from(title);
        let thread = thread::spawn(move || unsafe {
            // SAFETY: predefined STATIC class, the window lives and dies on this thread.
            let hwnd = CreateWindowExW(
                WS_EX_NOACTIVATE,
                w!("STATIC"),
                &title,
                WS_OVERLAPPEDWINDOW,
                100,
                100,
                320,
                200,
                None,
                None,
                None,
                None,
            )
            .expect("create window");
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            tx.send((hwnd.0 as isize, GetCurrentThreadId())).unwrap();
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let _ = DestroyWindow(hwnd);
        });
        let (hwnd, thread_id) = rx.recv().unwrap();
        TestWindow {
            hwnd,
            thread_id,
            thread: Some(thread),
        }
    }

    fn h(&self) -> HWND {
        HWND(self.hwnd as *mut _)
    }

    fn listed(&self) -> WindowInfo {
        list_windows()
            .into_iter()
            .find(|w| w.hwnd == self.hwnd)
            .expect("the test window is listed")
    }
}

impl Drop for TestWindow {
    fn drop(&mut self) {
        // SAFETY: wakes our own message-loop thread.
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn wait_until(mut cond: impl FnMut() -> bool) -> bool {
    for _ in 0..40 {
        if cond() {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    cond()
}

#[test]
fn minimized_window_that_restores_maximized_lists_its_maximized_size() {
    let win = TestWindow::new(&format!(
        "wincap: тест размера в list {}",
        std::process::id()
    ));
    // Minimized with "restore to maximized", without activating anything.
    // SAFETY: plain calls on our own window; `wp` lives on the stack.
    unsafe {
        let mut wp = WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        GetWindowPlacement(win.h(), &mut wp).unwrap();
        wp.flags = WPF_RESTORETOMAXIMIZED;
        wp.showCmd = SW_SHOWMINNOACTIVE.0 as u32;
        SetWindowPlacement(win.h(), &wp).unwrap();
    }
    // SAFETY: plain query on our own window.
    assert!(wait_until(|| unsafe { IsIconic(win.h()) }.as_bool()));
    let minimized = win.listed();
    assert!(minimized.minimized);

    // SAFETY: restores our own window without activation; it comes back maximized.
    unsafe {
        let _ = ShowWindow(win.h(), SW_SHOWNOACTIVATE);
    }
    // SAFETY: plain query on our own window.
    assert!(wait_until(|| unsafe { IsZoomed(win.h()) }.as_bool()));
    let maximized = win.listed();
    assert!(!maximized.minimized);
    assert!(maximized.width > 320, "really maximized: {maximized:?}");
    assert_eq!(
        (minimized.width, minimized.height),
        (maximized.width, maximized.height),
        "a minimized window that restores maximized lists its maximized size"
    );
}

#[test]
fn windows_json_escapes_text_and_keeps_every_field() {
    let w = WindowInfo {
        hwnd: 10,
        pid: 7,
        process: "a.exe".into(),
        title: "кавычки \" и \\ слеши\nи перенос".into(),
        width: 640,
        height: 480,
        minimized: true,
    };
    let v: serde_json::Value = serde_json::from_str(&windows_json(&[&w])).unwrap();
    assert_eq!(v[0]["title"], w.title.as_str());
    assert_eq!(v[0]["hwnd"], 10);
    assert_eq!(v[0]["minimized"], true);
    assert_eq!(windows_json(&[]), "[]");
}
