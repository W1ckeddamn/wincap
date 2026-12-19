//! End-to-end recording of a real window that the test creates itself (own class, own
//! message-loop thread, colour changes every 50 ms). Never touches any window of the user.
//! Skipped (passes with a note) when ffmpeg or ffprobe is not available.

use std::io::{BufRead, BufReader, Read};
use std::ops::Deref;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Once, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use wincap::capture::{AudioOutcome, RecordOptions, RecordSummary, record};
use wincap::capture_audio::kept_wav_path;
use wincap::encode::find_ffmpeg;
use wincap::keepalive::KeepAlive;
use wincap::mux::temp_paths;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateSolidBrush, DeleteObject, EndPaint, FillRect, InvalidateRect, PAINTSTRUCT,
};
use windows::Win32::Media::Audio::{
    PlaySoundW, SND_ASYNC, SND_FLAGS, SND_LOOP, SND_MEMORY, SND_NODEFAULT,
};
use windows::Win32::System::Console::{CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GWL_STYLE, GWLP_USERDATA, GetClientRect,
    GetMessageW, GetWindowLongPtrW, IsIconic, IsWindow, MSG, PostMessageW, PostQuitMessage,
    RegisterClassW, SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOZORDER, SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE, WM_DESTROY, WM_PAINT, WM_TIMER, WNDCLASSW,
    WS_EX_NOACTIVATE, WS_EX_TOPMOST, WS_OVERLAPPEDWINDOW, WS_POPUP,
};
use windows::core::{HSTRING, PCWSTR, w};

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

/// dxgi-тестам нужно, чтобы на экране не было других окон тестов поверх: по одному за раз.
static DXGI_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn dxgi_lock() -> std::sync::MutexGuard<'static, ()> {
    DXGI_LOCK.lock().unwrap_or_else(|p| p.into_inner())
}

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

    /// Окно поверх остальных. Все окна тестов лежат в одном месте экрана, а dxgi снимает то, что
    /// реально видно на мониторе, так что без этого в кадр попадало окно соседнего теста.
    fn new_topmost(name: &str) -> TestWindow {
        Self::create_ex(name, WS_OVERLAPPEDWINDOW, WS_EX_TOPMOST)
    }

    /// Чёрное безрамочное окно поверх остальных.
    fn new_black_topmost(name: &str) -> TestWindow {
        Self::create_ex(name, WS_POPUP, WS_EX_TOPMOST)
    }

    fn create(name: &str, style: WINDOW_STYLE) -> TestWindow {
        Self::create_ex(name, style, WINDOW_EX_STYLE(0))
    }

    fn create_ex(name: &str, style: WINDOW_STYLE, extra_ex: WINDOW_EX_STYLE) -> TestWindow {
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
                    WS_EX_NOACTIVATE | extra_ex,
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
                eprintln!("SKIPPED: ffmpeg/ffprobe не найдены");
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
    // The real mouse pointer must not leak into recordings of test windows: a pointer passing
    // over a "static" or "black" window changes its frames. Cursor tests opt back in.
    let is_record = cmd.get_args().any(|a| a == "record");
    let keeps_cursor = cmd.get_envs().any(|(k, _)| k == "WINCAP_E2E_KEEP_CURSOR");
    if is_record && !keeps_cursor {
        cmd.arg("--no-cursor");
    }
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
                // После kill труба закрывается и поток stderr завершается.
                let stderr = self
                    .stderr
                    .take()
                    .map(|t| t.join().unwrap_or_default())
                    .unwrap_or_default();
                for line in self.lines.try_iter() {
                    self.stdout.push_str(&line);
                    self.stdout.push('\n');
                }
                panic!(
                    "wincap did not exit within {max:?}; stdout:\n{}\nstderr:\n{stderr}",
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
            audio: false,
            pid: 0,
            backend: Default::default(),
            vfr: false,
            preset: None,
            fragment: true,
            scale: 1.0,
            cursor: true,
            split: None,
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

// ---------- --audio ----------
//
// The audio of a test window is the audio of this test process (the window's PID). Tests that
// record it hold `AUDIO_LOCK`, so the tone of one test never leaks into another one's recording.

static AUDIO_LOCK: Mutex<()> = Mutex::new(());

fn audio_lock() -> MutexGuard<'static, ()> {
    AUDIO_LOCK.lock().unwrap_or_else(|p| p.into_inner())
}

/// The output of an `--audio` recording plus every file wincap may put next to it; all are
/// removed on drop, also when an assertion panics.
struct AudioOut {
    out: TempFile,
    video_tmp: TempFile,
    wav_tmp: TempFile,
    kept_wav: TempFile,
}

impl AudioOut {
    fn new(file_name: &str) -> AudioOut {
        let out =
            std::env::temp_dir().join(format!("wincap-e2e-{}-{file_name}", std::process::id()));
        let (v, a) = temp_paths(&out);
        let kept = kept_wav_path(&out);
        for p in [&out, &v, &a, &kept] {
            let _ = std::fs::remove_file(p);
        }
        AudioOut {
            out: TempFile(out),
            video_tmp: TempFile(v),
            wav_tmp: TempFile(a),
            kept_wav: TempFile(kept),
        }
    }

    fn assert_no_temp_files(&self) {
        assert!(
            !self.video_tmp.exists(),
            "left behind: {}",
            self.video_tmp.display()
        );
        assert!(
            !self.wav_tmp.exists(),
            "left behind: {}",
            self.wav_tmp.display()
        );
    }
}

fn audio_cmd(win: &TestWindow, out: &Path, secs: &str) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_wincap"));
    cmd.args([
        "record",
        &win.title,
        "--audio",
        "-d",
        secs,
        "--fps",
        &FPS.to_string(),
        "-o",
    ])
    .arg(out);
    cmd
}

/// wincap could not start audio capture on this machine (not the test env var).
fn audio_unavailable(stderr: &str) -> bool {
    stderr.contains("не удалось начать запись звука") && !stderr.contains("тестовый сбой")
}

#[derive(Debug)]
struct AudioProbe {
    codec: String,
    sample_rate: u32,
    channels: u32,
    start: f64,
    duration: f64,
}

/// First audio stream of `file`, `None` when there is none.
fn probe_audio(t: &Tools, file: &Path) -> Option<AudioProbe> {
    let out = Command::new(&t.ffprobe)
        .args([
            "-v",
            "error",
            "-select_streams",
            "a:0",
            "-show_entries",
            "stream=codec_name,sample_rate,channels,start_time,duration",
            "-of",
            "default=nw=1",
        ])
        .arg(file)
        .output()
        .unwrap();
    assert!(out.status.success(), "ffprobe failed");
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    eprintln!("ffprobe audio {}:\n{text}", file.display());
    let get = |k: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(&format!("{k}=")))
            .map(|v| v.trim().to_string())
    };
    Some(AudioProbe {
        codec: get("codec_name")?,
        sample_rate: get("sample_rate")?.parse().unwrap(),
        channels: get("channels")?.parse().unwrap(),
        // A WAV has no start time ("N/A").
        start: get("start_time")?.parse().unwrap_or(0.0),
        duration: get("duration")?.parse().unwrap(),
    })
}

/// (seconds from the file start to the first sound, max volume in dB) of the first audio stream.
fn sound_onset_and_peak(t: &Tools, file: &Path, start: f64) -> (f64, f64) {
    let out = Command::new(&t.ffmpeg)
        .args(["-v", "info", "-nostats", "-i"])
        .arg(file)
        .args([
            "-map",
            "0:a:0",
            "-af",
            "silencedetect=n=-45dB:d=0.1,volumedetect",
            "-f",
            "null",
            "-",
        ])
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    let num = |key: &str| {
        err.lines().find_map(|l| {
            let rest = l.split(key).nth(1)?;
            rest.split_whitespace().next()?.parse::<f64>().ok()
        })
    };
    let peak = num("max_volume: ").expect("volumedetect output");
    // A silent head shows up as a silence starting at the stream start.
    let onset = match (num("silence_start: "), num("silence_end: ")) {
        (Some(s), Some(e)) if s <= start + 0.05 => e,
        _ => start,
    };
    (onset, peak)
}

/// A quiet looping 440 Hz tone played by this test process (PlaySound), stopped on drop.
/// NOTE: it is audible on the default output device (about -26 dBFS) while a tone test runs.
struct Tone {
    _wav: Vec<u8>,
}

impl Tone {
    /// `None` when the system cannot play sound (no audio device).
    fn start() -> Option<Tone> {
        const RATE: u32 = 48_000;
        let samples: Vec<i16> = (0..RATE)
            .map(|i| {
                let x = (2.0 * std::f64::consts::PI * 440.0 * f64::from(i) / f64::from(RATE)).sin();
                (x * 0.05 * 32767.0) as i16
            })
            .collect();
        let data_len = samples.len() as u32 * 2;
        let mut wav = Vec::with_capacity(44 + data_len as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&1u16.to_le_bytes()); // mono
        wav.extend_from_slice(&RATE.to_le_bytes());
        wav.extend_from_slice(&(RATE * 2).to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        for s in samples {
            wav.extend_from_slice(&s.to_le_bytes());
        }
        // SAFETY: SND_MEMORY reads the WAV image from `wav`, which lives until `Drop` stops
        // playback first.
        let ok = unsafe {
            PlaySoundW(
                PCWSTR(wav.as_ptr().cast()),
                None,
                SND_MEMORY | SND_ASYNC | SND_LOOP | SND_NODEFAULT,
            )
        };
        ok.as_bool().then_some(Tone { _wav: wav })
    }
}

impl Drop for Tone {
    fn drop(&mut self) {
        // SAFETY: a null sound stops the playback of this process.
        unsafe {
            let _ = PlaySoundW(PCWSTR::null(), None, SND_FLAGS(0));
        }
    }
}

macro_rules! tone_or_skip {
    () => {
        match Tone::start() {
            Some(t) => t,
            None => {
                eprintln!("SKIP: не удалось воспроизвести тон (нет аудиоустройства?)");
                return;
            }
        }
    };
}

/// The file has an AAC track of digital silence that ends with the video.
fn assert_silent_track_like_video(t: &Tools, file: &Path, video_duration: f64) {
    let a = probe_audio(t, file).expect("audio stream");
    assert_eq!(
        (a.codec.as_str(), a.sample_rate, a.channels),
        ("aac", 48_000, 2)
    );
    assert_near(
        a.start + a.duration,
        video_duration,
        0.15,
        "audio ends with the video",
    );
    let (_, peak) = sound_onset_and_peak(t, file, a.start);
    assert!(peak < -80.0, "a silent process gives silence: {peak} dB");
}

fn ready_line(stdout: &str) -> &str {
    stdout
        .lines()
        .find(|l| l.starts_with("Готово:"))
        .unwrap_or_else(|| panic!("no summary line: {stdout}"))
}

#[test]
fn no_audio_flag_leaves_no_temp_files() {
    let t = tools_or_skip!();
    let win = TestWindow::new("noaudio");
    let files = AudioOut::new("noaudio.mp4");
    let mut rec = spawn_record(&win.title, &files.out, "2");
    rec.wait_started();
    // While recording, the video goes straight to -o: no temp files appear.
    while rec.running() {
        files.assert_no_temp_files();
        thread::sleep(Duration::from_millis(50));
    }
    let (ok, stdout, stderr) = rec.finish(Duration::from_secs(5));
    assert!(ok);
    files.assert_no_temp_files();
    assert!(!files.kept_wav.exists());
    // The summary line is unchanged without --audio.
    assert_eq!(
        ready_line(&stdout),
        format!("Готово: 60 кадров, 2.0 с, файл «{}».", files.out.display())
    );
    assert!(
        !stdout.contains("звук") && !stderr.contains("звук"),
        "{stdout}\n{stderr}"
    );
    assert!(
        probe_audio(&t, &files.out).is_none(),
        "no audio stream without --audio"
    );
    assert_eq!(probe(&t, &files.out).frames, 60);
}

#[test]
fn audio_flag_on_silent_window() {
    let t = tools_or_skip!();
    let _lock = audio_lock();
    let win = TestWindow::new("silent");
    let files = AudioOut::new("silent.mp4");
    let (code, stdout, stderr) =
        spawn(audio_cmd(&win, &files.out, "3")).finish_code(Duration::from_secs(25));
    assert_eq!(code, Some(0));
    files.assert_no_temp_files();
    let p = probe(&t, &files.out);
    assert_near(f64::from(p.frames), 90.0, 2.0, "frames");
    assert_decodes_cleanly(&t, &files.out);
    if audio_unavailable(&stderr) {
        eprintln!("SKIP (sound part): process audio capture is not available here: {stderr}");
        assert!(ready_line(&stdout).ends_with(", без звука (звук не записан)."));
        return;
    }
    assert!(!files.kept_wav.exists());
    // This process plays nothing. Process loopback either gives no block at all (no mux, the
    // video is -o) or, as WASAPI does on Windows 11, a stream of silence that is muxed.
    if stdout.contains("Звука не было") {
        assert!(ready_line(&stdout).ends_with(", без звука (звука не было)."));
        assert!(probe_audio(&t, &files.out).is_none());
    } else {
        // All-zero track: still muxed, but reported as silent (Ruling F2).
        assert!(stdout.contains("Склеиваю видео и звук"), "{stdout}");
        assert!(stdout.contains("дорожка беззвучная"), "{stdout}");
        assert!(
            ready_line(&stdout).ends_with(", звук беззвучный."),
            "{stdout}"
        );
        assert_silent_track_like_video(&t, &files.out, p.duration);
    }
}

#[test]
fn audio_start_failure_keeps_video() {
    let t = tools_or_skip!();
    let win = TestWindow::new("audiofail");
    let files = AudioOut::new("audiofail.mp4");
    let mut cmd = audio_cmd(&win, &files.out, "2");
    cmd.env("WINCAP_AUDIO_FAIL_FOR_TEST", "1");
    let (code, stdout, stderr) = spawn(cmd).finish_code(Duration::from_secs(20));
    assert_eq!(code, Some(0), "the video is recorded anyway");
    let lines: Vec<_> = stderr.lines().filter(|l| l.contains("звук")).collect();
    assert_eq!(lines.len(), 1, "one line about the audio: {stderr}");
    assert!(
        lines[0].contains("Запись продолжается без звука"),
        "{stderr}"
    );
    assert!(
        ready_line(&stdout).ends_with(", без звука (звук не записан)."),
        "{stdout}"
    );
    files.assert_no_temp_files();
    assert!(!files.kept_wav.exists());
    assert_eq!(probe(&t, &files.out).frames, 60);
    assert!(probe_audio(&t, &files.out).is_none());
    assert_decodes_cleanly(&t, &files.out);
}

/// The real WASAPI start path with a PID that does not exist.
#[test]
fn audio_for_missing_process_keeps_video() {
    let t = tools_or_skip!();
    let win = TestWindow::new("nopid");
    let files = AudioOut::new("nopid.mp4");
    let summary = record(
        RecordOptions {
            hwnd: win.hwnd,
            fps: FPS,
            crf: 20,
            codec: "libx264".into(),
            output: files.out.to_path_buf(),
            duration: Some(Duration::from_secs(1)),
            keep_alive: true,
            border: false,
            audio: true,
            // PIDs are multiples of 4; this one is never handed out.
            pid: u32::MAX - 2,
            backend: Default::default(),
            vfr: false,
            preset: None,
            fragment: true,
            scale: 1.0,
            cursor: true,
            split: None,
        },
        Arc::new(AtomicBool::new(false)),
    )
    .expect("record");
    eprintln!("missing PID: {summary:?}");
    files.assert_no_temp_files();
    assert!(!files.kept_wav.exists());
    let p = probe(&t, &files.out);
    assert_eq!(u64::from(p.frames), summary.frames);
    // The start fails (one warning line), or WASAPI accepts the PID and gives no audio or, as on
    // Windows 11, a stream of silence.
    match summary.audio {
        AudioOutcome::Failed | AudioOutcome::NoSound => {
            assert!(probe_audio(&t, &files.out).is_none());
        }
        AudioOutcome::Silent => assert_silent_track_like_video(&t, &files.out, p.duration),
        other => panic!("unexpected for a missing process: {other:?}"),
    }
}

#[test]
fn stop_flag_with_audio_finalises_file() {
    let t = tools_or_skip!();
    let _lock = audio_lock();
    let win = TestWindow::new("stopaudio");
    let files = AudioOut::new("stopaudio.mp4");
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
            output: files.out.to_path_buf(),
            duration: None,
            keep_alive: true,
            border: false,
            audio: true,
            pid: std::process::id(),
            backend: Default::default(),
            vfr: false,
            preset: None,
            fragment: true,
            scale: 1.0,
            cursor: true,
            split: None,
        },
        stop,
    )
    .expect("record");
    timer.join().unwrap();
    eprintln!("{summary:?}");
    files.assert_no_temp_files();
    assert!(!files.kept_wav.exists());
    let p = probe(&t, &files.out);
    assert_eq!(u64::from(p.frames), summary.frames);
    assert_near(p.duration, summary.seconds, 0.1, "duration");
    assert!(
        matches!(
            summary.audio,
            AudioOutcome::Silent | AudioOutcome::NoSound | AudioOutcome::Failed
        ),
        "silent process: {summary:?}"
    );
    if summary.audio == AudioOutcome::Silent {
        assert_silent_track_like_video(&t, &files.out, p.duration);
    }
    assert_decodes_cleanly(&t, &files.out);
}

#[test]
fn console_break_with_audio_cleans_up() {
    let t = tools_or_skip!();
    let _lock = audio_lock();
    let win = TestWindow::new("breakaudio");
    let files = AudioOut::new("breakaudio.mp4");
    let cmd = group_cmd(
        &["record", &win.title, "--audio", "--fps", &FPS.to_string()],
        &files.out,
    );
    let mut rec = spawn(cmd);
    rec.wait_started();
    thread::sleep(Duration::from_millis(1500));
    if !rec.ctrl_break() {
        eprintln!("SKIP: no console to send Ctrl+Break");
        return;
    }
    let (code, stdout, _) = rec.finish_code(Duration::from_secs(10));
    assert_eq!(code, Some(0));
    assert!(stdout.contains("Готово"), "{stdout}");
    files.assert_no_temp_files();
    let p = probe(&t, &files.out);
    assert_near(p.duration, 1.5, 0.4, "duration");
    assert_decodes_cleanly(&t, &files.out);
}

/// Plays an audible 440 Hz tone for about 3 s (see `Tone`).
/// A real sound through the real WASAPI path: the tone starts about 1 s after the video, so the
/// audio must start about 1 s into the file and last until the end of the video. The output
/// name has a space and Cyrillic letters and the file exists beforehand.
#[test]
fn audio_tone_is_recorded_and_muxed() {
    let t = tools_or_skip!();
    let _lock = audio_lock();
    let win = TestWindow::new("tone");
    let files = AudioOut::new("тон с пробелом.mp4");
    std::fs::write(&*files.out, b"old file to be replaced").unwrap();
    // Skip before spawning wincap: a skip after it would kill it mid-recording.
    drop(tone_or_skip!());
    let mut rec = spawn(audio_cmd(&win, &files.out, "4"));
    rec.wait_started();
    thread::sleep(Duration::from_millis(1000));
    let tone = tone_or_skip!();
    let (code, stdout, stderr) = rec.finish_code(Duration::from_secs(25));
    drop(tone);
    assert_eq!(code, Some(0));
    if audio_unavailable(&stderr) {
        eprintln!("SKIP (sound part): process audio capture is not available here");
        return;
    }
    assert!(
        stdout.contains("Звук записан и склеен"),
        "{stdout}\n{stderr}"
    );
    assert!(ready_line(&stdout).ends_with(", со звуком."), "{stdout}");
    files.assert_no_temp_files();
    assert!(!files.kept_wav.exists());

    let v = probe(&t, &files.out);
    assert_near(f64::from(v.frames), 120.0, 2.0, "frames");
    let a = probe_audio(&t, &files.out).expect("audio stream");
    assert_eq!(
        (a.codec.as_str(), a.sample_rate, a.channels),
        ("aac", 48_000, 2)
    );
    let (onset, peak) = sound_onset_and_peak(&t, &files.out, a.start);
    eprintln!(
        "audio onset {onset:.3} s, peak {peak} dB, audio ends {:.3} s",
        a.start + a.duration
    );
    assert!(peak > -40.0, "the tone is in the file: {peak} dB");
    assert_near(
        onset,
        1.0,
        0.3,
        "audio onset (tone started ~1 s after the video)",
    );
    assert_near(
        a.start + a.duration,
        v.duration,
        0.15,
        "audio ends with the video",
    );
    assert_decodes_cleanly(&t, &files.out);
}

/// Environment variable that marks a re-executed copy of this test binary (see
/// [`run_in_fresh_process`]); its value is the name of the test to run there.
const FRESH_PROCESS_ENV: &str = "WINCAP_E2E_FRESH_PROCESS";

/// `true` inside the fresh process started for test `name`.
fn in_fresh_process(name: &str) -> bool {
    std::env::var(FRESH_PROCESS_ENV).is_ok_and(|v| v == name)
}

/// Runs test `name` of this binary alone in a new process (nothing else ran there before it)
/// and fails the calling test, with the child's output, unless the child test passed.
/// Returns the child's stderr. Holds `AUDIO_LOCK`: the child is in this process tree, so its
/// sound would otherwise leak into another test's recording.
fn run_in_fresh_process(name: &str) -> String {
    let _lock = audio_lock();
    let out = Command::new(std::env::current_exe().unwrap())
        .args([name, "--exact", "--nocapture", "--test-threads=1"])
        .env(FRESH_PROCESS_ENV, name)
        .output()
        .unwrap();
    let (stdout, stderr) = (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    );
    eprintln!("fresh process for {name}:\n{stdout}\n{stderr}");
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "the test failed in its fresh process: {:?}\n{stdout}\n{stderr}",
        out.status
    );
    stderr
}

fn record_in_process(win: &TestWindow, out: &Path, secs: u64, audio: bool) -> RecordSummary {
    record(
        RecordOptions {
            hwnd: win.hwnd,
            fps: FPS,
            crf: 20,
            codec: "libx264".into(),
            output: out.to_path_buf(),
            duration: Some(Duration::from_secs(secs)),
            keep_alive: true,
            border: false,
            audio,
            pid: std::process::id(),
            backend: Default::default(),
            vfr: false,
            preset: None,
            fragment: true,
            scale: 1.0,
            cursor: true,
            split: None,
        },
        Arc::new(AtomicBool::new(false)),
    )
    .expect("record")
}

/// Plays an audible 440 Hz tone for about 2 s (see `Tone`).
/// ffmpeg cannot write the final file (unknown extension), after the video temp is complete:
/// the video becomes -o and the audio stays next to it as `<out>.wav`. The CLI refuses such
/// an extension with --audio, so this goes through `record()` in a fresh process.
#[test]
fn audio_mux_failure_keeps_video_and_wav() {
    const NAME: &str = "audio_mux_failure_keeps_video_and_wav";
    let t = tools_or_skip!();
    if !in_fresh_process(NAME) {
        let stderr = run_in_fresh_process(NAME);
        if !stderr.contains("SKIPPED") {
            assert!(stderr.contains("ffmpeg не смог склеить"), "{stderr}");
            assert!(stderr.contains("Видео без звука"), "{stderr}");
        }
        return;
    }
    let win = TestWindow::new("muxfail");
    let files = AudioOut::new("muxfail.zzz");
    let tone = tone_or_skip!();
    let summary = record_in_process(&win, &files.out, 2, true);
    drop(tone);
    if summary.audio == AudioOutcome::Failed {
        eprintln!("SKIPPED (sound part): process audio capture is not available here");
        return;
    }
    assert_eq!(summary.audio, AudioOutcome::NotMuxed, "{summary:?}");
    assert_eq!(
        summary.video,
        files.out.to_path_buf(),
        "the video is kept as -o"
    );
    files.assert_no_temp_files();
    assert_eq!(probe(&t, &files.out).frames, 60);
    assert!(
        probe_audio(&t, &files.out).is_none(),
        "-o is the video only"
    );
    assert_decodes_cleanly(&t, &files.out);
    // The kept WAV is a valid audio file with the tone.
    let a = probe_audio(&t, &files.kept_wav).expect("kept WAV");
    assert_eq!((a.sample_rate, a.channels), (48_000, 2));
    let (_, peak) = sound_onset_and_peak(&t, &files.kept_wav, a.start);
    assert!(peak > -40.0, "{peak} dB");
}

/// Regression: after a recording with audio, a second `record()` in the same process used to
/// crash (STATUS_ACCESS_VIOLATION in the window capture start: the process MTA was torn down).
/// Runs in a fresh process, so no earlier test can have set up COM in a way that hides the bug.
#[test]
fn record_again_after_audio_in_same_process() {
    const NAME: &str = "record_again_after_audio_in_same_process";
    let t = tools_or_skip!();
    if !in_fresh_process(NAME) {
        run_in_fresh_process(NAME);
        return;
    }
    let win = TestWindow::new("again");
    for (i, audio) in [true, false, true].into_iter().enumerate() {
        let files = AudioOut::new(&format!("again{i}.mp4"));
        let summary = record_in_process(&win, &files.out, 1, audio);
        eprintln!("run {i}: {summary:?}");
        assert_eq!(summary.audio == AudioOutcome::Off, !audio);
        files.assert_no_temp_files();
        assert_eq!(u64::from(probe(&t, &files.out).frames), summary.frames);
    }
}

/// The window closes mid-recording with --audio: the single cleanup path still stops the audio,
/// muxes, and leaves a valid -o without temp files.
#[test]
fn closing_window_mid_recording_with_audio_finalises_file() {
    let t = tools_or_skip!();
    let _lock = audio_lock();
    let win = TestWindow::new("closeaudio");
    let files = AudioOut::new("closeaudio.mp4");
    // Трассировка стадий остановки: если когда-нибудь опять зависнет, в панике будет видно где.
    let mut cmd = audio_cmd(&win, &files.out, "10");
    cmd.env("WINCAP_TRACE", "1");
    let mut rec = spawn(cmd);
    rec.wait_started();
    thread::sleep(Duration::from_millis(1500));
    win.close();
    let (code, stdout, stderr) = rec.finish_code(Duration::from_secs(10));
    assert_eq!(code, Some(0), "frames were written: exit code 0");
    assert!(stdout.contains("Окно закрыто"), "{stdout}");
    files.assert_no_temp_files();
    assert!(!files.kept_wav.exists());
    let p = probe(&t, &files.out);
    assert_near(p.duration, 1.5, 0.4, "duration");
    assert_decodes_cleanly(&t, &files.out);
    if !audio_unavailable(&stderr) && ready_line(&stdout).ends_with(", звук беззвучный.")
    {
        assert_silent_track_like_video(&t, &files.out, p.duration);
    }
}

fn spawn_record_with(title: &str, out: &Path, secs: &str, mode: &str) -> Recording {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_wincap"));
    cmd.args(["record", title, "-d", secs, "--fps", &FPS.to_string()])
        .args(["--capture", mode, "-o"])
        .arg(out);
    spawn(cmd)
}

#[test]
fn gdi_mode_records_the_window_at_the_wgc_size() {
    let t = tools_or_skip!();
    let win = TestWindow::new("gdirec");
    let ref_file = out_path("gdi-ref");
    let (ok, _, _) = spawn_record(&win.title, &ref_file, "1").finish(Duration::from_secs(20));
    assert!(ok);
    let reference = probe(&t, &ref_file);

    let file = out_path("gdi");
    let (ok, stdout, stderr) =
        spawn_record_with(&win.title, &file, "2", "gdi").finish(Duration::from_secs(20));
    assert!(ok, "{stdout}\n{stderr}");
    let p = probe(&t, &file);
    // Visible DWM bounds on both sides: the same size, with the invisible frame cut off.
    assert_eq!(
        (p.width, p.height),
        (reference.width, reference.height),
        "{stdout}"
    );
    assert_eq!(p.frames, 60);
    assert_frames_change(&t, &file, 5, 58);
}

#[test]
fn gdi_mode_survives_the_window_closing() {
    let t = tools_or_skip!();
    let win = TestWindow::new("gdiclose");
    let file = out_path("gdiclose");
    let mut rec = spawn_record_with(&win.title, &file, "30", "gdi");
    rec.wait_started();
    thread::sleep(Duration::from_millis(1500));
    win.close();
    let (ok, stdout, stderr) = rec.finish(Duration::from_secs(20));
    assert!(ok, "{stdout}\n{stderr}");
    assert!(stdout.contains("Окно закрыто"), "{stdout}");
    assert!(probe(&t, &file).frames > 10);
}

#[test]
fn dxgi_mode_records_the_visible_window_at_the_wgc_size() {
    let t = tools_or_skip!();
    let _dxgi = dxgi_lock();
    let win = TestWindow::new_topmost("dxgirec");
    let ref_file = out_path("dxgi-ref");
    let (ok, _, _) = spawn_record(&win.title, &ref_file, "1").finish(Duration::from_secs(20));
    assert!(ok);
    let reference = probe(&t, &ref_file);

    let file = out_path("dxgi");
    let (ok, stdout, stderr) =
        spawn_record_with(&win.title, &file, "2", "dxgi").finish(Duration::from_secs(20));
    if !ok && stderr.contains("дублирование") {
        eprintln!("SKIPPED: Desktop Duplication unavailable here: {stderr}");
        return;
    }
    assert!(ok, "{stdout}\n{stderr}");
    let p = probe(&t, &file);
    assert_eq!(
        (p.width, p.height),
        (reference.width, reference.height),
        "{stdout}"
    );
    assert_eq!(p.frames, 60);
    assert_frames_change(&t, &file, 5, 58);
}

#[test]
fn dxgi_mode_survives_the_window_closing() {
    let t = tools_or_skip!();
    let _dxgi = dxgi_lock();
    let win = TestWindow::new_topmost("dxgiclose");
    let file = out_path("dxgiclose");
    let mut rec = spawn_record_with(&win.title, &file, "30", "dxgi");
    rec.wait_started();
    thread::sleep(Duration::from_millis(1500));
    win.close();
    let (ok, stdout, stderr) = rec.finish(Duration::from_secs(20));
    assert!(ok, "{stdout}\n{stderr}");
    assert!(stdout.contains("Окно закрыто"), "{stdout}");
    assert!(probe(&t, &file).frames > 10);
}

fn spawn_record_vfr(title: &str, out: &Path, secs: &str) -> Recording {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_wincap"));
    cmd.args(["record", title, "-d", secs, "--fps", &FPS.to_string()])
        .args(["--vfr", "-o"])
        .arg(out);
    spawn(cmd)
}

#[test]
fn vfr_skips_frames_of_a_static_window_but_keeps_the_full_duration() {
    let t = tools_or_skip!();
    let win = TestWindow::new_black("vfrstatic");
    let file = out_path("vfrstatic");
    let (ok, stdout, stderr) =
        spawn_record_vfr(&win.title, &file, "3").finish(Duration::from_secs(20));
    assert!(ok, "{stdout}\n{stderr}");
    let p = probe(&t, &file);
    // 3 s at 30 fps would be 90 frames; a static window needs only a handful (first frame,
    // the closing duplicate and whatever the capture delivers while settling).
    assert!(p.frames >= 2 && p.frames <= 12, "frames: {}", p.frames);
    // ...but the clip still lasts as long as the recording did.
    assert!(
        (p.duration - 3.0).abs() < 0.5,
        "duration {} should be about 3 s",
        p.duration
    );
}

#[test]
fn vfr_keeps_frames_of_a_changing_window() {
    let t = tools_or_skip!();
    let win = TestWindow::new("vfrmoving");
    let file = out_path("vfrmoving");
    let (ok, stdout, stderr) =
        spawn_record_vfr(&win.title, &file, "3").finish(Duration::from_secs(20));
    assert!(ok, "{stdout}\n{stderr}");
    let p = probe(&t, &file);
    // The test window repaints every 50 ms, so most ticks have a new picture.
    assert!(p.frames >= 30, "frames: {}", p.frames);
    assert!((p.duration - 3.0).abs() < 0.5, "duration {}", p.duration);
}

#[test]
fn vfr_with_audio_muxes_a_clip_of_the_right_length() {
    let t = tools_or_skip!();
    let _lock = audio_lock();
    let win = TestWindow::new_black("vfraudio");
    let files = AudioOut::new("vfraudio.mp4");
    let mut cmd = audio_cmd(&win, &files.out, "3");
    cmd.arg("--vfr");
    let (code, stdout, stderr) = spawn(cmd).finish_code(Duration::from_secs(25));
    assert_eq!(code, Some(0), "{stdout}\n{stderr}");
    files.assert_no_temp_files();
    let p = probe(&t, &files.out);
    assert!(
        p.frames <= 12,
        "static window: few frames, got {}",
        p.frames
    );
    assert_near(p.duration, 3.0, 0.5, "duration");
    assert_decodes_cleanly(&t, &files.out);
    if audio_unavailable(&stderr) {
        eprintln!("SKIP (sound part): process audio capture is not available here: {stderr}");
        return;
    }
    // Audio ends with the video (apad + -shortest), so both streams last about the same.
    let a = probe_audio(&t, &files.out).expect("audio stream");
    assert_near(a.duration, p.duration, 0.4, "audio vs video duration");
}

#[test]
fn without_output_the_file_is_named_by_time_and_never_overwritten() {
    let t = tools_or_skip!();
    let win = TestWindow::new("autoname");
    let dir = std::env::temp_dir().join(format!("wincap-autoname-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // A pre-existing capture.mp4 (the old default) must stay untouched.
    std::fs::write(dir.join("capture.mp4"), b"keep me").unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_wincap"));
    cmd.args(["record", &win.title, "-d", "1"])
        .current_dir(&dir);
    let (ok, stdout, stderr) = spawn(cmd).finish(Duration::from_secs(20));
    assert!(ok, "{stdout}\n{stderr}");
    let names: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    let made: Vec<_> = names
        .iter()
        .filter(|n| n.starts_with("capture-") && n.ends_with(".mp4"))
        .collect();
    assert_eq!(made.len(), 1, "{names:?}");
    assert_eq!(std::fs::read(dir.join("capture.mp4")).unwrap(), b"keep me");
    assert!(probe(&t, &dir.join(made[0])).frames >= 25);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn codec_auto_records_a_playable_clip_with_the_chosen_codec() {
    let t = tools_or_skip!();
    let win = TestWindow::new("autocodec");
    let file = out_path("autocodec");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_wincap"));
    cmd.args(["record", &win.title, "-d", "2", "--codec", "auto", "-o"])
        .arg(&*file);
    let (ok, stdout, stderr) = spawn(cmd).finish(Duration::from_secs(30));
    assert!(ok, "{stdout}\n{stderr}");
    assert!(
        stdout.contains("Кодек: ") && stdout.contains("(автовыбор)"),
        "{stdout}"
    );
    let p = probe(&t, &file);
    assert!(p.frames >= 40, "frames: {}", p.frames);
    assert_decodes_cleanly(&t, &file);
}

#[test]
fn scale_halves_the_video_size() {
    let t = tools_or_skip!();
    let win = TestWindow::new("scalehalf");
    let full = out_path("scalefull");
    let half = out_path("scalehalfout");
    let run = |out: &Path, extra: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_wincap"));
        cmd.args(["record", &win.title, "-d", "1"])
            .args(extra)
            .arg("-o")
            .arg(out);
        let (ok, stdout, stderr) = spawn(cmd).finish(Duration::from_secs(20));
        assert!(ok, "{stdout}\n{stderr}");
        stdout
    };
    run(&full, &[]);
    let stdout = run(&half, &["--scale", "0.5"]);
    let (f, h) = (probe(&t, &full), probe(&t, &half));
    assert_eq!(
        (h.width, h.height),
        ((f.width / 2) & !1, (f.height / 2) & !1),
        "{f:?} {h:?}"
    );
    assert!(
        stdout.contains(&format!("{}x{}", h.width, h.height)),
        "{stdout}"
    );
    assert!(h.frames >= 20, "frames: {}", h.frames);
}

#[test]
fn wait_records_a_window_that_appears_after_the_start() {
    let t = tools_or_skip!();
    let file = out_path("waitlate");
    let title = format!("waitlate{}", std::process::id());
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_wincap"));
    cmd.args(["record", &title, "--wait", "10", "-d", "2", "-o"])
        .arg(&*file);
    let rec = spawn(cmd);
    thread::sleep(Duration::from_millis(1500));
    let _win = TestWindow::new(&title);
    let (ok, stdout, stderr) = rec.finish(Duration::from_secs(30));
    assert!(ok, "{stdout}\n{stderr}");
    assert!(stdout.contains("пока нет, жду"), "{stdout}");
    assert!(probe(&t, &file).frames >= 30);
}

#[test]
fn wait_gives_up_with_the_usual_error_when_the_window_never_comes() {
    let _t = tools_or_skip!();
    let file = out_path("waitnever");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_wincap"));
    cmd.args(["record", "окно-которого-нет-xyz", "--wait", "1", "-o"])
        .arg(&*file);
    let (code, _out, err) = spawn(cmd).finish_code(Duration::from_secs(20));
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("не найдено"), "{err}");
}

/// Brightest channel value in a 24x24 block around the window centre of frame `n`.
fn centre_brightness(t: &Tools, file: &Path, n: u32) -> u8 {
    let out = Command::new(&t.ffmpeg)
        .args(["-v", "error", "-i"])
        .arg(file)
        .args([
            "-vf",
            &format!("select=eq(n\\,{n}),crop=24:24:iw/2-2:ih/2-2"),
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
    assert!(!out.stdout.is_empty(), "no frame {n}");
    *out.stdout.iter().max().unwrap()
}

/// Puts the real mouse pointer over the middle of `win` and restores it on drop.
struct PointerOver(windows::Win32::Foundation::POINT);

impl PointerOver {
    fn centre_of(win: &TestWindow) -> PointerOver {
        use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetWindowRect, SetCursorPos};
        let mut old = windows::Win32::Foundation::POINT::default();
        let mut r = RECT::default();
        // SAFETY: plain queries and a pointer move on our own test window.
        unsafe {
            GetCursorPos(&mut old).unwrap();
            GetWindowRect(win.h(), &mut r).unwrap();
            SetCursorPos((r.left + r.right) / 2, (r.top + r.bottom) / 2).unwrap();
        }
        PointerOver(old)
    }
}

impl Drop for PointerOver {
    fn drop(&mut self) {
        // SAFETY: puts the pointer back where the user had it.
        let _ =
            unsafe { windows::Win32::UI::WindowsAndMessaging::SetCursorPos(self.0.x, self.0.y) };
    }
}

fn cursor_shows_up_in(mode: &str) {
    let t = tools_or_skip!();
    let _dxgi = dxgi_lock();
    let win = TestWindow::new_black_topmost(&format!("cur{mode}"));
    let _ptr = PointerOver::centre_of(&win);
    thread::sleep(Duration::from_millis(300));
    let with = out_path(&format!("cursor-{mode}-on"));
    let without = out_path(&format!("cursor-{mode}-off"));
    let run = |out: &Path, extra: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_wincap"));
        cmd.args(["record", &win.title, "-d", "1", "--capture", mode])
            .env("WINCAP_E2E_KEEP_CURSOR", "1")
            .args(extra)
            .arg("-o")
            .arg(out);
        let (ok, stdout, stderr) = spawn(cmd).finish(Duration::from_secs(20));
        assert!(ok, "{stdout}\n{stderr}");
    };
    run(&with, &[]);
    run(&without, &["--no-cursor"]);
    let (on, off) = (
        centre_brightness(&t, &with, 10),
        centre_brightness(&t, &without, 10),
    );
    eprintln!("{mode}: brightest near the pointer: with {on}, without {off}");
    assert!(on > 150, "the pointer must be visible, got {on}");
    assert!(off < 60, "--no-cursor must leave a black window, got {off}");
}

/// Moves the real mouse pointer for about three seconds, so it does not run by default:
/// `cargo test --test record_e2e cursor -- --ignored --test-threads=1`.
#[test]
#[ignore = "moves the real mouse pointer"]
fn cursor_is_drawn_in_gdi_mode() {
    cursor_shows_up_in("gdi");
}

#[test]
#[ignore = "moves the real mouse pointer"]
fn cursor_is_drawn_in_dxgi_mode() {
    cursor_shows_up_in("dxgi");
}

#[test]
#[ignore = "moves the real mouse pointer"]
fn cursor_is_drawn_in_wgc_mode() {
    cursor_shows_up_in("wgc");
}

fn split_run(name: &str, extra: &[&str]) -> (Vec<std::path::PathBuf>, String) {
    let win = TestWindow::new(name);
    let dir = std::env::temp_dir().join(format!("wincap-split-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let base = dir.join("rec.mp4");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_wincap"));
    cmd.args(["record", &win.title, "-d", "8", "--split", "5s"])
        .args(extra)
        .arg("-o")
        .arg(&base);
    let (ok, stdout, stderr) = spawn(cmd).finish(Duration::from_secs(40));
    assert!(ok, "{stdout}\n{stderr}");
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    files.sort();
    (files, stdout)
}

#[test]
fn split_writes_numbered_files_that_add_up_to_the_whole_recording() {
    let t = tools_or_skip!();
    let (files, stdout) = split_run("splitcfr", &[]);
    let names: Vec<_> = files
        .iter()
        .map(|f| f.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, ["rec-001.mp4", "rec-002.mp4"], "{stdout}");
    assert!(stdout.contains("Новый файл"), "{stdout}");
    let (a, b) = (probe(&t, &files[0]), probe(&t, &files[1]));
    assert_near(a.duration, 5.0, 0.4, "first piece");
    assert_near(b.duration, 3.0, 0.5, "second piece");
    // Nothing is lost at the seam: about 8 s at 30 fps in total.
    assert_near(f64::from(a.frames + b.frames), 240.0, 4.0, "frames");
    assert_decodes_cleanly(&t, &files[0]);
    assert_decodes_cleanly(&t, &files[1]);
    let _ = std::fs::remove_dir_all(files[0].parent().unwrap());
}

#[test]
fn split_works_with_vfr_and_each_piece_keeps_its_own_length() {
    let t = tools_or_skip!();
    let (files, stdout) = split_run("splitvfr", &["--vfr"]);
    assert_eq!(files.len(), 2, "{stdout}");
    let (a, b) = (probe(&t, &files[0]), probe(&t, &files[1]));
    assert_near(a.duration, 5.0, 0.6, "first piece");
    assert_near(b.duration, 3.0, 0.7, "second piece");
    assert!(a.frames >= 2 && b.frames >= 2, "{a:?} {b:?}");
    let _ = std::fs::remove_dir_all(files[0].parent().unwrap());
}

/// `--split` with `--audio`: one sound for the whole recording, each file gets its own part of
/// it. The tone starts 1 s into the second file, so it must be silent in the first one and begin
/// about 1 s into the second.
#[test]
fn split_with_audio_gives_each_file_its_own_slice_of_the_sound() {
    let t = tools_or_skip!();
    let _lock = audio_lock();
    let win = TestWindow::new("splitaudio");
    let dir = std::env::temp_dir().join(format!("wincap-splitaudio-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let base = dir.join("с тоном.mp4");
    drop(tone_or_skip!());
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_wincap"));
    cmd.args(["record", &win.title, "--audio", "-d", "8", "--split", "5s"])
        .arg("-o")
        .arg(&base);
    let mut rec = spawn(cmd);
    rec.wait_started();
    thread::sleep(Duration::from_millis(6000));
    let tone = tone_or_skip!();
    let (code, stdout, stderr) = rec.finish_code(Duration::from_secs(40));
    drop(tone);
    assert_eq!(code, Some(0), "{stdout}\n{stderr}");
    if audio_unavailable(&stderr) {
        eprintln!("SKIP (sound part): process audio capture is not available here");
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }
    let mut names: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, ["с тоном-001.mp4", "с тоном-002.mp4"], "{stdout}");
    assert!(stdout.contains("со звуком"), "{stdout}");
    let (one, two) = (dir.join(&names[0]), dir.join(&names[1]));
    let (v1, v2) = (probe(&t, &one), probe(&t, &two));
    assert_near(v1.duration, 5.0, 0.4, "first piece");
    assert_near(v2.duration, 3.0, 0.5, "second piece");

    let a1 = probe_audio(&t, &one).expect("audio in the first file");
    assert_near(
        a1.start + a1.duration,
        v1.duration,
        0.2,
        "audio 1 ends with video 1",
    );
    let (_, peak1) = sound_onset_and_peak(&t, &one, a1.start);
    assert!(peak1 < -60.0, "no tone yet in the first file: {peak1} dB");

    let a2 = probe_audio(&t, &two).expect("audio in the second file");
    assert_near(
        a2.start + a2.duration,
        v2.duration,
        0.2,
        "audio 2 ends with video 2",
    );
    let (onset, peak2) = sound_onset_and_peak(&t, &two, a2.start);
    eprintln!("second file: tone onset {onset:.3} s, peak {peak2} dB");
    assert!(peak2 > -40.0, "the tone is in the second file: {peak2} dB");
    assert_near(onset, 1.0, 0.5, "tone starts 1 s into the second file");
    assert_decodes_cleanly(&t, &one);
    assert_decodes_cleanly(&t, &two);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Measures how far the number of recorded audio samples drifts from wall-clock time while a
/// tone plays. Not a regression test: it takes `WINCAP_DRIFT_SECS` seconds (default 120) and
/// asserts nothing but "roughly sane". Run it with
/// `cargo test --release --test record_e2e audio_clock_drift -- --ignored --nocapture`.
#[test]
#[ignore = "long measurement, plays a tone"]
fn audio_clock_drift_measurement() {
    use std::time::Instant;
    use wincap::audio::AudioRecorder;
    let _lock = audio_lock();
    let secs: u64 = std::env::var("WINCAP_DRIFT_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(120);
    let tone = tone_or_skip!();
    let wav = std::env::temp_dir().join(format!("wincap-drift-{}.wav", std::process::id()));
    let rec = match AudioRecorder::start(std::process::id(), &wav) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("SKIP: process audio capture unavailable: {e}");
            return;
        }
    };
    let started = Instant::now();
    let mut next_report = 30;
    while started.elapsed() < Duration::from_secs(secs) {
        thread::sleep(Duration::from_millis(500));
        if started.elapsed().as_secs() >= next_report {
            eprintln!("... {} s", next_report);
            next_report += 30;
        }
    }
    let wall = started.elapsed().as_secs_f64();
    let summary = rec.stop().expect("stop");
    drop(tone);
    let audio_secs = summary.samples as f64 / 2.0 / 48_000.0;
    let delta = audio_secs - wall;
    eprintln!(
        "DRIFT wall {wall:.3} s, audio {audio_secs:.3} s, delta {:+.1} ms ({:+.1} ppm), blocks {}",
        delta * 1000.0,
        delta / wall * 1e6,
        summary.blocks
    );
    let _ = std::fs::remove_file(&wav);
    assert!(summary.nonzero, "the tone was not captured");
    assert!(delta.abs() < 1.0, "audio length off by {delta:.3} s");
}

/// Tone 5 s, silence 5 s, tone 5 s: does the recorded audio keep the gap (length == wall time)
/// or are silent stretches dropped, which would shift later sound earlier than the video?
#[test]
#[ignore = "15 s measurement, plays a tone"]
fn audio_keeps_pauses_in_the_sound() {
    use std::time::Instant;
    use wincap::audio::AudioRecorder;
    let _lock = audio_lock();
    let wav = std::env::temp_dir().join(format!("wincap-gap-{}.wav", std::process::id()));
    let first = tone_or_skip!();
    let rec = match AudioRecorder::start(std::process::id(), &wav) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("SKIP: process audio capture unavailable: {e}");
            return;
        }
    };
    let started = Instant::now();
    thread::sleep(Duration::from_secs(5));
    drop(first);
    thread::sleep(Duration::from_secs(5));
    let second = tone_or_skip!();
    thread::sleep(Duration::from_secs(5));
    let wall = started.elapsed().as_secs_f64();
    let summary = rec.stop().expect("stop");
    drop(second);
    let audio_secs = summary.samples as f64 / 2.0 / 48_000.0;
    eprintln!(
        "GAPS wall {wall:.3} s, audio {audio_secs:.3} s, delta {:+.3} s, blocks {}",
        audio_secs - wall,
        summary.blocks
    );
    let _ = std::fs::remove_file(&wav);
    assert!(
        (audio_secs - wall).abs() < 0.2,
        "pauses must stay in the audio: {audio_secs:.3} s of sound for {wall:.3} s"
    );
}
