//! Защита окна от сворачивания.
//!
//! Отдельный поток с message loop ставит `SetWinEventHook(EVENT_SYSTEM_MINIMIZESTART)` только
//! для целевого окна. Когда окно сворачивается, оно возвращается через
//! `ShowWindowAsync(SW_SHOWNOACTIVATE)` и уходит на задний план `SetWindowPos(HWND_BOTTOM, ...)`
//! без активации, перемещения и изменения размера. Фокус не отбирается.
//!
//! `EVENT_SYSTEM_MINIMIZESTART` значит «окно начинает сворачиваться» и приходит асинхронно:
//! если к моменту обработки окно ещё не свёрнуто (`IsIconic` = false), возвращать нечего.
//! Тогда поток защиты ставит таймер и перепроверяет окно каждые [`RETRY_INTERVAL`] в течение
//! [`RETRY_WINDOW`]; повтор отменяется, как только окно возвращено, закрыто, защита поставлена
//! на паузу или остановлена.
//!
//! Горячая клавиша `Ctrl+Alt+P` переключает паузу. Пока защита на паузе, сворачивание не
//! трогается. После снятия паузы окно, свёрнутое во время паузы, НЕ возвращается задним
//! числом: реагируем только на новые события сворачивания.

use std::cell::RefCell;
use std::fmt;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CHILDID_SELF, EVENT_SYSTEM_MINIMIZESTART, GetMessageW, GetWindowThreadProcessId, HWND_BOTTOM,
    IsIconic, IsWindow, KillTimer, MSG, OBJID_WINDOW, PM_NOREMOVE, PeekMessageW,
    PostThreadMessageW, SW_SHOWNOACTIVATE, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SetTimer, SetWindowPos, ShowWindowAsync, WINEVENT_OUTOFCONTEXT, WM_APP, WM_HOTKEY,
    WM_QUIT, WM_TIMER,
};

const HOTKEY_ID: i32 = 0x7C01;
const VK_P: u32 = 0x50;
/// Сообщение потоку защиты из `set_paused(true)`: снять отложенную перепроверку сразу, даже
/// если пауза снимется раньше следующего срабатывания таймера.
const WM_CANCEL_RETRY: u32 = WM_APP + 0x7C;

/// Как часто перепроверять окно, если событие сворачивания пришло раньше, чем окно свернулось.
pub const RETRY_INTERVAL: Duration = Duration::from_millis(50);
/// Сколько всего перепроверять после одного события сворачивания.
pub const RETRY_WINDOW: Duration = Duration::from_millis(500);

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

/// Окна, для которых защита уже запущена в этом процессе (вторая защита того же окна запрещена).
static REGISTRY: Mutex<Vec<isize>> = Mutex::new(Vec::new());

fn registry() -> std::sync::MutexGuard<'static, Vec<isize>> {
    REGISTRY.lock().unwrap_or_else(|p| p.into_inner())
}

/// Удаляет запись из реестра при любом выходе из потока.
struct RegistryEntry(isize);

impl Drop for RegistryEntry {
    fn drop(&mut self) {
        registry().retain(|h| *h != self.0);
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
            if reg.contains(&hwnd) {
                return Err(KeepAliveError::AlreadyActive);
            }
            reg.push(hwnd);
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

    /// Пауза отменяет и ожидающую перепроверку: снятая сразу же пауза её не возобновит.
    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::SeqCst);
        if paused {
            // SAFETY: ставит сообщение в очередь потока защиты; если его уже нет — ошибка.
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_CANCEL_RETRY, WPARAM(0), LPARAM(0));
            }
        }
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

/// Отложенная перепроверка после события сворачивания.
struct Retry {
    timer: usize,
    deadline: Instant,
}

/// Состояние потока защиты. Колбэк хука и таймер вызываются в этом же потоке из
/// `GetMessageW`, поэтому хватает `thread_local`: у каждой защиты свой поток и своё окно.
struct LoopState {
    hwnd: isize,
    paused: Arc<AtomicBool>,
    retry: Option<Retry>,
}

thread_local! {
    static STATE: RefCell<Option<LoopState>> = const { RefCell::new(None) };
}

fn cancel_retry(state: &mut LoopState) {
    if let Some(r) = state.retry.take() {
        // SAFETY: снимаем таймер этого потока, который сами поставили.
        unsafe {
            let _ = KillTimer(None, r.timer);
        }
    }
}

/// Событие сворачивания целевого окна: вернуть сразу или, если окно ещё не свёрнуто,
/// перепроверять по таймеру до [`RETRY_WINDOW`].
fn handle_minimize(state: &mut LoopState) {
    let paused = state.paused.load(Ordering::SeqCst);
    if decide(true, paused) != Action::Restore {
        cancel_retry(state);
        return;
    }
    let hwnd = HWND(state.hwnd as *mut _);
    if restore(hwnd) {
        cancel_retry(state);
        return;
    }
    // SAFETY: проверка handle ничего не разыменовывает.
    if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        cancel_retry(state);
        return;
    }
    let deadline = Instant::now() + RETRY_WINDOW;
    match &mut state.retry {
        Some(r) => r.deadline = deadline,
        None => {
            // SAFETY: таймер потока (hwnd = NULL) без колбэка: WM_TIMER приходит в очередь
            // этого потока и разбирается в `run_loop`.
            let timer = unsafe { SetTimer(None, 0, RETRY_INTERVAL.as_millis() as u32, None) };
            if timer != 0 {
                state.retry = Some(Retry { timer, deadline });
            }
        }
    }
}

/// Срабатывание таймера перепроверки.
fn handle_retry_tick(state: &mut LoopState, timer: usize) {
    let Some(r) = &state.retry else {
        return;
    };
    if r.timer != timer {
        return;
    }
    let deadline = r.deadline;
    let hwnd = HWND(state.hwnd as *mut _);
    // SAFETY: проверка handle ничего не разыменовывает.
    let gone = !unsafe { IsWindow(Some(hwnd)) }.as_bool();
    if gone || state.paused.load(Ordering::SeqCst) || restore(hwnd) || Instant::now() >= deadline {
        cancel_retry(state);
    }
}

unsafe extern "system" fn on_event(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    if event != EVENT_SYSTEM_MINIMIZESTART
        || id_object != OBJID_WINDOW.0
        || id_child != CHILDID_SELF as i32
    {
        return;
    }
    let key = hwnd.0 as isize;
    // `try_borrow_mut`: колбэк не должен паниковать, даже если его вызвали повторно изнутри.
    STATE.with(|cell| {
        if let Ok(mut guard) = cell.try_borrow_mut()
            && let Some(state) = guard.as_mut()
            && state.hwnd == key
        {
            handle_minimize(state);
        }
    });
}

/// Сообщение о переключении паузы. Ошибка записи (stdout закрыт) молча игнорируется:
/// поток защиты не должен паниковать.
fn report_pause(paused: bool) {
    let text = if paused {
        "Защита от сворачивания на паузе (Ctrl+Alt+P — включить снова)."
    } else {
        "Защита снова включена."
    };
    let mut out = std::io::stdout();
    let _ = writeln!(out, "{text}");
    let _ = out.flush();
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
    STATE.with(|cell| {
        *cell.borrow_mut() = Some(LoopState {
            hwnd,
            paused: paused.clone(),
            retry: None,
        });
    });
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
        if r.0 == -1 {
            // С верными аргументами не случается; повторять вызов бессмысленно (цикл
            // крутился бы вхолостую), поэтому защита останавливается, но не молча.
            let e = windows::core::Error::from_thread();
            let _ = writeln!(
                std::io::stderr(),
                "Предупреждение: защита от сворачивания остановлена: ошибка очереди сообщений: {e}."
            );
            break;
        }
        if r.0 == 0 {
            break;
        }
        if msg.message == WM_HOTKEY && msg.wParam.0 as i32 == HOTKEY_ID {
            let now_paused = !paused.fetch_xor(true, Ordering::SeqCst);
            if now_paused {
                STATE.with(|cell| {
                    if let Some(state) = cell.borrow_mut().as_mut() {
                        cancel_retry(state);
                    }
                });
            }
            report_pause(now_paused);
        } else if msg.message == WM_CANCEL_RETRY && msg.hwnd.0.is_null() {
            STATE.with(|cell| {
                if let Some(state) = cell.borrow_mut().as_mut() {
                    cancel_retry(state);
                }
            });
        } else if msg.message == WM_TIMER && msg.hwnd.0.is_null() {
            let timer = msg.wParam.0;
            STATE.with(|cell| {
                if let Some(state) = cell.borrow_mut().as_mut() {
                    handle_retry_tick(state, timer);
                }
            });
        }
    }
    STATE.with(|cell| {
        if let Some(mut state) = cell.borrow_mut().take() {
            cancel_retry(&mut state);
        }
    });
    // SAFETY: снимаем только то, что установили выше.
    unsafe {
        if hotkey {
            let _ = UnregisterHotKey(None, HOTKEY_ID);
        }
        let _ = UnhookWinEvent(hook);
    }
}
