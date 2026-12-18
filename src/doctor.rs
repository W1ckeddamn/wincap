//! `wincap doctor`: проверка окружения без записи.
//!
//! Каждая проверка — чистая функция от уже собранных данных (путь ffmpeg, сборка Windows,
//! исход пробного кодирования), поэтому её можно проверить тестами без окружения. Настоящий
//! опрос системы делает только [`run`].

use std::io::{Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::audio::MIN_PROCESS_AUDIO_BUILD;
use crate::capture::MIN_BORDERLESS_BUILD;
use crate::encode::{
    CODEC_AUTO, DEFAULT_CODEC, DEFAULT_CRF, DEFAULT_FPS, EncodeError, EncodeOptions, FfmpegSource,
    build_args, locate_ffmpeg,
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// Сколько ждать ffmpeg в одной проверке; дольше — процесс убивается.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// Сторона пробного кадра.
const PROBE_SIZE: u32 = 256;
/// Минимальная сборка Windows с Windows Graphics Capture для окон (Windows 10 1903).
const MIN_WGC_BUILD: u32 = 18362;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Ok,
    Warn,
    Fail,
    Skip,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub name: &'static str,
    pub status: Status,
    pub detail: String,
    /// Что сделать; печатается следующей строкой с отступом, если проверка не прошла.
    pub hint: Option<String>,
}

/// Результат проверок как JSON (`doctor --json`): `ok` — нет ни одного FAIL (то же, что код
/// выхода 0), `checks` — по объекту на проверку, `hint` — `null`, если подсказки нет.
pub fn checks_json(checks: &[Check]) -> String {
    let status = |s: Status| match s {
        Status::Ok => "ok",
        Status::Warn => "warn",
        Status::Fail => "fail",
        Status::Skip => "skip",
    };
    serde_json::json!({
        "ok": !checks.iter().any(|c| c.status == Status::Fail),
        "checks": checks.iter().map(|c| serde_json::json!({
            "name": c.name,
            "status": status(c.status),
            "detail": c.detail,
            "hint": c.hint,
        })).collect::<Vec<_>>(),
    })
    .to_string()
}

/// Отступ строки с подсказкой: под текстом проверки, после метки `[ OK ] `.
const HINT_INDENT: &str = "       ";

/// Строка проверки, например `[ OK ] ffmpeg: …`; подсказка — на следующей строке с отступом.
pub fn render(c: &Check) -> String {
    let tag = match c.status {
        Status::Ok => "[ OK ]",
        Status::Warn => "[WARN]",
        Status::Fail => "[FAIL]",
        Status::Skip => "[SKIP]",
    };
    let mut s = format!("{tag} {}: {}", c.name, c.detail);
    if c.status != Status::Ok
        && let Some(h) = &c.hint
    {
        s.push('\n');
        s.push_str(HINT_INDENT);
        s.push_str(h);
    }
    s
}

/// Код выхода и итоговая строка: 1, если есть хоть один FAIL; WARN и SKIP не проваливают.
pub fn summarize(checks: &[Check]) -> (u8, String) {
    let count = |s: Status| checks.iter().filter(|c| c.status == s).count();
    let (fails, warns) = (count(Status::Fail), count(Status::Warn));
    if fails > 0 {
        (1, format!("Итог: есть проблемы ({fails})"))
    } else if warns > 0 {
        (0, format!("Итог: есть предупреждения ({warns})"))
    } else {
        (0, "Итог: всё в порядке".into())
    }
}

/// Версия из первой строки `ffmpeg -version`: `ffmpeg version 8.0-essentials_build-… Copyright`
/// даёт `8.0-essentials_build-…`.
pub fn parse_ffmpeg_version(banner: &str) -> Option<String> {
    let first = banner.lines().next()?.trim();
    let rest = first.strip_prefix("ffmpeg version ")?;
    rest.split_whitespace().next().map(str::to_string)
}

fn source_label(s: FfmpegSource) -> &'static str {
    match s {
        FfmpegSource::Env => "из WINCAP_FFMPEG",
        FfmpegSource::ExeDir => "рядом с wincap.exe",
        FfmpegSource::Path => "из PATH",
    }
}

/// Найден ли ffmpeg и откуда; `version` — разобранная версия (None — неизвестна).
pub fn check_ffmpeg(
    found: &Result<(PathBuf, FfmpegSource), EncodeError>,
    version: Option<&str>,
) -> Check {
    let name = "ffmpeg";
    match found {
        Ok((path, source)) => Check {
            name,
            status: Status::Ok,
            detail: format!(
                "{} ({}), {}",
                path.display(),
                source_label(*source),
                match version {
                    Some(v) => format!("версия {v}"),
                    None => "версия неизвестна".into(),
                }
            ),
            hint: None,
        },
        Err(EncodeError::FfmpegEnvMissing(path)) => Check {
            name,
            status: Status::Fail,
            detail: format!(
                "WINCAP_FFMPEG указывает на «{}», но такого файла нет",
                path.display()
            ),
            hint: Some("исправьте путь в WINCAP_FFMPEG или удалите переменную".into()),
        },
        Err(_) => Check {
            name,
            status: Status::Fail,
            detail: "не найден ни по WINCAP_FFMPEG, ни рядом с wincap.exe, ни в PATH".into(),
            hint: Some(
                "скачайте ffmpeg (например, сборку с gyan.dev) и положите ffmpeg.exe рядом с \
                 wincap.exe, добавьте его каталог в PATH или укажите путь в WINCAP_FFMPEG"
                    .into(),
            ),
        },
    }
}

/// Windows Graphics Capture: результат `GraphicsCaptureSession::IsSupported()`.
pub fn check_wgc(supported: Result<bool, String>) -> Check {
    let name = "Windows Graphics Capture";
    let hint = Some(format!(
        "нужна Windows 10 1903 (сборка {MIN_WGC_BUILD}) или новее с включённым рабочим столом"
    ));
    match supported {
        Ok(true) => Check {
            name,
            status: Status::Ok,
            detail: "доступен".into(),
            hint: None,
        },
        Ok(false) => Check {
            name,
            status: Status::Fail,
            detail: "не поддерживается в этой системе".into(),
            hint,
        },
        Err(e) => Check {
            name,
            status: Status::Fail,
            detail: format!("не удалось проверить: {e}"),
            hint,
        },
    }
}

/// Возможность, которой нужна сборка Windows не ниже `min`: OK или WARN.
fn check_build(
    name: &'static str,
    build: Option<u32>,
    min: u32,
    ok: &str,
    warn: &str,
    hint: &str,
) -> Check {
    match build {
        Some(b) if b >= min => Check {
            name,
            status: Status::Ok,
            detail: format!("{ok} (сборка {b})"),
            hint: None,
        },
        Some(b) => Check {
            name,
            status: Status::Warn,
            detail: format!("{warn} (сборка {b})"),
            hint: Some(hint.into()),
        },
        None => Check {
            name,
            status: Status::Warn,
            detail: "не удалось определить сборку Windows".into(),
            hint: Some(hint.into()),
        },
    }
}

/// Скрытие жёлтой рамки захвата: Windows 11.
pub fn check_border(build: Option<u32>) -> Check {
    check_build(
        "рамка захвата",
        build,
        MIN_BORDERLESS_BUILD,
        "скрывается",
        "рамка захвата останется (нужна Windows 11)",
        "запись работает, но вокруг окна будет жёлтая рамка",
    )
}

/// Звук приложения (`--audio`): process loopback, Windows 11 / сборка 20348+.
pub fn check_audio(build: Option<u32>) -> Check {
    check_build(
        "звук (--audio)",
        build,
        MIN_PROCESS_AUDIO_BUILD,
        "доступен",
        &format!("--audio не будет работать: нужна Windows 11 (сборка {MIN_PROCESS_AUDIO_BUILD}+)"),
        "запись картинки без --audio работает",
    )
}

/// Исход пробного запуска ffmpeg.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Probe {
    /// Код выхода (None — неизвестен), stdout и stderr.
    Exited {
        code: Option<i32>,
        stdout: String,
        stderr: String,
    },
    /// ffmpeg не завершился за [`PROBE_TIMEOUT`] и убит.
    TimedOut,
    /// ffmpeg не запустился.
    Spawn(String),
}

/// Первая содержательная строка stderr ffmpeg (без пустых строк).
pub fn first_error_line(stderr: &str) -> Option<&str> {
    stderr.lines().map(str::trim).find(|l| !l.is_empty())
}

/// Подсказка к кодеку, который не заработал.
pub fn codec_hint(codec: &str) -> String {
    let c = codec.to_ascii_lowercase();
    let hw = if c.contains("nvenc") {
        Some("нужна видеокарта NVIDIA с актуальным драйвером")
    } else if c.contains("qsv") {
        Some("нужна графика Intel с Quick Sync и актуальным драйвером")
    } else if c.contains("amf") {
        Some("нужна видеокарта AMD с актуальным драйвером")
    } else {
        None
    };
    match hw {
        Some(h) => format!("{h}; другой кодек: --codec libx264"),
        None => "список кодеков этой сборки ffmpeg: ffmpeg -hide_banner -encoders".into(),
    }
}

/// Кодек: `probe` — исход кодирования одного кадра (None — ffmpeg не найден, проверка пропущена).
pub fn check_codec(codec: &str, probe: Option<&Probe>) -> Check {
    let name = "кодек";
    let fail = |detail: String| Check {
        name,
        status: Status::Fail,
        detail,
        hint: Some(codec_hint(codec)),
    };
    match probe {
        None => Check {
            name,
            status: Status::Skip,
            detail: format!("{codec} — не проверен, ffmpeg не найден"),
            hint: None,
        },
        Some(Probe::Exited { code: Some(0), .. }) => Check {
            name,
            status: Status::Ok,
            detail: format!("{codec} кодирует"),
            hint: None,
        },
        Some(Probe::Exited { code, stderr, .. }) => fail(match first_error_line(stderr) {
            Some(line) => format!("{codec} — {line}"),
            None => match code {
                Some(c) => format!("{codec} — ffmpeg завершился с кодом {c}"),
                None => format!("{codec} — ffmpeg завершился с ошибкой"),
            },
        }),
        Some(Probe::TimedOut) => fail(format!(
            "{codec} — ffmpeg не закончил за {} с",
            PROBE_TIMEOUT.as_secs()
        )),
        Some(Probe::Spawn(e)) => fail(format!("{codec} — не удалось запустить ffmpeg: {e}")),
    }
}

/// Запускает ffmpeg, подаёт `input` на stdin и ждёт не дольше `timeout`; дольше — убивает.
/// stdin, stdout и stderr обслуживают отдельные потоки, поэтому ffmpeg не может заблокироваться
/// на трубе, а зависший ffmpeg не задерживает нас дольше таймаута.
fn run_ffmpeg(
    ffmpeg: &Path,
    args: &[std::ffi::OsString],
    input: Vec<u8>,
    timeout: Duration,
) -> Probe {
    let mut child = match Command::new(ffmpeg)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
    {
        Ok(c) => c,
        Err(e) => return Probe::Spawn(e.to_string()),
    };
    if let Some(mut stdin) = child.stdin.take() {
        // Ошибка записи (ffmpeg вышел раньше) видна по коду выхода и stderr.
        std::thread::spawn(move || {
            let _ = stdin.write_all(&input);
        });
    }
    let reader = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut p) = pipe {
                let _ = p.read_to_end(&mut buf);
            }
            String::from_utf8_lossy(&buf).into_owned()
        })
    };
    let out = reader(
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let err = reader(
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => break None,
        }
    };
    let Some(status) = status else {
        let _ = child.kill();
        let _ = child.wait();
        // Потоки чтения закончатся сами, когда трубы закроются; их не ждём.
        return Probe::TimedOut;
    };
    Probe::Exited {
        code: status.code(),
        stdout: out.join().unwrap_or_default(),
        stderr: err.join().unwrap_or_default(),
    }
}

/// Временный файл пробного кодирования; удаляется при выходе из области видимости.
struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn unique_temp_mp4() -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!("wincap-doctor-{}-{nanos}.mp4", std::process::id()))
}

/// Аппаратные кодеки, которые `--codec auto` пробует по порядку, прежде чем взять `libx264`.
pub const AUTO_CANDIDATES: [&str; 3] = ["h264_nvenc", "h264_qsv", "h264_amf"];

/// Есть ли кодировщик `name` в выводе `ffmpeg -encoders` (имя — второе слово строки).
pub fn encoder_listed(listing: &str, name: &str) -> bool {
    listing
        .lines()
        .any(|l| l.split_whitespace().nth(1) == Some(name))
}

/// Первый из [`AUTO_CANDIDATES`], который есть в `listing` и реально кодирует (`works`), иначе
/// кодек по умолчанию.
pub fn choose_codec(listing: &str, mut works: impl FnMut(&str) -> bool) -> &'static str {
    AUTO_CANDIDATES
        .into_iter()
        .find(|c| encoder_listed(listing, c) && works(c))
        .unwrap_or(DEFAULT_CODEC)
}

/// Кодек для записи: `requested`, а для `auto` — первый рабочий аппаратный или `libx264`.
/// «Рабочий» — кодирует один пробный кадр (наличие в списке не значит, что есть видеокарта).
pub fn resolve_codec(ffmpeg: &Path, requested: &str) -> String {
    if requested != CODEC_AUTO {
        return requested.to_string();
    }
    let listing = match run_ffmpeg(
        ffmpeg,
        &["-hide_banner".into(), "-encoders".into()],
        Vec::new(),
        PROBE_TIMEOUT,
    ) {
        Probe::Exited { stdout, .. } => stdout,
        _ => String::new(),
    };
    choose_codec(&listing, |c| {
        matches!(probe_codec(ffmpeg, c), Probe::Exited { code: Some(0), .. })
    })
    .to_string()
}

/// Кодирует один синтетический кадр так же, как `record`: те же аргументы `build_args`.
fn probe_codec(ffmpeg: &Path, codec: &str) -> Probe {
    let tmp = TempFile(unique_temp_mp4());
    let opts = EncodeOptions {
        width: PROBE_SIZE,
        height: PROBE_SIZE,
        fps: DEFAULT_FPS,
        crf: DEFAULT_CRF,
        codec: codec.into(),
        output: tmp.0.clone(),
        vfr: false,
        preset: crate::encode::default_preset(codec).map(String::from),
        fragmented: true,
        scale: 1.0,
    };
    let frame = vec![0x80u8; (PROBE_SIZE * PROBE_SIZE * 4) as usize];
    run_ffmpeg(ffmpeg, &build_args(&opts), frame, PROBE_TIMEOUT)
}

/// Сборка Windows по `RtlGetVersion` (не зависит от манифеста совместимости).
pub fn windows_build() -> Option<u32> {
    use ::windows::Wdk::System::SystemServices::RtlGetVersion;
    use ::windows::Win32::System::SystemInformation::OSVERSIONINFOW;
    let mut info = OSVERSIONINFOW {
        dwOSVersionInfoSize: std::mem::size_of::<OSVERSIONINFOW>() as u32,
        ..Default::default()
    };
    // SAFETY: указатель на заполненную по размеру структуру, живущую до конца вызова.
    let status = unsafe { RtlGetVersion(&mut info) };
    status.is_ok().then_some(info.dwBuildNumber)
}

/// Desktop Duplication (`--capture dxgi`): результат открытия дублирования основного монитора.
/// Не критично, поэтому проблема — предупреждение: режим по умолчанию (`wgc`) от него не зависит.
pub fn check_dxgi(opened: Result<(), String>) -> Check {
    let name = "захват монитора (--capture dxgi)";
    match opened {
        Ok(()) => Check {
            name,
            status: Status::Ok,
            detail: "доступен".into(),
            hint: None,
        },
        Err(e) => Check {
            name,
            status: Status::Warn,
            detail: format!("недоступен: {e}"),
            hint: Some(
                "режим dxgi не заработает (так бывает в удалённом сеансе или на экране \
                 блокировки); используйте --capture wgc или gdi"
                    .into(),
            ),
        },
    }
}

fn wgc_supported() -> Result<bool, String> {
    ::windows::Graphics::Capture::GraphicsCaptureSession::IsSupported().map_err(|e| e.to_string())
}

/// Все проверки по порядку: ffmpeg, WGC, dxgi, рамка, кодек, звук.
pub fn run(codec: &str) -> Vec<Check> {
    let found = locate_ffmpeg();
    let version = found.as_ref().ok().and_then(|(path, _)| {
        match run_ffmpeg(path, &["-version".into()], Vec::new(), PROBE_TIMEOUT) {
            Probe::Exited { stdout, .. } => parse_ffmpeg_version(&stdout),
            _ => None,
        }
    });
    let build = windows_build();
    // `auto`: показать, какой кодек выбран, и проверить именно его.
    let chosen = found
        .as_ref()
        .ok()
        .map(|(path, _)| resolve_codec(path, codec));
    let shown = chosen.as_deref().unwrap_or(codec);
    let probe = found
        .as_ref()
        .ok()
        .map(|(path, _)| probe_codec(path, shown));
    let mut codec_check = check_codec(shown, probe.as_ref());
    if codec == CODEC_AUTO && chosen.is_some() {
        codec_check.detail = format!("auto → {}", codec_check.detail);
    }
    vec![
        check_ffmpeg(&found, version.as_deref()),
        check_wgc(wgc_supported()),
        check_dxgi(crate::backend_dxgi::probe_primary()),
        check_border(build),
        codec_check,
        check_audio(build),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dxgi_check_is_a_warning_not_a_failure() {
        let ok = check_dxgi(Ok(()));
        assert_eq!(ok.status, Status::Ok);
        let bad = check_dxgi(Err("нет доступа".into()));
        assert_eq!(bad.status, Status::Warn);
        assert!(bad.detail.contains("нет доступа"));
        assert!(bad.hint.as_deref().unwrap().contains("--capture wgc"));
    }

    fn check(status: Status) -> Check {
        Check {
            name: "x",
            status,
            detail: "d".into(),
            hint: Some("h".into()),
        }
    }

    #[test]
    fn render_tags_and_hint_line() {
        let mut ok = check(Status::Ok);
        assert_eq!(render(&ok), "[ OK ] x: d");
        ok.hint = None;
        assert_eq!(render(&ok), "[ OK ] x: d");
        assert_eq!(render(&check(Status::Warn)), "[WARN] x: d\n       h");
        assert_eq!(render(&check(Status::Fail)), "[FAIL] x: d\n       h");
        let mut skip = check(Status::Skip);
        skip.hint = None;
        assert_eq!(render(&skip), "[SKIP] x: d");
    }

    #[test]
    fn summarize_counts_fails_then_warns() {
        use Status::*;
        let s = |v: &[Status]| summarize(&v.iter().map(|&st| check(st)).collect::<Vec<_>>());
        assert_eq!(s(&[Ok, Ok]), (0, "Итог: всё в порядке".into()));
        assert_eq!(s(&[]), (0, "Итог: всё в порядке".into()));
        assert_eq!(s(&[Ok, Skip]), (0, "Итог: всё в порядке".into()));
        assert_eq!(
            s(&[Ok, Warn, Warn]),
            (0, "Итог: есть предупреждения (2)".into())
        );
        assert_eq!(s(&[Warn, Fail]), (1, "Итог: есть проблемы (1)".into()));
        assert_eq!(
            s(&[Fail, Fail, Skip]),
            (1, "Итог: есть проблемы (2)".into())
        );
    }

    #[test]
    fn parses_real_ffmpeg_banners() {
        assert_eq!(
            parse_ffmpeg_version(
                "ffmpeg version 8.0-essentials_build-www.gyan.dev Copyright (c) 2000-2025 the FFmpeg developers\nbuilt with gcc"
            )
            .as_deref(),
            Some("8.0-essentials_build-www.gyan.dev")
        );
        assert_eq!(
            parse_ffmpeg_version("ffmpeg version N-117000-g1234abcd Copyright (c) 2000-2024")
                .as_deref(),
            Some("N-117000-g1234abcd")
        );
        assert_eq!(
            parse_ffmpeg_version("ffmpeg version 7.1\r\n").as_deref(),
            Some("7.1")
        );
    }

    #[test]
    fn version_garbage_is_none() {
        for s in [
            "",
            "\n",
            "hello",
            "ffprobe version 8.0",
            "ffmpeg version ",
            "ffmpeg",
        ] {
            assert_eq!(parse_ffmpeg_version(s), None, "{s:?}");
        }
    }

    #[test]
    fn ffmpeg_found_names_source_and_version() {
        let p = PathBuf::from(r"C:\ff\ffmpeg.exe");
        let c = check_ffmpeg(&Ok((p.clone(), FfmpegSource::Env)), Some("8.0"));
        assert_eq!(c.status, Status::Ok);
        assert_eq!(c.detail, r"C:\ff\ffmpeg.exe (из WINCAP_FFMPEG), версия 8.0");
        let c = check_ffmpeg(&Ok((p.clone(), FfmpegSource::ExeDir)), None);
        assert_eq!(
            c.detail,
            r"C:\ff\ffmpeg.exe (рядом с wincap.exe), версия неизвестна"
        );
        let c = check_ffmpeg(&Ok((p, FfmpegSource::Path)), Some("7.1"));
        assert!(c.detail.contains("(из PATH)"), "{}", c.detail);
    }

    #[test]
    fn ffmpeg_missing_fails_with_hint() {
        let c = check_ffmpeg(&Err(EncodeError::FfmpegNotFound), None);
        assert_eq!(c.status, Status::Fail);
        assert!(c.hint.as_deref().unwrap().contains("WINCAP_FFMPEG"));
        assert!(c.hint.as_deref().unwrap().contains("PATH"));

        let c = check_ffmpeg(
            &Err(EncodeError::FfmpegEnvMissing(PathBuf::from(
                r"C:\nope\ffmpeg.exe",
            ))),
            None,
        );
        assert_eq!(c.status, Status::Fail);
        assert!(c.detail.contains(r"«C:\nope\ffmpeg.exe»"), "{}", c.detail);
        assert!(c.detail.contains("WINCAP_FFMPEG"), "{}", c.detail);
    }

    #[test]
    fn wgc_check() {
        assert_eq!(check_wgc(Ok(true)).status, Status::Ok);
        let c = check_wgc(Ok(false));
        assert_eq!(c.status, Status::Fail);
        assert!(c.hint.unwrap().contains("1903"));
        let c = check_wgc(Err("класс не зарегистрирован".into()));
        assert_eq!(c.status, Status::Fail);
        assert!(c.detail.contains("класс не зарегистрирован"));
    }

    #[test]
    fn border_gate_is_windows_11() {
        assert_eq!(check_border(Some(22000)).status, Status::Ok);
        assert_eq!(check_border(Some(26200)).status, Status::Ok);
        let c = check_border(Some(19045));
        assert_eq!(c.status, Status::Warn);
        assert!(
            c.detail
                .contains("рамка захвата останется (нужна Windows 11)")
        );
        assert!(c.detail.contains("19045"));
        assert_eq!(check_border(None).status, Status::Warn);
    }

    #[test]
    fn audio_gate_uses_the_process_loopback_build() {
        assert_eq!(MIN_PROCESS_AUDIO_BUILD, 20348);
        assert_eq!(check_audio(Some(20348)).status, Status::Ok);
        let c = check_audio(Some(20347));
        assert_eq!(c.status, Status::Warn);
        assert!(
            c.detail
                .contains("--audio не будет работать: нужна Windows 11 (сборка 20348+)"),
            "{}",
            c.detail
        );
        assert_eq!(check_audio(None).status, Status::Warn);
    }

    #[test]
    fn codec_check_outcomes() {
        let c = check_codec("libx264", None);
        assert_eq!(c.status, Status::Skip);
        assert!(render(&c).starts_with("[SKIP] кодек: libx264 — "));

        let ok = Probe::Exited {
            code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
        };
        assert_eq!(check_codec("libx264", Some(&ok)).status, Status::Ok);

        let bad = Probe::Exited {
            code: Some(8),
            stdout: String::new(),
            stderr: "\n[vost#0:0 @ 0x1] Unknown encoder 'zzz'\nError selecting an encoder\n".into(),
        };
        let c = check_codec("zzz", Some(&bad));
        assert_eq!(c.status, Status::Fail);
        assert_eq!(c.detail, "zzz — [vost#0:0 @ 0x1] Unknown encoder 'zzz'");
        assert!(c.hint.unwrap().contains("-encoders"));

        let silent = Probe::Exited {
            code: Some(1),
            stdout: String::new(),
            stderr: "  \n".into(),
        };
        assert!(check_codec("zzz", Some(&silent)).detail.contains("кодом 1"));

        let c = check_codec("h264_nvenc", Some(&Probe::TimedOut));
        assert_eq!(c.status, Status::Fail);
        assert!(c.detail.contains("10 с"));
        assert!(c.hint.unwrap().contains("NVIDIA"));
        assert_eq!(
            check_codec("x", Some(&Probe::Spawn("нет доступа".into()))).status,
            Status::Fail
        );
    }

    #[test]
    fn codec_hints_name_the_hardware() {
        assert!(codec_hint("hevc_nvenc").contains("NVIDIA"));
        assert!(codec_hint("h264_qsv").contains("Intel"));
        assert!(codec_hint("h264_amf").contains("AMD"));
        assert!(codec_hint("libx265").contains("-encoders"));
    }

    #[test]
    fn first_error_line_skips_blank_lines() {
        assert_eq!(
            first_error_line("\n  \r\n bad thing \nmore"),
            Some("bad thing")
        );
        assert_eq!(first_error_line(" \n"), None);
    }
}
