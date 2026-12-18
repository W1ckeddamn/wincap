use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use clap::{Parser, Subcommand};

use wincap::capture::{AudioOutcome, CaptureError, RecordOptions, record};
use wincap::encode::find_ffmpeg;
use wincap::mux::temp_paths;
use wincap::target::resolve_target;
use wincap::windows::{filter_windows, list_windows};

/// Верхняя граница `--fps`.
const MAX_FPS: u32 = 240;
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
    },
    /// Записать окно в видеофайл (картинка; звук приложения — с --audio)
    Record {
        /// PID, часть заголовка или имя процесса
        window: String,
        /// Выходной файл
        #[arg(short, long, default_value = "capture.mp4")]
        output: PathBuf,
        /// Длительность в секундах (без неё — до Ctrl+C)
        #[arg(short, long, value_name = "СЕК", value_parser = parse_duration)]
        duration: Option<Duration>,
        /// Кадров в секунду
        #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u32).range(1..=MAX_FPS as i64))]
        fps: u32,
        /// Качество x264 (0 — без потерь, 51 — худшее)
        #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(0..=51))]
        crf: u32,
        /// Видеокодек ffmpeg
        #[arg(long, default_value = "libx264")]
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
    },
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
        Cmd::List { filter } => {
            let all = list_windows();
            let found = filter_windows(&all, filter.as_deref().unwrap_or(""));
            if found.is_empty() {
                println!("Ничего не найдено.");
            }
            for w in found {
                let min = if w.minimized {
                    "  [свёрнуто]"
                } else {
                    ""
                };
                println!(
                    "{}  {}  {}x{}{}  «{}»",
                    w.pid, w.process, w.width, w.height, min, w.title
                );
            }
            ExitCode::SUCCESS
        }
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
        }),
    }
}

struct RecordArgs {
    window: String,
    output: PathBuf,
    duration: Option<Duration>,
    fps: u32,
    crf: u32,
    codec: String,
    keep_alive: bool,
    border: bool,
    audio: bool,
}

/// Код выхода: 0, если записан хотя бы один кадр (в том числе когда окно закрылось посреди
/// записи); 1 при любой ошибке и когда файл не записан (в том числе Ctrl+C до первого кадра).
/// Повторный Ctrl+C во время остановки завершает процесс сразу с кодом 130.
fn run_record(a: RecordArgs) -> ExitCode {
    // ffmpeg проверяется до поиска окна: без него запись всё равно невозможна.
    if let Err(e) = find_ffmpeg() {
        eprintln!("Ошибка: {e}.");
        return ExitCode::from(1);
    }
    let all = list_windows();
    let target = match resolve_target(&all, &a.window) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("Ошибка: {e}. Список окон: wincap list");
            return ExitCode::from(1);
        }
    };

    let stop = Arc::new(AtomicBool::new(false));
    let handler_stop = stop.clone();
    let second_ctrl_c = second_ctrl_c_message(&a.output, a.audio);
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
        a.output.display(),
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
        output: a.output.clone(),
        duration: a.duration,
        keep_alive: a.keep_alive,
        border: a.border,
        audio: a.audio,
        pid: target.pid,
    };
    match record(opts, stop) {
        Ok(s) => {
            let sound = audio_suffix(s.audio);
            if s.video != a.output {
                // Видео не удалось переименовать в -o: это не успех, путь — настоящий.
                println!(
                    "Записано: {} кадров, {:.1} с, но файл «{}» не создан: видео осталось в «{}»{sound}.",
                    s.frames,
                    s.seconds,
                    a.output.display(),
                    s.video.display()
                );
                return ExitCode::from(1);
            }
            println!(
                "Готово: {} кадров, {:.1} с, файл «{}»{sound}.",
                s.frames,
                s.seconds,
                a.output.display()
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
fn second_ctrl_c_message(output: &std::path::Path, audio: bool) -> String {
    let mut m = String::from("Повторный Ctrl+C — выхожу немедленно, не дожидаясь ffmpeg.");
    if audio {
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
    use super::{AudioOutcome, audio_suffix, parse_duration, second_ctrl_c_message};
    use std::path::Path;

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
        let plain = second_ctrl_c_message(out, false);
        assert_eq!(
            plain,
            "Повторный Ctrl+C — выхожу немедленно, не дожидаясь ffmpeg."
        );
        let audio = second_ctrl_c_message(out, true);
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
