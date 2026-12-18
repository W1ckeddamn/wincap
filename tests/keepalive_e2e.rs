//! End-to-end: a real top-level window created by the test itself (its own message-loop thread),
//! never any window of the user.

use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use wincap::keepalive::{KeepAlive, RETRY_WINDOW};
use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Accessibility::NotifyWinEvent;
use windows::Win32::UI::WindowsAndMessaging::{
    CHILDID_SELF, CW_USEDEFAULT, CreateWindowExW, DestroyWindow, DispatchMessageW,
    EVENT_SYSTEM_MINIMIZESTART, GWL_STYLE, GetForegroundWindow, GetMessageW, GetWindowLongPtrW,
    GetWindowRect, IsIconic, IsZoomed, MSG, OBJID_WINDOW, PostThreadMessageW, SW_MAXIMIZE,
    SW_MINIMIZE, SW_SHOWNOACTIVATE, SetWindowLongPtrW, ShowWindow, TranslateMessage, WM_APP,
    WM_QUIT, WS_EX_NOACTIVATE, WS_MINIMIZE, WS_OVERLAPPEDWINDOW,
};

/// Thread message for the test window's loop: fire EVENT_SYSTEM_MINIMIZESTART from the window's
/// own thread (the keep-alive hook listens to that thread only) without minimizing anything.
const WM_FAKE_MINIMIZESTART: u32 = WM_APP + 1;
use windows::core::w;

/// Тесты этого файла идут параллельно, а окно соседнего теста при создании и сворачивании
/// перехватывает фокус: проверки «фокус не украден» ложно падали. Окно держит эту блокировку всю
/// свою жизнь, так что одновременно существует не больше одного окна.
static WINDOW_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct TestWindow {
    // Поля освобождаются в порядке объявления, но уже после тела `Drop`, которое закрывает окно:
    // блокировка снимается, когда окна больше нет.
    _serial: std::sync::MutexGuard<'static, ()>,
    hwnd: isize,
    thread_id: u32,
    thread: Option<thread::JoinHandle<()>>,
}

impl TestWindow {
    fn new() -> TestWindow {
        let serial = WINDOW_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let (tx, rx) = mpsc::channel();
        let thread = thread::spawn(move || unsafe {
            // SAFETY: predefined STATIC class, window lives and dies on this thread.
            let hwnd = CreateWindowExW(
                WS_EX_NOACTIVATE,
                w!("STATIC"),
                w!("wincap: тест защиты от сворачивания"),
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
                if msg.hwnd.0.is_null() && msg.message == WM_FAKE_MINIMIZESTART {
                    NotifyWinEvent(
                        EVENT_SYSTEM_MINIMIZESTART,
                        hwnd,
                        OBJID_WINDOW.0,
                        CHILDID_SELF as i32,
                    );
                    continue;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let _ = DestroyWindow(hwnd);
        });
        let (hwnd, thread_id) = rx.recv().unwrap();
        TestWindow {
            _serial: serial,
            hwnd,
            thread_id,
            thread: Some(thread),
        }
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

    /// The "minimize is starting" event, while the window is still NOT iconic: this is the race
    /// where the asynchronous event is handled before the window actually becomes minimized.
    fn fire_minimize_start_event(&self) {
        // SAFETY: posts to our own window thread's queue.
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_FAKE_MINIMIZESTART, WPARAM(0), LPARAM(0));
        }
    }

    /// Makes the window iconic WITHOUT a minimize event (WS_MINIMIZE is what IsIconic reports),
    /// i.e. "the minimize completes later", with no second event that could restore it.
    fn become_iconic_silently(&self) {
        // SAFETY: style change on our own window.
        unsafe {
            let style = GetWindowLongPtrW(self.h(), GWL_STYLE);
            SetWindowLongPtrW(self.h(), GWL_STYLE, style | WS_MINIMIZE.0 as isize);
        }
    }

    fn clear_iconic_silently(&self) {
        // SAFETY: style change on our own window.
        unsafe {
            let style = GetWindowLongPtrW(self.h(), GWL_STYLE);
            SetWindowLongPtrW(self.h(), GWL_STYLE, style & !(WS_MINIMIZE.0 as isize));
        }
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
    assert_ne!(
        fg_before, win.hwnd,
        "test window must not start as foreground"
    );

    let ka = KeepAlive::start(win.hwnd).expect("start");
    assert!(
        KeepAlive::start(win.hwnd).is_err(),
        "second instance for same hwnd is refused"
    );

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
    assert!(
        !KeepAlive::restore_now(win.hwnd),
        "not minimized: nothing to do"
    );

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

#[test]
fn minimize_completing_after_the_event_is_still_reverted() {
    let win = TestWindow::new();
    let ka = KeepAlive::start(win.hwnd).expect("start");

    // Control: a silent "minimize" (no event) is not reverted by anything else.
    win.become_iconic_silently();
    settle();
    assert!(win.iconic(), "without an event nothing restores the window");
    win.clear_iconic_silently();
    assert!(!win.iconic());

    // Event first (window not iconic yet: plain restore has nothing to do), iconic 150 ms later.
    win.fire_minimize_start_event();
    thread::sleep(Duration::from_millis(150));
    win.become_iconic_silently();
    assert!(
        wait_until(|| !win.iconic()),
        "the retry must restore a window that became iconic after the event"
    );
    drop(ka);
}

#[test]
fn retry_gives_up_after_its_window_and_respects_pause() {
    let win = TestWindow::new();
    let ka = KeepAlive::start(win.hwnd).expect("start");

    // Iconic only after the retry window is over: left alone.
    win.fire_minimize_start_event();
    thread::sleep(RETRY_WINDOW + Duration::from_millis(300));
    win.become_iconic_silently();
    settle();
    assert!(win.iconic(), "retries must stop after RETRY_WINDOW");
    win.clear_iconic_silently();

    // Paused right after the event: the pending retry is dropped.
    win.fire_minimize_start_event();
    thread::sleep(Duration::from_millis(30));
    ka.set_paused(true);
    thread::sleep(Duration::from_millis(100));
    win.become_iconic_silently();
    settle();
    assert!(win.iconic(), "paused: a pending retry must not restore");
    win.clear_iconic_silently();
    ka.set_paused(false);

    // Paused and unpaused again within one retry tick: the pending retry is still dropped.
    win.fire_minimize_start_event();
    thread::sleep(Duration::from_millis(30));
    ka.set_paused(true);
    ka.set_paused(false);
    thread::sleep(Duration::from_millis(100));
    win.become_iconic_silently();
    settle();
    assert!(
        win.iconic(),
        "a pause, even a brief one, must cancel the pending retry"
    );
    win.clear_iconic_silently();

    // Dropped right after the event: no retry outlives the keep-alive.
    win.fire_minimize_start_event();
    thread::sleep(Duration::from_millis(30));
    drop(ka);
    win.become_iconic_silently();
    settle();
    assert!(win.iconic(), "after drop: no retry");
    win.clear_iconic_silently();
}
