use std::time::Duration;

use wincap::frames::{BlackDetector, Pacer, fit_frame};

/// Build a BGRA frame of `w x h` where every pixel is `[b, g, r, a]`.
fn solid(w: u32, h: u32, px: [u8; 4]) -> Vec<u8> {
    px.repeat((w * h) as usize)
}

#[test]
fn fit_same_size_is_identity() {
    let src: Vec<u8> = (0..(3 * 2 * 4)).map(|i| i as u8).collect();
    let out = fit_frame(&src, 3, 2, 3, 2);
    assert_eq!(out, src);
}

#[test]
fn fit_downscale_keeps_buffer_length() {
    // 4x1 source, pixels p0..p3; nearest neighbour to 2x1 picks p0 and p2.
    let p0 = [1, 2, 3, 255];
    let p1 = [4, 5, 6, 255];
    let p2 = [7, 8, 9, 255];
    let p3 = [10, 11, 12, 255];
    let src: Vec<u8> = [p0, p1, p2, p3].concat();
    let out = fit_frame(&src, 4, 1, 2, 1);
    assert_eq!(out.len(), 8);
    assert_eq!(&out[0..4], &p0);
    assert_eq!(&out[4..8], &p2);
}

#[test]
fn fit_zero_source_gives_black_frame() {
    let out = fit_frame(&[], 0, 0, 5, 3);
    assert_eq!(out.len(), 5 * 3 * 4);
    assert!(out.as_chunks::<4>().0.iter().all(|px| px[0] == 0 && px[1] == 0 && px[2] == 0));
}

#[test]
fn fit_short_buffer_gives_black_frame_without_panic() {
    // Claims 2x2 but holds only one pixel.
    let out = fit_frame(&[9, 9, 9, 9], 2, 2, 4, 4);
    assert_eq!(out.len(), 4 * 4 * 4);
    assert!(out.as_chunks::<4>().0.iter().all(|px| px[0] == 0 && px[1] == 0 && px[2] == 0));
}

#[test]
fn fit_zero_destination_is_empty() {
    let src = solid(2, 2, [1, 2, 3, 4]);
    assert!(fit_frame(&src, 2, 2, 0, 5).is_empty());
    assert!(fit_frame(&src, 2, 2, 5, 0).is_empty());
}

#[test]
fn black_detector_fires_once_after_threshold() {
    let black = solid(2, 2, [0, 0, 0, 0]);
    let mut det = BlackDetector::new(3);
    assert!(!det.push(&black));
    assert!(!det.push(&black));
    assert!(det.push(&black), "third black frame reaches threshold");
    assert!(!det.push(&black), "must not fire again within the same run");
    assert!(!det.push(&black));
}

#[test]
fn black_detector_ignores_alpha() {
    let black_transparent = solid(1, 1, [0, 0, 0, 0]);
    let black_opaque = solid(1, 1, [0, 0, 0, 255]);
    let mut det = BlackDetector::new(1);
    assert!(det.push(&black_transparent));
    let mut det2 = BlackDetector::new(1);
    assert!(det2.push(&black_opaque));
}

#[test]
fn black_detector_empty_slice_is_not_black() {
    let mut det = BlackDetector::new(1);
    assert!(!det.push(&[]));
}

#[test]
fn black_detector_resets_on_non_black() {
    let black = solid(2, 2, [0, 0, 0, 0]);
    let bright = solid(2, 2, [0, 0, 1, 0]); // one red channel byte non-zero
    let mut det = BlackDetector::new(2);
    assert!(!det.push(&black));
    assert!(!det.push(&bright), "non-black frame resets the run");
    assert!(!det.push(&black));
    assert!(det.push(&black), "a fresh black run fires again");
}

#[test]
fn pacer_duplicates_frames_when_window_idle() {
    let mut pacer = Pacer::new(30);
    assert_eq!(pacer.frames_due(Duration::from_secs(2)), 60);
    assert_eq!(pacer.frames_due(Duration::from_secs(2)), 0);
    assert_eq!(pacer.frames_due(Duration::from_millis(2500)), 15);
}

#[test]
fn pacer_never_goes_backwards() {
    let mut pacer = Pacer::new(30);
    assert_eq!(pacer.frames_due(Duration::from_secs(1)), 30);
    assert_eq!(pacer.frames_due(Duration::from_millis(500)), 0);
    // Going back must not have emitted anything extra; catching up later is exact.
    assert_eq!(pacer.frames_due(Duration::from_secs(2)), 30);
}
