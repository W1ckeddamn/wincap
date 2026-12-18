use std::time::Duration;

use wincap::frames::{BlackDetector, Pacer, fit_frame, fit_frame_into, fit_frame_swap};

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

/// Distinct pixel for (x, y).
fn px(x: u32, y: u32) -> [u8; 4] {
    [x as u8, y as u8, (10 * y + x) as u8, 255]
}

fn grid(w: u32, h: u32) -> Vec<u8> {
    (0..h)
        .flat_map(|y| (0..w).map(move |x| px(x, y)))
        .flatten()
        .collect()
}

fn at(frame: &[u8], w: u32, x: u32, y: u32) -> [u8; 4] {
    let i = ((y * w + x) * 4) as usize;
    frame[i..i + 4].try_into().unwrap()
}

#[test]
fn fit_downscale_2d_picks_rows_and_columns() {
    // 4x4 -> 2x2 nearest neighbour: source rows and columns 0 and 2.
    let out = fit_frame(&grid(4, 4), 4, 4, 2, 2);
    assert_eq!(out.len(), 2 * 2 * 4);
    assert_eq!(at(&out, 2, 0, 0), px(0, 0));
    assert_eq!(at(&out, 2, 1, 0), px(2, 0));
    assert_eq!(at(&out, 2, 0, 1), px(0, 2));
    assert_eq!(at(&out, 2, 1, 1), px(2, 2));
}

#[test]
fn fit_upscale_2d_repeats_pixels() {
    // 2x2 -> 4x4: each source pixel becomes a 2x2 block.
    let out = fit_frame(&grid(2, 2), 2, 2, 4, 4);
    assert_eq!(out.len(), 4 * 4 * 4);
    for y in 0..4 {
        for x in 0..4 {
            assert_eq!(at(&out, 4, x, y), px(x / 2, y / 2), "({x}, {y})");
        }
    }
}

#[test]
fn fit_non_uniform_2d() {
    // 3x2 -> 2x3: columns 0, 1; rows 0, 0, 1.
    let out = fit_frame(&grid(3, 2), 3, 2, 2, 3);
    let want = [
        [px(0, 0), px(1, 0)],
        [px(0, 0), px(1, 0)],
        [px(0, 1), px(1, 1)],
    ];
    for (y, row) in want.iter().enumerate() {
        for (x, p) in row.iter().enumerate() {
            assert_eq!(at(&out, 2, x as u32, y as u32), *p, "({x}, {y})");
        }
    }
}

#[test]
fn fit_zero_source_gives_black_frame() {
    let out = fit_frame(&[], 0, 0, 5, 3);
    assert_eq!(out.len(), 5 * 3 * 4);
    assert!(
        out.as_chunks::<4>()
            .0
            .iter()
            .all(|px| px[0] == 0 && px[1] == 0 && px[2] == 0)
    );
}

#[test]
fn fit_short_buffer_gives_black_frame_without_panic() {
    // Claims 2x2 but holds only one pixel.
    let out = fit_frame(&[9, 9, 9, 9], 2, 2, 4, 4);
    assert_eq!(out.len(), 4 * 4 * 4);
    assert!(
        out.as_chunks::<4>()
            .0
            .iter()
            .all(|px| px[0] == 0 && px[1] == 0 && px[2] == 0)
    );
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

#[test]
fn pacer_integer_math_has_no_float_drift() {
    // 0.1 s at 10 fps is exactly one frame (a float `0.1 * 10.0` could floor to 0).
    let mut p = Pacer::new(10);
    assert_eq!(p.frames_due(Duration::from_millis(100)), 1);
    let mut p = Pacer::new(30);
    assert_eq!(p.frames_due(Duration::from_secs(1)), 30);
    // Many small steps add up to exactly the cumulative target.
    let mut p = Pacer::new(30);
    let total: u32 = (1..=300)
        .map(|i| p.frames_due(Duration::from_millis(i * 10)))
        .sum();
    assert_eq!(total, 90, "3 s at 30 fps");
    // Just below a frame boundary is not yet a frame.
    let mut p = Pacer::new(10);
    assert_eq!(p.frames_due(Duration::from_nanos(99_999_999)), 0);
}

#[test]
fn pacer_with_zero_fps_never_emits() {
    let mut p = Pacer::new(0);
    assert_eq!(p.frames_due(Duration::from_secs(10)), 0);
    assert_eq!(p.frames_due(Duration::from_secs(3600)), 0);
}

#[test]
fn black_detector_zero_threshold_acts_like_one() {
    let black = solid(2, 2, [0, 0, 0, 255]);
    let bright = solid(2, 2, [9, 9, 9, 255]);
    let mut det = BlackDetector::new(0);
    assert!(!det.push(&bright), "a non-black frame never fires");
    assert!(det.push(&black), "fires on the first black frame");
    assert!(!det.push(&black), "once per run");
    assert!(!det.push(&[]), "an empty frame is not black");
    assert!(!det.push(&bright));
    assert!(det.push(&black), "a new run fires again");
}

#[test]
fn fit_frame_into_matches_fit_frame_and_overwrites_old_content() {
    let cases: [(&[u8], u32, u32, u32, u32); 4] = [
        (&[1, 2, 3, 4, 5, 6, 7, 8], 2, 1, 2, 1),
        (&[1, 2, 3, 4, 5, 6, 7, 8], 2, 1, 1, 1),
        (&[1, 2, 3, 4], 1, 1, 3, 2),
        (&[], 0, 0, 2, 2),
    ];
    // Start with a dirty, oversized buffer: nothing of it may leak into the result.
    let mut out = vec![0xEE; 1000];
    for (src, sw, sh, dw, dh) in cases {
        fit_frame_into(src, sw, sh, dw, dh, &mut out);
        assert_eq!(out, fit_frame(src, sw, sh, dw, dh));
    }
    fit_frame_into(&[1, 2, 3, 4], 1, 1, 0, 5, &mut out);
    assert!(out.is_empty());
}

#[test]
fn fit_frame_into_reuses_the_allocation() {
    let src = vec![7u8; 64 * 64 * 4];
    let mut out = Vec::new();
    fit_frame_into(&src, 64, 64, 64, 64, &mut out);
    let ptr = out.as_ptr();
    for _ in 0..5 {
        fit_frame_into(&src, 64, 64, 64, 64, &mut out);
    }
    assert_eq!(out.as_ptr(), ptr, "same-size frames must not reallocate");
}

#[test]
fn fit_frame_swap_gives_the_same_frames_as_a_copy() {
    let grid: Vec<u8> = (0..4 * 3 * 4).map(|i| i as u8).collect();
    for (dw, dh) in [(4, 3), (2, 2), (6, 5)] {
        let mut src = grid.clone();
        let mut out = vec![9; 7];
        fit_frame_swap(&mut src, 4, 3, dw, dh, &mut out);
        assert_eq!(out, fit_frame(&grid, 4, 3, dw, dh), "{dw}x{dh}");
    }
    // A short buffer still yields the black placeholder, never a swap of garbage.
    let mut short = vec![1u8; 8];
    let mut out = Vec::new();
    fit_frame_swap(&mut short, 4, 3, 4, 3, &mut out);
    assert_eq!(out, fit_frame(&[1u8; 8], 4, 3, 4, 3));
}

#[test]
fn fit_frame_swap_does_not_copy_when_sizes_match() {
    let mut src = vec![3u8; 16 * 16 * 4];
    let ptr = src.as_ptr();
    let mut out = Vec::new();
    fit_frame_swap(&mut src, 16, 16, 16, 16, &mut out);
    assert_eq!(out.as_ptr(), ptr);
}
