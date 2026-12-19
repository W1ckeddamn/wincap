//! Запись звука приложения во временный WAV.
//!
//! `procear::Capture` не `Send` и инициализирует COM в своём потоке, поэтому источник
//! создаётся, читается и останавливается в одном выделенном потоке. [`AudioRecorder::start_with`]
//! возвращается только после того, как фабрика источника отработала, поэтому сбой старта
//! приходит синхронно как [`AudioError::Start`].
//!
//! Ошибка чтения посреди записи не теряет уже записанное: поток закрывает WAV (заголовок
//! корректен) и завершается, а [`AudioRecorder::stop`] возвращает итог за записанное время.

use std::fmt;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Минимальная сборка Windows для захвата звука одного процесса (process loopback, procear).
pub const MIN_PROCESS_AUDIO_BUILD: u32 = 20348;

/// Таймаут одного чтения: поток замечает остановку не позже чем через это время.
const READ_TIMEOUT_MS: u32 = 100;
/// Сколько ждём завершения потока при остановке.
const JOIN_TIMEOUT: Duration = Duration::from_secs(3);

/// Источник f32-сэмплов (стерео, интерливинг). Шов для тестов без аудиоустройства.
pub trait SampleSource {
    /// Пустой вектор значит «данных нет»; это не ошибка.
    fn read(&mut self, timeout_ms: u32) -> Result<Vec<f32>, String>;

    /// Явная остановка перед закрытием WAV (по умолчанию ничего не делает).
    fn stop(self) -> Result<(), String>
    where
        Self: Sized,
    {
        Ok(())
    }
}

impl SampleSource for procear::Capture {
    fn read(&mut self, timeout_ms: u32) -> Result<Vec<f32>, String> {
        procear::Capture::read(self, timeout_ms).map_err(|e| e.to_string())
    }

    fn stop(self) -> Result<(), String> {
        procear::Capture::stop(self).map_err(|e| e.to_string())
    }
}

/// Итог записи звука.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioSummary {
    /// Число непустых блоков.
    pub blocks: u64,
    /// Число f32-сэмплов (по всем каналам).
    pub samples: u64,
    /// Момент чтения первого непустого блока.
    pub first_block_at: Option<Instant>,
    /// Был хотя бы один ненулевой сэмпл (иначе дорожка — цифровая тишина).
    pub nonzero: bool,
    /// Чтение упало посреди записи: записан звук до этого момента.
    pub read_error: Option<String>,
}

#[derive(Debug)]
pub enum AudioError {
    /// Не удалось запустить захват звука.
    Start(String),
    /// Ошибка записи WAV.
    Wav(io::Error),
    /// Поток звука упал или не завершился вовремя.
    Thread,
}

impl fmt::Display for AudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Start(m) => write!(f, "не удалось начать запись звука: {m}"),
            Self::Wav(e) => write!(f, "ошибка записи WAV: {e}"),
            Self::Thread => write!(f, "поток записи звука завершился некорректно"),
        }
    }
}

impl std::error::Error for AudioError {}

/// Секунды `audio - video`: положительное, если звук начался позже видео.
pub fn compute_offset(video_first_frame: Instant, audio_first_block: Instant) -> f64 {
    match audio_first_block.checked_duration_since(video_first_frame) {
        Some(d) => d.as_secs_f64(),
        None => -video_first_frame
            .duration_since(audio_first_block)
            .as_secs_f64(),
    }
}

/// Запущенная запись звука в WAV.
pub struct AudioRecorder {
    stop: Arc<AtomicBool>,
    done: Receiver<Result<AudioSummary, AudioError>>,
    handle: Option<JoinHandle<()>>,
    /// Сколько ждать поток при остановке ([`JOIN_TIMEOUT`]; короче только в тестах).
    join_timeout: Duration,
}

impl AudioRecorder {
    /// Пишет звук приложения `pid` (стерео f32, 48000 Гц) в `wav_path`.
    pub fn start(pid: u32, wav_path: &Path) -> Result<AudioRecorder, AudioError> {
        Self::start_with(
            move || {
                procear::Capture::start(procear::CaptureConfig {
                    pid,
                    exclude: false,
                })
                .map_err(|e| e.to_string())
            },
            wav_path,
        )
    }

    /// Как [`start`](Self::start), но источник создаёт `make` внутри потока записи.
    pub fn start_with<S, F>(make: F, wav_path: &Path) -> Result<AudioRecorder, AudioError>
    where
        F: FnOnce() -> Result<S, String> + Send + 'static,
        S: SampleSource,
    {
        let stop = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), AudioError>>();
        let (done_tx, done_rx) = mpsc::channel();
        let (flag, path) = (stop.clone(), wav_path.to_path_buf());
        let handle = std::thread::Builder::new()
            .name("wincap-audio".into())
            .spawn(move || {
                let setup = make().map_err(AudioError::Start).and_then(|src| {
                    let spec = hound::WavSpec {
                        channels: procear::CHANNELS,
                        sample_rate: procear::SAMPLE_RATE,
                        bits_per_sample: 32,
                        sample_format: hound::SampleFormat::Float,
                    };
                    let w = hound::WavWriter::create(&path, spec).map_err(wav_err)?;
                    Ok((src, w))
                });
                let (src, writer) = match setup {
                    Ok(v) => {
                        let _ = ready_tx.send(Ok(()));
                        v
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                let _ = done_tx.send(record_loop(src, writer, &flag));
            })
            .map_err(|e| AudioError::Start(e.to_string()))?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(AudioRecorder {
                stop,
                done: done_rx,
                handle: Some(handle),
                join_timeout: JOIN_TIMEOUT,
            }),
            Ok(Err(e)) => {
                let _ = handle.join();
                Err(e)
            }
            Err(_) => Err(AudioError::Thread),
        }
    }

    /// Останавливает запись и закрывает WAV. Если чтение упало раньше, возвращает итог
    /// за записанное время: уже записанный звук не теряется.
    ///
    /// `Err(AudioError::Thread)` (поток не завершился за 3 с) значит, что WAV мог остаться
    /// незакрытым и непригодным: полагаться на файл вслепую нельзя.
    pub fn stop(mut self) -> Result<AudioSummary, AudioError> {
        self.finish()
    }

    fn finish(&mut self) -> Result<AudioSummary, AudioError> {
        self.stop.store(true, Ordering::SeqCst);
        let Some(handle) = self.handle.take() else {
            return Err(AudioError::Thread);
        };
        match self.done.recv_timeout(self.join_timeout) {
            Ok(r) => {
                let _ = handle.join();
                r
            }
            // Поток завис или упал: не ждём бесконечно, поток отсоединяется.
            Err(_) => Err(AudioError::Thread),
        }
    }
}

impl Drop for AudioRecorder {
    fn drop(&mut self) {
        if self.handle.is_some() {
            let _ = self.finish();
        }
    }
}

fn wav_err(e: hound::Error) -> AudioError {
    match e {
        hound::Error::IoError(e) => AudioError::Wav(e),
        other => AudioError::Wav(io::Error::other(other.to_string())),
    }
}

fn record_loop<S: SampleSource>(
    mut src: S,
    mut writer: hound::WavWriter<io::BufWriter<std::fs::File>>,
    stop: &AtomicBool,
) -> Result<AudioSummary, AudioError> {
    let mut sum = AudioSummary {
        blocks: 0,
        samples: 0,
        first_block_at: None,
        nonzero: false,
        read_error: None,
    };
    let mut write_err = None;
    while !stop.load(Ordering::SeqCst) {
        // Ошибка чтения заканчивает запись, но не теряет записанное.
        let block = match src.read(READ_TIMEOUT_MS) {
            Ok(b) => b,
            Err(e) => {
                sum.read_error = Some(e);
                break;
            }
        };
        if block.is_empty() {
            continue;
        }
        sum.first_block_at.get_or_insert_with(Instant::now);
        sum.blocks += 1;
        sum.samples += block.len() as u64;
        if !sum.nonzero {
            sum.nonzero = block.iter().any(|&x| x != 0.0);
        }
        if let Some(e) = block.iter().find_map(|&s| writer.write_sample(s).err()) {
            write_err = Some(wav_err(e));
            break;
        }
    }
    // Ошибка остановки источника не портит уже записанный звук: WAV закрывается всё равно.
    let _ = src.stop();
    let fin = writer.finalize().map_err(wav_err);
    match (write_err, fin) {
        (Some(e), _) | (None, Err(e)) => Err(e),
        (None, Ok(())) => Ok(sum),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every read takes `delay`: longer than the stop timeout below. `reading` is set once a
    /// read has begun, so a test can stop the recorder while it is certainly inside one.
    struct Slow(Duration, Arc<AtomicBool>);

    impl SampleSource for Slow {
        fn read(&mut self, _timeout_ms: u32) -> Result<Vec<f32>, String> {
            self.1.store(true, Ordering::SeqCst);
            std::thread::sleep(self.0);
            Ok(Vec::new())
        }
    }

    #[test]
    fn stop_gives_up_after_the_timeout_with_a_thread_error() {
        let dir = std::env::temp_dir().join(format!("wincap-audio-unit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let wav = dir.join("slow.wav");
        let read = Duration::from_millis(1500);
        let reading = Arc::new(AtomicBool::new(false));
        let flag = reading.clone();
        let mut rec = AudioRecorder::start_with(move || Ok(Slow(read, flag)), &wav).unwrap();
        rec.join_timeout = Duration::from_millis(50);
        // Without this a slow machine may stop the thread before its first read: it would then
        // exit at once with `Ok` instead of being stuck.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !reading.load(Ordering::SeqCst) {
            assert!(
                Instant::now() < deadline,
                "the source never started reading"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let t = Instant::now();
        let r = rec.stop();
        assert!(matches!(r, Err(AudioError::Thread)), "{r:?}");
        assert!(
            t.elapsed() < read,
            "returned after the short timeout, not the read"
        );
        // Let the detached thread close the WAV, then clean up.
        std::thread::sleep(read + Duration::from_millis(150));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
