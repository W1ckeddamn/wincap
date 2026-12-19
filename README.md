# wincap

**English** · [Русский](README.ru.md)

Record **a single window** (not the whole screen) to MP4 from the command line, and keep that window from being minimized mid-recording.

A minimized window stops rendering on Windows, so a plain window capture freezes on one frame. `wincap` puts the window back the instant it is minimized, hides the yellow capture border, can record the application's own sound, and survives crashes thanks to fragmented MP4.

[![CI](https://github.com/W1ckeddamn/wincap/actions/workflows/ci.yml/badge.svg)](https://github.com/W1ckeddamn/wincap/actions/workflows/ci.yml)
![Platform: Windows](https://img.shields.io/badge/platform-Windows%2010%2F11-blue)
![License: MIT](https://img.shields.io/badge/license-MIT-green)

```powershell
wincap record chrome -d 10 -o test.mp4
```

> **Note:** the program's own messages (progress lines, warnings, errors, `--help`) are in Russian. This README documents the behavior in English.

## Contents

- [Features](#features)
- [Requirements](#requirements)
- [Install](#install)
- [Quick start](#quick-start)
- [Commands](#commands)
  - [`list`](#list)
  - [`record`](#record)
  - [`doctor`](#doctor)
- [Capture modes](#capture-modes)
- [Anti-minimize protection](#anti-minimize-protection)
- [Audio (`--audio`)](#audio---audio)
- [Variable frame rate](#variable-frame-rate---vfr)
- [Splitting long recordings](#splitting-long-recordings---split)
- [When the window closes or resizes](#when-the-window-closes-or-resizes)
- [How it works](#how-it-works)
- [Limitations](#limitations)
- [License](#license)

## Features

- Records one window by PID, title fragment, or process name.
- **Anti-minimize**: a minimized window is restored without activation (no focus steal), so the recording never freezes. `Ctrl+Alt+P` pauses the protection.
- Three capture backends: `wgc` (default), `gdi`, `dxgi`.
- Application audio via WASAPI process loopback (`--audio`, Windows 11).
- Mouse cursor in the recording, on by default (`--no-cursor` to remove).
- Hardware encoder auto-pick (`--codec auto`: NVENC, QuickSync, AMF).
- `--vfr` for tiny files of static windows, `--scale` to shrink, `--split` for long sessions.
- Crash-safe fragmented MP4 by default.
- `--wait` for windows that do not exist yet, timestamped default file names, JSON output for scripts.
- `wincap doctor` diagnoses ffmpeg, capture, codec, and audio support.

## Requirements

- Windows 10 1903 or newer (Windows 11 is the target). `--audio` needs Windows 11 or Windows Server 2022, build 20348+. Hiding the capture border needs Windows 11.
- [`ffmpeg`](https://ffmpeg.org/) installed separately (5.1+ for `--vfr`).
- Rust (edition 2024, `rust-version` 1.95) to build from source.

## Install

```powershell
git clone https://github.com/W1ckeddamn/wincap.git
cd wincap
cargo build --release
```

The binary is `target\release\wincap.exe`. The [procear](https://github.com/W1ckeddamn/procear) dependency (audio capture) is fetched from git at a pinned revision, so the first build needs access to github.com.

### Where `wincap` looks for ffmpeg

1. The `WINCAP_FFMPEG` environment variable (full path to `ffmpeg.exe`). If it is set but the file does not exist, that is an error and nothing else is tried.
2. The directory containing `wincap.exe`.
3. The directories in `PATH`.

If ffmpeg is not found, `record` fails immediately with a hint. `wincap doctor` shows which one is used.

## Quick start

```powershell
# what can I record?
wincap list

# 10 seconds of Chrome into test.mp4
wincap record chrome -d 10 -o test.mp4

# by PID, until Ctrl+C; file name is capture-<date>-<time>.mp4
wincap record 12345

# 60 fps, higher quality
wincap record notepad --fps 60 --crf 16

# picture plus the application's sound, 30 seconds
wincap record chrome --audio -d 30 -o with-sound.mp4

# long session: hardware encoder, half size, a new file every 30 minutes
wincap record "My Game" --codec auto --scale 0.5 --split 30m --wait 60
```

Stop with `Ctrl+C`, when `-d` elapses, or when the window closes. ffmpeg is closed, the file is finalized, and the protection is removed.

## Commands

### `list`

```
wincap list [filter] [--json]
```

Shows visible top-level windows with a non-empty title: PID, process name, size, title. Sizes are in physical pixels (the visible window bounds, which is what ends up in the recording, rounded down to even numbers). Minimized windows are marked `[свёрнуто]` and show the size they will return to. The optional `filter` is a case-insensitive substring of the title or process name.

Microsoft Store (UWP) apps belong to `ApplicationFrameHost.exe`, so their window can be recorded but the app's sound comes from a different process and `--audio` will not capture it (a warning is printed).

With `--json` the output is one line: an array of `{"hwnd", "pid", "process", "title", "width", "height", "minimized"}`, or `[]` when nothing matches.

### `record`

```
wincap record <window> [flags]
```

`<window>` is a PID, a title fragment, or a process name. A number that matches the PID of some window is treated as a PID; otherwise it is a case-insensitive substring match. If several windows match, the largest one is chosen.

| Flag | Description |
|---|---|
| `-o`, `--output <file>` | Output file. Default: `capture-YYYYMMDD-HHMMSS.mp4` (local time) in the current folder, so a new recording never overwrites an older one (`-2`, `-3`, … is appended on a clash). An explicit existing file is overwritten without asking. |
| `-d`, `--duration <sec>` | Stop after N seconds (fractions allowed). Default: until Ctrl+C. |
| `--fps <N>` | Frames per second, 1–240. Default 30. |
| `--crf <N>` | Quality, ffmpeg's `-crf`, 0–51 (0 lossless, 51 worst). Default 20. Applies to codecs with a `crf` parameter; hardware codecs get it translated to their own quality parameter (`-cq`, `-global_quality`, `-qp_*`), which is similar but not identical to x264. |
| `--codec <name>` | ffmpeg video codec (`-c:v`). Default `libx264`. `--codec auto` tries `h264_nvenc`, `h264_qsv`, `h264_amf` and takes the first one that is present and actually encodes a probe frame, else `libx264`. The pixel format is always `yuv420p`. |
| `--preset <name>` | Codec preset. Default `veryfast` for `libx264`/`libx265` (much lighter on the CPU than `medium`); nothing is passed for other codecs. |
| `--no-keep-alive` | Do not protect the window from being minimized. |
| `--border` | Show the yellow Windows capture border (hidden by default; `wgc` only). |
| `--audio` | Also record the window application's sound into the same file. Windows 11, build 20348+; `-o` must be `.mp4`, `.mov`, `.mkv`, or `.m4v`. See [Audio](#audio---audio). |
| `--capture <mode>` | `wgc` (default), `gdi`, or `dxgi`. See [Capture modes](#capture-modes). |
| `--vfr` | Variable frame rate: write a frame only when the picture changed. See [Variable frame rate](#variable-frame-rate---vfr). |
| `--no-fragment` | Write a regular MP4. By default MP4/MOV/M4V are fragmented every second, so a killed process or power loss costs at most one second of video. Some editors handle fragmented MP4 worse. |
| `--scale <ratio>` | Shrink the frame: 0.1–1 (`0.5` halves both sides, rounded to even) using ffmpeg's `area` filter, so text stays readable. The pipe still carries full-size frames. |
| `--wait <sec>` | If the window does not exist yet, wait for it for up to this long (the window list is re-read twice a second). Handy in scripts. |
| `--no-cursor` | Do not draw the mouse cursor (drawn by default in all three modes). |
| `--split <time>` | Start a new file every so often: `30m`, `1h`, `1h30m`, `90s`, or plain seconds (minimum 5 s). See [Splitting](#splitting-long-recordings---split). |

The final line reports the result: frames, seconds, and the file (or file list). With `--audio` it ends with `со звуком` (with sound), `звук беззвучный` (track is silent), `без звука (звука не было)`, `без звука (звук не записан)`, or `звук не склеен` (not muxed).

If stopping hangs (for example ffmpeg does not respond), a second `Ctrl+C` exits at once with code 130; ffmpeg finalizes the file on its own as far as it can. With `--audio` the temporary files stay next to `-o` and their paths are printed.

**Exit codes:** `0` file recorded (also without sound if the audio could not be muxed); `1` error or no file written; `130` second `Ctrl+C`.

### `doctor`

```
wincap doctor [--codec <name>] [--json]
```

Checks the environment without recording and prints one line per check: `[ OK ]`, `[WARN]`, `[FAIL]`, or `[SKIP]`, with a hint under any check that did not pass.

1. **ffmpeg**: found or not, where from, and which version. Missing, or `WINCAP_FFMPEG` points nowhere: `[FAIL]`.
2. **Windows Graphics Capture**: available (Windows 10 1903+). No: `[FAIL]`.
3. **Monitor capture (`--capture dxgi`)**: Desktop Duplication opens on the primary monitor. No: `[WARN]`, the default mode does not depend on it.
4. **Capture border**: can be hidden (Windows 11, build 22000+). No: `[WARN]`.
5. **Codec**: ffmpeg encodes one 256×256 probe frame with the selected codec (`auto` resolves the choice first and shows it). Failure: `[FAIL]` with ffmpeg's first message line. Without ffmpeg: `[SKIP]`.
6. **Audio (`--audio`)**: Windows build 20348+. No: `[WARN]`, picture still works.

The exit code is 0 unless there is a `[FAIL]`. With `--json` the output is one object: `{"ok": bool, "checks": [{"name", "status", "detail", "hint"}]}`.

## Capture modes

`--capture` chooses how frames of the window are obtained.

| Mode | How it works | Pros | Cons |
|---|---|---|---|
| `wgc` (default) | Windows Graphics Capture of one window | Fast, GPU-rendered windows are fine, cursor is drawn by the system, other windows covering it do not matter | Windows 10 1903+; border hidden only on Windows 11; a minimized window stops delivering frames (hence the anti-minimize protection) |
| `gdi` | `PrintWindow` of one window | Works on any Windows, no border, captures covered windows | Slow (roughly 10–30 fps on a large window); GPU-rendered windows (games, accelerated browsers) can come out black; cursor is overlaid by `wincap`; cannot capture a minimized window |
| `dxgi` | Desktop Duplication of the monitor, the window's region is cropped out | Fast, no border, sees what WGC sometimes misses | Records **what is visible on screen**: if another window covers it, that window appears in the video; no minimized windows; cursor overlaid by `wincap`; rotated monitors and HDR are not supported; only the monitor the window is on (follows it to another monitor) |

When a window delivers black frames, `wincap` warns about it and suggests another mode. The video size is the same in all modes (the visible window bounds). Anti-minimize, `--audio`, and stopping on window close behave identically in every mode.

## Anti-minimize protection

On by default (`--no-keep-alive` turns it off). When the user minimizes the window, `wincap` restores it right away without activating it: focus is not stolen, position and size do not change. A slowly minimizing window is re-checked every 50 ms for half a second. If the window stays minimized for over a second despite the protection, a warning is printed (the recording is stuck on one frame meanwhile).

If the window is already minimized at start it is restored before recording begins. If that fails (or protection is off), `wincap` prints one line and waits without a time limit until the window is restored; `Ctrl+C` or closing the window then ends the program without a file (exit code 1).

`Ctrl+Alt+P` pauses and resumes the protection. If another program owns that hotkey, protection still works and a line at start says the pause is unavailable. A window minimized during a pause is not restored when the pause ends; restore it by hand and it is protected again.

The **yellow capture border** Windows draws around captured windows is hidden by default (Windows 11 only); older systems record with the border and print one line about it. `--border` keeps it.

## Audio (`--audio`)

With `--audio` the sound of the window's process tree (PID taken from the found window) is recorded via WASAPI process loopback, the same mechanism as [procear](https://github.com/W1ckeddamn/procear), and muxed into the same MP4. Video is copied (`-c:v copy`), audio is encoded to AAC. Without the flag nothing changes.

- **Requirements**: Windows 11 / Server 2022, build 20348+. On an older system, or if audio cannot start, one warning line is printed and the video is recorded without sound.
- **Silent app**: if the application plays nothing, Windows delivers continuous silence. The track is still muxed and reported as silent. "No sound at all" (not a single audio block arrived) skips muxing and leaves a video-only file.
- **Sync**: `wincap` measures the moment of the first video frame and the first audio block and shifts the audio by the difference (accuracy tens of milliseconds). Audio length is fitted to video length. Measured clock drift is negligible, see [Limitations](#limitations).
- **Temporary files**: while recording, video goes to `<output>.video.tmp.mp4` and sound to `<output>.audio.tmp.wav`. After stopping, `wincap` muxes them and removes both.
- **Output format**: `-o` must be `.mp4`, `.mov`, `.mkv`, or `.m4v`; otherwise `record --audio` fails immediately, before looking for the window.
- **Video is never lost.** If muxing fails, `-o` is the video without sound and the recorded sound stays beside it as `<output>.wav`. If the audio thread cannot be closed cleanly, the WAV is left at its temporary path. If audio breaks mid-recording, the sound up to that point is muxed. If renaming the temporary video to `-o` fails (for example, `-o` is open in a player), the video stays as `<output>.video.tmp.mp4`, its path is printed, and the exit code is 1.

Audio-only recording is still [procear](https://github.com/W1ckeddamn/procear)'s job.

## Variable frame rate (`--vfr`)

By default frames are written at a constant `--fps`, so a static window encodes identical frames. With `--vfr` a frame goes to ffmpeg only when the picture actually changed (exact pixel comparison) and is timestamped with its arrival time. The last frame is duplicated at stop so the video lasts as long as the recording.

- Static window: a handful of frames for the whole recording instead of 30 per second; much smaller file.
- Changing window: as many frames as there are changes, at most `--fps` per second.
- Audio is synchronized exactly as without `--vfr`.
- Downside: some editors and players handle variable frame rate worse (seeking jerks, drifting A/V sync). For editing, record without `--vfr` or convert afterwards: `ffmpeg -i in.mp4 -r 30 out.mp4`. Needs ffmpeg 5.1+.

## Splitting long recordings (`--split`)

`--split 30m` starts a new file every 30 minutes: `rec-001.mp4`, `rec-002.mp4`, … The next encoder starts before the previous one closes, so no frame is lost at the seam. Each piece is an ordinary standalone file, so after a crash only the last piece is at risk. With `--vfr` every piece lasts as long as its part of the recording.

Works with `--audio`: the sound is recorded as one stream for the whole session and, after stopping, every file is muxed with its own slice of it (starting from that file's first frame). While recording, the pieces live in temporary `<output>.video.tmp-001.mp4`, … and the final files appear at the end. If muxing one piece fails, that file stays video-only and the whole sound is kept as `<output>.wav`.

## When the window closes or resizes

- **Window closed mid-recording**: the file is finalized, exit code 0 (if at least one frame was written). Closed before the first frame: no file, exit code 1.
- **Process ended or its PID was taken by another process** (compared by process creation time; skipped if the process cannot be opened, for example due to elevation): recording stops, exit code 0.
- **Window resized**: the video size is fixed by the first frame; later frames are scaled to it. Odd widths and heights are cut to even (a `yuv420p` requirement).
- **No frames in 5 seconds** from a non-minimized window (zero size or not drawing): error, no file, exit code 1.
- **`Ctrl+C` before the first frame**: no file, exit code 1.
- **Capture stopped by itself while the window is open**: what was recorded is kept, an error is printed, exit code 1.
- **Errors** (window not found, ffmpeg missing or died, file busy, bad codec) exit with code 1; ffmpeg's own messages are printed with the prefix `ffmpeg:`. The protection is removed in every case.

## How it works

Frames arrive through WGC (the `windows-capture` crate, capture only); the latest frame is stored and the main loop sends it at the target rate as raw BGRA through a pipe to `ffmpeg`, which writes the MP4. The anti-minimize protection is a separate thread: a WinEvent hook (`EVENT_SYSTEM_MINIMIZESTART`) watches only the target window, restores it (`SW_SHOWNOACTIVATE`) and moves it to the back; if the window has not yet minimized, a timer re-checks it. `gdi` and `dxgi` produce frames into the same shared slot, so everything downstream is identical.

## Limitations

- **Audio clock drift: none detected.** Measured on a development machine (continuous tone, application sound through WASAPI): 9 ms less sound than elapsed time over 30 s and 11 ms over 15 minutes (900 s), a slope of about 2 µs per second (≈8 ms per hour); the constant 9–11 ms is a start/stop offset. Pauses in the sound do not cause drift either (a "5 s tone, 5 s silence, 5 s tone" test gave 14.99 s of audio for 15.02 s of wall time). The measurement is repeatable with `WINCAP_DRIFT_SECS=900 cargo test --release --test record_e2e audio_clock_drift -- --ignored --nocapture`; other audio devices may behave differently.
- Windows with capture protection (DRM) and games in exclusive fullscreen give black frames. After about two seconds of black frames a warning is printed and recording continues. Borderless-window games are usually fine.
- A restored window flickers briefly.
- While protection is on, the window cannot be minimized by hand: pause it (`Ctrl+Alt+P`) or run with `--no-keep-alive`.
- A restored window is moved to the back (`HWND_BOTTOM`); an "always on top" flag is lost.
- Sound only with `--audio`, and only on Windows 11 / Server 2022, build 20348+.
- Only visible top-level windows with a title are listed; one window is recorded per run.
- `--split` pieces with `--audio` appear only after the recording stops.
- The capture border can be hidden only on Windows 11.

## License

MIT, see [LICENSE](LICENSE).
