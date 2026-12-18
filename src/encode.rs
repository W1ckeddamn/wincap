use std::fmt;
use std::io::{self, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone)]
pub struct EncodeOptions {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub crf: u32,
    pub codec: String,
    pub output: PathBuf,
}

#[derive(Debug)]
pub enum EncodeError {
    FfmpegNotFound,
    BadFrameSize { expected: usize, got: usize },
    Pipe(io::Error),
    FfmpegFailed(i32),
}

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EncodeError::FfmpegNotFound => write!(
                f,
                "ffmpeg не найден: укажите путь в переменной WINCAP_FFMPEG, положите ffmpeg.exe рядом с wincap.exe или добавьте его в PATH"
            ),
            EncodeError::BadFrameSize { expected, got } => write!(
                f,
                "неверный размер кадра: ожидалось {expected} байт, получено {got}"
            ),
            EncodeError::Pipe(e) => write!(f, "ошибка передачи кадров в ffmpeg: {e}"),
            EncodeError::FfmpegFailed(code) => {
                write!(f, "ffmpeg завершился с ошибкой (код {code})")
            }
        }
    }
}

impl std::error::Error for EncodeError {}

/// Ищет ffmpeg: `WINCAP_FFMPEG` (если задана, то обязана указывать на существующий файл),
/// затем каталог текущего exe, затем `PATH`.
pub fn find_ffmpeg() -> Result<PathBuf, EncodeError> {
    if let Some(v) = std::env::var_os("WINCAP_FFMPEG") {
        let p = PathBuf::from(v);
        return if p.is_file() {
            Ok(p)
        } else {
            Err(EncodeError::FfmpegNotFound)
        };
    }
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(Path::to_path_buf))
    {
        let p = dir.join("ffmpeg.exe");
        if p.is_file() {
            return Ok(p);
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let p = dir.join("ffmpeg.exe");
            if p.is_file() {
                return Ok(p);
            }
        }
    }
    Err(EncodeError::FfmpegNotFound)
}

fn even_down(v: u32) -> u32 {
    (v & !1).max(2)
}

pub fn build_args(o: &EncodeOptions) -> Vec<String> {
    let (ew, eh) = (even_down(o.width), even_down(o.height));
    vec![
        "-loglevel".to_string(),
        "error".into(),
        "-f".into(),
        "rawvideo".into(),
        "-pix_fmt".into(),
        "bgra".into(),
        "-s".into(),
        format!("{}x{}", o.width, o.height),
        "-r".into(),
        o.fps.to_string(),
        "-i".into(),
        "-".into(),
        "-vf".into(),
        format!("crop={ew}:{eh}:0:0"),
        "-c:v".into(),
        o.codec.clone(),
        "-crf".into(),
        o.crf.to_string(),
        "-pix_fmt".into(),
        "yuv420p".into(),
        "-y".into(),
        o.output.to_string_lossy().into_owned(),
    ]
}

pub struct Encoder {
    child: Child,
    stdin: Option<ChildStdin>,
    frame_len: usize,
}

impl Encoder {
    pub fn start(ffmpeg: &Path, o: &EncodeOptions) -> Result<Encoder, EncodeError> {
        let mut child = Command::new(ffmpeg)
            .args(build_args(o))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(EncodeError::Pipe)?;
        let stdin = child.stdin.take();
        Ok(Encoder {
            child,
            stdin,
            frame_len: o.width as usize * o.height as usize * 4,
        })
    }

    pub fn write_frame(&mut self, bgra: &[u8]) -> Result<(), EncodeError> {
        if bgra.len() != self.frame_len {
            return Err(EncodeError::BadFrameSize {
                expected: self.frame_len,
                got: bgra.len(),
            });
        }
        let stdin = self.stdin.as_mut().ok_or_else(|| {
            EncodeError::Pipe(io::Error::new(io::ErrorKind::BrokenPipe, "stdin закрыт"))
        })?;
        stdin.write_all(bgra).map_err(EncodeError::Pipe)
    }

    pub fn finish(mut self) -> Result<(), EncodeError> {
        drop(self.stdin.take());
        let status = self.child.wait().map_err(EncodeError::Pipe)?;
        if status.success() {
            Ok(())
        } else {
            Err(EncodeError::FfmpegFailed(status.code().unwrap_or(-1)))
        }
    }
}
