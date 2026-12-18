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
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{IsIconic, IsWindow};

use crate::backend::{CaptureBackend, Shared, Source};
pub use crate::capture_audio::AudioOutcome;
use crate::capture_audio::{AudioSession, plan_outputs};
use crate::doctor::resolve_codec;
use crate::encode::{
    CODEC_AUTO, EncodeError, EncodeOptions, Encoder, default_preset, find_ffmpeg,
    scaled_output_size, supports_fragmented,
};
use crate::frames::{BlackDetector, Pacer, fit_frame_swap};
use crate::keepalive::KeepAlive;
use crate::mux::mux;
use crate::process_identity::ProcessIdentity;

/// Сколько ждать первого пригодного кадра (не меньше 2x2), пока окно НЕ свёрнуто. Пока окно
/// свёрнуто, ожидание не ограничено: запись начнётся, когда окно развернут.
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(5);
/// Сколько после возврата окна не принимать кадры того размера, что приходили, пока оно было
/// свёрнуто (запоздавший кадр свёрнутого окна не должен задать размер видео).
const ICONIC_FRAME_GRACE: Duration = Duration::from_secs(1);
/// Окно свёрнуто дольше этого при включённой и не поставленной на паузу защите: предупреждение.
const STUCK_ICONIC_WARNING: Duration = Duration::from_secs(1);
/// Сколько ждать, что окно исчезнет, если поток захвата завершился сам (окно закрывается).
/// Отладочная трассировка стадий остановки: `WINCAP_TRACE=1` печатает в stderr метки времени.
/// Нужна, чтобы поймать редкое зависание при закрытии окна: по последней стадии видно, где оно.
fn trace(stage: &str) {
    use std::sync::OnceLock;
    static ON: OnceLock<(bool, Instant)> = OnceLock::new();
    let (on, t0) = ON.get_or_init(|| (std::env::var_os("WINCAP_TRACE").is_some(), Instant::now()));
    if *on {
        eprintln!("[trace {:>7.3}] {stage}", t0.elapsed().as_secs_f64());
    }
}

const CAPTURE_EXIT_GRACE: Duration = Duration::from_millis(300);
/// Сколько ждать, пока свёрнутое окно вернётся после `restore_now`.
const RESTORE_TIMEOUT: Duration = Duration::from_secs(2);
/// Минимальная сборка Windows, где рамку захвата можно скрыть (Windows 11,
/// `IsBorderRequired`); на более старых `record` пишет с рамкой.
pub const MIN_BORDERLESS_BUILD: u32 = 22000;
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
    /// Способ захвата кадров (`--capture`).
    pub backend: CaptureBackend,
    /// Переменная частота кадров (`--vfr`): неизменившиеся кадры не пишутся.
    pub vfr: bool,
    /// Пресет кодека; `None` — по умолчанию для кодека (`encode::default_preset`).
    pub preset: Option<String>,
    /// Писать фрагментированный MP4 (где контейнер это позволяет).
    pub fragment: bool,
    /// Во сколько раз уменьшить кадр (`--scale`, `1.0` — не менять).
    pub scale: f64,
    /// Рисовать курсор мыши в записи (`--no-cursor` выключает).
    pub cursor: bool,
    /// Резать запись на файлы по столько времени (`--split`); `None` — один файл.
    pub split: Option<Duration>,
}

/// Пресет, который можно передать выбранному кодеку: заданный вручную — кроме случая `auto`,
/// когда выбран кодек без пресетов x264 (`default_preset == None`): там имя могло быть
/// написано под x264 и не подошло бы.
fn preset_for(requested_codec: &str, chosen: &str, preset: Option<&str>) -> Option<String> {
    let preset = preset?;
    if requested_codec == CODEC_AUTO && default_preset(chosen).is_none() {
        return None;
    }
    Some(preset.to_string())
}

/// Имя файла `index`-го куска (с 1): `видео.mp4` → `видео-001.mp4`.
pub fn segment_path(base: &Path, index: u32) -> PathBuf {
    let stem = base.file_stem().unwrap_or_default().to_string_lossy();
    let name = match base.extension() {
        Some(ext) => format!("{stem}-{index:03}.{}", ext.to_string_lossy()),
        None => format!("{stem}-{index:03}"),
    };
    base.with_file_name(name)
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
    /// Файлы записи по порядку при `--split`; пусто, если запись одним файлом.
    pub segments: Vec<PathBuf>,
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
    /// Несовместимые параметры (например, `--split` вместе с `--audio`).
    InvalidOptions(&'static str),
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
            Self::InvalidOptions(why) => write!(f, "{why}"),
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

/// Останавливает источник кадров при любом выходе.
struct CaptureGuard(Option<Box<dyn Source>>);

impl CaptureGuard {
    fn finished(&self) -> bool {
        self.0.as_ref().is_none_or(|c| c.finished())
    }

    /// Ошибка завершившегося источника, текстом.
    fn take_error(&mut self) -> String {
        match self.0.take().map(Source::stop) {
            Some(Err(e)) => e,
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
pub(crate) enum StopReason {
    /// Флаг `stop` (Ctrl+C).
    Requested,
    /// Истекла `--duration`.
    Duration,
    /// Окно закрыто.
    WindowClosed,
    /// Процесс окна завершился или его pid занят другим процессом.
    ProcessChanged,
    /// Поток захвата остановился сам, а окно живо: ошибка захвата.
    CaptureFailed,
}

/// Как часто проверяется личность процесса окна.
const PROCESS_CHECK_INTERVAL: Duration = Duration::from_millis(500);

/// Решает, пора ли остановиться. Приоритет: окно пропало, затем процесс завершился или
/// заменён, затем сбой захвата, затем флаг, затем длительность.
pub(crate) fn stop_reason(
    stop_requested: bool,
    window_closed: bool,
    process_changed: bool,
    capture_failed: bool,
    elapsed: Duration,
    duration: Option<Duration>,
) -> Option<StopReason> {
    if window_closed {
        Some(StopReason::WindowClosed)
    } else if process_changed {
        Some(StopReason::ProcessChanged)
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
pub(crate) fn poll_interval(fps: u32) -> Duration {
    let half = Duration::from_secs(1) / fps.max(1) / 2;
    half.clamp(Duration::from_millis(1), Duration::from_millis(15))
}

/// `true`, если кадр с такими размерами и длиной буфера пригоден для записи как есть; иначе
/// `fit_frame` подставит чёрный кадр-заглушку (его нельзя считать «чёрным кадром окна»).
fn frame_is_real(data_len: usize, width: u32, height: u32) -> bool {
    width > 0 && height > 0 && data_len >= width as usize * height as usize * 4
}

/// Решение [`SizeGate`] на очередном шаге ожидания первого кадра.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gate {
    /// Размер видео определён.
    Size((u32, u32)),
    /// Ждать дальше.
    Wait,
    /// Пригодного кадра не было до срока: [`CaptureError::NoFrames`].
    TimedOut,
}

/// Кадр годится для размера видео: не меньше 2x2.
fn big_enough(size: (u32, u32)) -> bool {
    size.0 >= 2 && size.1 >= 2
}

/// Выбор размера видео по первым кадрам. Размер фиксируется по первому кадру не меньше 2x2,
/// пришедшему, пока окно НЕ свёрнуто: это настоящий размер, а не размер свёрнутого окна. Пока
/// окно свёрнуто, срок не идёт; после возврата окна [`ICONIC_FRAME_GRACE`] не принимаются
/// кадры тех размеров, что приходили, пока оно было свёрнуто (запоздавший кадр свёрнутого окна).
/// Когда этот срок прошёл, берётся последний кадр, даже если его размер уже встречался: окно
/// могло вернуться неподвижным, и нового кадра не будет (при другом размере после возврата
/// захват присылает новый кадр, и он принимается сразу).
struct SizeGate {
    /// Номер последнего рассмотренного кадра (0 — кадров не было).
    seen_seq: u64,
    /// Размер последнего рассмотренного кадра.
    latest: (u32, u32),
    iconic_sizes: Vec<(u32, u32)>,
    /// Окно было свёрнуто во время ожидания.
    was_iconic: bool,
    /// Когда окно вернулось после последнего сворачивания.
    restored_at: Option<Instant>,
    deadline: Instant,
}

impl SizeGate {
    fn new(now: Instant) -> SizeGate {
        SizeGate {
            seen_seq: 0,
            latest: (0, 0),
            iconic_sizes: Vec::new(),
            was_iconic: false,
            restored_at: None,
            deadline: now + FIRST_FRAME_TIMEOUT,
        }
    }

    /// Окно свёрнуто; последний кадр захвата — `seq` размера `size`.
    fn iconic(&mut self, seq: u64, size: (u32, u32)) {
        self.was_iconic = true;
        self.restored_at = None;
        if seq > self.seen_seq {
            self.seen_seq = seq;
            self.latest = size;
            if !self.iconic_sizes.contains(&size) {
                self.iconic_sizes.push(size);
            }
        }
    }

    /// Окно не свёрнуто; последний кадр захвата — `seq` размера `size`; `window` — размер окна
    /// сейчас (`None`, если узнать не удалось).
    fn visible(
        &mut self,
        now: Instant,
        seq: u64,
        size: (u32, u32),
        window: Option<(u32, u32)>,
    ) -> Gate {
        if self.was_iconic && self.restored_at.is_none() {
            self.restored_at = Some(now);
            self.deadline = now + FIRST_FRAME_TIMEOUT;
        }
        let in_grace = self
            .restored_at
            .is_some_and(|t| now.duration_since(t) < ICONIC_FRAME_GRACE);
        if seq > self.seen_seq {
            self.seen_seq = seq;
            self.latest = size;
            let stale = in_grace && self.iconic_sizes.contains(&size);
            // Окно было свёрнуто: кадр годится, только если он размером с окно сейчас (первый
            // кадр после возврата может оказаться запоздавшим кадром свёрнутого окна, даже если
            // пока окно было свёрнуто, кадров не приходило).
            let fits_window = !self.was_iconic || window.is_none_or(|w| w == size);
            if big_enough(size) && !stale && fits_window {
                return Gate::Size(size);
            }
        }
        // Срок недоверия прошёл, а нового размера нет: последний кадр и есть настоящий, если
        // он совпадает с размером окна сейчас. Иначе это запоздавший кадр свёрнутого окна (окно
        // возвращается медленно), и ждём настоящего.
        if self.restored_at.is_some()
            && !in_grace
            && big_enough(self.latest)
            && window == Some(self.latest)
        {
            return Gate::Size(self.latest);
        }
        if now >= self.deadline {
            Gate::TimedOut
        } else {
            Gate::Wait
        }
    }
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

/// Включает защиту от сворачивания и печатает об этом строку; сбой — предупреждение, запись
/// идёт без защиты.
fn start_keep_alive(hwnd: isize) -> Option<KeepAlive> {
    match KeepAlive::start(hwnd) {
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
}

/// Подсказка в предупреждении о чёрных кадрах: другой режим захвата, который может помочь.
fn black_hint(backend: CaptureBackend) -> &'static str {
    match backend {
        CaptureBackend::Wgc | CaptureBackend::Dxgi => "--capture gdi",
        CaptureBackend::Gdi => "--capture wgc или --capture dxgi",
    }
}

/// Запускает источник кадров выбранного режима.
fn start_source(opts: &RecordOptions, shared: &Arc<Shared>) -> Result<Box<dyn Source>, String> {
    match opts.backend {
        CaptureBackend::Wgc => {
            crate::backend_wgc::start(opts.hwnd, opts.border, opts.cursor, shared)
        }
        CaptureBackend::Gdi => crate::backend_gdi::start(opts.hwnd, opts.fps, opts.cursor, shared),
        CaptureBackend::Dxgi => {
            crate::backend_dxgi::start(opts.hwnd, opts.fps, opts.cursor, shared)
        }
    }
}

/// Записывает окно `opts.hwnd` в `opts.output` до `stop`, `duration` или закрытия окна.
pub fn record(opts: RecordOptions, stop: Arc<AtomicBool>) -> Result<RecordSummary, CaptureError> {
    if opts.split.is_some() && opts.audio {
        return Err(CaptureError::InvalidOptions(
            "--split пока нельзя сочетать с --audio: звук пишется одним файлом",
        ));
    }
    let ffmpeg = find_ffmpeg().map_err(|err| CaptureError::Encode {
        err,
        output: opts.output.clone(),
    })?;
    if !window_alive(opts.hwnd) {
        return Err(CaptureError::WindowGone);
    }
    // `--codec auto`: первый рабочий аппаратный кодек или libx264.
    let codec = resolve_codec(&ffmpeg, &opts.codec);
    if opts.codec == CODEC_AUTO {
        println!("Кодек: {codec} (автовыбор).");
    }
    // Пресет, заданный вручную, при автовыборе мог быть написан под x264; у аппаратных кодеков
    // другие имена пресетов (nvenc: p1..p7), и ffmpeg отказался бы стартовать.
    let preset = preset_for(&opts.codec, &codec, opts.preset.as_deref());
    if preset.is_none() && opts.preset.is_some() {
        eprintln!(
            "Предупреждение: --preset {} не применён: автовыбор взял {codec}, у него другие имена \
             пресетов. Задайте кодек явно (--codec {codec} --preset …) или --codec libx264.",
            opts.preset.as_deref().unwrap_or_default()
        );
    }
    let stopped = || stop.load(Ordering::SeqCst);
    // Нельзя открыть процесс (повышенные права) — проверка просто не выполняется.
    let identity = ProcessIdentity::capture(opts.pid);

    // Защита снимается последней: объявлена первой, значит удаляется последней.
    let keep_alive = opts
        .keep_alive
        .then(|| start_keep_alive(opts.hwnd))
        .flatten();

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
    let control = start_source(&opts, &shared).map_err(CaptureError::Capture)?;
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

    // Размер видео — по первому настоящему кадру (см. `SizeGate`). Пока окно свёрнуто, ждём
    // без ограничения времени (до возврата окна, его закрытия или Ctrl+C).
    let mut gate = SizeGate::new(Instant::now());
    let mut waiting_printed = false;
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
        let (seq, size) = {
            let latest = shared.lock();
            (latest.seq, (latest.width, latest.height))
        };
        if window_iconic(opts.hwnd) {
            if !waiting_printed {
                waiting_printed = true;
                print_waiting_for_restore(keep_alive.is_some());
            }
            gate.iconic(seq, size);
        } else {
            match gate.visible(
                Instant::now(),
                seq,
                size,
                crate::windows::visible_size(opts.hwnd),
            ) {
                Gate::Size(s) => break s,
                Gate::TimedOut => return Err(CaptureError::NoFrames),
                Gate::Wait => {}
            }
        }
        thread::sleep(Duration::from_millis(20));
    };

    let enc_opts = EncodeOptions {
        width,
        height,
        fps: opts.fps,
        crf: opts.crf,
        codec: codec.clone(),
        preset: preset.or_else(|| default_preset(&codec).map(String::from)),
        fragmented: opts.fragment && supports_fragmented(&video_target),
        output: if opts.split.is_some() {
            segment_path(&video_target, 1)
        } else {
            video_target
        },
        vfr: opts.vfr,
        scale: opts.scale,
    };
    let encode_err = |err| CaptureError::Encode {
        err,
        output: opts.output.clone(),
    };
    let mut encoder = Encoder::start(&ffmpeg, &enc_opts).map_err(encode_err)?;
    // `--split`: файлы записи по порядку; кадры текущего куска и время его начала.
    let mut segments: Vec<PathBuf> = if opts.split.is_some() {
        vec![enc_opts.output.clone()]
    } else {
        Vec::new()
    };
    let mut seg_frames = 0u64;
    let mut seg_started = Instant::now();
    if let Some(a) = audio.as_mut() {
        a.video_started();
    }
    let (out_w, out_h) = scaled_output_size(width, height, opts.scale);
    println!("Запись началась: {out_w}x{out_h}. Остановка — Ctrl+C.");

    let mut pacer = Pacer::new(opts.fps);
    let mut black = BlackDetector::new(opts.fps.saturating_mul(BLACK_SECONDS));
    let mut black_warning = false;
    let mut frame: Vec<u8> = Vec::new();
    let mut frame_real = false;
    let mut frame_seq = 0u64;
    // `--vfr`: последний записанный кадр и признак «с тех пор изменилось».
    let mut last_written: Vec<u8> = Vec::new();
    let mut dirty = true;
    let mut frames = 0u64;
    // Нулевой кадр видео соответствует этому моменту (по нему считается смещение звука).
    let started = Instant::now();
    let interval = poll_interval(opts.fps);
    let mut iconic_since: Option<Instant> = None;
    let mut stuck_warned = false;
    let mut process_checked = Instant::now();
    let mut process_changed = false;

    let reason = loop {
        let elapsed = started.elapsed();
        let gone = window_gone();
        if let Some(id) = &identity
            && !process_changed
            && process_checked.elapsed() >= PROCESS_CHECK_INTERVAL
        {
            process_checked = Instant::now();
            process_changed = !id.is_alive_same();
        }
        let failed = !gone && !process_changed && capture_failed(&capture);
        let reason = stop_reason(
            stopped(),
            gone,
            process_changed,
            failed,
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
                let mut latest = shared.lock();
                if latest.seq != frame_seq {
                    frame_seq = latest.seq;
                    frame_real = frame_is_real(latest.data.len(), latest.width, latest.height);
                    let (lw, lh) = (latest.width, latest.height);
                    fit_frame_swap(&mut latest.data, lw, lh, width, height, &mut frame);
                    if opts.vfr {
                        dirty = frame != last_written;
                    }
                }
            }
            for _ in 0..due {
                // С `--vfr` неизменившийся кадр не пишется (первый пишется всегда).
                if !opts.vfr || dirty || seg_frames == 0 {
                    if let Err(err) = encoder.write_frame(&frame) {
                        // ffmpeg, скорее всего, умер: его код выхода объясняет больше, чем труба.
                        let err = match encoder.finish() {
                            Err(e @ EncodeError::FfmpegFailed(_)) => e,
                            _ => err,
                        };
                        return Err(encode_err(err));
                    }
                    frames += 1;
                    seg_frames += 1;
                    if opts.vfr {
                        dirty = false;
                        last_written.clone_from(&frame);
                    }
                }
                // Заглушка вместо пустого кадра — не признак DRM, детектор её не видит.
                if frame_real && black.push(&frame) && !black_warning {
                    black_warning = true;
                    eprintln!(
                        "Предупреждение: окно отдаёт полностью чёрные кадры. Обычно это защита \
                         от захвата (DRM) или эксклюзивный полноэкранный режим; попробуйте \
                         режим «окно без рамки» или {}.",
                        black_hint(opts.backend)
                    );
                }
            }
        }
        if let Some(r) = reason {
            break r;
        }
        // Пора начинать следующий файл: новый ffmpeg стартует до закрытия старого, так что ни
        // один такт не пропадает.
        if let Some(limit) = opts.split
            && seg_frames > 0
            && seg_started.elapsed() >= limit
        {
            if opts.vfr
                && !frame.is_empty()
                && let Err(err) = encoder.write_frame(&frame)
            {
                return Err(encode_err(err));
            }
            let next_path = segment_path(&opts.output, segments.len() as u32 + 1);
            let next_opts = EncodeOptions {
                output: next_path.clone(),
                ..enc_opts.clone()
            };
            let next = Encoder::start(&ffmpeg, &next_opts).map_err(encode_err)?;
            std::mem::replace(&mut encoder, next)
                .finish()
                .map_err(encode_err)?;
            println!("Новый файл: «{}».", next_path.display());
            segments.push(next_path);
            seg_frames = 0;
            seg_started = Instant::now();
            dirty = true;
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

    // С `--vfr` последний кадр пишется ещё раз в момент остановки: так его длительность
    // доходит до конца записи, а не обрывается на последнем изменении.
    if opts.vfr
        && seg_frames > 0
        && !frame.is_empty()
        && let Err(err) = encoder.write_frame(&frame)
    {
        return Err(encode_err(err));
    }
    trace(&format!("stop: {reason:?}, останавливаю захват"));
    let capture_error = (reason == StopReason::CaptureFailed).then(|| capture.take_error());
    drop(capture);
    trace("захват остановлен, закрываю кодировщик");
    encoder.finish().map_err(encode_err)?;
    trace("кодировщик закрыт, снимаю защиту окна");
    drop(keep_alive);
    trace("защита снята, останавливаю звук");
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

    trace("звук обработан, готово");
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
    if reason == StopReason::ProcessChanged {
        println!("Процесс окна завершился или заменён — запись остановлена.");
    }
    Ok(RecordSummary {
        frames,
        seconds: if opts.vfr {
            started.elapsed().as_secs_f64()
        } else {
            frames as f64 / f64::from(opts.fps)
        },
        black_warning,
        audio,
        video,
        segments,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: Duration = Duration::from_secs(1);

    const MS: Duration = Duration::from_millis(1);
    const REAL: (u32, u32) = (800, 600);
    const TINY: (u32, u32) = (160, 28);

    #[test]
    fn manual_preset_survives_unless_auto_picked_a_hardware_codec() {
        assert_eq!(
            preset_for("libx264", "libx264", Some("slow")).as_deref(),
            Some("slow")
        );
        assert_eq!(
            preset_for("auto", "libx264", Some("slow")).as_deref(),
            Some("slow")
        );
        // Asked for explicitly with a named codec: the user knows the names, pass it through.
        assert_eq!(
            preset_for("h264_nvenc", "h264_nvenc", Some("p5")).as_deref(),
            Some("p5")
        );
        assert_eq!(preset_for("auto", "h264_nvenc", Some("veryfast")), None);
        assert_eq!(preset_for("auto", "h264_nvenc", None), None);
    }

    #[test]
    fn split_with_audio_is_refused_by_the_library_too() {
        let opts = RecordOptions {
            hwnd: 0,
            fps: 30,
            crf: 20,
            codec: "libx264".into(),
            output: PathBuf::from("x.mp4"),
            duration: None,
            keep_alive: false,
            border: false,
            audio: true,
            pid: 0,
            backend: Default::default(),
            vfr: false,
            preset: None,
            fragment: true,
            scale: 1.0,
            cursor: true,
            split: Some(Duration::from_secs(60)),
        };
        let err = record(opts, Arc::new(AtomicBool::new(false))).unwrap_err();
        assert!(matches!(err, CaptureError::InvalidOptions(_)), "{err}");
    }

    #[test]
    fn segment_names_insert_the_number_before_the_extension() {
        let p = |s: &str, i| segment_path(Path::new(s), i);
        assert_eq!(p("a.mp4", 1), Path::new("a-001.mp4"));
        assert_eq!(
            p("dir/запись.v2.mkv", 12),
            Path::new("dir/запись.v2-012.mkv")
        );
        assert_eq!(p("noext", 3), Path::new("noext-003"));
        assert_eq!(p("a.mp4", 1000), Path::new("a-1000.mp4"));
    }

    #[test]
    fn gate_takes_the_first_real_frame() {
        let t = Instant::now();
        let mut g = SizeGate::new(t);
        assert_eq!(
            g.visible(t, 0, (0, 0), Some((0, 0))),
            Gate::Wait,
            "no frame yet"
        );
        assert_eq!(
            g.visible(t, 1, (1, 600), Some((1, 600))),
            Gate::Wait,
            "smaller than 2x2"
        );
        assert_eq!(g.visible(t + MS, 2, REAL, Some(REAL)), Gate::Size(REAL));
    }

    #[test]
    fn gate_times_out_without_a_real_frame() {
        let t = Instant::now();
        let mut g = SizeGate::new(t);
        assert_eq!(
            g.visible(t + FIRST_FRAME_TIMEOUT - MS, 1, (1, 1), Some((1, 1))),
            Gate::Wait
        );
        assert_eq!(
            g.visible(t + FIRST_FRAME_TIMEOUT, 1, (1, 1), Some((1, 1))),
            Gate::TimedOut
        );
    }

    #[test]
    fn gate_has_no_deadline_while_iconic_and_restarts_it_on_restore() {
        let t = Instant::now();
        let mut g = SizeGate::new(t);
        g.iconic(1, (1, 1));
        let back = t + 60 * S;
        assert_eq!(g.visible(back, 1, (1, 1), Some((1, 1))), Gate::Wait);
        assert_eq!(
            g.visible(back + FIRST_FRAME_TIMEOUT - MS, 1, (1, 1), Some((1, 1))),
            Gate::Wait
        );
        assert_eq!(
            g.visible(back + FIRST_FRAME_TIMEOUT, 1, (1, 1), Some((1, 1))),
            Gate::TimedOut
        );
    }

    #[test]
    fn gate_skips_a_late_iconic_size_and_takes_the_new_one() {
        let t = Instant::now();
        let mut g = SizeGate::new(t);
        g.iconic(1, TINY);
        assert_eq!(
            g.visible(t, 2, TINY, Some(TINY)),
            Gate::Wait,
            "late frame of the minimized window"
        );
        assert_eq!(
            g.visible(t + 100 * MS, 3, REAL, Some(REAL)),
            Gate::Size(REAL)
        );
    }

    #[test]
    fn gate_takes_a_frame_of_a_new_size_at_once_after_restore() {
        let t = Instant::now();
        let mut g = SizeGate::new(t);
        g.iconic(1, TINY);
        assert_eq!(g.visible(t, 2, REAL, Some(REAL)), Gate::Size(REAL));
    }

    #[test]
    fn gate_accepts_the_iconic_size_after_the_grace_for_a_static_window() {
        // The frame while minimized already had the real size; the restored window is static,
        // so no new frame arrives. After the grace the latest frame is the real one.
        let t = Instant::now();
        let mut g = SizeGate::new(t);
        g.iconic(1, REAL);
        assert_eq!(g.visible(t, 1, REAL, Some(REAL)), Gate::Wait);
        assert_eq!(
            g.visible(t + ICONIC_FRAME_GRACE - MS, 1, REAL, Some(REAL)),
            Gate::Wait
        );
        assert_eq!(
            g.visible(t + ICONIC_FRAME_GRACE, 1, REAL, Some(REAL)),
            Gate::Size(REAL)
        );
    }

    #[test]
    fn gate_accepts_a_skipped_same_size_frame_after_the_grace() {
        // One frame after restore with the size seen while minimized, then nothing.
        let t = Instant::now();
        let mut g = SizeGate::new(t);
        g.iconic(1, REAL);
        assert_eq!(g.visible(t, 1, REAL, Some(REAL)), Gate::Wait);
        assert_eq!(
            g.visible(t + 200 * MS, 2, REAL, Some(REAL)),
            Gate::Wait,
            "in grace: maybe stale"
        );
        assert_eq!(
            g.visible(t + ICONIC_FRAME_GRACE, 2, REAL, Some(REAL)),
            Gate::Size(REAL)
        );
    }

    #[test]
    fn gate_does_not_take_a_stale_iconic_frame_when_the_window_size_differs() {
        // The window comes back slowly: after the grace the latest frame is still the tiny
        // minimized one, but the window is already REAL. Wait for a real frame instead.
        let t = Instant::now();
        let mut g = SizeGate::new(t);
        g.iconic(1, TINY);
        assert_eq!(g.visible(t, 1, TINY, Some(REAL)), Gate::Wait);
        assert_eq!(
            g.visible(t + ICONIC_FRAME_GRACE, 1, TINY, Some(REAL)),
            Gate::Wait
        );
        assert_eq!(
            g.visible(t + 2 * ICONIC_FRAME_GRACE, 2, REAL, Some(REAL)),
            Gate::Size(REAL)
        );
    }

    #[test]
    fn gate_after_restore_skips_a_first_frame_that_is_not_the_window_size() {
        // No frame arrived while minimized, so the late tiny frame was never recorded as an
        // iconic size; it still must not set the video size when the window is already REAL.
        let t = Instant::now();
        let mut g = SizeGate::new(t);
        g.iconic(0, (0, 0));
        assert_eq!(g.visible(t, 1, TINY, Some(REAL)), Gate::Wait);
        assert_eq!(
            g.visible(t + 100 * MS, 2, REAL, Some(REAL)),
            Gate::Size(REAL)
        );
    }

    #[test]
    fn gate_does_not_take_a_tiny_latest_frame_after_the_grace() {
        let t = Instant::now();
        let mut g = SizeGate::new(t);
        g.iconic(1, (1, 1));
        assert_eq!(g.visible(t, 1, (1, 1), Some((1, 1))), Gate::Wait);
        assert_eq!(
            g.visible(t + ICONIC_FRAME_GRACE, 1, (1, 1), Some((1, 1))),
            Gate::Wait
        );
    }

    #[test]
    fn stop_reason_priority_and_duration() {
        let sr = |stop, closed, process, failed, el, d| {
            stop_reason(stop, closed, process, failed, el, d)
        };
        assert_eq!(sr(false, false, false, false, S, None), None);
        assert_eq!(sr(false, false, false, false, S, Some(2 * S)), None);
        assert_eq!(
            sr(false, false, false, false, 2 * S, Some(2 * S)),
            Some(StopReason::Duration)
        );
        assert_eq!(
            sr(true, false, false, false, 3 * S, Some(2 * S)),
            Some(StopReason::Requested)
        );
        assert_eq!(
            sr(true, false, false, true, 3 * S, Some(2 * S)),
            Some(StopReason::CaptureFailed)
        );
        assert_eq!(
            sr(true, false, true, true, 3 * S, Some(2 * S)),
            Some(StopReason::ProcessChanged)
        );
        assert_eq!(
            sr(true, true, true, true, 3 * S, Some(2 * S)),
            Some(StopReason::WindowClosed)
        );
    }

    #[test]
    fn black_hint_never_suggests_the_mode_in_use() {
        assert!(black_hint(CaptureBackend::Wgc).contains("gdi"));
        assert!(black_hint(CaptureBackend::Dxgi).contains("gdi"));
        let gdi = black_hint(CaptureBackend::Gdi);
        assert!(gdi.contains("wgc") && gdi.contains("dxgi") && !gdi.contains("--capture gdi"));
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
