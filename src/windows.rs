use std::collections::HashMap;

use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_EXSTYLE, GetWindowLongPtrW, GetWindowPlacement, GetWindowRect,
    GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
    WINDOWPLACEMENT, WPF_RESTORETOMAXIMIZED, WS_EX_TOOLWINDOW,
};
use windows::core::BOOL;

/// Окна как JSON-массив (`list --json`): по объекту на окно, текст как есть, без «Ничего не
/// найдено» — пустой список это `[]`.
pub fn windows_json(windows: &[&WindowInfo]) -> String {
    let items: Vec<serde_json::Value> = windows
        .iter()
        .map(|w| {
            serde_json::json!({
                "hwnd": w.hwnd,
                "pid": w.pid,
                "process": w.process,
                "title": w.title,
                "width": w.width,
                "height": w.height,
                "minimized": w.minimized,
            })
        })
        .collect();
    serde_json::Value::Array(items).to_string()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowInfo {
    // `width`/`height`: видимые границы окна в физических пикселях (как в кадре WGC, если
    // процесс DPI aware). У свёрнутого окна — размер, с которым оно вернётся (`rcNormalPosition`
    // или, если оно вернётся развёрнутым на весь экран, рабочая область его монитора), а не
    // размер иконки свёрнутого окна.
    pub hwnd: isize,
    pub pid: u32,
    pub process: String,
    pub title: String,
    pub width: u32,
    pub height: u32,
    pub minimized: bool,
}

/// Подстрока в заголовке или имени процесса без учёта регистра; пустая строка возвращает все окна.
pub fn filter_windows<'a>(all: &'a [WindowInfo], needle: &str) -> Vec<&'a WindowInfo> {
    let needle = needle.to_lowercase();
    all.iter()
        .filter(|w| {
            needle.is_empty()
                || w.title.to_lowercase().contains(&needle)
                || w.process.to_lowercase().contains(&needle)
        })
        .collect()
}

/// Видимые окна верхнего уровня с непустым заголовком, без cloaked и tool-окон.
pub fn list_windows() -> Vec<WindowInfo> {
    let mut hwnds: Vec<HWND> = Vec::new();
    // SAFETY: the callback only dereferences `lparam` as the `Vec` that outlives this call.
    unsafe {
        let _ = EnumWindows(Some(collect), LPARAM(&mut hwnds as *mut Vec<HWND> as isize));
    }

    let procs = process_names();
    let mut out: Vec<WindowInfo> = hwnds
        .into_iter()
        .filter_map(|h| describe(h, &procs))
        .collect();
    out.sort_by_key(|w| (w.pid, w.hwnd));
    out
}

unsafe extern "system" fn collect(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: `lparam` is the `&mut Vec<HWND>` passed by `list_windows`.
    let v = unsafe { &mut *(lparam.0 as *mut Vec<HWND>) };
    v.push(hwnd);
    BOOL(1)
}

fn process_names() -> HashMap<u32, String> {
    use sysinfo::{ProcessRefreshKind, RefreshKind, System};
    // Имена процессов читаются всегда; память, CPU, командная строка и прочее не нужны.
    match System::new_with_specifics(
        RefreshKind::nothing().with_processes(ProcessRefreshKind::nothing()),
    ) {
        Ok(sys) => sys
            .processes()
            .values()
            .map(|p| (p.pid().as_u32(), p.name().to_string_lossy().into_owned()))
            .collect(),
        Err(_) => HashMap::new(),
    }
}

fn describe(hwnd: HWND, procs: &HashMap<u32, String>) -> Option<WindowInfo> {
    // SAFETY: plain Win32 queries on a window handle; stale handles just make the calls fail.
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            return None;
        }
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        if ex & WS_EX_TOOLWINDOW.0 != 0 {
            return None;
        }
        let mut cloaked: u32 = 0;
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut _,
            size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked != 0
        {
            return None;
        }
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return None;
        }
        let mut buf = vec![0u16; len as usize + 1];
        let n = GetWindowTextW(hwnd, &mut buf);
        let title = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
        if title.trim().is_empty() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let minimized = IsIconic(hwnd).as_bool();
        let rect = window_size_rect(hwnd, minimized);
        Some(WindowInfo {
            hwnd: hwnd.0 as isize,
            pid,
            process: procs.get(&pid).cloned().unwrap_or_default(),
            title,
            width: (rect.right - rect.left).max(0) as u32,
            height: (rect.bottom - rect.top).max(0) as u32,
            minimized,
        })
    }
}

/// Видимый размер обычного (не свёрнутого) окна в физических пикселях: то, что сейчас пишет WGC.
/// `None` для пустого или недоступного окна.
pub(crate) fn visible_size(raw: isize) -> Option<(u32, u32)> {
    // SAFETY: handle только читается; устаревший handle даёт пустой прямоугольник.
    let r = unsafe { window_size_rect(HWND(raw as *mut _), false) };
    let (w, h) = (r.right - r.left, r.bottom - r.top);
    (w > 0 && h > 0).then_some((w as u32, h as u32))
}

/// Прямоугольник для размера окна. Свёрнутое: положение в развёрнутом виде (`rcNormalPosition`,
/// с невидимыми рамками изменения размера, поэтому на несколько пикселей больше кадра), а если
/// окно вернётся развёрнутым на весь экран (`WPF_RESTORETOMAXIMIZED`), — рабочая область его
/// монитора (видимые границы развёрнутого окна). Обычное:
/// видимые границы DWM (`DWMWA_EXTENDED_FRAME_BOUNDS`, ровно то, что пишет WGC), иначе
/// `GetWindowRect`.
///
/// # Safety
/// `hwnd` — handle окна; устаревший handle только приводит к ошибкам вызовов.
unsafe fn window_size_rect(hwnd: HWND, minimized: bool) -> RECT {
    // SAFETY: все буферы живут на стеке на время вызовов.
    unsafe {
        if minimized {
            let mut wp = WINDOWPLACEMENT {
                length: size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            if GetWindowPlacement(hwnd, &mut wp).is_ok() {
                if wp.flags & WPF_RESTORETOMAXIMIZED == WPF_RESTORETOMAXIMIZED {
                    // У свёрнутого окна монитор берётся по его положению до сворачивания.
                    let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
                    let mut mi = MONITORINFO {
                        cbSize: size_of::<MONITORINFO>() as u32,
                        ..Default::default()
                    };
                    if GetMonitorInfoW(monitor, &mut mi).as_bool() {
                        return mi.rcWork;
                    }
                }
                return wp.rcNormalPosition;
            }
        } else {
            let mut rect = RECT::default();
            if DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                &mut rect as *mut RECT as *mut _,
                size_of::<RECT>() as u32,
            )
            .is_ok()
            {
                return rect;
            }
        }
        let mut rect = RECT::default();
        let _ = GetWindowRect(hwnd, &mut rect);
        rect
    }
}
