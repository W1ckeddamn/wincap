use std::fmt;
use std::io;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::encode::forward_stderr;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug)]
pub enum MuxError {
    /// ffmpeg не запустился.
    Spawn(io::Error),
    /// ffmpeg завершился с ошибкой (код выхода).
    Failed(i32),
}

impl fmt::Display for MuxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MuxError::Spawn(err) => {
                write!(f, "не удалось запустить ffmpeg для склейки звука: {err}")
            }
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
pub fn build_mux_args(video: &Path, audio: &Path, offset_secs: f64, output: &Path) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-loglevel".into(),
        "error".into(),
        "-i".into(),
        video.to_string_lossy().into_owned(),
    ];
    if offset_secs > 0.0 {
        args.push("-itsoffset".into());
        args.push(format!("{offset_secs:.3}"));
    } else if offset_secs < 0.0 {
        args.push("-ss".into());
        args.push(format!("{:.3}", -offset_secs));
    }
    // hound пишет длину данных WAV в u32: f32-стерео 48 кГц переполняет её примерно через
    // 3,1 ч, и без `-ignore_length` ffmpeg прочитал бы мусорную длину (звук стал бы тишиной).
    args.extend([
        "-ignore_length".into(),
        "1".into(),
        "-i".into(),
        audio.to_string_lossy().into_owned(),
        "-map".into(),
        "0:v:0".into(),
        "-map".into(),
        "1:a:0".into(),
        "-c:v".into(),
        "copy".into(),
        "-c:a".into(),
        "aac".into(),
        "-af".into(),
        "apad".into(),
        "-shortest".into(),
        "-y".into(),
        output.to_string_lossy().into_owned(),
    ]);
    args
}

/// Склеивает видео и звук в `output`. Сообщения ffmpeg идут в stderr с префиксом `ffmpeg: `.
pub fn mux(
    ffmpeg: &Path,
    video: &Path,
    audio: &Path,
    offset_secs: f64,
    output: &Path,
) -> Result<(), MuxError> {
    let mut child = Command::new(ffmpeg)
        .args(build_mux_args(video, audio, offset_secs, output))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(MuxError::Spawn)?;
    let reader = child.stderr.take().and_then(forward_stderr);
    let status = child.wait().map_err(MuxError::Spawn)?;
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
