//! Запись окна: кадры Windows Graphics Capture (крейт `windows-capture`, только захват)
//! → последний кадр в общем буфере → основной цикл по `Pacer` пишет его в `Encoder` (ffmpeg).
//!
//! Все выходы идут через RAII: `Encoder` в `Drop` закрывает stdin и ждёт ffmpeg (файл
//! дописывается), `CaptureGuard` останавливает захват, `KeepAlive` в `Drop` снимает защиту.
//! Переменные объявлены в обратном порядке, поэтому при ошибке или панике защита снимается
//! последней. Обычный выход делает то же явно и проверяет результат `Encoder::finish`.

use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{IsIconic, IsWindow};
use windows_capture::capture::{CaptureControl, Context, GraphicsCaptureApiHandler};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::InternalCaptureControl;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
    MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
};
use windows_capture::window::Window;

use crate::encode::{EncodeError, EncodeOptions, Encoder, find_ffmpeg};
use crate::frames::{BlackDetector, Pacer, fit_frame};
use crate::keepalive::KeepAlive;

/// Сколько ждать первого пригодного кадра (не меньше 2x2) после старта захвата.
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(5);
/// Сколько ждать, пока свёрнутое окно вернётся после `restore_now`.
const RESTORE_TIMEOUT: Duration = Duration::from_secs(2);
/// Длина серии полностью чёрных кадров для предупреждения, в секундах видео.
const BLACK_SECONDS: u32 = 2;

#[derive(Debug, Clone)]
pub struct RecordOptions {
    pub hwnd: isize,
    pub fps: u32,
    pub crf: u32,
    pub codec: String,
    pub output: PathBuf,
    pub duration: Option<Duration>,
    pub keep_alive: bool,
    /// Оставить жёлтую рамку захвата Windows (по умолчанию она скрыта, где это возможно).
    pub border: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RecordSummary {
    pub frames: u64,
    pub seconds: f64,
    pub black_warning: bool,
}

#[derive(Debug)]
pub enum CaptureError {
    /// Окна нет (закрыто до начала записи или неверный handle).
    WindowGone,
    /// Окно закрылось раньше, чем пришёл первый кадр: файл не создан.
    ClosedBeforeFirstFrame,
    /// Захват не отдал ни одного кадра размером хотя бы 2x2.
    NoFrames,
    /// Ошибка Windows Graphics Capture.
    Capture(String),
    /// Ошибка кодирования; `output` нужен для подсказки.
    Encode { err: EncodeError, output: PathBuf },
}

impl fmt::Display for CaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WindowGone => write!(f, "окно не найдено или уже закрыто"),
            Self::ClosedBeforeFirstFrame => {
                write!(f, "окно закрылось до первого кадра, файл не записан")
            }
            Self::NoFrames => write!(
                f,
                "захват не отдал ни одного кадра (окно нулевого размера или не рисуется)"
            ),
            Self::Capture(e) => write!(f, "ошибка захвата окна: {e}"),
            Self::Encode { err, output } => {
                write!(f, "{err}")?;
                if matches!(err, EncodeError::Pipe(_) | EncodeError::FfmpegFailed(_)) {
                    write!(
                        f,
                        "\nПодсказка: проверьте, что файл «{}» не открыт в другой программе, \
                         а папка существует и доступна для записи.",
                        output.display()
                    )?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for CaptureError {}

/// Последний пришедший кадр (BGRA без отступов строк).
#[derive(Default)]
struct Latest {
    data: Vec<u8>,
    width: u32,
    height: u32,
    /// Номер кадра от захвата; 0 означает «кадров ещё не было».
    seq: u64,
}

#[derive(Default)]
struct Shared {
    latest: Mutex<Latest>,
    closed: AtomicBool,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Latest> {
        self.latest.lock().unwrap_or_else(|p| p.into_inner())
    }
}

struct Handler {
    shared: Arc<Shared>,
    scratch: Vec<u8>,
}

impl GraphicsCaptureApiHandler for Handler {
    type Flags = Arc<Shared>;
    type Error = String;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        Ok(Self {
            shared: ctx.flags,
            scratch: Vec::new(),
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        _control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        // Ошибка из колбэка остановила бы захват, поэтому плохой кадр просто пропускаем.
        let Ok(buffer) = frame.buffer() else {
            return Ok(());
        };
        let (w, h) = (buffer.width(), buffer.height());
        let pixels = buffer.as_nopadding_buffer(&mut self.scratch);
        let mut latest = self.shared.lock();
        latest.data.clear();
        latest.data.extend_from_slice(pixels);
        latest.width = w;
        latest.height = h;
        latest.seq += 1;
        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        self.shared.closed.store(true, Ordering::SeqCst);
        Ok(())
    }
}

/// Останавливает поток захвата при любом выходе.
struct CaptureGuard(Option<CaptureControl<Handler, String>>);

impl CaptureGuard {
    fn finished(&self) -> bool {
        self.0.as_ref().is_none_or(CaptureControl::is_finished)
    }
}

impl Drop for CaptureGuard {
    fn drop(&mut self) {
        if let Some(c) = self.0.take() {
            let _ = c.stop();
        }
    }
}

fn hwnd_of(raw: isize) -> HWND {
    HWND(raw as *mut _)
}

fn window_alive(raw: isize) -> bool {
    // SAFETY: проверка handle ничего не разыменовывает; устаревший handle даёт `false`.
    unsafe { IsWindow(Some(hwnd_of(raw))) }.as_bool()
}

fn window_iconic(raw: isize) -> bool {
    // SAFETY: запрос состояния по handle; для закрытого окна вернёт `false`.
    unsafe { IsIconic(hwnd_of(raw)) }.as_bool()
}

/// Ждёт `cond` до `timeout`, проверяя каждые 20 мс.
fn wait_for(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if cond() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// Причина остановки основного цикла.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// Флаг `stop` (Ctrl+C).
    Requested,
    /// Истекла `--duration`.
    Duration,
    /// Окно закрыто или захват завершился.
    WindowClosed,
}

/// Решает, пора ли остановиться. Приоритет: окно пропало, затем флаг, затем длительность.
pub fn stop_reason(
    stop_requested: bool,
    window_closed: bool,
    elapsed: Duration,
    duration: Option<Duration>,
) -> Option<StopReason> {
    if window_closed {
        Some(StopReason::WindowClosed)
    } else if stop_requested {
        Some(StopReason::Requested)
    } else if duration.is_some_and(|d| elapsed >= d) {
        Some(StopReason::Duration)
    } else {
        None
    }
}

/// Пауза основного цикла: половина интервала кадра, от 1 до 15 мс.
pub fn poll_interval(fps: u32) -> Duration {
    let half = Duration::from_secs(1) / fps.max(1) / 2;
    half.clamp(Duration::from_millis(1), Duration::from_millis(15))
}

/// Записывает окно `opts.hwnd` в `opts.output` до `stop`, `duration` или закрытия окна.
pub fn record(opts: RecordOptions, stop: Arc<AtomicBool>) -> Result<RecordSummary, CaptureError> {
    let ffmpeg = find_ffmpeg().map_err(|err| CaptureError::Encode {
        err,
        output: opts.output.clone(),
    })?;
    if !window_alive(opts.hwnd) {
        return Err(CaptureError::WindowGone);
    }

    // Защита снимается последней: объявлена первой, значит удаляется последней.
    let keep_alive = if opts.keep_alive {
        match KeepAlive::start(opts.hwnd) {
            Ok(ka) => {
                if ka.hotkey_registered() {
                    println!("Защита от сворачивания включена. Ctrl+Alt+P — пауза/продолжение.");
                } else {
                    println!(
                        "Защита от сворачивания включена (Ctrl+Alt+P занята другой программой, пауза недоступна)."
                    );
                }
                Some(ka)
            }
            Err(e) => {
                eprintln!("Предупреждение: защита от сворачивания не включена: {e}.");
                None
            }
        }
    } else {
        None
    };

    if window_iconic(opts.hwnd) {
        if keep_alive.is_some() {
            println!("Окно свёрнуто — возвращаю его, чтобы запись не замёрзла.");
            KeepAlive::restore_now(opts.hwnd);
            if !wait_for(RESTORE_TIMEOUT, || !window_iconic(opts.hwnd)) {
                eprintln!(
                    "Предупреждение: окно не вернулось из свёрнутого состояния, запись может стоять на одном кадре."
                );
            }
        } else {
            eprintln!(
                "Предупреждение: окно свёрнуто, а защита отключена (--no-keep-alive): \
                 запись будет стоять на одном кадре, пока окно не развернут."
            );
        }
    }

    let shared = Arc::new(Shared::default());
    let start = |border: DrawBorderSettings| {
        Handler::start_free_threaded(Settings::new(
            Window::from_raw_hwnd(opts.hwnd as *mut _),
            CursorCaptureSettings::Default,
            border,
            SecondaryWindowSettings::Default,
            MinimumUpdateIntervalSettings::Default,
            DirtyRegionSettings::Default,
            ColorFormat::Bgra8,
            shared.clone(),
        ))
    };
    // Без рамки захвата по умолчанию (IsBorderRequired = false, только Windows 11). Если
    // система или крейт не дают её убрать, пишем с рамкой.
    let control = if opts.border {
        start(DrawBorderSettings::Default)
    } else {
        start(DrawBorderSettings::WithoutBorder).or_else(|_| {
            println!("Рамку захвата скрыть не удалось (нужна Windows 11), запись пойдёт с рамкой.");
            start(DrawBorderSettings::Default)
        })
    }
    .map_err(|e| CaptureError::Capture(e.to_string()))?;
    let capture = CaptureGuard(Some(control));
    let closed =
        || shared.closed.load(Ordering::SeqCst) || capture.finished() || !window_alive(opts.hwnd);

    // Размер видео фиксируется по первому кадру не меньше 2x2 (после возврата окна, так что
    // это настоящий размер, а не размер иконки свёрнутого окна).
    let mut first_seq = 0;
    let (width, height) = loop {
        {
            let latest = shared.lock();
            if latest.seq > first_seq {
                first_seq = latest.seq;
                if latest.width >= 2 && latest.height >= 2 {
                    break (latest.width, latest.height);
                }
            }
        }
        if closed() {
            return Err(CaptureError::ClosedBeforeFirstFrame);
        }
        if stop.load(Ordering::SeqCst) {
            return Err(CaptureError::NoFrames);
        }
        if !wait_for(FIRST_FRAME_TIMEOUT, || {
            shared.lock().seq > first_seq || closed()
        }) {
            return Err(CaptureError::NoFrames);
        }
    };

    let enc_opts = EncodeOptions {
        width,
        height,
        fps: opts.fps,
        crf: opts.crf,
        codec: opts.codec.clone(),
        output: opts.output.clone(),
    };
    let encode_err = |err| CaptureError::Encode {
        err,
        output: opts.output.clone(),
    };
    let mut encoder = Encoder::start(&ffmpeg, &enc_opts).map_err(encode_err)?;
    println!("Запись началась: {width}x{height}. Остановка — Ctrl+C.");

    let mut pacer = Pacer::new(opts.fps);
    let mut black = BlackDetector::new(opts.fps.saturating_mul(BLACK_SECONDS));
    let mut black_warning = false;
    let mut frame: Vec<u8> = Vec::new();
    let mut frame_seq = 0u64;
    let mut frames = 0u64;
    let started = Instant::now();
    let interval = poll_interval(opts.fps);

    let reason = loop {
        let elapsed = started.elapsed();
        let reason = stop_reason(
            stop.load(Ordering::SeqCst),
            closed(),
            elapsed,
            opts.duration,
        );
        // При остановке по длительности дописываем кадры ровно до неё.
        let at = match (reason, opts.duration) {
            (Some(StopReason::Duration), Some(d)) => d,
            _ => elapsed,
        };
        let mut due = pacer.frames_due(at);
        if reason.is_some() && frames == 0 {
            // Хотя бы один кадр, иначе ffmpeg не создаст файл (очень короткая -d).
            due = due.max(1);
        }
        if due > 0 {
            {
                let latest = shared.lock();
                if latest.seq != frame_seq {
                    frame_seq = latest.seq;
                    frame = fit_frame(&latest.data, latest.width, latest.height, width, height);
                }
            }
            for _ in 0..due {
                if let Err(err) = encoder.write_frame(&frame) {
                    // ffmpeg, скорее всего, умер: его код выхода объясняет больше, чем труба.
                    let err = match encoder.finish() {
                        Err(e @ EncodeError::FfmpegFailed(_)) => e,
                        _ => err,
                    };
                    return Err(encode_err(err));
                }
                frames += 1;
                if black.push(&frame) && !black_warning {
                    black_warning = true;
                    eprintln!(
                        "Предупреждение: окно отдаёт полностью чёрные кадры. Обычно это защита \
                         от захвата (DRM) или эксклюзивный полноэкранный режим; попробуйте \
                         режим «окно без рамки»."
                    );
                }
            }
        }
        if let Some(r) = reason {
            break r;
        }
        thread::sleep(interval);
    };

    drop(capture);
    encoder.finish().map_err(encode_err)?;
    drop(keep_alive);

    if reason == StopReason::WindowClosed {
        println!("Окно закрыто — запись завершена.");
    }
    Ok(RecordSummary {
        frames,
        seconds: frames as f64 / f64::from(opts.fps),
        black_warning,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: Duration = Duration::from_secs(1);

    #[test]
    fn stop_reason_priority_and_duration() {
        assert_eq!(stop_reason(false, false, S, None), None);
        assert_eq!(stop_reason(false, false, S, Some(2 * S)), None);
        assert_eq!(
            stop_reason(false, false, 2 * S, Some(2 * S)),
            Some(StopReason::Duration)
        );
        assert_eq!(
            stop_reason(true, false, 3 * S, Some(2 * S)),
            Some(StopReason::Requested)
        );
        assert_eq!(
            stop_reason(true, true, 3 * S, Some(2 * S)),
            Some(StopReason::WindowClosed)
        );
    }

    #[test]
    fn poll_interval_is_half_a_frame_clamped() {
        assert_eq!(poll_interval(30), Duration::from_millis(15));
        assert_eq!(poll_interval(60), Duration::from_nanos(8_333_333));
        assert_eq!(poll_interval(240), Duration::from_nanos(2_083_333));
        assert_eq!(poll_interval(0), Duration::from_millis(15));
        assert_eq!(poll_interval(u32::MAX), Duration::from_millis(1));
    }
}
