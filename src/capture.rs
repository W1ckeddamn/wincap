//! Запись окна: кадры Windows Graphics Capture (крейт `windows-capture`, только захват)
//! → последний кадр в общем буфере → основной цикл по `Pacer` пишет его в `Encoder` (ffmpeg).
//!
//! Все выходы идут через RAII: `Encoder` в `Drop` закрывает stdin и ждёт ffmpeg (файл
//! дописывается), `CaptureGuard` останавливает захват, `AudioSession` (только с `--audio`)
//! останавливает звук и превращает временное видео в `-o`, `KeepAlive` в `Drop` снимает защиту.
//! Переменные объявлены в обратном порядке, поэтому при ошибке или панике видео дописано раньше,
//! чем `AudioSession` его переносит, а защита снимается последней. Обычный выход делает то же
//! явно: проверяет `Encoder::finish`, снимает защиту, затем `AudioSession::finish` склеивает.

use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{IsIconic, IsWindow};
use windows_capture::capture::{
    CaptureControl, Context, GraphicsCaptureApiError, GraphicsCaptureApiHandler,
};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::{self, InternalCaptureControl};
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
    MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
};
use windows_capture::window::Window;

pub use crate::capture_audio::AudioOutcome;
use crate::capture_audio::{AudioSession, plan_outputs};
use crate::encode::{EncodeError, EncodeOptions, Encoder, find_ffmpeg, output_size};
use crate::frames::{BlackDetector, Pacer, fit_frame};
use crate::keepalive::KeepAlive;
use crate::mux::mux;

/// Сколько ждать первого пригодного кадра (не меньше 2x2), пока окно НЕ свёрнуто. Пока окно
/// свёрнуто, ожидание не ограничено: запись начнётся, когда окно развернут.
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(5);
/// Сколько после возврата окна не принимать кадры того размера, что приходили, пока оно было
/// свёрнуто (запоздавший кадр свёрнутого окна не должен задать размер видео).
const ICONIC_FRAME_GRACE: Duration = Duration::from_secs(1);
/// Окно свёрнуто дольше этого при включённой и не поставленной на паузу защите: предупреждение.
const STUCK_ICONIC_WARNING: Duration = Duration::from_secs(1);
/// Сколько ждать, что окно исчезнет, если поток захвата завершился сам (окно закрывается).
const CAPTURE_EXIT_GRACE: Duration = Duration::from_millis(300);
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
    /// Записать и звук процесса `pid` (`--audio`), по умолчанию `false`.
    pub audio: bool,
    /// PID владельца окна (`WindowInfo.pid`); нужен только для звука.
    pub pid: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RecordSummary {
    pub frames: u64,
    pub seconds: f64,
    pub black_warning: bool,
    /// Итог звука; `Off` без `--audio`.
    pub audio: AudioOutcome,
    /// Где лежит записанное видео: `output`, а с `--audio` — временный файл, если переименовать
    /// его в `output` не удалось.
    pub video: PathBuf,
}

#[derive(Debug)]
pub enum CaptureError {
    /// Окна нет (закрыто до начала записи или неверный handle).
    WindowGone,
    /// Окно закрылось раньше, чем пришёл первый кадр: файл не создан.
    ClosedBeforeFirstFrame,
    /// Остановка (Ctrl+C) раньше, чем пришёл первый кадр: файл не создан.
    StoppedBeforeFirstFrame,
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
            Self::StoppedBeforeFirstFrame => {
                write!(f, "остановлено до первого кадра, файл не записан")
            }
            Self::NoFrames => write!(
                f,
                "захват не отдал ни одного кадра (окно нулевого размера или не рисуется)"
            ),
            Self::Capture(e) => write!(f, "ошибка захвата окна: {e}"),
            Self::Encode { err, output } => {
                write!(f, "{err}")?;
                if matches!(
                    err,
                    EncodeError::Pipe(_) | EncodeError::FfmpegExited | EncodeError::FfmpegFailed(_)
                ) {
                    write!(
                        f,
                        "\nПодсказка: причина обычно в сообщении ffmpeg выше. Проверьте --codec и \
                         --crf, а также что файл «{}» не открыт в другой программе, а папка \
                         существует и доступна для записи.",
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

    /// Ошибка завершившегося потока захвата, текстом.
    fn take_error(&mut self) -> String {
        match self.0.take().map(CaptureControl::stop) {
            Some(Err(e)) => e.to_string(),
            _ => "поток захвата завершился без сообщения об ошибке".into(),
        }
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
    /// Окно закрыто.
    WindowClosed,
    /// Поток захвата остановился сам, а окно живо: ошибка захвата.
    CaptureFailed,
}

/// Решает, пора ли остановиться. Приоритет: окно пропало, затем сбой захвата, затем флаг,
/// затем длительность.
pub fn stop_reason(
    stop_requested: bool,
    window_closed: bool,
    capture_failed: bool,
    elapsed: Duration,
    duration: Option<Duration>,
) -> Option<StopReason> {
    if window_closed {
        Some(StopReason::WindowClosed)
    } else if capture_failed {
        Some(StopReason::CaptureFailed)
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

/// `true`, если кадр с такими размерами и длиной буфера пригоден для записи как есть; иначе
/// `fit_frame` подставит чёрный кадр-заглушку (его нельзя считать «чёрным кадром окна»).
fn frame_is_real(data_len: usize, width: u32, height: u32) -> bool {
    width > 0 && height > 0 && data_len >= width as usize * height as usize * 4
}

/// Первое сообщение об ожидании свёрнутого окна.
fn print_waiting_for_restore(keep_alive: bool) {
    if keep_alive {
        println!("Окно всё ещё свёрнуто — жду, пока его развернут; запись начнётся после этого.");
    } else {
        println!(
            "Окно свёрнуто, а защита отключена (--no-keep-alive) — жду, пока окно развернут; \
             запись начнётся после этого."
        );
    }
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
    let stopped = || stop.load(Ordering::SeqCst);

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

    if window_iconic(opts.hwnd) && keep_alive.is_some() {
        println!("Окно свёрнуто — возвращаю его, чтобы запись не замёрзла.");
        KeepAlive::restore_now(opts.hwnd);
        wait_for(RESTORE_TIMEOUT, || !window_iconic(opts.hwnd) || stopped());
    }

    // С `--audio` видео пишется во временный файл; `AudioSession` объявлена раньше захвата и
    // `Encoder`, поэтому при ошибке удаляется после них, когда видео уже дописано.
    let (video_target, audio_wav) = plan_outputs(&opts.output, opts.audio);
    let mut audio = audio_wav.map(|wav| AudioSession::new(&opts.output, video_target.clone(), wav));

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
    // система не даёт её убрать (`BorderConfigUnsupported`), пишем с рамкой; любая другая
    // ошибка старта — это ошибка захвата.
    let control = if opts.border {
        start(DrawBorderSettings::Default)
    } else {
        match start(DrawBorderSettings::WithoutBorder) {
            Err(GraphicsCaptureApiError::GraphicsCaptureApiError(
                graphics_capture_api::Error::BorderConfigUnsupported,
            )) => {
                println!(
                    "Рамку захвата скрыть не удалось (нужна Windows 11), запись пойдёт с рамкой."
                );
                start(DrawBorderSettings::Default)
            }
            other => other,
        }
    }
    .map_err(|e| CaptureError::Capture(e.to_string()))?;
    let mut capture = CaptureGuard(Some(control));
    // Звук запускается, когда захват видео уже идёт; сбой — одна строка, видео продолжается.
    if let Some(a) = audio.as_mut() {
        a.start(opts.pid);
    }
    let window_gone = || shared.closed.load(Ordering::SeqCst) || !window_alive(opts.hwnd);
    // Поток захвата завершился, а окно живо. Закрытие окна тоже завершает поток, поэтому
    // сначала даём окну немного времени исчезнуть.
    let capture_failed = |capture: &CaptureGuard| {
        capture.finished() && !window_gone() && !wait_for(CAPTURE_EXIT_GRACE, window_gone)
    };

    // Размер видео фиксируется по первому кадру не меньше 2x2, пришедшему, пока окно НЕ
    // свёрнуто: это настоящий размер, а не размер свёрнутого окна. Пока окно свёрнуто,
    // ждём без ограничения времени (до возврата окна, его закрытия или Ctrl+C).
    let mut first_seq = 0;
    let mut deadline = Instant::now() + FIRST_FRAME_TIMEOUT;
    let mut waiting_printed = false;
    let mut iconic_sizes: Vec<(u32, u32)> = Vec::new();
    let mut restored_at: Option<Instant> = None;
    let (width, height) = loop {
        if stopped() {
            return Err(CaptureError::StoppedBeforeFirstFrame);
        }
        if window_gone() {
            return Err(CaptureError::ClosedBeforeFirstFrame);
        }
        if capture_failed(&capture) {
            return Err(CaptureError::Capture(capture.take_error()));
        }
        if window_iconic(opts.hwnd) {
            if !waiting_printed {
                waiting_printed = true;
                print_waiting_for_restore(keep_alive.is_some());
            }
            let latest = shared.lock();
            if latest.seq > first_seq {
                first_seq = latest.seq;
                if !iconic_sizes.contains(&(latest.width, latest.height)) {
                    iconic_sizes.push((latest.width, latest.height));
                }
            }
            drop(latest);
            restored_at = None;
            thread::sleep(Duration::from_millis(20));
            continue;
        }
        if waiting_printed && restored_at.is_none() {
            restored_at = Some(Instant::now());
            deadline = Instant::now() + FIRST_FRAME_TIMEOUT;
        }
        let in_grace = restored_at.is_some_and(|t| t.elapsed() < ICONIC_FRAME_GRACE);
        {
            let latest = shared.lock();
            if latest.seq > first_seq {
                first_seq = latest.seq;
                let size = (latest.width, latest.height);
                let stale = in_grace && iconic_sizes.contains(&size);
                if size.0 >= 2 && size.1 >= 2 && !stale {
                    break size;
                }
            }
        }
        if Instant::now() >= deadline {
            return Err(CaptureError::NoFrames);
        }
        thread::sleep(Duration::from_millis(20));
    };

    let enc_opts = EncodeOptions {
        width,
        height,
        fps: opts.fps,
        crf: opts.crf,
        codec: opts.codec.clone(),
        output: video_target,
    };
    let encode_err = |err| CaptureError::Encode {
        err,
        output: opts.output.clone(),
    };
    let mut encoder = Encoder::start(&ffmpeg, &enc_opts).map_err(encode_err)?;
    if let Some(a) = audio.as_mut() {
        a.video_started();
    }
    let (out_w, out_h) = output_size(width, height);
    println!("Запись началась: {out_w}x{out_h}. Остановка — Ctrl+C.");

    let mut pacer = Pacer::new(opts.fps);
    let mut black = BlackDetector::new(opts.fps.saturating_mul(BLACK_SECONDS));
    let mut black_warning = false;
    let mut frame: Vec<u8> = Vec::new();
    let mut frame_real = false;
    let mut frame_seq = 0u64;
    let mut frames = 0u64;
    // Нулевой кадр видео соответствует этому моменту (по нему считается смещение звука).
    let started = Instant::now();
    let interval = poll_interval(opts.fps);
    let mut iconic_since: Option<Instant> = None;
    let mut stuck_warned = false;

    let reason = loop {
        let elapsed = started.elapsed();
        let gone = window_gone();
        let failed = !gone && capture_failed(&capture);
        let reason = stop_reason(stopped(), gone, failed, elapsed, opts.duration);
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
                    frame_real = frame_is_real(latest.data.len(), latest.width, latest.height);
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
                // Заглушка вместо пустого кадра — не признак DRM, детектор её не видит.
                if frame_real && black.push(&frame) && !black_warning {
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
        // Защита включена и не на паузе, а окно всё равно свёрнуто: предупредить один раз за
        // каждый такой случай.
        let guarded = keep_alive.as_ref().is_some_and(|ka| !ka.is_paused());
        if guarded && window_iconic(opts.hwnd) {
            let since = *iconic_since.get_or_insert_with(Instant::now);
            if !stuck_warned && since.elapsed() >= STUCK_ICONIC_WARNING {
                stuck_warned = true;
                eprintln!(
                    "Предупреждение: окно свёрнуто и не возвращается, запись стоит на одном \
                     кадре. Разверните окно вручную."
                );
            }
        } else {
            iconic_since = None;
            stuck_warned = false;
        }
        thread::sleep(interval);
    };

    let capture_error = (reason == StopReason::CaptureFailed).then(|| capture.take_error());
    drop(capture);
    encoder.finish().map_err(encode_err)?;
    drop(keep_alive);
    // Видео дописано: остановить звук, склеить или применить правила сбоя.
    let (audio, video) = match audio {
        Some(a) => {
            let f = a.finish(started, |video, wav, offset, out| {
                mux(&ffmpeg, video, wav, offset, out)
            });
            (f.outcome, f.video)
        }
        None => (AudioOutcome::Off, opts.output.clone()),
    };

    if let Some(e) = capture_error {
        return Err(CaptureError::Capture(format!(
            "поток захвата остановился, а окно осталось открытым: {e}. Записанное ({frames} \
             кадров) сохранено в «{}».",
            video.display()
        )));
    }
    if reason == StopReason::WindowClosed {
        println!("Окно закрыто — запись завершена.");
    }
    Ok(RecordSummary {
        frames,
        seconds: frames as f64 / f64::from(opts.fps),
        black_warning,
        audio,
        video,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: Duration = Duration::from_secs(1);

    #[test]
    fn stop_reason_priority_and_duration() {
        assert_eq!(stop_reason(false, false, false, S, None), None);
        assert_eq!(stop_reason(false, false, false, S, Some(2 * S)), None);
        assert_eq!(
            stop_reason(false, false, false, 2 * S, Some(2 * S)),
            Some(StopReason::Duration)
        );
        assert_eq!(
            stop_reason(true, false, false, 3 * S, Some(2 * S)),
            Some(StopReason::Requested)
        );
        assert_eq!(
            stop_reason(true, false, true, 3 * S, Some(2 * S)),
            Some(StopReason::CaptureFailed)
        );
        assert_eq!(
            stop_reason(true, true, true, 3 * S, Some(2 * S)),
            Some(StopReason::WindowClosed)
        );
    }

    #[test]
    fn placeholder_frames_are_not_real() {
        assert!(frame_is_real(2 * 2 * 4, 2, 2));
        assert!(!frame_is_real(0, 0, 0));
        assert!(!frame_is_real(0, 2, 2));
        assert!(!frame_is_real(4, 2, 2));
        assert!(!frame_is_real(16, 0, 2));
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
