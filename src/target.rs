use std::fmt;

use crate::windows::{WindowInfo, filter_windows};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetError {
    NotFound(String),
}

impl fmt::Display for TargetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TargetError::NotFound(spec) => {
                write!(f, "окно «{spec}» не найдено среди видимых окон")
            }
        }
    }
}

impl std::error::Error for TargetError {}

/// Выбирает окно по `spec`: число, совпадающее с PID окна, либо подстрока заголовка/процесса.
/// При нескольких совпадениях берётся окно с наибольшей площадью, при равной площади с меньшим `hwnd`.
pub fn resolve_target<'a>(
    all: &'a [WindowInfo],
    spec: &str,
) -> Result<&'a WindowInfo, TargetError> {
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

/// Как [`resolve_target`], но пока окна нет, список перечитывается каждые `poll`, не дольше
/// `wait` (`None` — одна попытка). `list` отдаёт текущие окна, `sleep` ждёт между попытками;
/// оба передаются снаружи, чтобы логику можно было проверить без настоящих окон и без ожидания.
/// Пустое имя сразу ошибка: ждать нечего.
pub fn resolve_waiting(
    spec: &str,
    wait: Option<std::time::Duration>,
    poll: std::time::Duration,
    mut list: impl FnMut() -> Vec<WindowInfo>,
    mut sleep: impl FnMut(std::time::Duration),
    mut on_first_miss: impl FnMut(),
) -> Result<WindowInfo, TargetError> {
    let mut waited = std::time::Duration::ZERO;
    let mut announced = false;
    loop {
        match resolve_target(&list(), spec) {
            Ok(w) => return Ok(w.clone()),
            Err(e) => {
                let Some(limit) = wait else { return Err(e) };
                if spec.trim().is_empty() || waited >= limit {
                    return Err(e);
                }
                if !announced {
                    announced = true;
                    on_first_miss();
                }
                let step = poll.min(limit - waited);
                sleep(step);
                waited += step;
            }
        }
    }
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
