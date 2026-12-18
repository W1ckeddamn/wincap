use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use clap::{Parser, Subcommand};

use wincap::capture::{RecordOptions, record};
use wincap::encode::find_ffmpeg;
use wincap::target::resolve_target;
use wincap::windows::{filter_windows, list_windows};

/// Верхняя граница `--fps`.
const MAX_FPS: u32 = 240;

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
    /// Записать окно в видеофайл (только картинка)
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

fn main() -> ExitCode {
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
        } => run_record(RecordArgs {
            window,
            output,
            duration,
            fps,
            crf,
            codec,
            keep_alive: !no_keep_alive,
            border,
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
}

/// Код выхода: 0, если записан хотя бы один кадр (в том числе когда окно закрылось посреди
/// записи); 1 при любой ошибке.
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
    if let Err(e) = ctrlc::set_handler(move || handler_stop.store(true, Ordering::SeqCst)) {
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

    let opts = RecordOptions {
        hwnd: target.hwnd,
        fps: a.fps,
        crf: a.crf,
        codec: a.codec,
        output: a.output.clone(),
        duration: a.duration,
        keep_alive: a.keep_alive,
        border: a.border,
    };
    match record(opts, stop) {
        Ok(s) => {
            println!(
                "Готово: {} кадров, {:.1} с, файл «{}».",
                s.frames,
                s.seconds,
                a.output.display()
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("Ошибка: {e}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::parse_duration;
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
