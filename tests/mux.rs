use std::path::{Path, PathBuf};
use std::process::Command;
use wincap::encode::find_ffmpeg;
use wincap::mux::{build_mux_args, mux, temp_paths};

fn s(v: &[String]) -> Vec<&str> {
    v.iter().map(String::as_str).collect()
}

fn pos(args: &[String], needle: &str) -> usize {
    args.iter()
        .position(|a| a == needle)
        .unwrap_or_else(|| panic!("нет {needle} в {args:?}"))
}

#[test]
fn args_use_itsoffset_for_late_audio() {
    let a = build_mux_args(
        Path::new("v.mp4"),
        Path::new("a.wav"),
        0.5,
        Path::new("o.mp4"),
    );
    let i = pos(&a, "-itsoffset");
    assert_eq!(a[i + 1], "0.500");
    // смещение стоит прямо перед аудиовходом (вторым -i)
    assert_eq!(a[i + 2], "-i");
    assert_eq!(a[i + 3], "a.wav");
    assert!(!a.contains(&"-ss".to_string()));
}

#[test]
fn args_trim_start_for_early_audio() {
    let a = build_mux_args(
        Path::new("v.mp4"),
        Path::new("a.wav"),
        -1.25,
        Path::new("o.mp4"),
    );
    let i = pos(&a, "-ss");
    assert_eq!(a[i + 1], "1.250");
    assert_eq!(a[i + 2], "-i");
    assert_eq!(a[i + 3], "a.wav");
    assert!(!a.contains(&"-itsoffset".to_string()));
}

#[test]
fn zero_offset_has_no_offset_flag() {
    let a = build_mux_args(
        Path::new("v.mp4"),
        Path::new("a.wav"),
        0.0,
        Path::new("o.mp4"),
    );
    assert!(!a.contains(&"-itsoffset".to_string()));
    assert!(!a.contains(&"-ss".to_string()));
}

#[test]
fn args_map_and_codecs() {
    let a = build_mux_args(
        Path::new("v.mp4"),
        Path::new("a.wav"),
        0.0,
        Path::new("o.mp4"),
    );
    assert_eq!(
        s(&a),
        [
            "-loglevel",
            "error",
            "-i",
            "v.mp4",
            "-i",
            "a.wav",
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
            "o.mp4"
        ]
    );
}

#[test]
fn temp_paths_unicode_and_spaces() {
    let (v, a) = temp_paths(Path::new(r"D:\a b\запись.mkv"));
    assert_eq!(v, PathBuf::from(r"D:\a b\запись.mkv.video.tmp.mp4"));
    assert_eq!(a, PathBuf::from(r"D:\a b\запись.mkv.audio.tmp.wav"));
}

// ---- реальные файлы ----

struct Dir(PathBuf);
impl Dir {
    fn new(name: &str) -> Dir {
        let d = std::env::temp_dir().join(format!("wincap-mux-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn tools() -> Option<(PathBuf, PathBuf)> {
    let ffmpeg = match find_ffmpeg() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("пропуск: ffmpeg не найден ({e})");
            return None;
        }
    };
    let probe = ffmpeg.with_file_name("ffprobe.exe");
    if probe.is_file() {
        return Some((ffmpeg, probe));
    }
    if Command::new("ffprobe").arg("-version").output().is_ok() {
        return Some((ffmpeg, PathBuf::from("ffprobe")));
    }
    eprintln!("пропуск: ffprobe не найден");
    None
}

fn run(ffmpeg: &Path, args: &[&str]) {
    let st = Command::new(ffmpeg)
        .args(["-loglevel", "error", "-y"])
        .args(args)
        .status()
        .unwrap();
    assert!(st.success(), "ffmpeg {args:?}");
}

fn make_video(ffmpeg: &Path, path: &Path, secs: u32) {
    run(
        ffmpeg,
        &[
            "-f",
            "lavfi",
            "-i",
            &format!("testsrc=duration={secs}:size=320x240:rate=30"),
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            path.to_str().unwrap(),
        ],
    );
}

fn make_wav(ffmpeg: &Path, path: &Path, secs: u32) {
    run(
        ffmpeg,
        &[
            "-f",
            "lavfi",
            "-i",
            &format!("sine=frequency=440:duration={secs}:sample_rate=48000"),
            "-c:a",
            "pcm_f32le",
            "-ar",
            "48000",
            "-ac",
            "2",
            path.to_str().unwrap(),
        ],
    );
}

/// `ffprobe -show_entries stream=codec_type,codec_name,start_time,duration:format=duration`
/// -> строки `ключ=значение` (по потокам и формату).
fn probe(ffprobe: &Path, file: &Path) -> String {
    let out = Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type,codec_name,start_time:format=duration",
            "-of",
            "default=nw=1",
        ])
        .arg(file)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn field(info: &str, key: &str) -> Vec<String> {
    info.lines()
        .filter_map(|l| l.strip_prefix(&format!("{key}=")))
        .map(str::to_string)
        .collect()
}

fn duration(info: &str) -> f64 {
    field(info, "duration")[0].parse().unwrap()
}

/// start_time аудиопотока (второй поток) в секундах.
fn audio_start(info: &str) -> f64 {
    field(info, "start_time")[1].parse().unwrap()
}

fn check_streams(info: &str) {
    assert_eq!(field(info, "codec_type").len(), 2, "{info}");
    assert_eq!(field(info, "codec_name"), ["h264", "aac"], "{info}");
}

#[test]
fn mux_real_files() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let d = Dir::new("real");
    let (v, a, o) = (d.0.join("v.mp4"), d.0.join("a.wav"), d.0.join("o.mp4"));
    make_video(&ffmpeg, &v, 2);
    make_wav(&ffmpeg, &a, 2);
    mux(&ffmpeg, &v, &a, 0.0, &o).unwrap();
    let info = probe(&ffprobe, &o);
    check_streams(&info);
    assert!((duration(&info) - 2.0).abs() < 0.2, "{info}");
}

#[test]
fn mux_short_audio_is_padded() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let d = Dir::new("short");
    let (v, a, o) = (d.0.join("v.mp4"), d.0.join("a.wav"), d.0.join("o.mp4"));
    make_video(&ffmpeg, &v, 3);
    make_wav(&ffmpeg, &a, 1);
    mux(&ffmpeg, &v, &a, 0.0, &o).unwrap();
    let info = probe(&ffprobe, &o);
    check_streams(&info);
    assert!((duration(&info) - 3.0).abs() < 0.2, "{info}");
}

#[test]
fn mux_long_audio_is_trimmed() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let d = Dir::new("long");
    let (v, a, o) = (d.0.join("v.mp4"), d.0.join("a.wav"), d.0.join("o.mp4"));
    make_video(&ffmpeg, &v, 2);
    make_wav(&ffmpeg, &a, 5);
    mux(&ffmpeg, &v, &a, 0.0, &o).unwrap();
    let info = probe(&ffprobe, &o);
    check_streams(&info);
    assert!((duration(&info) - 2.0).abs() < 0.2, "{info}");
}

#[test]
fn mux_late_audio_is_delayed_and_early_audio_is_trimmed() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let d = Dir::new("offset");
    let (v, a) = (d.0.join("v.mp4"), d.0.join("a.wav"));
    make_video(&ffmpeg, &v, 3);
    make_wav(&ffmpeg, &a, 3);

    // звук начался позже на 1 с: первая секунда тишина, длительность = видео
    let late = d.0.join("late.mp4");
    mux(&ffmpeg, &v, &a, 1.0, &late).unwrap();
    let info = probe(&ffprobe, &late);
    check_streams(&info);
    assert!((duration(&info) - 3.0).abs() < 0.2, "{info}");
    // звук реально сдвинут: аудиопоток начинается примерно на 1 с позже видео
    let start = audio_start(&info);
    assert!(
        (start - 1.0).abs() < 0.1,
        "start_time звука {start}: {info}"
    );

    // звук начался раньше на 1 с: он сразу слышен, длительность = видео
    let early = d.0.join("early.mp4");
    mux(&ffmpeg, &v, &a, -1.0, &early).unwrap();
    let info = probe(&ffprobe, &early);
    check_streams(&info);
    assert!((duration(&info) - 3.0).abs() < 0.2, "{info}");
    let start = audio_start(&info);
    assert!(start.abs() < 0.1, "start_time звука {start}: {info}");
}

#[test]
fn mux_paths_with_spaces_and_cyrillic() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let d = Dir::new("пути с пробелами");
    let out = d.0.join("моя запись.mkv");
    let (tv, ta) = temp_paths(&out);
    make_video(&ffmpeg, &tv, 1);
    make_wav(&ffmpeg, &ta, 1);
    mux(&ffmpeg, &tv, &ta, 0.0, &out).unwrap();
    let info = probe(&ffprobe, &out);
    check_streams(&info);
}

#[test]
fn mux_failure_reports_code() {
    let Some((ffmpeg, _)) = tools() else {
        return;
    };
    let d = Dir::new("fail");
    let err = mux(
        &ffmpeg,
        &d.0.join("нет.mp4"),
        &d.0.join("нет.wav"),
        0.0,
        &d.0.join("o.mp4"),
    )
    .unwrap_err();
    assert!(matches!(err, wincap::mux::MuxError::Failed(c) if c != 0));
    assert!(err.to_string().contains("ffmpeg"));
}

#[test]
fn mux_spawn_error_is_reported() {
    let err = mux(
        Path::new(r"C:\нет\ffmpeg.exe"),
        Path::new("v.mp4"),
        Path::new("a.wav"),
        0.0,
        Path::new("o.mp4"),
    )
    .unwrap_err();
    assert!(matches!(err, wincap::mux::MuxError::Spawn { .. }));
    assert!(err.to_string().contains("не удалось запустить"));
}
