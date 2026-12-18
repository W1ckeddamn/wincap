//! Pure frame logic: BGRA scaling, black-frame detection and frame pacing.
//! Std only, no Win32, so it is testable on any platform.

use std::time::Duration;

const BLACK_PIXEL: [u8; 4] = [0, 0, 0, 255];

/// Fit a BGRA frame of `sw x sh` into `dw x dh` using nearest-neighbour sampling.
///
/// Returns an empty Vec when the destination is empty. When the source is empty
/// or its buffer is shorter than `sw * sh * 4`, returns a black `dw x dh` frame.
/// When sizes already match, returns a copy of the source.
pub fn fit_frame(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    let mut out = Vec::new();
    fit_frame_into(src, sw, sh, dw, dh, &mut out);
    out
}

/// То же, что [`fit_frame`], но результат пишется в `out`: его память переиспользуется, так что
/// на каждый кадр (4K — это 33 МБ) не выделяется новый буфер.
pub fn fit_frame_into(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32, out: &mut Vec<u8>) {
    out.clear();
    if dw == 0 || dh == 0 {
        return;
    }
    let need = sw as usize * sh as usize * 4;
    if sw == 0 || sh == 0 || src.len() < need {
        for _ in 0..dw as usize * dh as usize {
            out.extend_from_slice(&BLACK_PIXEL);
        }
        return;
    }
    if sw == dw && sh == dh {
        out.extend_from_slice(&src[..need]);
        return;
    }
    out.reserve(dw as usize * dh as usize * 4);
    for y in 0..dh as u64 {
        let sy = (y * sh as u64 / dh as u64) as usize;
        for x in 0..dw as u64 {
            let sx = (x * sw as u64 / dw as u64) as usize;
            let i = (sy * sw as usize + sx) * 4;
            out.extend_from_slice(&src[i..i + 4]);
        }
    }
}

/// Detects runs of fully black frames.
#[derive(Debug, Clone)]
pub struct BlackDetector {
    threshold_frames: u32,
    run: u32,
    fired: bool,
}

impl BlackDetector {
    /// `threshold_frames == 0` behaves like 1: the first black frame of a run fires.
    pub fn new(threshold_frames: u32) -> Self {
        Self {
            threshold_frames,
            run: 0,
            fired: false,
        }
    }

    /// Feed one BGRA frame. Returns `true` once per black run, when the run
    /// reaches `threshold_frames`. A non-black frame ends the run.
    pub fn push(&mut self, bgra: &[u8]) -> bool {
        if !is_black(bgra) {
            self.run = 0;
            self.fired = false;
            return false;
        }
        self.run = self.run.saturating_add(1);
        if self.run >= self.threshold_frames && !self.fired {
            self.fired = true;
            return true;
        }
        false
    }
}

fn is_black(bgra: &[u8]) -> bool {
    let (pixels, _) = bgra.as_chunks::<4>();
    !pixels.is_empty()
        && pixels
            .iter()
            .all(|px| px[0] == 0 && px[1] == 0 && px[2] == 0)
}

/// Decides how many frames are due so that video duration tracks wall-clock time.
#[derive(Debug, Clone)]
pub struct Pacer {
    fps: u32,
    emitted: u64,
}

impl Pacer {
    pub fn new(fps: u32) -> Self {
        Self { fps, emitted: 0 }
    }

    /// Number of ADDITIONAL frames due by `elapsed` since the start of recording.
    /// The cumulative target is `floor(elapsed_secs * fps)`; it never goes below
    /// what was already emitted, so an `elapsed` that goes backwards returns 0.
    /// Integer nanosecond math (no float drift); `fps == 0` never emits a frame.
    pub fn frames_due(&mut self, elapsed: Duration) -> u32 {
        let target = (elapsed.as_nanos() * self.fps as u128 / 1_000_000_000) as u64;
        if target <= self.emitted {
            return 0;
        }
        let due = target - self.emitted;
        self.emitted = target;
        due.min(u32::MAX as u64) as u32
    }
}
