use std::fmt;

use crate::windows::{WindowInfo, filter_windows};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetError {
    NotFound(String),
    NoVisibleWindow(u32),
}

impl fmt::Display for TargetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TargetError::NotFound(spec) => {
                write!(f, "окно «{spec}» не найдено среди видимых окон")
            }
            TargetError::NoVisibleWindow(pid) => {
                write!(f, "у процесса с PID {pid} нет видимого окна")
            }
        }
    }
}

impl std::error::Error for TargetError {}

/// Выбирает окно по `spec`: число, совпадающее с PID окна, либо подстрока заголовка/процесса.
/// При нескольких совпадениях берётся окно с наибольшей площадью, при равной площади с меньшим `hwnd`.
pub fn resolve_target<'a>(all: &'a [WindowInfo], spec: &str) -> Result<&'a WindowInfo, TargetError> {
    let needle = spec.trim();
    if needle.is_empty() {
        return Err(TargetError::NotFound(spec.to_string()));
    }

    if let Ok(pid) = needle.parse::<u32>() {
        let by_pid: Vec<&WindowInfo> = all.iter().filter(|w| w.pid == pid).collect();
        if let Some(best) = pick_best(&by_pid) {
            return Ok(best);
        }
    }

    let by_text = filter_windows(all, needle);
    pick_best(&by_text).ok_or_else(|| TargetError::NotFound(spec.to_string()))
}

fn pick_best<'a>(candidates: &[&'a WindowInfo]) -> Option<&'a WindowInfo> {
    candidates.iter().copied().reduce(|best, w| {
        let best_area = u64::from(best.width) * u64::from(best.height);
        let area = u64::from(w.width) * u64::from(w.height);
        if area > best_area || (area == best_area && w.hwnd < best.hwnd) {
            w
        } else {
            best
        }
    })
}
