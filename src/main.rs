use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use clap::{Parser, Subcommand};

use wincap::backend::CaptureBackend;
use wincap::capture::{AudioOutcome, CaptureError, RecordOptions, record};
use wincap::capture_audio::check_audio_container;
use wincap::doctor;
use wincap::encode::{DEFAULT_CODEC, DEFAULT_CRF, DEFAULT_FPS, find_ffmpeg};
use wincap::mux::temp_paths;
use wincap::target::resolve_waiting;
use wincap::windows::{WindowInfo, filter_windows, list_windows};

/// Верхняя граница `--fps`.
/// Как часто с `--wait` перечитывается список окон.
const WAIT_POLL: Duration = Duration::from_millis(500);
const MAX_FPS: u32 = 240;
/// Верхняя граница `--crf`.
const MAX_CRF: u32 = 51;
/// Код выхода при повторном Ctrl+C (как у консольных программ, прерванных по SIGINT).
const EXIT_SECOND_CTRL_C: i32 = 130;

#[derive(Parser)]
#[command(name = "wincap", about = "Запись картинки одного окна Windows")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Показать окна и их PID
    List {
        /// Подстрока заголовка или имени процесса
        filter: Option<String>,
        /// Вывести JSON-массив вместо текста (для скриптов)
        #[arg(long)]
        json: bool,
    },
    /// Записать окно в видеофайл (картинка; звук приложения — с --audio)
    Record {
        /// PID, часть заголовка или имя процесса
        window: String,
        /// Выходной файл (по умолчанию capture-ГГГГММДД-ЧЧММСС.mp4 в текущей папке)
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Длительность в секундах (без неё — до Ctrl+C)
        #[arg(short, long, value_name = "СЕК", value_parser = parse_duration)]
        duration: Option<Duration>,
        /// Кадров в секунду
        #[arg(long, default_value_t = DEFAULT_FPS, value_parser = parse_fps)]
        fps: u32,
        /// Качество x264 (0 — без потерь, 51 — худшее)
        #[arg(long, default_value_t = DEFAULT_CRF, value_parser = parse_crf)]
        crf: u32,
        /// Видеокодек ffmpeg; auto — первый рабочий аппаратный (nvenc, qsv, amf), иначе libx264
        #[arg(long, default_value = DEFAULT_CODEC)]
        codec: String,
        /// Не защищать окно от сворачивания
        #[arg(long)]
        no_keep_alive: bool,
        /// Показывать жёлтую рамку захвата вокруг окна (по умолчанию скрыта)
        #[arg(long)]
        border: bool,
        /// Записать и звук приложения окна (нужна Windows 11, сборка 20348+)
        #[arg(long)]
        audio: bool,
        /// Способ захвата: wgc (по умолчанию: одно окно, рамка скрыта на Windows 11), gdi (любая
        /// Windows, без рамки, медленно, у GPU-окон бывают чёрные кадры) или dxgi (быстро, но
        /// пишет то, что видно на экране: перекрытое окно покажет окно сверху)
        #[arg(long, value_enum, default_value_t = CaptureBackend::Wgc)]
        capture: CaptureBackend,
        /// Переменная частота кадров: не писать неизменившиеся кадры (файл меньше, нагрузка ниже
        /// на статичном окне); --fps тогда задаёт верхнюю границу частоты
        #[arg(long)]
        vfr: bool,
        /// Пресет кодека (-preset). По умолчанию veryfast для libx264/libx265, для остальных
        /// кодеков не передаётся
        #[arg(long)]
        preset: Option<String>,
        /// Писать обычный MP4 вместо фрагментированного (фрагментированный проигрывается, даже
        /// если запись оборвана, но некоторые редакторы его не любят)
        #[arg(long)]
        no_fragment: bool,
        /// Уменьшить кадр: доля от 0.1 до 1 (0.5 — вдвое по каждой стороне). Файл меньше,
        /// кодирование легче; 1 — без изменений
        #[arg(long, default_value_t = 1.0, value_parser = parse_scale)]
        scale: f64,
        /// Если окна ещё нет, ждать его появления до этого числа секунд (по умолчанию не ждать)
        #[arg(long, value_name = "СЕКУНДЫ", value_parser = parse_duration)]
        wait: Option<Duration>,
        /// Не рисовать курсор мыши в записи
        #[arg(long)]
        no_cursor: bool,
        /// Резать запись на файлы по столько времени: 30m, 1h, 1h30m, 90s или число секунд
        /// (не меньше 5 с). Файлы получат номера: видео-001.mp4, видео-002.mp4. С --audio звук режется по кускам
        /// при склейке в конце записи.
        #[arg(long, value_name = "ВРЕМЯ", value_parser = parse_span)]
        split: Option<Duration>,
    },
    /// Проверить окружение без записи: ffmpeg, захват окон, рамку, кодек и звук
    Doctor {
        /// Видеокодек ffmpeg, который проверить (как у record --codec)
        #[arg(long, default_value = DEFAULT_CODEC)]
        codec: String,
        /// Вывести результат проверок JSON-объектом вместо текста (для скриптов); код выхода
        /// тот же
        #[arg(long)]
        json: bool,
    },
}

/// Целое из `range`; сообщения по-русски (текст вокруг них печатает clap).
fn parse_in_range(s: &str, range: std::ops::RangeInclusive<u32>) -> Result<u32, String> {
    let v: u32 = s
        .trim()
        .parse()
        .map_err(|_| format!("«{s}» — не целое неотрицательное число"))?;
    if range.contains(&v) {
        Ok(v)
    } else {
        Err(format!(
            "допустимо от {} до {}, указано {v}",
            range.start(),
            range.end()
        ))
    }
}

fn parse_fps(s: &str) -> Result<u32, String> {
    parse_in_range(s, 1..=MAX_FPS)
}

fn parse_crf(s: &str) -> Result<u32, String> {
    parse_in_range(s, 0..=MAX_CRF)
}

/// Доля уменьшения кадра: число от 0.1 до 1.
fn parse_scale(s: &str) -> Result<f64, String> {
    let v: f64 = s
        .trim()
        .replace(',', ".")
        .parse()
        .map_err(|_| format!("«{s}» — не число"))?;
    if !(0.1..=1.0).contains(&v) {
        return Err("масштаб должен быть от 0.1 до 1 (например, 0.5)".into());
    }
    Ok(v)
}

/// Нижняя граница `--split`: короче файлы — это уже поток крошечных файлов.
const MIN_SPLIT: Duration = Duration::from_secs(5);

/// Промежуток времени: `90`, `90s`, `30m`, `2h`, `1h30m`, `1h30m15s`; число без единицы — секунды.
fn parse_span(s: &str) -> Result<Duration, String> {
    let bad = || format!("«{s}» — не время (примеры: 30m, 1h, 1h30m, 90s, 600)");
    let text = s.trim().to_lowercase();
    if text.is_empty() {
        return Err(bad());
    }
    let total = if let Ok(secs) = text.parse::<u64>() {
        secs
    } else {
        let (mut total, mut digits) = (0u64, String::new());
        let mut last_unit = u64::MAX;
        for ch in text.chars() {
            if ch.is_ascii_digit() {
                digits.push(ch);
                continue;
            }
            let unit = match ch {
                'h' => 3600,
                'm' => 60,
                's' => 1,
                _ => return Err(bad()),
            };
            // Единицы идут по убыванию и не повторяются: «30m1h» и «1h1h» — ошибка.
            if digits.is_empty() || unit >= last_unit {
                return Err(bad());
            }
            let n: u64 = digits.parse().map_err(|_| bad())?;
            total = n
                .checked_mul(unit)
                .and_then(|v| total.checked_add(v))
                .ok_or_else(bad)?;
            digits.clear();
            last_unit = unit;
        }
        if !digits.is_empty() {
            return Err(bad());
        }
        total
    };
    let d = Duration::from_secs(total);
    if d < MIN_SPLIT {
        return Err(format!("не меньше {} с", MIN_SPLIT.as_secs()));
    }
    Ok(d)
}

/// Положительное конечное число секунд, можно дробное.
fn parse_duration(s: &str) -> Result<Duration, String> {
    let secs: f64 = s
        .trim()
        .parse()
        .map_err(|_| format!("«{s}» — не число секунд"))?;
    if !secs.is_finite() || secs <= 0.0 {
        return Err("длительность должна быть положительным числом секунд".into());
    }
    Duration::try_from_secs_f64(secs).map_err(|_| "слишком большая длительность".into())
}

/// Размеры окон в `list` и кадры WGC — в физических пикселях (per-monitor DPI aware v2).
/// Ошибка не фатальна (например, режим уже задан манифестом).
fn set_dpi_awareness() {
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
    };
    // SAFETY: меняет только режим DPI этого процесса, до создания окон и потоков.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

fn main() -> ExitCode {
    set_dpi_awareness();
    let cli = match Cli::try_parse() {
        Ok(c) => c,
        Err(e) => {
            // --help / --version are not errors; everything else exits with 1.
            let _ = e.print();
            return if e.use_stderr() {
                ExitCode::from(1)
            } else {
                ExitCode::SUCCESS
            };
        }
    };
    match cli.cmd {
        Cmd::List { filter, json } => run_list(filter.as_deref().unwrap_or(""), json),
        Cmd::Record {
            window,
            output,
            duration,
            fps,
            crf,
            codec,
            no_keep_alive,
            border,
            audio,
            capture,
            vfr,
            preset,
            no_fragment,
            scale,
            wait,
            no_cursor,
            split,
        } => run_record(RecordArgs {
            window,
            output,
            duration,
            fps,
            crf,
            codec,
            keep_alive: !no_keep_alive,
            border,
            audio,
            capture,
            vfr,
            preset,
            fragment: !no_fragment,
            scale,
            wait,
            cursor: !no_cursor,
            split,
        }),
        Cmd::Doctor { codec, json } => run_doctor(&codec, json),
    }
}

/// Имя выходного файла по умолчанию: `capture-ГГГГММДД-ЧЧММСС.mp4` по местному времени, чтобы
/// новая запись не затирала прежнюю.
fn timestamped_name(y: u16, mo: u16, d: u16, h: u16, mi: u16, sec: u16) -> String {
    format!("capture-{y:04}{mo:02}{d:02}-{h:02}{mi:02}{sec:02}.mp4")
}

fn default_output(split: bool) -> PathBuf {
    use windows::Win32::System::SystemInformation::GetLocalTime;
    // SAFETY: возвращает структуру по значению, указателей нет.
    let t = unsafe { GetLocalTime() };
    let base = timestamped_name(t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond);
    unique_name(Path::new(&base), |p| {
        p.exists() || (split && wincap::capture::segment_path(p, 1).exists())
    })
}

/// `base`, а если такой файл уже есть (`taken`) — `base` с `-2`, `-3`… перед расширением: две
/// записи, начатые в одну секунду, не затирают друг друга.
fn unique_name(base: &Path, taken: impl Fn(&Path) -> bool) -> PathBuf {
    if !taken(base) {
        return base.to_path_buf();
    }
    let stem = base.file_stem().unwrap_or_default().to_string_lossy();
    let ext = base.extension().map(|e| e.to_string_lossy());
    (2u32..)
        .map(|n| match &ext {
            Some(e) => base.with_file_name(format!("{stem}-{n}.{e}")),
            None => base.with_file_name(format!("{stem}-{n}")),
        })
        .find(|p| !taken(p))
        .expect("бесконечный перебор")
}

/// `doctor`: по строке на проверку и итог; код выхода 1, если есть хоть один FAIL.
/// Закрытый stdout — не ошибка печати, код выхода всё равно по итогам проверок.
fn run_doctor(codec: &str, json: bool) -> ExitCode {
    let checks = doctor::run(codec);
    let (code, summary) = doctor::summarize(&checks);
    let mut out = io::stdout().lock();
    let printed = (|| {
        if json {
            writeln!(out, "{}", doctor::checks_json(&checks))?;
        } else {
            for c in &checks {
                writeln!(out, "{}", doctor::render(c))?;
            }
            writeln!(out, "{summary}")?;
        }
        out.flush()
    })();
    if let Err(e) = printed
        && e.kind() != io::ErrorKind::BrokenPipe
    {
        eprintln!("Ошибка: не удалось вывести результаты проверки: {e}.");
        return ExitCode::from(1);
    }
    ExitCode::from(code)
}

/// Строка `list`: PID, процесс (если известен), размер, отметка свёрнутого окна, заголовок.
fn list_line(w: &WindowInfo) -> String {
    let mut line = w.pid.to_string();
    if !w.process.is_empty() {
        line.push_str("  ");
        line.push_str(&w.process);
    }
    line.push_str(&format!("  {}x{}", w.width, w.height));
    if w.minimized {
        line.push_str("  [свёрнуто]");
    }
    line.push_str(&format!("  «{}»", w.title));
    line
}

/// `list`: закрытый stdout (например, `wincap list | head`) — не ошибка, выход 0 без паники.
fn run_list(filter: &str, json: bool) -> ExitCode {
    let all = list_windows();
    let found = filter_windows(&all, filter);
    let mut out = io::stdout().lock();
    let printed = (|| {
        if json {
            return writeln!(out, "{}", wincap::windows::windows_json(&found))
                .and_then(|_| out.flush());
        }
        if found.is_empty() {
            writeln!(out, "Ничего не найдено.")?;
        }
        for w in &found {
            writeln!(out, "{}", list_line(w))?;
        }
        out.flush()
    })();
    match printed {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Ошибка: не удалось вывести список окон: {e}.");
            ExitCode::from(1)
        }
    }
}

struct RecordArgs {
    window: String,
    /// `None` — имя по умолчанию, выбирается после появления окна (см. `default_output`).
    output: Option<PathBuf>,
    duration: Option<Duration>,
    fps: u32,
    crf: u32,
    codec: String,
    keep_alive: bool,
    border: bool,
    audio: bool,
    capture: CaptureBackend,
    vfr: bool,
    preset: Option<String>,
    fragment: bool,
    scale: f64,
    wait: Option<Duration>,
    cursor: bool,
    split: Option<Duration>,
}

/// Код выхода: 0, если записан хотя бы один кадр (в том числе когда окно закрылось посреди
/// записи); 1 при любой ошибке и когда файл не записан (в том числе Ctrl+C до первого кадра).
/// Повторный Ctrl+C во время остановки завершает процесс сразу с кодом 130.
fn run_record(a: RecordArgs) -> ExitCode {
    // До всего остального: иначе видео и звук склеились бы не в тот контейнер, что в имени.
    if a.audio
        && let Some(out) = &a.output
        && let Err(e) = check_audio_container(out)
    {
        eprintln!("Ошибка: {e}.");
        return ExitCode::from(1);
    }
    // ffmpeg проверяется до поиска окна: без него запись всё равно невозможна.
    if let Err(e) = find_ffmpeg() {
        eprintln!("Ошибка: {e}.");
        return ExitCode::from(1);
    }
    let target = match resolve_waiting(
        &a.window,
        a.wait,
        WAIT_POLL,
        list_windows,
        std::thread::sleep,
        || {
            println!(
                "Окна «{}» пока нет, жду до {:.0} с…",
                a.window,
                a.wait.map_or(0.0, |w| w.as_secs_f64())
            )
        },
    ) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("Ошибка: {e}. Список окон: wincap list");
            return ExitCode::from(1);
        }
    };

    // Имя по умолчанию — по времени начала записи (после ожидания окна), без затирания файлов.
    let output = a
        .output
        .clone()
        .unwrap_or_else(|| default_output(a.split.is_some()));
    let stop = Arc::new(AtomicBool::new(false));
    let handler_stop = stop.clone();
    let second_ctrl_c = second_ctrl_c_message(&output, a.audio, a.split.is_some());
    let on_ctrl_c = move || {
        if handler_stop.swap(true, Ordering::SeqCst) {
            // Второй Ctrl+C: остановка зависла (например, ffmpeg не отвечает). Выходим сразу;
            // труба ffmpeg закрывается вместе с процессом, и ffmpeg дописывает файл сам.
            let _ = writeln!(std::io::stderr(), "{second_ctrl_c}");
            std::process::exit(EXIT_SECOND_CTRL_C);
        }
    };
    if let Err(e) = ctrlc::set_handler(on_ctrl_c) {
        eprintln!("Предупреждение: Ctrl+C не перехвачен ({e}); остановка только по -d.");
    }

    let limit = match a.duration {
        Some(d) => format!("{:.1} с", d.as_secs_f64()),
        None => "до Ctrl+C".into(),
    };
    println!(
        "Запись окна «{}» (PID {}, {}) в «{}», {} fps, {limit}.",
        target.title,
        target.pid,
        target.process,
        output.display(),
        a.fps
    );
    if a.audio
        && target
            .process
            .eq_ignore_ascii_case("ApplicationFrameHost.exe")
    {
        eprintln!(
            "Предупреждение: окно принадлежит ApplicationFrameHost.exe (приложение из Microsoft \
             Store): звука самого приложения в записи не будет. Его звук можно записать отдельно \
             procear по PID приложения."
        );
    }

    let opts = RecordOptions {
        hwnd: target.hwnd,
        fps: a.fps,
        crf: a.crf,
        codec: a.codec,
        output: output.clone(),
        duration: a.duration,
        keep_alive: a.keep_alive,
        border: a.border,
        audio: a.audio,
        pid: target.pid,
        backend: a.capture,
        vfr: a.vfr,
        preset: a.preset.clone(),
        fragment: a.fragment,
        scale: a.scale,
        cursor: a.cursor,
        split: a.split,
    };
    match record(opts, stop) {
        Ok(s) => {
            let sound = audio_suffix(s.audio);
            if let (Some(first), Some(last)) = (s.segments.first(), s.segments.last()) {
                println!(
                    "Готово: {} кадров, {:.1} с, файлов: {} («{}» … «{}»){sound}.",
                    s.frames,
                    s.seconds,
                    s.segments.len(),
                    first.display(),
                    last.display()
                );
                return ExitCode::SUCCESS;
            }
            if s.video != output {
                // Видео не удалось переименовать в -o: это не успех, путь — настоящий.
                println!(
                    "Записано: {} кадров, {:.1} с, но файл «{}» не создан: видео осталось в «{}»{sound}.",
                    s.frames,
                    s.seconds,
                    output.display(),
                    s.video.display()
                );
                return ExitCode::from(1);
            }
            println!(
                "Готово: {} кадров, {:.1} с, файл «{}»{sound}.",
                s.frames,
                s.seconds,
                output.display()
            );
            ExitCode::SUCCESS
        }
        Err(CaptureError::StoppedBeforeFirstFrame) => {
            println!("Остановлено до первого кадра, файл не записан.");
            ExitCode::from(1)
        }
        Err(e) => {
            eprintln!("Ошибка: {e}");
            ExitCode::from(1)
        }
    }
}

/// Хвост итоговой строки про звук; без --audio пустой (строка не меняется).
fn audio_suffix(audio: AudioOutcome) -> &'static str {
    match audio {
        AudioOutcome::Off => "",
        AudioOutcome::Muxed => ", со звуком",
        AudioOutcome::Silent => ", звук беззвучный",
        AudioOutcome::NoSound => ", без звука (звука не было)",
        AudioOutcome::Failed => ", без звука (звук не записан)",
        AudioOutcome::NotMuxed => ", звук не склеен",
    }
}

/// Сообщение при повторном Ctrl+C; с --audio называет временные файлы, которые останутся.
fn second_ctrl_c_message(output: &std::path::Path, audio: bool, split: bool) -> String {
    let mut m = String::from("Повторный Ctrl+C — выхожу немедленно, не дожидаясь ffmpeg.");
    if audio && split {
        let (video, wav) = temp_paths(output);
        m.push_str(&format!(
            " Временные файлы остаются: «{}» и остальные куски с тем же началом имени, «{}»; \
             склеенные куски ffmpeg может дописать в фоне.",
            wincap::capture::segment_path(&video, 1).display(),
            wav.display()
        ));
    } else if audio {
        let (video, wav) = temp_paths(output);
        m.push_str(&format!(
            " Временные файлы остаются: «{}» и «{}»; если склейка уже шла, ffmpeg может \
             дописать «{}» в фоне.",
            video.display(),
            wav.display(),
            output.display()
        ));
    }
    m
}

#[cfg(test)]
mod tests {
    use super::{
        AudioOutcome, WindowInfo, audio_suffix, default_output, list_line, parse_crf,
        parse_duration, parse_fps, parse_scale, parse_span, second_ctrl_c_message,
        timestamped_name, unique_name,
    };
    use std::path::Path;

    fn win(process: &str, minimized: bool) -> WindowInfo {
        WindowInfo {
            hwnd: 1,
            pid: 42,
            process: process.into(),
            title: "Блокнот".into(),
            width: 800,
            height: 600,
            minimized,
        }
    }

    #[test]
    fn list_line_has_single_separators() {
        assert_eq!(
            list_line(&win("notepad.exe", false)),
            "42  notepad.exe  800x600  «Блокнот»"
        );
        assert_eq!(
            list_line(&win("notepad.exe", true)),
            "42  notepad.exe  800x600  [свёрнуто]  «Блокнот»"
        );
        // Unknown process name: no doubled gap.
        assert_eq!(list_line(&win("", false)), "42  800x600  «Блокнот»");
    }

    #[test]
    fn fps_and_crf_ranges_are_checked_in_russian() {
        assert_eq!(parse_fps("1"), Ok(1));
        assert_eq!(parse_fps(" 240 "), Ok(240));
        assert_eq!(
            parse_fps("0"),
            Err("допустимо от 1 до 240, указано 0".into())
        );
        assert!(parse_fps("241").unwrap_err().contains("от 1 до 240"));
        assert!(parse_fps("-5").unwrap_err().contains("не целое"));
        assert!(parse_fps("abc").unwrap_err().contains("«abc»"));
        assert_eq!(parse_crf("0"), Ok(0));
        assert_eq!(parse_crf("51"), Ok(51));
        assert!(parse_crf("52").unwrap_err().contains("от 0 до 51"));
    }

    #[test]
    fn span_accepts_units_in_descending_order() {
        let secs = |s: &str| parse_span(s).unwrap().as_secs();
        assert_eq!(secs("600"), 600);
        assert_eq!(secs("90s"), 90);
        assert_eq!(secs("30m"), 1800);
        assert_eq!(secs("2h"), 7200);
        assert_eq!(secs("1h30m"), 5400);
        assert_eq!(secs("1h30m15s"), 5415);
        assert_eq!(secs(" 10M "), 600);
    }

    #[test]
    fn span_rejects_nonsense_and_too_short() {
        for bad in [
            "",
            "m",
            "abc",
            "1x",
            "30m1h",
            "1h1h",
            "1.5h",
            "-5m",
            "99999999999999999999h",
        ] {
            assert!(parse_span(bad).is_err(), "{bad}");
        }
        assert!(parse_span("4").unwrap_err().contains("не меньше"));
        assert!(parse_span("5").is_ok());
    }

    #[test]
    fn scale_accepts_a_fraction_and_rejects_the_rest() {
        assert_eq!(parse_scale("0.5").unwrap(), 0.5);
        assert_eq!(parse_scale("0,75").unwrap(), 0.75);
        assert_eq!(parse_scale("1").unwrap(), 1.0);
        for bad in ["0", "0.05", "1.5", "-1", "abc", "nan", ""] {
            assert!(parse_scale(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn default_output_name_has_the_local_time_in_it() {
        assert_eq!(
            timestamped_name(2026, 3, 7, 9, 5, 2),
            "capture-20260307-090502.mp4"
        );
    }

    #[test]
    fn unique_name_skips_taken_names_and_keeps_the_extension() {
        let taken: Vec<&str> = vec!["a.mp4", "a-2.mp4", "a-3.mp4"];
        let is = |p: &Path| taken.iter().any(|t| Path::new(t) == p);
        assert_eq!(unique_name(Path::new("a.mp4"), is), Path::new("a-4.mp4"));
        assert_eq!(unique_name(Path::new("b.mp4"), is), Path::new("b.mp4"));
        assert_eq!(
            unique_name(Path::new("dir/c"), |p| p == Path::new("dir/c")),
            Path::new("dir/c-2")
        );
    }

    #[test]
    fn default_output_is_a_plain_mp4_name_in_the_current_folder() {
        let p = default_output(false);
        let name = p.to_string_lossy();
        assert!(
            name.starts_with("capture-")
                && name.ends_with(".mp4")
                && p.parent() == Some("".as_ref()),
            "{name}"
        );
        assert_eq!(name.len(), "capture-20260307-090502.mp4".len());
    }

    #[test]
    fn audio_suffixes_are_distinct_and_empty_when_off() {
        use AudioOutcome::*;
        let all = [Off, Muxed, Silent, NoSound, Failed, NotMuxed].map(audio_suffix);
        assert_eq!(all[0], "");
        assert_eq!(audio_suffix(Silent), ", звук беззвучный");
        assert_eq!(audio_suffix(NotMuxed), ", звук не склеен");
        for (i, a) in all.iter().enumerate() {
            for b in &all[i + 1..] {
                assert_ne!(a, b);
            }
        }
    }

    #[test]
    fn second_ctrl_c_names_temp_files_only_with_audio() {
        let out = Path::new(r"C:\з п\out.mp4");
        let plain = second_ctrl_c_message(out, false, false);
        assert_eq!(
            plain,
            "Повторный Ctrl+C — выхожу немедленно, не дожидаясь ffmpeg."
        );
        let audio = second_ctrl_c_message(out, true, false);
        assert!(audio.contains(r"«C:\з п\out.mp4.video.tmp.mp4»"), "{audio}");
        assert!(audio.contains(r"«C:\з п\out.mp4.audio.tmp.wav»"), "{audio}");
    }

    use std::time::Duration;

    #[test]
    fn duration_accepts_positive_and_fractional() {
        assert_eq!(parse_duration("4"), Ok(Duration::from_secs(4)));
        assert_eq!(parse_duration("0.5"), Ok(Duration::from_millis(500)));
    }

    #[test]
    fn duration_rejects_zero_negative_nan_inf_and_text() {
        for s in ["0", "-1", "-0.0", "NaN", "inf", "abc", ""] {
            assert!(parse_duration(s).is_err(), "{s}");
        }
    }
}
