use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use wincap::audio::{AudioError, AudioRecorder, SampleSource, compute_offset};

/// Отдаёт заранее заданные блоки (`None` = пустой блок), затем пустые.
/// Число выданных (взятых) элементов видно снаружи через `taken`.
struct Fake {
    items: VecDeque<(Duration, Option<Vec<f32>>)>,
    taken: Arc<AtomicUsize>,
}

impl SampleSource for Fake {
    fn read(&mut self, _timeout_ms: u32) -> Result<Vec<f32>, String> {
        match self.items.pop_front() {
            Some((delay, block)) => {
                std::thread::sleep(delay);
                self.taken.fetch_add(1, Ordering::SeqCst);
                Ok(block.unwrap_or_default())
            }
            None => {
                std::thread::sleep(Duration::from_millis(5));
                Ok(Vec::new())
            }
        }
    }
}

type Factory = Box<dyn FnOnce() -> Result<Fake, String> + Send>;

fn fake(items: Vec<(Duration, Option<Vec<f32>>)>) -> (Factory, Arc<AtomicUsize>, usize) {
    let taken = Arc::new(AtomicUsize::new(0));
    let n = items.len();
    let t = taken.clone();
    (
        Box::new(move || {
            Ok(Fake {
                items: items.into(),
                taken: t,
            })
        }),
        taken,
        n,
    )
}

fn blocks(bs: Vec<Vec<f32>>) -> Vec<(Duration, Option<Vec<f32>>)> {
    bs.into_iter().map(|b| (Duration::ZERO, Some(b))).collect()
}

/// Ждёт, пока источник отдаст `n` элементов; стоп после этого ничего не теряет,
/// потому что цикл записывает блок до проверки флага остановки.
fn wait_taken(taken: &AtomicUsize, n: usize) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while taken.load(Ordering::SeqCst) < n {
        assert!(
            Instant::now() < deadline,
            "источник не был прочитан вовремя"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Временный файл, удаляется при выходе из теста.
struct Tmp(PathBuf);

impl Tmp {
    fn new(name: &str) -> Tmp {
        let dir = std::env::temp_dir().join(format!("wincap-audio-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Tmp(dir.join(name))
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        if let Some(d) = self.0.parent() {
            let _ = std::fs::remove_dir(d);
        }
    }
}

fn read_back(path: &Path) -> Vec<f32> {
    let r = hound::WavReader::open(path).unwrap();
    r.into_samples::<f32>().map(|s| s.unwrap()).collect()
}

fn expected(parts: &[(f32, usize)]) -> Vec<f32> {
    parts
        .iter()
        .flat_map(|&(v, n)| std::iter::repeat_n(v, n))
        .collect()
}

#[test]
fn writes_wav_with_all_samples() {
    let t = Tmp::new("all.wav");
    let (make, taken, n) = fake(blocks(vec![vec![0.1; 4], vec![0.2; 6], vec![0.3; 2]]));
    let rec = AudioRecorder::start_with(make, t.path()).unwrap();
    wait_taken(&taken, n);
    let s = rec.stop().unwrap();
    assert_eq!((s.blocks, s.samples), (3, 12));
    assert!(s.nonzero);
    assert_eq!(s.read_error, None);
    let r = hound::WavReader::open(t.path()).unwrap();
    let spec = r.spec();
    assert_eq!(spec.channels, 2);
    assert_eq!(spec.sample_rate, 48000);
    assert_eq!(spec.bits_per_sample, 32);
    assert_eq!(spec.sample_format, hound::SampleFormat::Float);
    drop(r);
    assert_eq!(
        read_back(t.path()),
        expected(&[(0.1, 4), (0.2, 6), (0.3, 2)])
    );
}

#[test]
fn no_blocks_gives_empty_summary() {
    let t = Tmp::new("empty.wav");
    let (make, taken, n) = fake(vec![(Duration::ZERO, None), (Duration::ZERO, None)]);
    let rec = AudioRecorder::start_with(make, t.path()).unwrap();
    wait_taken(&taken, n);
    let s = rec.stop().unwrap();
    assert_eq!((s.blocks, s.samples), (0, 0));
    assert!(s.first_block_at.is_none());
    assert!(!s.nonzero);
    assert_eq!(hound::WavReader::open(t.path()).unwrap().len(), 0);
}

#[test]
fn first_block_instant_is_recorded() {
    let t = Tmp::new("instant.wav");
    let delay = Duration::from_millis(60);
    let before = Instant::now();
    // Сначала пустой блок (не должен ставить момент), потом непустой с задержкой.
    let (make, taken, n) = fake(vec![
        (Duration::ZERO, None),
        (delay, Some(vec![0.5; 2])),
        (Duration::ZERO, Some(vec![0.6; 2])),
    ]);
    let rec = AudioRecorder::start_with(make, t.path()).unwrap();
    wait_taken(&taken, n);
    let s = rec.stop().unwrap();
    let at = s.first_block_at.unwrap();
    assert!(
        at.duration_since(before) >= delay,
        "момент поставлен раньше первого непустого блока"
    );
    assert!(at <= Instant::now());
    assert_eq!(s.blocks, 2);
}

#[test]
fn start_failure_is_reported() {
    let t = Tmp::new("fail.wav");
    let r = AudioRecorder::start_with(|| Err::<Fake, _>("нет звука".to_string()), t.path());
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
    let t = Tmp::new("drop.wav");
    let (make, taken, n) = fake(blocks(vec![vec![0.1; 4], vec![0.2; 4]]));
    let rec = AudioRecorder::start_with(make, t.path()).unwrap();
    wait_taken(&taken, n);
    drop(rec);
    assert_eq!(read_back(t.path()), expected(&[(0.1, 4), (0.2, 4)]));
}

#[test]
fn read_error_keeps_wav_valid() {
    struct Bad {
        sent: bool,
        failed: Arc<AtomicUsize>,
    }
    impl SampleSource for Bad {
        fn read(&mut self, _t: u32) -> Result<Vec<f32>, String> {
            if self.sent {
                self.failed.store(1, Ordering::SeqCst);
                Err("сбой".into())
            } else {
                self.sent = true;
                Ok(vec![0.1; 4])
            }
        }
    }
    let t = Tmp::new("bad.wav");
    let failed = Arc::new(AtomicUsize::new(0));
    let f = failed.clone();
    let rec = AudioRecorder::start_with(
        move || {
            Ok(Bad {
                sent: false,
                failed: f,
            })
        },
        t.path(),
    )
    .unwrap();
    wait_taken(&failed, 1);
    let s = rec.stop().unwrap();
    assert_eq!((s.blocks, s.samples), (1, 4));
    assert_eq!(s.read_error.as_deref(), Some("сбой"));
    assert_eq!(read_back(t.path()), expected(&[(0.1, 4)]));
}

#[test]
fn all_zero_blocks_are_not_nonzero() {
    let t = Tmp::new("zeros.wav");
    let (make, taken, n) = fake(blocks(vec![vec![0.0; 4], vec![-0.0; 4]]));
    let rec = AudioRecorder::start_with(make, t.path()).unwrap();
    wait_taken(&taken, n);
    let s = rec.stop().unwrap();
    assert_eq!(s.blocks, 2);
    assert!(!s.nonzero, "digital silence only");
}

#[test]
fn one_nonzero_sample_makes_the_track_nonzero() {
    let t = Tmp::new("onenz.wav");
    let mut b = vec![0.0; 6];
    b[5] = 1e-6;
    let (make, taken, n) = fake(blocks(vec![vec![0.0; 4], b]));
    let rec = AudioRecorder::start_with(make, t.path()).unwrap();
    wait_taken(&taken, n);
    assert!(rec.stop().unwrap().nonzero);
}

#[test]
fn compute_offset_positive_and_negative() {
    let a = Instant::now();
    let b = a + Duration::from_millis(250);
    assert!((compute_offset(a, b) - 0.25).abs() < 1e-9);
    assert!((compute_offset(b, a) + 0.25).abs() < 1e-9);
}
