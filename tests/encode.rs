use std::path::{Path, PathBuf};

use wincap::encode::{EncodeError, EncodeOptions, Encoder, build_args, find_ffmpeg};

fn opts(width: u32, height: u32) -> EncodeOptions {
    EncodeOptions {
        width,
        height,
        fps: 30,
        crf: 20,
        codec: "libx264".to_string(),
        output: PathBuf::from("out.mp4"),
    }
}

fn has_pair(args: &[String], key: &str, value: &str) -> bool {
    args.windows(2).any(|w| w[0] == key && w[1] == value)
}

#[test]
fn args_contain_rawvideo_input() {
    let args = build_args(&opts(1280, 720));
    assert!(has_pair(&args, "-f", "rawvideo"));
    assert!(has_pair(&args, "-pix_fmt", "bgra"));
    assert!(has_pair(&args, "-s", "1280x720"));
    assert!(has_pair(&args, "-r", "30"));
    assert!(has_pair(&args, "-i", "-"));
}

#[test]
fn args_use_defaults_crf_and_codec() {
    let args = build_args(&opts(1280, 720));
    assert!(has_pair(&args, "-c:v", "libx264"));
    assert!(has_pair(&args, "-crf", "20"));
    assert!(has_pair(&args, "-pix_fmt", "yuv420p"));
    assert!(has_pair(&args, "-loglevel", "error"));
    assert_eq!(args.last().map(String::as_str), Some("out.mp4"));
    assert!(args.contains(&"-y".to_string()));
}

#[test]
fn odd_size_is_handled() {
    let args = build_args(&opts(1281, 721));
    // вход сохраняет реальный размер
    assert!(has_pair(&args, "-s", "1281x721"));
    // выход обрезается до чётного
    assert!(has_pair(&args, "-vf", "crop=1280:720:0:0"));
}

#[test]
fn write_frame_rejects_wrong_length() {
    let Ok(ffmpeg) = find_ffmpeg() else { return };
    let mut o = opts(64, 64);
    o.output = std::env::temp_dir().join("wincap_encode_wronglen.mp4");
    let mut enc = Encoder::start(&ffmpeg, &o).expect("start");
    let err = enc.write_frame(&[0u8; 10]).unwrap_err();
    assert!(matches!(err, EncodeError::BadFrameSize { .. }), "{err}");
    let _ = enc.finish();
    let _ = std::fs::remove_file(&o.output);
}

#[test]
fn find_ffmpeg_honors_env_var() {
    // Один тест на все проверки переменной окружения: тесты идут параллельно.
    let dir = std::env::temp_dir();
    let fake = dir.join("wincap_fake_ffmpeg.exe");
    std::fs::write(&fake, b"").unwrap();

    // SAFETY: других тестов, читающих эту переменную, в этом бинарнике нет.
    unsafe { std::env::set_var("WINCAP_FFMPEG", &fake) };
    assert_eq!(find_ffmpeg().unwrap(), fake);

    let missing = dir.join("wincap_no_such_ffmpeg.exe");
    unsafe { std::env::set_var("WINCAP_FFMPEG", &missing) };
    assert!(matches!(find_ffmpeg(), Err(EncodeError::FfmpegNotFound)));

    unsafe { std::env::remove_var("WINCAP_FFMPEG") };
    let _ = std::fs::remove_file(&fake);
}

#[test]
fn encodes_real_clip() {
    let Ok(ffmpeg) = find_ffmpeg() else { return };
    let mut o = opts(64, 64);
    o.output = std::env::temp_dir().join("wincap_encode_clip.mp4");
    let _ = std::fs::remove_file(&o.output);
    let mut enc = Encoder::start(&ffmpeg, &o).expect("start");
    for i in 0..10u8 {
        let frame = vec![i * 20; 64 * 64 * 4];
        enc.write_frame(&frame).expect("write");
    }
    enc.finish().expect("finish");
    let len = std::fs::metadata(Path::new(&o.output)).expect("file").len();
    assert!(len > 0);
    let _ = std::fs::remove_file(&o.output);
}
