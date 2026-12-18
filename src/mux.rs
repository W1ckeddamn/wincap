use std::ffi::OsString;
use std::fmt;
use std::io;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::encode::{file_arg, forward_stderr};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug)]
pub enum MuxError {
    /// ffmpeg не запустился.
    Spawn(io::Error),
    /// ffmpeg запущен, но дождаться его завершения не удалось.
    Wait(io::Error),
    /// Выходной файл совпадает с одним из входных: склейка затёрла бы исходник.
    SameFile(PathBuf),
    /// ffmpeg завершился с ошибкой (код выхода).
    Failed(i32),
}

impl fmt::Display for MuxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MuxError::Spawn(err) => {
                write!(f, "не удалось запустить ffmpeg для склейки звука: {err}")
            }
            MuxError::Wait(err) => {
                write!(
                    f,
                    "не удалось дождаться завершения ffmpeg при склейке: {err}"
                )
            }
            MuxError::SameFile(path) => write!(
                f,
                "выходной файл «{}» совпадает с входным файлом склейки",
                path.display()
            ),
            MuxError::Failed(code) => {
                write!(f, "ffmpeg не смог склеить видео и звук (код {code})")
            }
        }
    }
}

impl std::error::Error for MuxError {}

/// Временные файлы рядом с выходным: к ПОЛНОМУ имени (с расширением) добавляется суффикс.
pub fn temp_paths(output: &Path) -> (PathBuf, PathBuf) {
    let with_suffix = |suffix: &str| {
        let mut name = output.as_os_str().to_os_string();
        name.push(suffix);
        PathBuf::from(name)
    };
    (with_suffix(".video.tmp.mp4"), with_suffix(".audio.tmp.wav"))
}

/// Аргументы ffmpeg для склейки. `offset_secs > 0`: звук начался позже видео (сдвиг вперёд,
/// `-itsoffset`); `< 0`: раньше (отрезать начало, `-ss`). `apad` бесконечен, поэтому
/// `-shortest` заканчивает выход по концу видео: звук дополняется тишиной или обрезается.
pub fn build_mux_args(
    video: &Path,
    audio: &Path,
    offset_secs: f64,
    output: &Path,
) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec!["-loglevel".into(), "error".into(), "-i".into()];
    args.push(file_arg(video));
    if offset_secs > 0.0 {
        args.push("-itsoffset".into());
        args.push(format!("{offset_secs:.3}").into());
    } else if offset_secs < 0.0 {
        args.push("-ss".into());
        args.push(format!("{:.3}", -offset_secs).into());
    }
    // hound пишет длину данных WAV в u32: f32-стерео 48 кГц переполняет её примерно через
    // 3,1 ч, и без `-ignore_length` ffmpeg прочитал бы мусорную длину (звук стал бы тишиной).
    args.extend(["-ignore_length", "1", "-i"].map(OsString::from));
    args.push(file_arg(audio));
    args.extend(
        [
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-c:v",
            "copy",
            "-c:a",
            "aac",
            "-af",
            "apad",
            "-shortest",
            "-y",
        ]
        .map(OsString::from),
    );
    args.push(file_arg(output));
    args
}

/// Один и тот же файл: равные пути или (если оба существуют) один и тот же файл на диске.
fn same_file(a: &Path, b: &Path) -> bool {
    a == b
        || matches!(
            (a.canonicalize(), b.canonicalize()),
            (Ok(x), Ok(y)) if x == y
        )
}

/// Склеивает видео и звук в `output`. Сообщения ffmpeg идут в stderr с префиксом `ffmpeg: `.
pub fn mux(
    ffmpeg: &Path,
    video: &Path,
    audio: &Path,
    offset_secs: f64,
    output: &Path,
) -> Result<(), MuxError> {
    if same_file(output, video) || same_file(output, audio) {
        return Err(MuxError::SameFile(output.to_path_buf()));
    }
    let mut child = Command::new(ffmpeg)
        .args(build_mux_args(video, audio, offset_secs, output))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(MuxError::Spawn)?;
    let reader = child.stderr.take().and_then(forward_stderr);
    let status = child.wait().map_err(MuxError::Wait)?;
    if let Some(t) = reader {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !t.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        if t.is_finished() {
            let _ = t.join();
        }
    }
    if status.success() {
        Ok(())
    } else {
        Err(MuxError::Failed(status.code().unwrap_or(-1)))
    }
}
