//! Режимы захвата кадров окна и общий буфер, через который любой режим отдаёт кадры основному
//! циклу записи (`capture::record`).
//!
//! Режим запускает свой поток (или использует поток системы), который кладёт самый новый кадр в
//! [`Shared`]. Основной цикл по `Pacer` берёт оттуда последний кадр и пишет его в ffmpeg, поэтому
//! все режимы ведут себя одинаково: разный только способ получить пиксели окна.

use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::atomic::AtomicBool;

use clap::ValueEnum;

/// Способ получить кадры окна (`record --capture`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum CaptureBackend {
    /// Windows Graphics Capture: одно окно, GPU-содержимое, рамка скрывается на Windows 11.
    #[default]
    Wgc,
    /// `PrintWindow` одного окна: любая Windows, без рамки, можно снять и перекрытое окно;
    /// медленно, у окон с GPU-отрисовкой бывают чёрные кадры.
    Gdi,
    /// Desktop Duplication монитора с вырезанным прямоугольником окна: быстро, без рамки, но
    /// записывается то, что видно на экране (перекрытое окно покажет окно сверху).
    Dxgi,
}

impl CaptureBackend {
    /// Имя режима, как в `--capture`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Wgc => "wgc",
            Self::Gdi => "gdi",
            Self::Dxgi => "dxgi",
        }
    }
}

/// Последний пришедший кадр (BGRA без отступов строк).
#[derive(Default)]
pub(crate) struct Latest {
    pub(crate) data: Vec<u8>,
    pub(crate) width: u32,
    pub(crate) height: u32,
    /// Номер кадра от захвата; 0 означает «кадров ещё не было».
    pub(crate) seq: u64,
}

/// Буфер между потоком захвата и основным циклом.
#[derive(Default)]
pub(crate) struct Shared {
    pub(crate) latest: Mutex<Latest>,
    /// Источник сообщил, что окно закрыто.
    pub(crate) closed: AtomicBool,
}

impl Shared {
    pub(crate) fn lock(&self) -> MutexGuard<'_, Latest> {
        self.latest.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Кладёт кадр (BGRA, `width * height * 4` байт без отступов) как самый новый.
    pub(crate) fn publish(&self, pixels: &[u8], width: u32, height: u32) {
        let mut latest = self.lock();
        latest.data.clear();
        latest.data.extend_from_slice(pixels);
        latest.width = width;
        latest.height = height;
        latest.seq += 1;
    }
}

/// Запущенный источник кадров. Остановка — [`Source::stop`]; `Drop` источника тоже обязан его
/// остановить.
pub(crate) trait Source {
    /// Поток источника завершился (сам или после ошибки).
    fn finished(&self) -> bool;
    /// Останавливает источник; `Err` — текст ошибки, с которой он завершился.
    fn stop(self: Box<Self>) -> Result<(), String>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    #[test]
    fn publish_replaces_the_frame_and_counts_it() {
        let s = Shared::default();
        assert_eq!(s.lock().seq, 0);
        s.publish(&[1, 2, 3, 4], 1, 1);
        s.publish(&[5, 6, 7, 8, 9, 10, 11, 12], 2, 1);
        let l = s.lock();
        assert_eq!((l.seq, l.width, l.height), (2, 2, 1));
        assert_eq!(l.data, [5, 6, 7, 8, 9, 10, 11, 12]);
    }

    #[test]
    fn closed_flag_starts_clear() {
        assert!(!Shared::default().closed.load(Ordering::SeqCst));
    }

    #[test]
    fn default_backend_is_wgc_and_names_match_the_flag() {
        assert_eq!(CaptureBackend::default(), CaptureBackend::Wgc);
        for b in [
            CaptureBackend::Wgc,
            CaptureBackend::Gdi,
            CaptureBackend::Dxgi,
        ] {
            let v = b.to_possible_value().unwrap();
            assert_eq!(v.get_name(), b.name());
        }
    }
}
