use std::ffi::OsString;
use std::fmt;
use std::io::{self, BufRead, BufReader, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdin, Command, Stdio};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone)]
pub struct EncodeOptions {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub crf: u32,
    pub codec: String,
    pub output: PathBuf,
    /// Переменная частота кадров (`--vfr`): ffmpeg ставит метки времени по моменту получения
    /// кадра, `fps` тогда лишь верхняя граница частоты, которую выдерживает вызывающий.
    pub vfr: bool,
    /// Пресет кодека (`-preset`); `None` — не передавать (по умолчанию ffmpeg).
    pub preset: Option<String>,
    /// Фрагментированный MP4: файл проигрывается, даже если запись оборвана.
    pub fragmented: bool,
    /// Во сколько раз уменьшить кадр (`--scale`): `1.0` — не менять, меньше — уменьшить.
    pub scale: f64,
}

#[derive(Debug)]
pub enum EncodeError {
    /// ffmpeg не найден ни рядом с exe, ни в `PATH` (переменная `WINCAP_FFMPEG` не задана).
    FfmpegNotFound,
    /// `WINCAP_FFMPEG` задана, но по этому пути нет файла.
    FfmpegEnvMissing(PathBuf),
    /// ffmpeg найден, но не запустился.
    Spawn {
        ffmpeg: PathBuf,
        err: io::Error,
    },
    BadFrameSize {
        expected: usize,
        got: usize,
    },
    Pipe(io::Error),
    /// ffmpeg закрыл вход (труба разорвана): процесс завершился, не дождавшись конца кадров.
    FfmpegExited,
    FfmpegFailed(i32),
}

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EncodeError::FfmpegNotFound => write!(
                f,
                "ffmpeg не найден: укажите путь в переменной WINCAP_FFMPEG, положите ffmpeg.exe рядом с wincap.exe или добавьте его в PATH"
            ),
            EncodeError::FfmpegEnvMissing(path) => write!(
                f,
                "ffmpeg не найден: переменная WINCAP_FFMPEG указывает на «{}», но такого файла нет",
                path.display()
            ),
            EncodeError::Spawn { ffmpeg, err } => {
                write!(
                    f,
                    "не удалось запустить ffmpeg «{}»: {err}",
                    ffmpeg.display()
                )
            }
            EncodeError::BadFrameSize { expected, got } => write!(
                f,
                "неверный размер кадра: ожидалось {expected} байт, получено {got}"
            ),
            EncodeError::Pipe(e) => write!(f, "ошибка передачи кадров в ffmpeg: {e}"),
            EncodeError::FfmpegExited => write!(
                f,
                "ffmpeg завершился раньше времени и больше не принимает кадры"
            ),
            EncodeError::FfmpegFailed(code) => {
                write!(f, "ffmpeg завершился с ошибкой (код {code})")
            }
        }
    }
}

impl std::error::Error for EncodeError {}

/// Видеокодек `record --codec` по умолчанию.
pub const DEFAULT_CODEC: &str = "libx264";
/// `record --fps` по умолчанию.
pub const DEFAULT_FPS: u32 = 30;
/// `record --crf` по умолчанию.
pub const DEFAULT_CRF: u32 = 20;

/// Откуда взят ffmpeg.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FfmpegSource {
    /// Переменная `WINCAP_FFMPEG`.
    Env,
    /// Каталог wincap.exe.
    ExeDir,
    /// Переменная `PATH`.
    Path,
}

/// Ищет ffmpeg: `WINCAP_FFMPEG` (если задана, то обязана указывать на существующий файл),
/// затем каталог текущего exe, затем `PATH`.
pub fn find_ffmpeg() -> Result<PathBuf, EncodeError> {
    locate_ffmpeg().map(|(p, _)| p)
}

/// Как [`find_ffmpeg`], но называет и источник.
pub fn locate_ffmpeg() -> Result<(PathBuf, FfmpegSource), EncodeError> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(Path::to_path_buf));
    locate_ffmpeg_in(
        std::env::var_os("WINCAP_FFMPEG"),
        exe_dir.as_deref(),
        std::env::var_os("PATH"),
    )
}

/// Чистая часть поиска: окружение передаётся аргументами.
pub fn find_ffmpeg_in(
    env_value: Option<OsString>,
    exe_dir: Option<&Path>,
    path_var: Option<OsString>,
) -> Result<PathBuf, EncodeError> {
    locate_ffmpeg_in(env_value, exe_dir, path_var).map(|(p, _)| p)
}

/// Чистая часть поиска с источником: окружение передаётся аргументами.
pub fn locate_ffmpeg_in(
    env_value: Option<OsString>,
    exe_dir: Option<&Path>,
    path_var: Option<OsString>,
) -> Result<(PathBuf, FfmpegSource), EncodeError> {
    if let Some(v) = env_value {
        let p = PathBuf::from(v);
        return if p.is_file() {
            Ok((p, FfmpegSource::Env))
        } else {
            Err(EncodeError::FfmpegEnvMissing(p))
        };
    }
    if let Some(dir) = exe_dir {
        let p = dir.join("ffmpeg.exe");
        if p.is_file() {
            return Ok((p, FfmpegSource::ExeDir));
        }
    }
    if let Some(path) = path_var {
        for dir in std::env::split_paths(&path) {
            let p = dir.join("ffmpeg.exe");
            if p.is_file() {
                return Ok((p, FfmpegSource::Path));
            }
        }
    }
    Err(EncodeError::FfmpegNotFound)
}

fn even_down(v: u32) -> u32 {
    (v & !1).max(2)
}

/// Значение `--codec`, при котором кодек выбирается автоматически (см. `doctor::choose_codec`).
pub const CODEC_AUTO: &str = "auto";

/// Аргументы качества для кодека: у `libx264`/`libx265` это `-crf`, у аппаратных кодеков
/// ту же шкалу (меньше — лучше) задают свои параметры; без них они пишут с битрейтом по
/// умолчанию, и качество получается заметно хуже. Незнакомые кодеки получают `-crf`, как раньше.
pub fn quality_args(codec: &str, crf: u32) -> Vec<String> {
    let q = crf.to_string();
    let v = |items: &[&str]| items.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    match codec {
        "h264_nvenc" | "hevc_nvenc" => v(&["-rc", "vbr", "-cq", &q, "-b:v", "0"]),
        "h264_qsv" | "hevc_qsv" => v(&["-global_quality", &q]),
        "h264_amf" | "hevc_amf" => v(&["-rc", "cqp", "-qp_i", &q, "-qp_p", &q, "-qp_b", &q]),
        _ => v(&["-crf", &q]),
    }
}

/// Пресет по умолчанию для кодека: у `libx264`/`libx265` без него работает тяжёлый `medium`,
/// для экрана хватает `veryfast`. У остальных кодеков имена пресетов свои (у `nvenc` это
/// `p1`..`p7` и т. д.), поэтому им по умолчанию ничего не передаётся.
pub fn default_preset(codec: &str) -> Option<&'static str> {
    matches!(codec, "libx264" | "libx265").then_some("veryfast")
}

/// Можно ли писать фрагментированный MP4 (флаг `-movflags` понимают только контейнеры
/// семейства MP4; у `mkv` и прочих запись и так переживает обрыв).
pub fn supports_fragmented(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        ["mp4", "m4v", "mov"]
            .iter()
            .any(|k| e.eq_ignore_ascii_case(k))
    })
}

/// Размер видео в файле: вход обрезается до чётных ширины и высоты (`yuv420p`), не меньше 2.
pub fn output_size(width: u32, height: u32) -> (u32, u32) {
    (even_down(width), even_down(height))
}

/// Размер видео в файле с учётом `--scale`: сначала обрезка до чётного, потом уменьшение
/// (результат тоже чётный, не меньше 2). Масштаб `>= 1` ничего не меняет: увеличивать нечего.
pub fn scaled_output_size(width: u32, height: u32, scale: f64) -> (u32, u32) {
    let (w, h) = output_size(width, height);
    // NaN тоже «не уменьшать».
    if scale.partial_cmp(&1.0) != Some(std::cmp::Ordering::Less) {
        return (w, h);
    }
    let shrink = |v: u32| even_down((f64::from(v) * scale).round() as u32);
    (shrink(w), shrink(h))
}

/// Путь для ffmpeg как `file:<путь>`, без преобразования в UTF-8: имя, начинающееся с `-`,
/// иначе было бы принято за ключ, а `что-то:` в начале — за протокол.
pub(crate) fn file_arg(path: &Path) -> OsString {
    let mut arg = OsString::from("file:");
    arg.push(path.as_os_str());
    arg
}

pub fn build_args(o: &EncodeOptions) -> Vec<OsString> {
    let (ew, eh) = output_size(o.width, o.height);
    let (sw, sh) = scaled_output_size(o.width, o.height, o.scale);
    let mut args: Vec<String> = vec!["-loglevel".to_string(), "error".into()];
    if o.vfr {
        // Метка времени кадра — момент, когда ffmpeg его прочитал; частоту не навязываем.
        args.extend(["-use_wallclock_as_timestamps".into(), "1".into()]);
    }
    args.extend([
        "-f".into(),
        "rawvideo".into(),
        "-pix_fmt".into(),
        "bgra".into(),
        "-s".into(),
        format!("{}x{}", o.width, o.height),
    ]);
    if !o.vfr {
        args.extend(["-r".into(), o.fps.to_string()]);
    }
    args.extend([
        "-i".into(),
        "-".into(),
        "-vf".into(),
        if (sw, sh) == (ew, eh) {
            format!("crop={ew}:{eh}:0:0")
        } else {
            // `area` усредняет пиксели при уменьшении: без неё текст превращается в кашу.
            format!("crop={ew}:{eh}:0:0,scale={sw}:{sh}:flags=area")
        },
    ]);
    if o.vfr {
        args.extend(["-fps_mode".into(), "vfr".into()]);
    }
    args.extend(["-c:v".into(), o.codec.clone()]);
    args.extend(quality_args(&o.codec, o.crf));
    args.extend(["-pix_fmt".into(), "yuv420p".into()]);
    if let Some(p) = &o.preset {
        args.extend(["-preset".into(), p.clone()]);
    }
    if o.fragmented {
        // Фрагмент каждую секунду, а не только на ключевых кадрах (x264 ставит их раз в 250
        // кадров): при обрыве теряется не больше секунды записи.
        args.extend([
            "-movflags".into(),
            "+frag_keyframe+empty_moov+default_base_moof".into(),
            "-frag_duration".into(),
            "1000000".into(),
            // Без этого записанные фрагменты оседают в буфере ввода-вывода ffmpeg и при обрыве
            // не доходят до файла.
            "-flush_packets".into(),
            "1".into(),
        ]);
    }
    args.push("-y".into());
    let mut args: Vec<OsString> = args.into_iter().map(OsString::from).collect();
    args.push(file_arg(&o.output));
    args
}

pub struct Encoder {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    /// Поток, который пересылает stderr ffmpeg в stderr wincap.
    stderr: Option<JoinHandle<()>>,
    frame_len: usize,
}

/// Пересылает сообщения ffmpeg (`-loglevel error`, то есть только ошибки) в наш stderr с
/// префиксом. Отдельный поток читает трубу до конца, поэтому ffmpeg не может заблокироваться
/// на записи в stderr. Труба, а не наследование: ffmpeg запущен без консоли (`CREATE_NO_WINDOW`).
pub(crate) fn forward_stderr(pipe: ChildStderr) -> Option<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("wincap-ffmpeg-stderr".into())
        .spawn(move || {
            for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                let line = line.trim_end();
                if !line.is_empty() {
                    let _ = writeln!(io::stderr(), "ffmpeg: {line}");
                }
            }
        })
        .ok()
}

impl Encoder {
    pub fn start(ffmpeg: &Path, o: &EncodeOptions) -> Result<Encoder, EncodeError> {
        let mut child = Command::new(ffmpeg)
            .args(build_args(o))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|err| EncodeError::Spawn {
                ffmpeg: ffmpeg.to_path_buf(),
                err,
            })?;
        let stdin = child.stdin.take();
        let stderr = child.stderr.take().and_then(forward_stderr);
        Ok(Encoder {
            child: Some(child),
            stdin,
            stderr,
            frame_len: o.width as usize * o.height as usize * 4,
        })
    }

    /// Дождаться (не дольше 2 с), пока все сообщения ffmpeg напечатаны: после выхода ffmpeg
    /// труба закрывается. Если трубу держит кто-то ещё (дочерний процесс ffmpeg), поток
    /// просто остаётся работать в фоне.
    fn join_stderr(&mut self) {
        if let Some(t) = self.stderr.take() {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !t.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            if t.is_finished() {
                let _ = t.join();
            }
        }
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
        stdin.write_all(bgra).map_err(|e| match e.kind() {
            // ffmpeg вышел (ошибка кодека, вывода и т. п.): дело не в трубе, а в нём самом.
            io::ErrorKind::BrokenPipe => EncodeError::FfmpegExited,
            _ => EncodeError::Pipe(e),
        })
    }

    pub fn finish(mut self) -> Result<(), EncodeError> {
        drop(self.stdin.take());
        let Some(mut child) = self.child.take() else {
            return Ok(());
        };
        let status = child.wait().map_err(EncodeError::Pipe)?;
        self.join_stderr();
        if status.success() {
            Ok(())
        } else {
            Err(EncodeError::FfmpegFailed(status.code().unwrap_or(-1)))
        }
    }
}

impl Drop for Encoder {
    /// Если `finish` не вызывался: закрыть stdin, дать ffmpeg дописать файл, затем убить.
    fn drop(&mut self) {
        drop(self.stdin.take());
        let Some(mut child) = self.child.take() else {
            return;
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
            }
        }
        self.join_stderr();
    }
}
