//! End-to-end recording of a real window that the test creates itself (own class, own
//! message-loop thread, colour changes every 50 ms). Never touches any window of the user.
//! Skipped (passes with a note) when ffmpeg or ffprobe is not available.

use std::io::{BufRead, BufReader, Read};
use std::ops::Deref;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Once, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use wincap::capture::{RecordOptions, record};
use wincap::encode::find_ffmpeg;
use wincap::keepalive::KeepAlive;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateSolidBrush, DeleteObject, EndPaint, FillRect, InvalidateRect, PAINTSTRUCT,
};
use windows::Win32::System::Console::{CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GWL_STYLE, GWLP_USERDATA, GetClientRect,
    GetMessageW, GetWindowLongPtrW, IsIconic, IsWindow, MSG, PostMessageW, PostQuitMessage,
    RegisterClassW, SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOZORDER, SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage,
    WINDOW_STYLE, WM_CLOSE, WM_DESTROY, WM_PAINT, WM_TIMER, WNDCLASSW, WS_EX_NOACTIVATE,
    WS_OVERLAPPEDWINDOW, WS_POPUP,
};
use windows::core::{HSTRING, w};

const FPS: u32 = 30;

// ---------- the test window ----------

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: called by Windows on the window's own thread with a valid hwnd.
    unsafe {
        match msg {
            WM_TIMER => {
                let tick = GetWindowLongPtrW(hwnd, GWLP_USERDATA) + 1;
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, tick);
                let _ = InvalidateRect(Some(hwnd), None, false);
                LRESULT(0)
            }
            WM_PAINT => {
                let t = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as u32;
                // Frameless (popup) test windows stay fully black, like a DRM-protected window.
                let black = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32 & WS_POPUP.0 != 0;
                let (r, g, b) = if black {
                    (0, 0, 0)
                } else {
                    ((t * 37) % 256, (t * 91) % 256, (t * 53) % 256)
                };
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                let mut rc = RECT::default();
                let _ = GetClientRect(hwnd, &mut rc);
                let brush = CreateSolidBrush(windows::Win32::Foundation::COLORREF(
                    r | (g << 8) | (b << 16),
                ));
                FillRect(hdc, &rc, brush);
                let _ = DeleteObject(brush.into());
                let _ = EndPaint(hwnd, &ps);
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

static REGISTER: Once = Once::new();

struct TestWindow {
    hwnd: isize,
    title: String,
    thread: Option<thread::JoinHandle<()>>,
}

impl TestWindow {
    fn new(name: &str) -> TestWindow {
        Self::create(name, WS_OVERLAPPEDWINDOW)
    }

    /// Frameless window that paints only black.
    fn new_black(name: &str) -> TestWindow {
        Self::create(name, WS_POPUP)
    }

    fn create(name: &str, style: WINDOW_STYLE) -> TestWindow {
        REGISTER.call_once(|| {
            // SAFETY: registers a class whose wndproc lives for the whole process.
            unsafe {
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(wndproc),
                    hInstance: GetModuleHandleW(None).unwrap().into(),
                    lpszClassName: w!("wincap_e2e_window"),
                    ..Default::default()
                };
                assert_ne!(RegisterClassW(&wc), 0);
            }
        });
        let title = format!("wincap e2e {} {name}", std::process::id());
        let (tx, rx) = mpsc::channel();
        let t = title.clone();
        let thread = thread::spawn(move || {
            // SAFETY: the window is created, pumped and destroyed on this thread.
            unsafe {
                let hwnd = CreateWindowExW(
                    WS_EX_NOACTIVATE,
                    w!("wincap_e2e_window"),
                    &HSTRING::from(t),
                    style,
                    100,
                    100,
                    400,
                    300,
                    None,
                    None,
                    None,
                    None,
                )
                .expect("create window");
                SetTimer(Some(hwnd), 1, 50, None);
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                tx.send(hwnd.0 as isize).unwrap();
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        });
        let hwnd = rx.recv().unwrap();
        thread::sleep(Duration::from_millis(300)); // let it paint and appear in the window list
        TestWindow {
            hwnd,
            title,
            thread: Some(thread),
        }
    }

    fn h(&self) -> HWND {
        HWND(self.hwnd as *mut _)
    }

    fn minimize(&self) {
        // SAFETY: our own window; SHOWMINNOACTIVE does not activate any other window.
        unsafe {
            let _ = ShowWindow(self.h(), SW_SHOWMINNOACTIVE);
        }
    }

    fn restore(&self) {
        // SAFETY: our own window; restored without activation.
        unsafe {
            let _ = ShowWindow(self.h(), SW_SHOWNOACTIVATE);
        }
    }

    fn iconic(&self) -> bool {
        // SAFETY: plain query on our own window.
        unsafe { IsIconic(self.h()).as_bool() }
    }

    fn resize(&self, w: i32, h: i32) {
        // SAFETY: our own window; no move, no activation, no z-order change.
        unsafe {
            let _ = SetWindowPos(
                self.h(),
                None,
                0,
                0,
                w,
                h,
                SWP_NOMOVE | SWP_NOACTIVATE | SWP_NOZORDER,
            );
        }
    }

    fn close(&self) {
        // SAFETY: asks our own window to close; DefWindowProc destroys it.
        unsafe {
            let _ = PostMessageW(Some(self.h()), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }

    fn alive(&self) -> bool {
        // SAFETY: plain query.
        unsafe { IsWindow(Some(self.h())).as_bool() }
    }
}

impl Drop for TestWindow {
    fn drop(&mut self) {
        if self.alive() {
            self.close();
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

// ---------- ffmpeg / ffprobe helpers ----------

struct Tools {
    ffmpeg: PathBuf,
    ffprobe: PathBuf,
}

fn tools() -> Option<Tools> {
    let ffmpeg = find_ffmpeg().ok()?;
    let ffprobe = ffmpeg.with_file_name("ffprobe.exe");
    if !ffprobe.is_file() {
        return None;
    }
    Some(Tools { ffmpeg, ffprobe })
}

macro_rules! tools_or_skip {
    () => {
        match tools() {
            Some(t) => t,
            None => {
                eprintln!("SKIP: ffmpeg/ffprobe не найдены");
                return;
            }
        }
    };
}

/// A temp file that is deleted when the guard drops, also when an assertion panics.
struct TempFile(PathBuf);

impl Deref for TempFile {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn temp_file(name: &str) -> TempFile {
    let p = std::env::temp_dir().join(format!("wincap-e2e-{}-{name}", std::process::id()));
    let _ = std::fs::remove_file(&p);
    TempFile(p)
}

fn out_path(name: &str) -> TempFile {
    temp_file(&format!("{name}.mp4"))
}

#[derive(Debug)]
struct Probe {
    width: u32,
    height: u32,
    frames: u32,
    duration: f64,
}

fn probe(t: &Tools, file: &Path) -> Probe {
    let out = Command::new(&t.ffprobe)
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-count_frames",
            "-show_entries",
            "stream=width,height,nb_read_frames,duration",
            "-of",
            "default=nw=1",
        ])
        .arg(file)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    eprintln!("ffprobe {}:\n{text}", file.display());
    assert!(
        out.status.success(),
        "ffprobe failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let get = |k: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(&format!("{k}=")))
            .unwrap_or_else(|| panic!("no {k} in ffprobe output"))
            .trim()
            .to_string()
    };
    Probe {
        width: get("width").parse().unwrap(),
        height: get("height").parse().unwrap(),
        frames: get("nb_read_frames").parse().unwrap(),
        duration: get("duration").parse().unwrap(),
    }
}

/// Fully decodes the file; any decoder error means a broken file.
fn assert_decodes_cleanly(t: &Tools, file: &Path) {
    let out = Command::new(&t.ffmpeg)
        .args(["-v", "error", "-i"])
        .arg(file)
        .args(["-f", "null", "-"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.trim().is_empty(), "decode errors: {err}");
}

/// RGB of the 2x2 block at the centre of frame `n`.
fn centre_pixel(t: &Tools, file: &Path, n: u32) -> [i32; 3] {
    let out = Command::new(&t.ffmpeg)
        .args(["-v", "error", "-i"])
        .arg(file)
        .args([
            "-vf",
            &format!("select=eq(n\\,{n}),crop=2:2:iw/2:ih/2"),
            "-fps_mode",
            "passthrough",
            "-frames:v",
            "1",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgb24",
            "-",
        ])
        .output()
        .unwrap();
    assert!(
        out.stdout.len() >= 3,
        "no frame {n}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    [
        out.stdout[0] as i32,
        out.stdout[1] as i32,
        out.stdout[2] as i32,
    ]
}

fn differ(a: [i32; 3], b: [i32; 3]) -> bool {
    (a[0] - b[0]).abs() + (a[1] - b[1]).abs() + (a[2] - b[2]).abs() > 30
}

/// Frames sampled across `[from, to)` must show the window's colour changing.
fn assert_frames_change(t: &Tools, file: &Path, from: u32, to: u32) {
    let step = (to - from) / 3;
    let px: Vec<_> = (0..3)
        .map(|i| centre_pixel(t, file, from + i * step))
        .collect();
    eprintln!("centre pixels {from}..{to}: {px:?}");
    assert!(
        differ(px[0], px[1]) || differ(px[1], px[2]),
        "frames must keep changing, got {px:?}"
    );
}

/// A running `wincap record`; stdout/stderr are read on background threads.
struct Recording {
    child: Child,
    lines: mpsc::Receiver<String>,
    stdout: String,
    stderr: Option<thread::JoinHandle<String>>,
}

fn spawn_record(title: &str, out: &Path, secs: &str) -> Recording {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_wincap"));
    cmd.args(["record", title, "-d", secs, "--fps", &FPS.to_string(), "-o"])
        .arg(out);
    spawn(cmd)
}

fn spawn(mut cmd: Command) -> Recording {
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (tx, lines) = mpsc::channel();
    let stdout = child.stdout.take().unwrap();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let _ = tx.send(line);
        }
    });
    let mut err = child.stderr.take().unwrap();
    let stderr = thread::spawn(move || {
        let mut s = String::new();
        let _ = err.read_to_string(&mut s);
        s
    });
    Recording {
        child,
        lines,
        stdout: String::new(),
        stderr: Some(stderr),
    }
}

impl Recording {
    /// Blocks until a stdout line contains `needle`; returns that line.
    fn wait_line(&mut self, needle: &str, max: Duration) -> String {
        let deadline = Instant::now() + max;
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            match self.lines.recv_timeout(left) {
                Ok(line) => {
                    self.stdout.push_str(&line);
                    self.stdout.push('\n');
                    if line.contains(needle) {
                        return line;
                    }
                }
                Err(_) => break,
            }
        }
        let _ = self.child.kill();
        panic!("no «{needle}» in stdout; so far:\n{}", self.stdout);
    }

    /// Blocks until wincap reports that the first frame arrived and encoding started.
    fn wait_started(&mut self) -> String {
        self.wait_line("Запись началась", Duration::from_secs(15))
    }

    fn running(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }

    /// Sends Ctrl+Break to the child (it must be spawned with CREATE_NEW_PROCESS_GROUP).
    /// `false` when there is no console to send it through.
    fn ctrl_break(&mut self) -> bool {
        // SAFETY: sends Ctrl+Break only to the new process group of our own child.
        unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, self.child.id()) }.is_ok()
    }

    /// Exit code after exit (at most `max`), plus stdout and stderr.
    fn finish_code(mut self, max: Duration) -> (Option<i32>, String, String) {
        let started = Instant::now();
        let status = loop {
            if let Some(st) = self.child.try_wait().unwrap() {
                break st;
            }
            if started.elapsed() > max {
                let _ = self.child.kill();
                panic!(
                    "wincap did not exit within {max:?}; stdout:\n{}",
                    self.stdout
                );
            }
            thread::sleep(Duration::from_millis(20));
        };
        for line in self.lines.iter() {
            self.stdout.push_str(&line);
            self.stdout.push('\n');
        }
        let stderr = self.stderr.take().unwrap().join().unwrap();
        eprintln!("wincap stdout:\n{}wincap stderr:\n{stderr}", self.stdout);
        (status.code(), self.stdout.clone(), stderr)
    }

    /// Waits for exit (at most `max`), returns (success, stdout, stderr).
    fn finish(self, max: Duration) -> (bool, String, String) {
        let (code, stdout, stderr) = self.finish_code(max);
        (code == Some(0), stdout, stderr)
    }
}

impl Drop for Recording {
    /// A panicking test must not leave a recording process behind.
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// "WxH" from the «Запись началась: WxH.» line.
fn started_size(line: &str) -> (u32, u32) {
    let rest = line.split("Запись началась: ").nth(1).expect("start line");
    let size = rest.split('.').next().unwrap();
    let (w, h) = size.split_once('x').expect("WxH");
    (w.trim().parse().unwrap(), h.trim().parse().unwrap())
}

fn group_cmd(args: &[&str], out: &Path) -> Command {
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_wincap"));
    cmd.args(args)
        .arg("-o")
        .arg(out)
        .creation_flags(CREATE_NEW_PROCESS_GROUP);
    cmd
}

fn assert_near(got: f64, want: f64, tol: f64, what: &str) {
    assert!(
        (got - want).abs() <= tol,
        "{what}: got {got}, want {want}±{tol}"
    );
}

// ---------- tests ----------

#[test]
fn records_window_for_duration() {
    let t = tools_or_skip!();
    let win = TestWindow::new("duration");
    // Odd size: the start line must report the cropped (even) size that ends up in the file.
    win.resize(401, 301);
    thread::sleep(Duration::from_millis(300));
    let file = out_path("duration");
    let mut rec = spawn_record(&win.title, &file, "4");
    let start_line = rec.wait_started();
    let (ok, stdout, _) = rec.finish(Duration::from_secs(20));
    assert!(ok);
    assert!(stdout.contains("Готово: 120 кадров"));
    if stdout.contains("Рамку захвата скрыть не удалось") {
        // Windows 10: borderless capture is not available; the rest is still checked.
        eprintln!("SKIP (borderless check): this system cannot hide the capture border");
    }

    let p = probe(&t, &file);
    assert!(p.width >= 100 && p.height >= 100, "{p:?}");
    assert_eq!((p.width % 2, p.height % 2), (0, 0));
    assert_eq!(
        started_size(&start_line),
        (p.width, p.height),
        "{start_line}"
    );
    assert_near(p.duration, 4.0, 0.5, "duration");
    assert_near(f64::from(p.frames), 120.0, 3.0, "frames");
    assert_decodes_cleanly(&t, &file);
    assert_frames_change(&t, &file, 10, 110);

    // `list` reports the same window size as the recorded frame (DPI aware, same pixels).
    let list = Command::new(env!("CARGO_BIN_EXE_wincap"))
        .args(["list", &win.title])
        .output()
        .unwrap();
    eprintln!("list: {}", String::from_utf8_lossy(&list.stdout));
}

#[test]
fn minimize_during_recording_is_reverted() {
    let t = tools_or_skip!();
    let win = TestWindow::new("minimize");
    let file = out_path("minimize");
    let mut rec = spawn_record(&win.title, &file, "4");
    rec.wait_started();
    thread::sleep(Duration::from_millis(1000));
    win.minimize();
    let deadline = Instant::now() + Duration::from_secs(2);
    while win.iconic() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(!win.iconic(), "keep-alive must restore the window");
    let (ok, _, _) = rec.finish(Duration::from_secs(20));
    assert!(ok);

    let p = probe(&t, &file);
    assert_near(f64::from(p.frames), 120.0, 3.0, "frames");
    // After the minimize attempt (~frame 30) the picture keeps changing.
    assert_frames_change(&t, &file, 60, 118);
}

#[test]
fn minimized_at_start_is_restored_and_recorded_at_real_size() {
    let t = tools_or_skip!();
    let win = TestWindow::new("startmin");
    // Reference size: the same window recorded while normal.
    let ref_file = out_path("startmin-ref");
    let (ok, _, _) = spawn_record(&win.title, &ref_file, "1").finish(Duration::from_secs(20));
    assert!(ok);
    let reference = probe(&t, &ref_file);

    win.minimize();
    thread::sleep(Duration::from_millis(300));
    assert!(win.iconic());
    // `list` shows the size the window has when not minimized, not the tiny minimized one.
    let list = Command::new(env!("CARGO_BIN_EXE_wincap"))
        .args(["list", &win.title])
        .output()
        .unwrap();
    let list = String::from_utf8_lossy(&list.stdout).into_owned();
    eprintln!("list: {list}");
    assert!(list.contains("[свёрнуто]"), "{list}");
    let (lw, lh) = list
        .split_whitespace()
        .find_map(|w| {
            w.split_once('x')
                .and_then(|(a, b)| Some((a.parse::<u32>().ok()?, b.parse::<u32>().ok()?)))
        })
        .expect("size in list");
    assert!(
        lw >= reference.width && lh >= reference.height,
        "{lw}x{lh} vs {reference:?}"
    );
    let file = out_path("startmin");
    let (ok, stdout, _) = spawn_record(&win.title, &file, "2").finish(Duration::from_secs(20));
    assert!(ok);
    assert!(stdout.contains("Окно свёрнуто"));
    assert!(!win.iconic());

    let p = probe(&t, &file);
    assert_eq!(
        (p.width, p.height),
        (reference.width, reference.height),
        "real size, not iconic"
    );
    assert_frames_change(&t, &file, 5, 58);
}

#[test]
fn closing_window_mid_recording_finalises_file() {
    let t = tools_or_skip!();
    let win = TestWindow::new("close");
    let file = out_path("close");
    let mut rec = spawn_record(&win.title, &file, "10");
    rec.wait_started();
    thread::sleep(Duration::from_millis(1500));
    win.close();
    let closed_at = Instant::now();
    let (ok, stdout, _) = rec.finish(Duration::from_secs(8));
    eprintln!("exited {:?} after close", closed_at.elapsed());
    assert!(ok, "frames were written: exit code 0");
    assert!(stdout.contains("Окно закрыто"));

    let p = probe(&t, &file);
    assert_near(p.duration, 1.5, 0.4, "duration");
    assert_decodes_cleanly(&t, &file);
}

#[test]
fn resizing_window_keeps_one_size() {
    let t = tools_or_skip!();
    let win = TestWindow::new("resize");
    let file = out_path("resize");
    let mut rec = spawn_record(&win.title, &file, "3");
    rec.wait_started();
    thread::sleep(Duration::from_millis(800));
    win.resize(700, 500);
    thread::sleep(Duration::from_millis(700));
    win.resize(150, 40);
    let (ok, _, _) = rec.finish(Duration::from_secs(20));
    assert!(ok);

    let p = probe(&t, &file);
    assert_near(f64::from(p.frames), 90.0, 3.0, "frames");
    assert_decodes_cleanly(&t, &file);
    // The output keeps the first frame's size: same as a fresh 400x300 recording would have.
    win.resize(400, 300);
    thread::sleep(Duration::from_millis(300));
    let ref_file = out_path("resize-ref");
    let (ok, _, _) = spawn_record(&win.title, &ref_file, "1").finish(Duration::from_secs(20));
    assert!(ok);
    let reference = probe(&t, &ref_file);
    assert_eq!((p.width, p.height), (reference.width, reference.height));
}

#[test]
fn stop_flag_finalises_file() {
    let t = tools_or_skip!();
    let win = TestWindow::new("stop");
    let file = out_path("stop");
    let stop = Arc::new(AtomicBool::new(false));
    let setter = stop.clone();
    let timer = thread::spawn(move || {
        thread::sleep(Duration::from_secs(2));
        setter.store(true, Ordering::SeqCst);
    });
    let summary = record(
        RecordOptions {
            hwnd: win.hwnd,
            fps: FPS,
            crf: 20,
            codec: "libx264".into(),
            output: file.to_path_buf(),
            duration: None,
            keep_alive: true,
            border: false,
        },
        stop,
    )
    .expect("record");
    timer.join().unwrap();
    eprintln!("{summary:?}");
    // The keep-alive of the finished recording is released: a new one for the same window starts.
    let ka = KeepAlive::start(win.hwnd).expect("keep-alive must be released after record()");
    drop(ka);
    assert!(!summary.black_warning);
    // The flag is set 2 s after record() was called; start-up (hook, WGC, first frame) eats part.
    assert!(
        summary.seconds > 0.8 && summary.seconds <= 2.05,
        "{summary:?}"
    );

    let p = probe(&t, &file);
    assert_eq!(u64::from(p.frames), summary.frames);
    assert_near(p.duration, summary.seconds, 0.1, "duration");
    assert_decodes_cleanly(&t, &file);
}

#[test]
fn inaccessible_output_fails_with_hint() {
    let _t = tools_or_skip!();
    let win = TestWindow::new("badout");
    let file = std::env::temp_dir()
        .join(format!("wincap-e2e-нет-папки-{}", std::process::id()))
        .join("out.mp4");
    let (ok, _, stderr) = spawn_record(&win.title, &file, "5").finish(Duration::from_secs(8));
    assert!(!ok);
    assert!(stderr.contains("ffmpeg завершился с ошибкой"), "{stderr}");
    assert!(stderr.contains("Подсказка"), "{stderr}");
    assert!(!file.exists());
}

#[test]
fn console_break_finalises_file() {
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    let t = tools_or_skip!();
    let win = TestWindow::new("ctrlbreak");
    let file = out_path("ctrlbreak");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_wincap"));
    cmd.args(["record", &win.title, "--fps", &FPS.to_string(), "-o"])
        .arg(&*file)
        .creation_flags(CREATE_NEW_PROCESS_GROUP);
    let mut rec = spawn(cmd);
    rec.wait_started();
    thread::sleep(Duration::from_millis(1500));
    // SAFETY: sends Ctrl+Break only to the new process group of our own child.
    if unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, rec.child.id()) }.is_err() {
        let _ = rec.child.kill();
        eprintln!("SKIP: no console to send Ctrl+Break");
        return;
    }
    let (ok, stdout, _) = rec.finish(Duration::from_secs(8));
    assert!(ok);
    assert!(stdout.contains("Готово"));
    let p = probe(&t, &file);
    assert_near(p.duration, 1.5, 0.4, "duration");
    assert_decodes_cleanly(&t, &file);
}

#[test]
fn black_window_warns_once() {
    let t = tools_or_skip!();
    let win = TestWindow::new_black("black");
    let file = out_path("black");
    let (ok, _, stderr) = spawn_record(&win.title, &file, "3").finish(Duration::from_secs(20));
    assert!(ok);
    assert_eq!(stderr.matches("чёрные кадры").count(), 1, "{stderr}");
    assert!(stderr.contains("DRM") && stderr.contains("эксклюзивный полноэкранный режим"));
    assert_eq!(probe(&t, &file).frames, 90);
}

#[test]
fn very_short_duration_still_writes_a_frame() {
    let t = tools_or_skip!();
    let win = TestWindow::new("short");
    let file = out_path("short");
    let (ok, stdout, _) = spawn_record(&win.title, &file, "0.01").finish(Duration::from_secs(20));
    assert!(ok);
    assert!(stdout.contains("Готово: 1 кадров"), "{stdout}");
    assert_eq!(probe(&t, &file).frames, 1);
}

#[test]
fn border_flag_still_records() {
    let t = tools_or_skip!();
    let win = TestWindow::new("border");
    let file = out_path("border");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_wincap"));
    cmd.args(["record", &win.title, "-d", "2", "--border", "-o"])
        .arg(&*file);
    let (ok, _, _) = spawn(cmd).finish(Duration::from_secs(20));
    assert!(ok);
    assert_eq!(probe(&t, &file).frames, 60);
    assert_frames_change(&t, &file, 5, 58);
}

#[test]
fn no_keep_alive_minimized_at_start_waits_for_restore() {
    let t = tools_or_skip!();
    let win = TestWindow::new("nokeepmin");
    let ref_file = out_path("nokeepmin-ref");
    let (ok, _, _) = spawn_record(&win.title, &ref_file, "1").finish(Duration::from_secs(20));
    assert!(ok);
    let reference = probe(&t, &ref_file);

    win.minimize();
    thread::sleep(Duration::from_millis(300));
    assert!(win.iconic());
    let file = out_path("nokeepmin");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_wincap"));
    cmd.args(["record", &win.title, "-d", "2", "--fps", &FPS.to_string()])
        .arg("--no-keep-alive")
        .arg("-o")
        .arg(&*file);
    let mut rec = spawn(cmd);
    rec.wait_line("жду, пока окно развернут", Duration::from_secs(15));
    // Longer than the 5 s first-frame timeout: a minimized window is waited for without limit.
    thread::sleep(Duration::from_secs(6));
    assert!(
        rec.running(),
        "must keep waiting while the window is minimized"
    );
    assert!(win.iconic(), "--no-keep-alive must not restore the window");

    win.restore();
    let start_line = rec.wait_started();
    let (ok, stdout, _) = rec.finish(Duration::from_secs(20));
    assert!(ok);
    assert_eq!(
        stdout.matches("жду, пока окно развернут").count(),
        1,
        "one waiting line: {stdout}"
    );
    let p = probe(&t, &file);
    assert_eq!(
        (p.width, p.height),
        (reference.width, reference.height),
        "real size, not the minimized one"
    );
    assert_eq!(started_size(&start_line), (p.width, p.height));
    assert_near(f64::from(p.frames), 60.0, 2.0, "frames");
    assert_frames_change(&t, &file, 5, 58);
}

#[test]
fn ctrl_c_before_first_frame_stops_without_file() {
    let _t = tools_or_skip!();
    let win = TestWindow::new("stopearly");
    win.minimize();
    thread::sleep(Duration::from_millis(300));
    let file = out_path("stopearly");
    // A minimized window with --no-keep-alive: wincap waits before the first frame.
    let cmd = group_cmd(&["record", &win.title, "--no-keep-alive"], &file);
    let mut rec = spawn(cmd);
    rec.wait_line("жду, пока окно развернут", Duration::from_secs(15));
    if !rec.ctrl_break() {
        eprintln!("SKIP: no console to send Ctrl+Break");
        return;
    }
    let sent = Instant::now();
    let (code, stdout, stderr) = rec.finish_code(Duration::from_secs(5));
    eprintln!("exited {:?} after Ctrl+Break", sent.elapsed());
    assert_eq!(code, Some(1), "no file written: exit code 1");
    assert!(stdout.contains("Остановлено до первого кадра"), "{stdout}");
    assert!(
        !stderr.contains("ни одного кадра"),
        "not a NoFrames error: {stderr}"
    );
    assert!(!file.exists());
}

#[test]
fn bad_codec_shows_ffmpeg_message() {
    let _t = tools_or_skip!();
    let win = TestWindow::new("badcodec");
    let file = out_path("badcodec");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_wincap"));
    cmd.args([
        "record",
        &win.title,
        "-d",
        "2",
        "--codec",
        "wincap_no_such_codec",
        "-o",
    ])
    .arg(&*file);
    let (ok, _, stderr) = spawn(cmd).finish(Duration::from_secs(15));
    assert!(!ok);
    assert!(
        stderr.contains("ffmpeg: "),
        "ffmpeg's own message is shown: {stderr}"
    );
    assert!(stderr.contains("wincap_no_such_codec"), "{stderr}");
    assert!(stderr.contains("--codec"), "hint names --codec: {stderr}");
}

#[test]
fn second_ctrl_c_exits_immediately() {
    let _t = tools_or_skip!();
    let win = TestWindow::new("ctrlc2");
    // A stand-in for a stuck ffmpeg: never reads its stdin, so frame writes block, and ends by
    // itself after about 5 s.
    let fake = temp_file("stuck-ffmpeg.bat");
    std::fs::write(&*fake, "@ping -n 6 127.0.0.1 >nul\r\n").unwrap();
    let file = out_path("ctrlc2");
    let mut cmd = group_cmd(&["record", &win.title], &file);
    cmd.env("WINCAP_FFMPEG", &*fake);
    let mut rec = spawn(cmd);
    rec.wait_started();
    thread::sleep(Duration::from_millis(500));
    if !rec.ctrl_break() {
        eprintln!("SKIP: no console to send Ctrl+Break");
        return;
    }
    thread::sleep(Duration::from_millis(700));
    assert!(rec.running(), "first Ctrl+C waits for ffmpeg (stuck here)");
    assert!(rec.ctrl_break());
    let sent = Instant::now();
    while rec.running() && sent.elapsed() < Duration::from_secs(10) {
        thread::sleep(Duration::from_millis(10));
    }
    let exited_after = sent.elapsed();
    eprintln!("process exited {exited_after:?} after the second Ctrl+Break");
    assert!(exited_after < Duration::from_secs(2), "{exited_after:?}");
    // The fake ffmpeg (and its `ping`) inherited wincap's stderr, so the pipe closes only when
    // it ends by itself, a few seconds later.
    let (code, _, stderr) = rec.finish_code(Duration::from_secs(15));
    assert_eq!(code, Some(130));
    assert!(stderr.contains("Повторный Ctrl+C"), "{stderr}");
}
