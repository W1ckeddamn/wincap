use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use wincap::audio::{AudioError, AudioRecorder, SampleSource, compute_offset};

/// Отдаёт заранее заданные блоки, затем пустые.
struct Fake(VecDeque<Vec<f32>>);

impl SampleSource for Fake {
    fn read(&mut self, _timeout_ms: u32) -> Result<Vec<f32>, String> {
        match self.0.pop_front() {
            Some(b) => Ok(b),
            None => {
                std::thread::sleep(Duration::from_millis(5));
                Ok(Vec::new())
            }
        }
    }
}

fn fake(blocks: Vec<Vec<f32>>) -> impl FnOnce() -> Result<Fake, String> + Send + 'static {
    move || Ok(Fake(blocks.into()))
}

fn tmp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("wincap-audio-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(name)
}

#[test]
fn writes_wav_with_all_samples() {
    let path = tmp("all.wav");
    let rec =
        AudioRecorder::start_with(fake(vec![vec![0.1; 4], vec![0.2; 6], vec![0.3; 2]]), &path)
            .unwrap();
    std::thread::sleep(Duration::from_millis(100));
    let s = rec.stop().unwrap();
    assert_eq!((s.blocks, s.samples), (3, 12));
    let r = hound::WavReader::open(&path).unwrap();
    let spec = r.spec();
    assert_eq!(spec.channels, 2);
    assert_eq!(spec.sample_rate, 48000);
    assert_eq!(spec.bits_per_sample, 32);
    assert_eq!(spec.sample_format, hound::SampleFormat::Float);
    assert_eq!(r.len(), 12);
}

#[test]
fn no_blocks_gives_empty_summary() {
    let path = tmp("empty.wav");
    let rec = AudioRecorder::start_with(fake(vec![]), &path).unwrap();
    std::thread::sleep(Duration::from_millis(50));
    let s = rec.stop().unwrap();
    assert_eq!((s.blocks, s.samples), (0, 0));
    assert!(s.first_block_at.is_none());
    assert_eq!(hound::WavReader::open(&path).unwrap().len(), 0);
}

#[test]
fn first_block_instant_is_recorded() {
    let path = tmp("instant.wav");
    let before = Instant::now();
    let rec = AudioRecorder::start_with(fake(vec![vec![], vec![0.5; 2]]), &path).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    let s = rec.stop().unwrap();
    let at = s.first_block_at.unwrap();
    assert!(at >= before && at <= Instant::now());
    assert_eq!(s.blocks, 1);
}

#[test]
fn start_failure_is_reported() {
    let path = tmp("fail.wav");
    let r = AudioRecorder::start_with(|| Err::<Fake, _>("нет звука".to_string()), &path);
    match r {
        Err(AudioError::Start(m)) => assert_eq!(m, "нет звука"),
        other => panic!(
            "ожидалась AudioError::Start, получено {:?}",
            other.map(|_| ())
        ),
    }
}

#[test]
fn drop_without_stop_closes_wav() {
    let path = tmp("drop.wav");
    let rec = AudioRecorder::start_with(fake(vec![vec![0.1; 8]]), &path).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    drop(rec);
    assert_eq!(hound::WavReader::open(&path).unwrap().len(), 8);
}

#[test]
fn read_error_keeps_wav_valid() {
    struct Bad(bool);
    impl SampleSource for Bad {
        fn read(&mut self, _t: u32) -> Result<Vec<f32>, String> {
            if std::mem::replace(&mut self.0, true) {
                Err("сбой".into())
            } else {
                Ok(vec![0.1; 4])
            }
        }
    }
    let path = tmp("bad.wav");
    let rec = AudioRecorder::start_with(|| Ok(Bad(false)), &path).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    let s = rec.stop().unwrap();
    assert_eq!(s.samples, 4);
    assert_eq!(hound::WavReader::open(&path).unwrap().len(), 4);
}

#[test]
fn compute_offset_positive_and_negative() {
    let a = Instant::now();
    let b = a + Duration::from_millis(250);
    assert!((compute_offset(a, b) - 0.25).abs() < 1e-9);
    assert!((compute_offset(b, a) + 0.25).abs() < 1e-9);
}
