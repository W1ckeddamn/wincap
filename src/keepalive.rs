//! Защита окна от сворачивания.
//!
//! Отдельный поток с message loop ставит `SetWinEventHook(EVENT_SYSTEM_MINIMIZESTART)` только
//! для целевого окна. Когда окно сворачивается, оно возвращается через
//! `ShowWindowAsync(SW_SHOWNOACTIVATE)` и уходит на задний план `SetWindowPos(HWND_BOTTOM, ...)`
//! без активации, перемещения и изменения размера. Фокус не отбирается.
//!
//! Горячая клавиша `Ctrl+Alt+P` переключает паузу. Пока защита на паузе, сворачивание не
//! трогается. После снятия паузы окно, свёрнутое во время паузы, НЕ возвращается задним
//! числом: реагируем только на новые события сворачивания.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EVENT_SYSTEM_MINIMIZESTART, GetMessageW, GetWindowThreadProcessId, HWND_BOTTOM, IsIconic,
    IsWindow, MSG, OBJID_WINDOW, PM_NOREMOVE, PeekMessageW, PostThreadMessageW, SW_SHOWNOACTIVATE,
    SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos, ShowWindowAsync, WINEVENT_OUTOFCONTEXT,
    WM_HOTKEY, WM_QUIT,
};

const HOTKEY_ID: i32 = 0x7C01;
const VK_P: u32 = 0x50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Restore,
    Ignore,
}

/// `Restore` только если произошло сворачивание и защита не на паузе.
pub fn decide(event_minimized: bool, paused: bool) -> Action {
    if event_minimized && !paused {
        Action::Restore
    } else {
        Action::Ignore
    }
}

#[derive(Debug)]
pub enum KeepAliveError {
    /// Окна нет или оно уже закрыто.
    WindowGone,
    /// Для этого окна защита уже запущена.
    AlreadyActive,
    /// Не удалось поставить хук событий.
    HookFailed,
    /// Не удалось запустить поток защиты.
    ThreadFailed(String),
}

impl fmt::Display for KeepAliveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WindowGone => write!(f, "окно не найдено или уже закрыто"),
            Self::AlreadyActive => write!(f, "защита от сворачивания для этого окна уже запущена"),
            Self::HookFailed => write!(f, "не удалось установить хук событий окна"),
            Self::ThreadFailed(e) => write!(f, "не удалось запустить поток защиты: {e}"),
        }
    }
}

impl std::error::Error for KeepAliveError {}

/// Реестр активных защит: C-колбэк хука находит по hwnd флаг паузы.
static REGISTRY: Mutex<Vec<(isize, Arc<AtomicBool>)>> = Mutex::new(Vec::new());

fn registry() -> std::sync::MutexGuard<'static, Vec<(isize, Arc<AtomicBool>)>> {
    REGISTRY.lock().unwrap_or_else(|p| p.into_inner())
}

/// Удаляет запись из реестра при любом выходе из потока.
struct RegistryEntry(isize);

impl Drop for RegistryEntry {
    fn drop(&mut self) {
        registry().retain(|(h, _)| *h != self.0);
    }
}

pub struct KeepAlive {
    paused: Arc<AtomicBool>,
    hotkey_registered: bool,
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
}

impl KeepAlive {
    /// Запускает защиту окна `hwnd`. Возвращается после установки хука в потоке защиты.
    /// Если `Ctrl+Alt+P` занята другой программой, защита всё равно работает, а
    /// `hotkey_registered()` возвращает `false`.
    pub fn start(hwnd: isize) -> Result<KeepAlive, KeepAliveError> {
        let h = HWND(hwnd as *mut _);
        // SAFETY: проверка handle не разыменовывает его; устаревший handle даёт `false`.
        if !unsafe { IsWindow(Some(h)) }.as_bool() {
            return Err(KeepAliveError::WindowGone);
        }
        let paused = Arc::new(AtomicBool::new(false));
        {
            let mut reg = registry();
            if reg.iter().any(|(k, _)| *k == hwnd) {
                return Err(KeepAliveError::AlreadyActive);
            }
            reg.push((hwnd, paused.clone()));
        }
        let entry = RegistryEntry(hwnd);

        let (tx, rx) = mpsc::channel::<Result<(u32, bool), KeepAliveError>>();
        let thread_paused = paused.clone();
        let spawned = std::thread::Builder::new()
            .name("wincap-keepalive".into())
            .spawn(move || run_loop(hwnd, thread_paused, entry, tx));
        let thread = match spawned {
            Ok(t) => t,
            // `entry` уже перемещён в замыкание и удалён вместе с ним.
            Err(e) => return Err(KeepAliveError::ThreadFailed(e.to_string())),
        };
        match rx.recv() {
            Ok(Ok((thread_id, hotkey_registered))) => Ok(KeepAlive {
                paused,
                hotkey_registered,
                thread_id,
                thread: Some(thread),
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                let _ = thread.join();
                Err(KeepAliveError::HookFailed)
            }
        }
    }

    /// Разовое возвращение уже свёрнутого окна (при старте записи). Возвращает `true`,
    /// если окно было свёрнуто и возврат ЗАПРОШЕН. Вызовы асинхронные и не блокируются даже
    /// на зависшем окне: окно вернётся чуть позже, когда его поток обработает сообщение.
    /// Без активации, перемещения и изменения размера; развёрнутое окно возвращается развёрнутым.
    pub fn restore_now(hwnd: isize) -> bool {
        restore(HWND(hwnd as *mut _))
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }

    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::SeqCst);
    }

    /// `false`, если `Ctrl+Alt+P` не удалось зарегистрировать (занята другой программой).
    pub fn hotkey_registered(&self) -> bool {
        self.hotkey_registered
    }
}

impl Drop for KeepAlive {
    fn drop(&mut self) {
        if let Some(thread) = self.thread.take() {
            // SAFETY: просто ставит сообщение в очередь потока; если потока уже нет, вернёт ошибку.
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
            let _ = thread.join();
        }
    }
}

fn restore(hwnd: HWND) -> bool {
    // SAFETY: обычные вызовы Win32 над handle окна; закрытое или зависшее окно даёт ошибку,
    // а не UB, результаты намеренно игнорируются.
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() || !IsIconic(hwnd).as_bool() {
            return false;
        }
        let _ = ShowWindowAsync(hwnd, SW_SHOWNOACTIVATE);
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_BOTTOM),
            0,
            0,
            0,
            0,
            SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_ASYNCWINDOWPOS,
        );
    }
    true
}

unsafe extern "system" fn on_event(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    _id_child: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    if id_object != OBJID_WINDOW.0 {
        return;
    }
    let key = hwnd.0 as isize;
    let paused = {
        let reg = registry();
        match reg.iter().find(|(h, _)| *h == key) {
            Some((_, p)) => p.load(Ordering::SeqCst),
            None => return,
        }
    };
    if decide(event == EVENT_SYSTEM_MINIMIZESTART, paused) == Action::Restore {
        restore(hwnd);
    }
}

fn run_loop(
    hwnd: isize,
    paused: Arc<AtomicBool>,
    _entry: RegistryEntry,
    ready: mpsc::Sender<Result<(u32, bool), KeepAliveError>>,
) {
    let h = HWND(hwnd as *mut _);
    let mut pid = 0u32;
    // SAFETY: `pid` живёт на стеке на время вызова; закрытое окно даёт thread id 0.
    let window_thread = unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
    if window_thread == 0 {
        let _ = ready.send(Err(KeepAliveError::WindowGone));
        return;
    }
    // SAFETY: `on_event` соответствует WINEVENTPROC; OUTOFCONTEXT не требует модуля, колбэк
    // вызывается в этом потоке из GetMessageW.
    let hook = unsafe {
        SetWinEventHook(
            EVENT_SYSTEM_MINIMIZESTART,
            EVENT_SYSTEM_MINIMIZESTART,
            None,
            Some(on_event),
            pid,
            window_thread,
            WINEVENT_OUTOFCONTEXT,
        )
    };
    if hook.0.is_null() {
        let _ = ready.send(Err(KeepAliveError::HookFailed));
        return;
    }
    // SAFETY: регистрация на очередь этого потока; ошибка (клавиша занята) не фатальна.
    let hotkey = unsafe {
        RegisterHotKey(None, HOTKEY_ID, MOD_CONTROL | MOD_ALT | MOD_NOREPEAT, VK_P).is_ok()
    };
    let mut msg = MSG::default();
    // SAFETY: PeekMessageW создаёт очередь сообщений потока, чтобы WM_QUIT из `Drop`
    // не потерялся; `msg` живёт на стеке.
    unsafe {
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
        let _ = ready.send(Ok((GetCurrentThreadId(), hotkey)));
    }
    loop {
        // SAFETY: `msg` валиден; 0 означает WM_QUIT, -1 ошибку.
        let r = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if r.0 <= 0 {
            break;
        }
        if msg.message == WM_HOTKEY && msg.wParam.0 as i32 == HOTKEY_ID {
            paused.fetch_xor(true, Ordering::SeqCst);
        }
    }
    // SAFETY: снимаем только то, что установили выше.
    unsafe {
        if hotkey {
            let _ = UnregisterHotKey(None, HOTKEY_ID);
        }
        let _ = UnhookWinEvent(hook);
    }
}
