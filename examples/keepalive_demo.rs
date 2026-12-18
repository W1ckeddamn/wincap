//! Usage: keepalive_demo <hwnd|pid> [seconds=30]
//! Protects a window from minimizing. A value that is a PID of a process with a visible window
//! selects that process's first window; otherwise it is treated as an hwnd.
use std::time::{Duration, Instant};

use wincap::keepalive::KeepAlive;
use wincap::windows::list_windows;

fn main() {
    let mut args = std::env::args().skip(1);
    let Some(id) = args.next().and_then(|s| s.parse::<isize>().ok()) else {
        eprintln!("usage: keepalive_demo <hwnd|pid> [seconds=30]");
        std::process::exit(2);
    };
    let secs: u64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(30);
    let hwnd = list_windows()
        .iter()
        .find(|w| w.pid as isize == id)
        .map(|w| w.hwnd)
        .unwrap_or(id);

    let _ = KeepAlive::restore_now(hwnd);
    let ka = match KeepAlive::start(hwnd) {
        Ok(k) => k,
        Err(e) => {
            eprintln!("ошибка: {e}");
            std::process::exit(1);
        }
    };
    println!(
        "защита включена для {hwnd} на {secs} с; Ctrl+Alt+P — пауза{}",
        if ka.hotkey_registered() {
            ""
        } else {
            " (недоступна: клавиша занята)"
        }
    );
    let end = Instant::now() + Duration::from_secs(secs);
    let mut last = ka.is_paused();
    while Instant::now() < end {
        std::thread::sleep(Duration::from_millis(200));
        if ka.is_paused() != last {
            last = ka.is_paused();
            println!(
                "{}",
                if last {
                    "пауза"
                } else {
                    "возобновлено"
                }
            );
        }
    }
}
