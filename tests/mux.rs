use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use wincap::encode::find_ffmpeg;
use wincap::mux::{MuxError, build_mux_args, mux, temp_paths};

fn s(v: &[OsString]) -> Vec<&str> {
    v.iter().map(|a| a.to_str().unwrap()).collect()
}

fn pos(args: &[OsString], needle: &str) -> usize {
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
    // смещение стоит прямо перед аудиовходом (вторым -i) и его -ignore_length
    assert_eq!(
        s(&a[i + 2..i + 6]),
        ["-ignore_length", "1", "-i", "file:a.wav"]
    );
    assert!(!a.iter().any(|x| x == "-ss"));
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
    assert_eq!(
        s(&a[i + 2..i + 6]),
        ["-ignore_length", "1", "-i", "file:a.wav"]
    );
    assert!(!a.iter().any(|x| x == "-itsoffset"));
}

#[test]
fn zero_offset_has_no_offset_flag() {
    let a = build_mux_args(
        Path::new("v.mp4"),
        Path::new("a.wav"),
        0.0,
        Path::new("o.mp4"),
    );
    assert!(!a.iter().any(|x| x == "-itsoffset"));
    assert!(!a.iter().any(|x| x == "-ss"));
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
            "file:v.mp4",
            // длина data в заголовке WAV (u32) переполняется на ~3,1 ч: читать до конца файла
            "-ignore_length",
            "1",
            "-i",
            "file:a.wav",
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
            "file:o.mp4"
        ]
    );
}

#[test]
fn paths_go_to_ffmpeg_as_files() {
    // A name starting with '-' is not an option, a "x:" prefix is not a protocol.
    let a = build_mux_args(
        Path::new("-v.mp4"),
        Path::new(r"C:\з п\a.wav"),
        0.0,
        Path::new("-o.mp4"),
    );
    assert_eq!(a[3], "file:-v.mp4");
    assert!(a.iter().any(|x| x == r"file:C:\з п\a.wav"), "{a:?}");
    assert_eq!(a.last().unwrap(), "file:-o.mp4");
}

#[test]
fn temp_paths_edge_names() {
    let (v, a) = temp_paths(Path::new("x.mp4"));
    assert_eq!(v, PathBuf::from("x.mp4.video.tmp.mp4"));
    assert_eq!(a, PathBuf::from("x.mp4.audio.tmp.wav"));
    // An output that already looks like a temp name still gets distinct temps.
    let out = Path::new("a.video.tmp.mp4");
    let (v, a) = temp_paths(out);
    assert_eq!(v, PathBuf::from("a.video.tmp.mp4.video.tmp.mp4"));
    assert_eq!(a, PathBuf::from("a.video.tmp.mp4.audio.tmp.wav"));
    assert_ne!(v, out);
    // A trailing dot is kept as written (suffix appended to the full name).
    let (v, a) = temp_paths(Path::new(r"D:\out."));
    assert_eq!(v, PathBuf::from(r"D:\out..video.tmp.mp4"));
    assert_eq!(a, PathBuf::from(r"D:\out..audio.tmp.wav"));
}

#[test]
fn output_equal_to_an_input_is_refused() {
    // No ffmpeg needed: refused before anything is started.
    let ffmpeg = Path::new(r"C:\нет\ffmpeg.exe");
    let (v, a) = (Path::new("v.mp4"), Path::new("a.wav"));
    let err = mux(ffmpeg, v, a, 0.0, v).unwrap_err();
    assert!(matches!(err, MuxError::SameFile(_)), "{err:?}");
    assert!(err.to_string().contains("совпадает"), "{err}");
    assert!(matches!(
        mux(ffmpeg, v, a, 0.0, a),
        Err(MuxError::SameFile(_))
    ));
    // The same existing file spelled differently is caught too.
    let d = Dir::new("same");
    let video = d.0.join("v.mp4");
    std::fs::write(&video, b"VIDEO").unwrap();
    let other_spelling = d.0.join(".").join("V.MP4");
    assert!(matches!(
        mux(ffmpeg, &video, a, 0.0, &other_spelling),
        Err(MuxError::SameFile(_))
    ));
    assert_eq!(std::fs::read(&video).unwrap(), b"VIDEO");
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
            eprintln!("SKIPPED: ffmpeg не найден ({e})");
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
    eprintln!("SKIPPED: ffprobe не найден");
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
    assert!(
        out.status.success(),
        "ffprobe упал на {}: {}",
        file.display(),
        String::from_utf8_lossy(&out.stderr)
    );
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

/// WAV: `silence` секунд тишины, затем `tone` секунд синуса (f32 stereo 48000).
fn make_marker_wav(ffmpeg: &Path, path: &Path, silence: u32, tone: u32) {
    let graph = format!(
        "anullsrc=r=48000:cl=stereo,atrim=duration={silence}[s];\
         sine=frequency=440:duration={tone}:sample_rate=48000,aformat=channel_layouts=stereo[t];\
         [s][t]concat=n=2:v=0:a=1,aformat=sample_fmts=flt[out]"
    );
    run(
        ffmpeg,
        &[
            "-filter_complex",
            &graph,
            "-map",
            "[out]",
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

/// Моно-сэмплы аудиодорожки файла (f32, 48000), как их отдаёт декодер, без дополнения
/// ведущей паузы: момент первого сэмпла = `start_time` потока.
fn decode_audio(ffmpeg: &Path, file: &Path) -> Vec<f32> {
    decode(ffmpeg, file, &[])
}

/// То же, но с t=0 файла: пауза до `start_time` дорожки заполнена декодером тишиной
/// (`aresample=async=1:first_pts=0`), поэтому сэмпл i — это момент i/48000 выхода.
fn decode_audio_from_zero(ffmpeg: &Path, file: &Path) -> Vec<f32> {
    decode(ffmpeg, file, &["-af", "aresample=async=1:first_pts=0"])
}

fn decode(ffmpeg: &Path, file: &Path, filter: &[&str]) -> Vec<f32> {
    let out = Command::new(ffmpeg)
        .args(["-v", "error", "-i"])
        .arg(file)
        .arg("-vn")
        .args(filter)
        .args(["-ac", "1", "-ar", "48000", "-f", "f32le", "-"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "ffmpeg не декодировал звук {}: {}",
        file.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| f32::from_le_bytes(*c))
        .collect()
}

/// RMS на отрезке [from, to) секунд выхода; сэмплы вне дорожки считаются тишиной.
fn rms(samples: &[f32], t0: f64, from: f64, to: f64) -> f64 {
    let (mut sum, mut n) = (0.0f64, 0usize);
    let mut t = from;
    while t < to {
        let i = ((t - t0) * 48000.0).round();
        let v = if i >= 0.0 && (i as usize) < samples.len() {
            samples[i as usize] as f64
        } else {
            0.0
        };
        sum += v * v;
        n += 1;
        t += 1.0 / 48000.0;
    }
    (sum / n as f64).sqrt()
}

const TONE: f64 = 0.02; // у синуса sine RMS около 0.088
const SILENT: f64 = 0.005;

#[test]
fn mux_late_audio_is_delayed_by_content() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let d = Dir::new("late");
    let (v, a, o) = (d.0.join("v.mp4"), d.0.join("a.wav"), d.0.join("late.mp4"));
    make_video(&ffmpeg, &v, 3);
    make_wav(&ffmpeg, &a, 3); // тон с t=0
    // звук начался позже на 1 с
    mux(&ffmpeg, &v, &a, 1.0, &o).unwrap();
    let info = probe(&ffprobe, &o);
    check_streams(&info);
    assert!((duration(&info) - 3.0).abs() < 0.2, "{info}");
    let t0 = audio_start(&info);
    assert!((t0 - 1.0).abs() < 0.1, "start_time звука {t0}: {info}");
    // Вход звучит с самого начала: та же проверка тишины на нём не проходит, значит она
    // различает сдвинутый звук и несдвинутый.
    let input_head = rms(&decode_audio(&ffmpeg, &a), 0.0, 0.0, 0.75);
    assert!(input_head > TONE, "вход звучит с t=0: {input_head}");
    // Декодированный с t=0 выход (пауза заполнена реальными сэмплами, а не считается тишиной
    // по определению): первые 0.75 с тихие, после смещения тон.
    let s = decode_audio_from_zero(&ffmpeg, &o);
    let head = rms(&s, 0.0, 0.0, 0.75);
    let tail = rms(&s, 0.0, 1.3, 2.7);
    assert!(head < SILENT, "первые 0.75 с должны быть тишиной: {head}");
    assert!(tail > TONE, "после смещения должен быть тон: {tail}");
}

#[test]
fn mux_early_audio_is_trimmed_by_content() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let d = Dir::new("early");
    let (v, a, o) = (d.0.join("v.mp4"), d.0.join("a.wav"), d.0.join("early.mp4"));
    make_video(&ffmpeg, &v, 3);
    make_marker_wav(&ffmpeg, &a, 1, 2); // 1 с тишины, потом 2 с тона
    // звук начался раньше на 1 с: тишина должна быть срезана, тон слышен с t=0
    mux(&ffmpeg, &v, &a, -1.0, &o).unwrap();
    let info = probe(&ffprobe, &o);
    check_streams(&info);
    assert!((duration(&info) - 3.0).abs() < 0.2, "{info}");
    let t0 = audio_start(&info);
    assert!(t0.abs() < 0.1, "start_time звука {t0}: {info}");
    let s = decode_audio(&ffmpeg, &o);
    let head = rms(&s, t0, 0.0, 0.5);
    assert!(head > TONE, "тон должен звучать с самого начала: {head}");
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
