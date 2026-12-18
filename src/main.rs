use std::process::ExitCode;

use clap::{Parser, Subcommand};

use wincap::windows::{filter_windows, list_windows};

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
    /// Записать окно (пока не реализовано)
    Record,
}

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(c) => c,
        Err(e) => {
            // --help / --version are not errors; everything else exits with 1.
            let _ = e.print();
            return if e.use_stderr() { ExitCode::from(1) } else { ExitCode::SUCCESS };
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
                let min = if w.minimized { "  [свёрнуто]" } else { "" };
                println!("{}  {}  {}x{}{}  «{}»", w.pid, w.process, w.width, w.height, min, w.title);
            }
            ExitCode::SUCCESS
        }
        Cmd::Record => {
            eprintln!("Ошибка: запись пока не реализована.");
            ExitCode::from(1)
        }
    }
}
