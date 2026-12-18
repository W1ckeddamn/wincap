//! Замер цены копий кадра 4K (не часть продукта): cargo run --release --example bench_frames
use std::time::Instant;
use wincap::frames::fit_frame_into;

fn main() {
    let (w, h) = (3840u32, 2160u32);
    let src = vec![0x55u8; (w * h * 4) as usize];
    let n = 100;
    let mut shared = Vec::new();
    let t = Instant::now();
    for _ in 0..n {
        shared.clear();
        shared.extend_from_slice(&src);
    }
    println!(
        "publish copy:      {:.2} ms",
        t.elapsed().as_secs_f64() * 1000.0 / n as f64
    );
    let mut frame = Vec::new();
    let t = Instant::now();
    for _ in 0..n {
        fit_frame_into(&shared, w, h, w, h, &mut frame);
    }
    println!(
        "fit (same size):   {:.2} ms",
        t.elapsed().as_secs_f64() * 1000.0 / n as f64
    );
    let t = Instant::now();
    for _ in 0..n {
        fit_frame_into(&shared, w, h, w - 2, h - 2, &mut frame);
    }
    println!(
        "fit (resize path): {:.2} ms",
        t.elapsed().as_secs_f64() * 1000.0 / n as f64
    );
    let last = frame.clone();
    let t = Instant::now();
    let mut same = 0;
    for _ in 0..n {
        same += (frame == last) as u32;
    }
    println!(
        "vfr compare:       {:.2} ms ({same})",
        t.elapsed().as_secs_f64() * 1000.0 / n as f64
    );
}
