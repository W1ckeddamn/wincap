//! Личность процесса: пара (pid, время создания). Pid может быть переиспользован другим
//! процессом, а время создания у него будет другим.

use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE};
use windows::Win32::System::Threading::{
    GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};

/// Код выхода, который `GetExitCodeProcess` отдаёт у ещё работающего процесса.
const STILL_ACTIVE: u32 = 259;

/// Процесс, на который была нацелена запись.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessIdentity {
    pub pid: u32,
    /// Время создания процесса, FILETIME как `u64`.
    pub created: u64,
}

/// Закрывает дескриптор при выходе из области видимости.
struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: дескриптор получен из `OpenProcess` и закрывается ровно один раз.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// Тот же ли это процесс: время создания известно и совпадает с ожидаемым.
pub fn same_process(expected: u64, actual: Option<u64>) -> bool {
    actual == Some(expected)
}

/// Время создания работающего процесса `pid`; `None`, если процесса нет, он завершён или
/// открыть его нельзя (повышенные права, защищённый процесс).
fn creation_time(pid: u32) -> Option<u64> {
    // SAFETY: обычный запрос; дескриптор закрывается в `Handle`.
    unsafe {
        let handle = Handle(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?);
        let mut code = 0u32;
        GetExitCodeProcess(handle.0, &mut code).ok()?;
        if code != STILL_ACTIVE {
            return None;
        }
        let (mut created, mut exit, mut kernel, mut user) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        GetProcessTimes(handle.0, &mut created, &mut exit, &mut kernel, &mut user).ok()?;
        Some((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
    }
}

impl ProcessIdentity {
    /// Личность работающего процесса `pid`; `None`, если его нельзя открыть.
    pub fn capture(pid: u32) -> Option<ProcessIdentity> {
        creation_time(pid).map(|created| ProcessIdentity { pid, created })
    }

    /// `true`, пока процесс жив и это тот же самый процесс (а не новый с тем же pid).
    pub fn is_alive_same(&self) -> bool {
        same_process(self.created, creation_time(self.pid))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_process_needs_equal_known_time() {
        assert!(same_process(5, Some(5)));
        assert!(!same_process(5, Some(6)));
        assert!(!same_process(5, None));
    }
}
