use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use wincap::encode::{
    EncodeError, EncodeOptions, Encoder, FfmpegSource, build_args, find_ffmpeg, find_ffmpeg_in,
    locate_ffmpeg_in,
};

fn opts(width: u32, height: u32) -> EncodeOptions {
    EncodeOptions {
        width,
        height,
        fps: 30,
        crf: 20,
        codec: "libx264".to_string(),
        output: PathBuf::from("out.mp4"),
        vfr: false,
        preset: None,
        fragmented: false,
        scale: 1.0,
    }
}

fn has_pair(args: &[OsString], key: &str, value: &str) -> bool {
    args.windows(2).any(|w| w[0] == key && w[1] == value)
}

/// ffmpeg for tests that need a real one; prints a clear line when it is missing.
fn ffmpeg_or_skip() -> Option<PathBuf> {
    match find_ffmpeg() {
        Ok(p) => Some(p),
        Err(e) => {
            eprintln!("SKIPPED: ffmpeg не найден ({e})");
            None
        }
    }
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
    assert_eq!(
        args.last().map(OsString::as_os_str),
        Some("file:out.mp4".as_ref())
    );
    assert!(args.iter().any(|a| a == "-y"));
}

#[test]
fn args_carry_custom_crf_and_codec() {
    let mut o = opts(640, 480);
    o.crf = 35;
    o.codec = "libx265".into();
    let args = build_args(&o);
    assert!(has_pair(&args, "-c:v", "libx265"));
    assert!(has_pair(&args, "-crf", "35"));
    assert!(!has_pair(&args, "-c:v", "libx264"));
}

#[test]
fn output_path_is_passed_as_a_file_url_without_lossy_conversion() {
    use std::os::windows::ffi::OsStringExt;
    // A name that starts with '-' would otherwise be parsed by ffmpeg as an option, and a
    // "proto:" prefix as a protocol; `file:` makes every output a plain file.
    let mut o = opts(64, 64);
    o.output = PathBuf::from("-weird.mp4");
    assert_eq!(build_args(&o).last().unwrap(), "file:-weird.mp4");
    o.output = PathBuf::from(r"C:\з п\out.mp4");
    assert_eq!(build_args(&o).last().unwrap(), r"file:C:\з п\out.mp4");
    // An unpaired surrogate survives (to_string_lossy would turn it into U+FFFD).
    let odd = OsString::from_wide(&[0x61, 0xD800, 0x2E, 0x6D, 0x70, 0x34]);
    o.output = PathBuf::from(odd.clone());
    let mut want = OsString::from("file:");
    want.push(&odd);
    assert_eq!(build_args(&o).last().unwrap(), &want);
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
    let Some(ffmpeg) = ffmpeg_or_skip() else {
        return;
    };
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
    // Чистая функция: глобальное окружение процесса не трогаем.
    let dir = std::env::temp_dir();
    let fake = dir.join("wincap_fake_ffmpeg.exe");
    std::fs::write(&fake, b"").unwrap();

    let found = find_ffmpeg_in(Some(fake.clone().into_os_string()), None, None);
    assert_eq!(found.unwrap(), fake);

    // Заданная, но неверная переменная не откатывается на PATH.
    let missing = dir.join("wincap_no_such_ffmpeg.exe");
    let path_with_fake = std::env::join_paths([&dir]).unwrap();
    let r = find_ffmpeg_in(
        Some(missing.clone().into_os_string()),
        Some(&dir),
        Some(path_with_fake),
    );
    match r {
        Err(e @ EncodeError::FfmpegEnvMissing(_)) => {
            let text = e.to_string();
            assert!(text.contains("WINCAP_FFMPEG"), "{text}");
            assert!(text.contains("wincap_no_such_ffmpeg.exe"), "{text}");
        }
        other => panic!("expected FfmpegEnvMissing, got {other:?}"),
    }

    // Без переменной ищется рядом с exe.
    let exe_dir = dir.join("wincap_exe_dir_test");
    std::fs::create_dir_all(&exe_dir).unwrap();
    std::fs::write(exe_dir.join("ffmpeg.exe"), b"").unwrap();
    let r = find_ffmpeg_in(None, Some(&exe_dir), None).unwrap();
    assert_eq!(r, exe_dir.join("ffmpeg.exe"));

    // И затем по PATH.
    let path = std::env::join_paths([&exe_dir]).unwrap();
    let r = find_ffmpeg_in(None, None, Some(path)).unwrap();
    assert_eq!(r, exe_dir.join("ffmpeg.exe"));

    assert!(matches!(
        find_ffmpeg_in(None, None, None),
        Err(EncodeError::FfmpegNotFound)
    ));

    let _ = std::fs::remove_file(&fake);
    let _ = std::fs::remove_dir_all(&exe_dir);
}

#[test]
fn locate_ffmpeg_names_the_source() {
    let dir = std::env::temp_dir().join("wincap_locate_source_test");
    std::fs::create_dir_all(&dir).unwrap();
    let ff = dir.join("ffmpeg.exe");
    std::fs::write(&ff, b"").unwrap();
    let path = std::env::join_paths([&dir]).unwrap();

    let r = locate_ffmpeg_in(Some(ff.clone().into_os_string()), Some(&dir), None).unwrap();
    assert_eq!(r, (ff.clone(), FfmpegSource::Env));
    let r = locate_ffmpeg_in(None, Some(&dir), Some(path.clone())).unwrap();
    assert_eq!(r, (ff.clone(), FfmpegSource::ExeDir));
    let r = locate_ffmpeg_in(None, None, Some(path)).unwrap();
    assert_eq!(r, (ff, FfmpegSource::Path));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn drop_without_finish_finalizes_file() {
    let Some(ffmpeg) = ffmpeg_or_skip() else {
        return;
    };
    let mut o = opts(64, 64);
    o.output = std::env::temp_dir().join("wincap_encode_drop.mp4");
    let _ = std::fs::remove_file(&o.output);
    {
        let mut enc = Encoder::start(&ffmpeg, &o).expect("start");
        for i in 0..5u8 {
            enc.write_frame(&vec![i * 30; 64 * 64 * 4]).expect("write");
        }
    }
    // ftyp is written at once, `moov` only when ffmpeg finalises the MP4 on EOF.
    let bytes = std::fs::read(&o.output).expect("file");
    let _ = std::fs::remove_file(&o.output);
    assert!(has_atom(&bytes, b"ftyp"), "no ftyp");
    assert!(
        has_atom(&bytes, b"moov"),
        "no moov: the MP4 was not finalised"
    );
}

/// Top-level MP4 box of type `kind` (walks the box headers: size + type).
fn has_atom(bytes: &[u8], kind: &[u8; 4]) -> bool {
    let mut pos = 0usize;
    while pos + 8 <= bytes.len() {
        let size = u32::from_be_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
        if &bytes[pos + 4..pos + 8] == kind {
            return true;
        }
        let size = match size {
            0 => return false,
            1 if pos + 16 <= bytes.len() => {
                u64::from_be_bytes(bytes[pos + 8..pos + 16].try_into().unwrap()) as usize
            }
            n => n,
        };
        if size < 8 {
            return false;
        }
        pos += size;
    }
    false
}

#[test]
fn spawn_failure_has_its_own_message() {
    let missing = std::env::temp_dir()
        .join("wincap_no_such_dir")
        .join("ffmpeg.exe");
    let err = match Encoder::start(&missing, &opts(64, 64)) {
        Err(e) => e,
        Ok(_) => panic!("spawn of a missing exe must fail"),
    };
    assert!(matches!(err, EncodeError::Spawn { .. }), "{err:?}");
    let text = err.to_string();
    assert!(text.contains("не удалось запустить ffmpeg"), "{text}");
    assert!(!text.contains("передачи кадров"), "{text}");
}

#[test]
fn encodes_real_clip() {
    let Some(ffmpeg) = ffmpeg_or_skip() else {
        return;
    };
    let mut o = opts(64, 64);
    o.output = std::env::temp_dir().join("wincap_encode_clip.mp4");
    let _ = std::fs::remove_file(&o.output);
    let mut enc = Encoder::start(&ffmpeg, &o).expect("start");
    for i in 0..10u8 {
        let frame = vec![i * 20; 64 * 64 * 4];
        enc.write_frame(&frame).expect("write");
    }
    enc.finish().expect("finish");
    let bytes = std::fs::read(Path::new(&o.output)).expect("file");
    let _ = std::fs::remove_file(&o.output);
    assert!(has_atom(&bytes, b"ftyp"), "no ftyp");
    assert!(
        has_atom(&bytes, b"moov"),
        "no moov: the MP4 was not finalised"
    );
}

/// Removes the file when dropped, also when an assertion panics.
struct Remove(PathBuf);

impl Drop for Remove {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[test]
fn output_name_starting_with_dash_is_a_file() {
    let Some(ffmpeg) = ffmpeg_or_skip() else {
        return;
    };
    // Relative to the current directory (the package root under `cargo test`).
    let name = format!("-wincap-weird-{}.mp4", std::process::id());
    let _guard = Remove(PathBuf::from(&name));
    let mut o = opts(64, 64);
    o.output = PathBuf::from(&name);
    let mut enc = Encoder::start(&ffmpeg, &o).expect("start");
    for i in 0..5u8 {
        enc.write_frame(&vec![i * 40; 64 * 64 * 4]).expect("write");
    }
    enc.finish()
        .expect("ffmpeg must take a name starting with '-' as the output file");
    let bytes = std::fs::read(&name).expect("file written under its own name");
    assert!(has_atom(&bytes, b"moov"));
}

#[test]
fn dead_ffmpeg_is_reported_as_such_and_finish_gives_its_code() {
    let Some(ffmpeg) = ffmpeg_or_skip() else {
        return;
    };
    let mut o = opts(64, 64);
    o.codec = "wincap_no_such_codec".into();
    o.output =
        std::env::temp_dir().join(format!("wincap_encode_badcodec_{}.mp4", std::process::id()));
    let _guard = Remove(o.output.clone());
    let mut enc = Encoder::start(&ffmpeg, &o).expect("start");
    let frame = vec![0u8; 64 * 64 * 4];
    let deadline = Instant::now() + Duration::from_secs(10);
    let err = loop {
        match enc.write_frame(&frame) {
            Ok(()) => {
                assert!(
                    Instant::now() < deadline,
                    "ffmpeg with a bad codec kept running"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => break e,
        }
    };
    assert!(matches!(err, EncodeError::FfmpegExited), "{err:?}");
    let text = err.to_string();
    assert!(text.contains("ffmpeg завершился"), "{text}");
    assert!(
        !text.contains("передачи кадров"),
        "not a pipe wording: {text}"
    );
    match enc.finish() {
        Err(EncodeError::FfmpegFailed(code)) => assert_ne!(code, 0),
        other => panic!("expected FfmpegFailed, got {other:?}"),
    }
}

#[test]
fn vfr_uses_wallclock_timestamps_and_no_fixed_input_rate() {
    let mut o = opts(640, 480);
    o.vfr = true;
    let args = build_args(&o);
    assert!(
        has_pair(&args, "-use_wallclock_as_timestamps", "1"),
        "{args:?}"
    );
    assert!(has_pair(&args, "-fps_mode", "vfr"), "{args:?}");
    assert!(
        !args.iter().any(|a| a == "-r"),
        "no fixed input rate: {args:?}"
    );
    // Wallclock must be an input option: before `-i`.
    let pos = |k: &str| args.iter().position(|a| a == k).unwrap();
    assert!(pos("-use_wallclock_as_timestamps") < pos("-i"));
    assert!(pos("-fps_mode") > pos("-i"));
}

#[test]
fn constant_rate_keeps_the_fixed_input_rate_and_no_vfr_flags() {
    let args = build_args(&opts(640, 480));
    assert!(has_pair(&args, "-r", "30"), "{args:?}");
    assert!(
        !args
            .iter()
            .any(|a| a == "-fps_mode" || a == "-use_wallclock_as_timestamps")
    );
}

#[test]
fn preset_and_fragment_flags_are_passed_when_asked() {
    let mut o = opts(640, 480);
    o.preset = Some("veryfast".into());
    o.fragmented = true;
    let args = build_args(&o);
    assert!(has_pair(&args, "-preset", "veryfast"), "{args:?}");
    assert!(
        has_pair(
            &args,
            "-movflags",
            "+frag_keyframe+empty_moov+default_base_moof"
        ),
        "{args:?}"
    );
    assert!(has_pair(&args, "-frag_duration", "1000000"), "{args:?}");
    assert!(has_pair(&args, "-flush_packets", "1"), "{args:?}");
    let plain = build_args(&opts(640, 480));
    assert!(
        !plain
            .iter()
            .any(|a| a == "-preset" || a == "-movflags" || a == "-frag_duration")
    );
}

#[test]
fn default_preset_is_only_for_x264_and_x265() {
    use wincap::encode::default_preset;
    assert_eq!(default_preset("libx264"), Some("veryfast"));
    assert_eq!(default_preset("libx265"), Some("veryfast"));
    // Other encoders name their presets differently: passing veryfast would make ffmpeg fail.
    assert_eq!(default_preset("h264_nvenc"), None);
    assert_eq!(default_preset("libvpx-vp9"), None);
}

#[test]
fn fragmented_output_only_for_the_mp4_family() {
    use wincap::encode::supports_fragmented;
    for ok in ["a.mp4", "A.MP4", "x.m4v", "x.mov", "dir/c.video.tmp.mp4"] {
        assert!(supports_fragmented(std::path::Path::new(ok)), "{ok}");
    }
    for no in ["a.mkv", "a.webm", "a", "a.mp4.wav"] {
        assert!(!supports_fragmented(std::path::Path::new(no)), "{no}");
    }
}

/// Hard-killing ffmpeg (no chance to write the moov atom) must leave a fragmented file readable,
/// while a plain MP4 written the same way is lost: that is the point of fragmenting.
#[test]
fn a_killed_ffmpeg_leaves_a_playable_fragmented_file() {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let Ok(ffmpeg) = find_ffmpeg() else {
        eprintln!("SKIPPED: ffmpeg not found");
        return;
    };
    let ffprobe = ffmpeg.with_file_name("ffprobe.exe");
    if !ffprobe.exists() {
        eprintln!("SKIPPED: ffprobe not next to ffmpeg");
        return;
    }
    let dir = std::env::temp_dir().join(format!("wincap-frag-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let frames_of = |fragmented: bool, name: &str| -> Option<u32> {
        let mut o = opts(64, 64);
        o.output = dir.join(name);
        o.fragmented = fragmented;
        o.preset = Some("ultrafast".into());
        let mut child = Command::new(&ffmpeg)
            .args(build_args(&o))
            .stdin(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let frame = vec![0x40u8; 64 * 64 * 4];
        // 2.5 s of media time at 30 fps, well under the 250-frame keyframe interval.
        for _ in 0..75 {
            stdin.write_all(&frame).unwrap();
        }
        stdin.flush().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1500));
        child.kill().unwrap(); // no graceful finish: no moov at the end
        let _ = child.wait();
        let out = Command::new(&ffprobe)
            .args(["-v", "error", "-select_streams", "v:0", "-count_frames"])
            .args(["-show_entries", "stream=nb_read_frames", "-of", "csv=p=0"])
            .arg(&o.output)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout)
            .trim()
            .trim_end_matches(',')
            .parse()
            .ok()
    };
    let fragmented = frames_of(true, "frag.mp4");
    let plain = frames_of(false, "plain.mp4");
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        fragmented.is_some_and(|n| n >= 30),
        "fragmented file should keep at least the first second: {fragmented:?}"
    );
    assert_eq!(
        plain, None,
        "a plain MP4 killed mid-write has no moov: {plain:?}"
    );
}

#[test]
fn quality_args_follow_the_codec() {
    use wincap::encode::quality_args;
    assert_eq!(quality_args("libx264", 20), ["-crf", "20"]);
    assert_eq!(quality_args("something_new", 7), ["-crf", "7"]);
    assert_eq!(
        quality_args("h264_nvenc", 20),
        ["-rc", "vbr", "-cq", "20", "-b:v", "0"]
    );
    assert_eq!(quality_args("h264_qsv", 18), ["-global_quality", "18"]);
    assert!(quality_args("h264_amf", 22).contains(&"-qp_i".to_string()));
    // The x264 path of build_args is unchanged.
    assert!(has_pair(&build_args(&opts(64, 64)), "-crf", "20"));
}

#[test]
fn auto_codec_picks_the_first_listed_working_encoder() {
    use wincap::doctor::{choose_codec, encoder_listed};
    let listing = " V....D h264_amf  AMD\n V....D h264_nvenc NVIDIA\n V..... h264_qsv Intel\n";
    assert!(encoder_listed(listing, "h264_nvenc"));
    assert!(!encoder_listed(listing, "hevc_nvenc"));
    assert_eq!(choose_codec(listing, |_| true), "h264_nvenc");
    // nvenc listed but no GPU: falls through to the next one that works.
    assert_eq!(choose_codec(listing, |c| c != "h264_nvenc"), "h264_qsv");
    assert_eq!(choose_codec(listing, |_| false), "libx264");
    assert_eq!(choose_codec("", |_| true), "libx264");
}

#[test]
fn scaled_size_is_even_never_grows_and_never_collapses() {
    use wincap::encode::scaled_output_size;
    assert_eq!(scaled_output_size(1920, 1080, 1.0), (1920, 1080));
    assert_eq!(scaled_output_size(1920, 1080, 0.5), (960, 540));
    // Odd input is cropped to even first, then scaled to an even size again.
    assert_eq!(scaled_output_size(1001, 601, 0.5), (500, 300));
    assert_eq!(scaled_output_size(1000, 600, 0.333), (332, 200));
    assert_eq!(scaled_output_size(100, 100, 2.0), (100, 100));
    assert_eq!(scaled_output_size(100, 100, f64::NAN), (100, 100));
    assert_eq!(scaled_output_size(4, 4, 0.1), (2, 2));
}

#[test]
fn scale_adds_an_area_scaler_after_the_crop_only_when_shrinking() {
    let mut o = opts(1920, 1080);
    o.scale = 0.5;
    let args = build_args(&o);
    assert!(
        has_pair(&args, "-vf", "crop=1920:1080:0:0,scale=960:540:flags=area"),
        "{args:?}"
    );
    // The raw input stays full size: ffmpeg does the scaling.
    assert!(has_pair(&args, "-s", "1920x1080"), "{args:?}");
    let plain = build_args(&opts(1920, 1080));
    assert!(has_pair(&plain, "-vf", "crop=1920:1080:0:0"), "{plain:?}");
}
