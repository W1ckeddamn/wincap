//! End-to-end: a real top-level window created by the test itself (its own message-loop thread),
//! never any window of the user.

use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use wincap::keepalive::KeepAlive;
use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CW_USEDEFAULT, CreateWindowExW, DestroyWindow, DispatchMessageW, GetForegroundWindow,
    GetMessageW, GetWindowRect, IsIconic, IsZoomed, SW_MAXIMIZE, MSG, PostThreadMessageW, SW_MINIMIZE, SW_SHOWNOACTIVATE, ShowWindow,
    TranslateMessage, WM_QUIT, WS_EX_NOACTIVATE, WS_OVERLAPPEDWINDOW,
};
use windows::core::w;

struct TestWindow {
    hwnd: isize,
    thread_id: u32,
    thread: Option<thread::JoinHandle<()>>,
}

impl TestWindow {
    fn new() -> TestWindow {
        let (tx, rx) = mpsc::channel();
        let thread = thread::spawn(move || unsafe {
            // SAFETY: predefined STATIC class, window lives and dies on this thread.
            let hwnd = CreateWindowExW(
                WS_EX_NOACTIVATE,
                w!("STATIC"),
                w!("wincap keepalive test"),
                WS_OVERLAPPEDWINDOW,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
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
        TestWindow { hwnd, thread_id, thread: Some(thread) }
    }

    fn h(&self) -> HWND {
        HWND(self.hwnd as *mut _)
    }

    fn minimize(&self) {
        // SAFETY: plain call on our own window.
        unsafe {
            let _ = ShowWindow(self.h(), SW_MINIMIZE);
        }
    }

    fn maximize(&self) {
        // SAFETY: plain call on our own window.
        unsafe {
            let _ = ShowWindow(self.h(), SW_MAXIMIZE);
        }
    }

    fn zoomed(&self) -> bool {
        // SAFETY: plain query on our own window.
        unsafe { IsZoomed(self.h()).as_bool() }
    }

    fn rect(&self) -> (i32, i32, i32, i32) {
        let mut r = RECT::default();
        // SAFETY: `r` lives on the stack for the call.
        unsafe {
            let _ = GetWindowRect(self.h(), &mut r);
        }
        (r.left, r.top, r.right, r.bottom)
    }

    fn iconic(&self) -> bool {
        // SAFETY: plain query on our own window.
        unsafe { IsIconic(self.h()).as_bool() }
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

fn settle() {
    thread::sleep(Duration::from_millis(600));
}

fn foreground() -> isize {
    // SAFETY: plain query.
    unsafe { GetForegroundWindow() }.0 as isize
}

#[test]
fn minimize_is_reverted_paused_is_left_alone_and_drop_stops_it() {
    let win = TestWindow::new();
    let fg_before = foreground();
    assert_ne!(fg_before, win.hwnd, "test window must not start as foreground");

    let ka = KeepAlive::start(win.hwnd).expect("start");
    assert!(KeepAlive::start(win.hwnd).is_err(), "second instance for same hwnd is refused");

    // 1. active: minimize is reverted, focus untouched
    win.minimize();
    assert!(wait_until(|| !win.iconic()), "window must be restored");
    settle();
    assert_ne!(foreground(), win.hwnd, "window must not steal focus");
    assert_eq!(foreground(), fg_before, "foreground window must not change");

    // 2. paused: minimize sticks
    ka.set_paused(true);
    assert!(ka.is_paused());
    win.minimize();
    settle();
    assert!(win.iconic(), "paused: window must stay minimized");

    // 3. unpausing does not retroactively restore
    ka.set_paused(false);
    settle();
    assert!(win.iconic(), "unpause must not restore retroactively");

    // restore_now brings back a minimized window
    assert!(KeepAlive::restore_now(win.hwnd));
    assert!(wait_until(|| !win.iconic()));
    assert!(!KeepAlive::restore_now(win.hwnd), "not minimized: nothing to do");

    // 4. after drop minimize sticks
    drop(ka);
    win.minimize();
    settle();
    assert!(win.iconic(), "after drop: window must stay minimized");

    // can start again for the same hwnd after drop; destroyed window is tolerated
    let ka = KeepAlive::start(win.hwnd).expect("restart after drop");
    drop(win);
    drop(ka);
}

#[test]
fn start_on_missing_window_fails() {
    assert!(KeepAlive::start(0x7FFF_FFF0).is_err());
}

#[test]
fn maximized_window_comes_back_maximized_with_same_rect() {
    let win = TestWindow::new();
    win.maximize();
    assert!(wait_until(|| win.zoomed()));
    let rect_before = win.rect();
    let fg_before = foreground();

    let ka = KeepAlive::start(win.hwnd).expect("start");
    win.minimize();
    assert!(wait_until(|| !win.iconic()), "window must be restored");
    settle();
    assert!(win.zoomed(), "must come back maximized");
    assert_eq!(win.rect(), rect_before, "rect must not change");
    assert_eq!(foreground(), fg_before, "must not steal focus");
    drop(ka);

    // restore_now path as well
    win.minimize();
    settle();
    assert!(win.iconic());
    assert!(KeepAlive::restore_now(win.hwnd));
    assert!(wait_until(|| !win.iconic()));
    settle();
    assert!(win.zoomed());
    assert_eq!(win.rect(), rect_before);
    assert_eq!(foreground(), fg_before);
}
