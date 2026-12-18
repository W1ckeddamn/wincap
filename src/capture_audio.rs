//! Звук для `record --audio`: запуск записи звука, итоговые файлы и склейка.
//!
//! С `--audio` видео пишется во временный `<выход>.video.tmp.mp4`, звук во временный
//! `<выход>.audio.tmp.wav` (имена из [`temp_paths`]). [`AudioSession`] владеет обоими и
//! отвечает за итог: после того как `Encoder` дописал видео, [`AudioSession::finish`]
//! останавливает звук, склеивает файлы в `-o` или применяет правила сбоя. Если `record`
//! выходит с ошибкой или паникой, то же делает `Drop` (без склейки): видео с кадрами всё равно
//! становится `-o`, временные файлы не остаются.
//!
//! Видео не теряется ни на одном пути: при сбое склейки временное видео заменяет `-o` (даже
//! если `ffmpeg` уже затёр или недописал `-o`), а звук остаётся рядом как `<выход>.wav`.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::audio::{AudioError, AudioRecorder, AudioSummary, compute_offset};
use crate::mux::{MuxError, temp_paths};

/// Только для тестов: `1` имитирует сбой старта записи звука (проверка ветки «видео без
/// звука» без зависимости от версии Windows). В справке и README не упоминается.
const FAIL_FOR_TEST_ENV: &str = "WINCAP_AUDIO_FAIL_FOR_TEST";

/// Итог звука в записи.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioOutcome {
    /// `--audio` не задан.
    Off,
    /// Звук записан и склеен с видео в `-o`.
    Muxed,
    /// Приложение не отдало ни одного блока звука: `-o` — видео без звука.
    NoSound,
    /// Звук не записан или не склеен; видео сохранено в `-o`.
    Failed,
}

/// Куда писать видео и (с `--audio`) временный WAV. Без `--audio` видео идёт прямо в `-o`.
pub fn plan_outputs(output: &Path, audio: bool) -> (PathBuf, Option<PathBuf>) {
    if audio {
        let (video, wav) = temp_paths(output);
        (video, Some(wav))
    } else {
        (output.to_path_buf(), None)
    }
}

/// Куда сохраняется звук, если склеить его с видео не удалось: `<выход>.wav` (суффикс к полному
/// имени, как у временных файлов).
pub fn kept_wav_path(output: &Path) -> PathBuf {
    let mut name = output.as_os_str().to_os_string();
    name.push(".wav");
    PathBuf::from(name)
}

/// Итог по результату записи звука (`None` — звук не записан: не стартовал или остановился с
/// ошибкой) и склейки (`None` — склейка не выполнялась).
pub fn decide_outcome(
    summary: Option<AudioSummary>,
    mux: Option<&Result<(), MuxError>>,
) -> AudioOutcome {
    match (summary, mux) {
        (None, _) => AudioOutcome::Failed,
        (Some(s), _) if s.blocks == 0 => AudioOutcome::NoSound,
        (Some(_), Some(Ok(()))) => AudioOutcome::Muxed,
        (Some(_), Some(Err(_)) | None) => AudioOutcome::Failed,
    }
}

/// Смещение для склейки: NaN и бесконечности заменяются нулём.
pub fn finite_offset(secs: f64) -> f64 {
    if secs.is_finite() { secs } else { 0.0 }
}

/// Держит MTA процесса до его конца (одна ссылка `CoIncrementMTAUsage`, не отпускается).
///
/// Без этого после записи со звуком MTA процесса разрушается (потоки захвата окна и звука,
/// последние в MTA, завершились), и следующий старт захвата окна в том же процессе падал с
/// `STATUS_ACCESS_VIOLATION` внутри `windows-capture`. CLI вызывает `record` один раз, но
/// `record` — открытый API, и повторный вызов (как в e2e-тестах) должен быть безопасен.
fn hold_process_mta() {
    static HOLD: std::sync::Once = std::sync::Once::new();
    HOLD.call_once(|| {
        // SAFETY: только увеличивает счётчик использования MTA; куки намеренно не отпускается.
        if let Err(e) = unsafe { windows::Win32::System::Com::CoIncrementMTAUsage() } {
            eprintln!("Предупреждение: не удалось закрепить COM MTA: {e}.");
        }
    });
}

/// Заменяет `to` файлом `from`. `rename` в Windows заменяет существующий файл; если не вышло
/// (например, `to` недописан и помечен только для чтения), удаляем `to` и пробуем ещё раз.
fn replace_file(from: &Path, to: &Path) -> io::Result<()> {
    fs::rename(from, to).or_else(|_| {
        let _ = fs::remove_file(to);
        fs::rename(from, to)
    })
}

fn remove_if_exists(path: &Path) {
    if let Err(e) = fs::remove_file(path)
        && e.kind() != io::ErrorKind::NotFound
    {
        eprintln!(
            "Предупреждение: не удалось удалить временный файл «{}»: {e}.",
            path.display()
        );
    }
}

/// Чем закончилась запись звука.
enum Stopped {
    /// Звук не записывался (старт не удался).
    NotRecorded,
    Done(AudioSummary),
    /// Поток звука не завершился вовремя: WAV, возможно, ещё открыт и недописан.
    Unusable(AudioError),
    /// Запись WAV упала; поток завершился, файл закрыт, но звук может быть неполным.
    Broken(AudioError),
}

/// Временные файлы записи с `--audio` и поток звука. Объявляется в `record` раньше захвата и
/// `Encoder`, поэтому при ошибке или панике удаляется после них, когда видео уже дописано.
pub struct AudioSession {
    output: PathBuf,
    video_tmp: PathBuf,
    wav_tmp: PathBuf,
    recorder: Option<AudioRecorder>,
    /// `Encoder` запущен: временное видео наше (а не остаток прошлого запуска).
    video_started: bool,
    done: bool,
}

impl AudioSession {
    /// `video_tmp` и `wav_tmp` — пути из [`plan_outputs`] для `output`.
    pub fn new(output: &Path, video_tmp: PathBuf, wav_tmp: PathBuf) -> AudioSession {
        AudioSession {
            output: output.to_path_buf(),
            video_tmp,
            wav_tmp,
            recorder: None,
            video_started: false,
            done: false,
        }
    }

    /// Начинает запись звука процесса `pid` (и его дочерних). При сбое печатает одну строку и
    /// возвращает `false`: запись видео продолжается без звука.
    pub fn start(&mut self, pid: u32) -> bool {
        hold_process_mta();
        self.start_with(|wav| {
            // Только для тестов, см. `FAIL_FOR_TEST_ENV`.
            if std::env::var_os(FAIL_FOR_TEST_ENV).is_some_and(|v| v == "1") {
                return Err(AudioError::Start(format!(
                    "тестовый сбой ({FAIL_FOR_TEST_ENV}=1)"
                )));
            }
            AudioRecorder::start(pid, wav)
        })
    }

    /// Как [`start`](Self::start), но запись звука запускает `start` (шов для тестов).
    pub fn start_with(
        &mut self,
        start: impl FnOnce(&Path) -> Result<AudioRecorder, AudioError>,
    ) -> bool {
        match start(&self.wav_tmp) {
            Ok(r) => {
                self.recorder = Some(r);
                true
            }
            Err(e) => {
                eprintln!("Предупреждение: {e}. Запись продолжается без звука.");
                false
            }
        }
    }

    /// `Encoder` запущен и пишет во временное видео.
    pub fn video_started(&mut self) {
        self.video_started = true;
    }

    fn stop_audio(&mut self) -> Stopped {
        match self.recorder.take().map(AudioRecorder::stop) {
            None => Stopped::NotRecorded,
            Some(Ok(s)) => Stopped::Done(s),
            Some(Err(e @ AudioError::Thread)) => Stopped::Unusable(e),
            Some(Err(e)) => Stopped::Broken(e),
        }
    }

    /// Временное видео становится `-o`. `false` (с сообщением), если переименовать не вышло.
    fn place_video(&self) -> bool {
        match replace_file(&self.video_tmp, &self.output) {
            Ok(()) => true,
            Err(e) => {
                eprintln!(
                    "Ошибка: не удалось переименовать «{}» в «{}»: {e}. Видео осталось в «{}».",
                    self.video_tmp.display(),
                    self.output.display(),
                    self.video_tmp.display()
                );
                false
            }
        }
    }

    /// Временный WAV становится `<выход>.wav`; возвращает путь, где звук в итоге лежит.
    fn keep_wav(&self) -> PathBuf {
        let kept = kept_wav_path(&self.output);
        match replace_file(&self.wav_tmp, &kept) {
            Ok(()) => kept,
            Err(e) => {
                eprintln!(
                    "Предупреждение: не удалось переименовать «{}» в «{}»: {e}.",
                    self.wav_tmp.display(),
                    kept.display()
                );
                self.wav_tmp.clone()
            }
        }
    }

    /// Обычное завершение, когда `Encoder` уже дописал временное видео: останавливает звук,
    /// склеивает (`mux(видео, звук, смещение, выход)`) или применяет правила сбоя.
    /// `video_first_frame` — момент, соответствующий нулевому кадру видео.
    pub fn finish(
        mut self,
        video_first_frame: Instant,
        mux: impl FnOnce(&Path, &Path, f64, &Path) -> Result<(), MuxError>,
    ) -> AudioOutcome {
        self.done = true;
        let out = self.output.display().to_string();
        match self.stop_audio() {
            Stopped::NotRecorded => {
                // Сбой старта уже объяснён одной строкой.
                self.place_video();
                AudioOutcome::Failed
            }
            Stopped::Unusable(e) => {
                self.place_video();
                eprintln!(
                    "Предупреждение: {e}; звук не склеен. Видео сохранено без звука в «{out}»; \
                     файл звука мог остаться недописанным: «{}».",
                    self.wav_tmp.display()
                );
                AudioOutcome::Failed
            }
            Stopped::Broken(e) => {
                self.place_video();
                let kept = self.keep_wav();
                eprintln!(
                    "Предупреждение: {e}. Видео сохранено без звука в «{out}», записанный звук \
                     (возможно, неполный) — в «{}».",
                    kept.display()
                );
                AudioOutcome::Failed
            }
            Stopped::Done(s) => {
                let mux_result = s.first_block_at.map(|first| {
                    let offset = finite_offset(compute_offset(video_first_frame, first));
                    mux(&self.video_tmp, &self.wav_tmp, offset, &self.output)
                });
                let outcome = decide_outcome(Some(s), mux_result.as_ref());
                match outcome {
                    AudioOutcome::Muxed => {
                        remove_if_exists(&self.video_tmp);
                        remove_if_exists(&self.wav_tmp);
                        println!("Звук записан и склеен с видео.");
                    }
                    AudioOutcome::NoSound => {
                        remove_if_exists(&self.wav_tmp);
                        if self.place_video() {
                            println!(
                                "Звука не было: приложение ничего не воспроизводило, видео \
                                 сохранено без звука."
                            );
                        }
                    }
                    _ => {
                        // ffmpeg мог недописать или уже затереть `-o` (`-y`): видео заменяет его.
                        self.place_video();
                        let kept = self.keep_wav();
                        let why = match mux_result {
                            Some(Err(e)) => e.to_string(),
                            _ => "звук не удалось склеить с видео".into(),
                        };
                        eprintln!(
                            "Предупреждение: {why}. Видео сохранено без звука в «{out}», звук — \
                             в «{}».",
                            kept.display()
                        );
                    }
                }
                outcome
            }
        }
    }

    /// Выход из `record` с ошибкой или паникой: без склейки, но видео с кадрами становится
    /// `-o`, записанный звук остаётся рядом, временных файлов не остаётся.
    fn abort(&mut self) {
        let stopped = self.stop_audio();
        let has_video = self.video_started
            && fs::metadata(&self.video_tmp).is_ok_and(|m| m.is_file() && m.len() > 0);
        if self.video_started && !has_video {
            remove_if_exists(&self.video_tmp);
        }
        if has_video {
            self.place_video();
        }
        match stopped {
            Stopped::NotRecorded => {}
            Stopped::Unusable(e) => eprintln!(
                "Предупреждение: {e}; файл звука мог остаться недописанным: «{}».",
                self.wav_tmp.display()
            ),
            Stopped::Done(s) if s.blocks > 0 && has_video => {
                let kept = self.keep_wav();
                eprintln!(
                    "Звук не склеен из-за ошибки записи. Видео без звука — «{}», звук — «{}».",
                    self.output.display(),
                    kept.display()
                );
            }
            Stopped::Broken(_) if has_video => {
                let kept = self.keep_wav();
                eprintln!(
                    "Звук не склеен из-за ошибки записи. Видео без звука — «{}», звук \
                     (возможно, неполный) — «{}».",
                    self.output.display(),
                    kept.display()
                );
            }
            // Видео нет (ошибка до первого кадра) или звука нет: WAV не нужен.
            Stopped::Done(_) | Stopped::Broken(_) => remove_if_exists(&self.wav_tmp),
        }
    }
}

impl Drop for AudioSession {
    fn drop(&mut self) {
        if !self.done {
            self.done = true;
            self.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn summary(blocks: u64) -> AudioSummary {
        AudioSummary {
            blocks,
            samples: blocks * 960,
            first_block_at: (blocks > 0).then(Instant::now),
        }
    }

    #[test]
    fn plan_outputs_without_audio_writes_straight_to_output() {
        let out = Path::new(r"D:\з п\out file.mp4");
        assert_eq!(plan_outputs(out, false), (out.to_path_buf(), None));
    }

    #[test]
    fn plan_outputs_with_audio_uses_temp_files() {
        let out = Path::new(r"D:\з п\out file.mkv");
        let (video, wav) = plan_outputs(out, true);
        assert_eq!(video, PathBuf::from(r"D:\з п\out file.mkv.video.tmp.mp4"));
        assert_eq!(
            wav,
            Some(PathBuf::from(r"D:\з п\out file.mkv.audio.tmp.wav"))
        );
    }

    #[test]
    fn kept_wav_is_next_to_output_with_full_name() {
        assert_eq!(
            kept_wav_path(Path::new(r"C:\a b\x.mp4")),
            PathBuf::from(r"C:\a b\x.mp4.wav")
        );
        assert_eq!(kept_wav_path(Path::new("x")), PathBuf::from("x.wav"));
    }

    #[test]
    fn decide_outcome_rules() {
        let ok: Result<(), MuxError> = Ok(());
        let failed: Result<(), MuxError> = Err(MuxError::Failed(1));
        // Звук не записан (сбой старта или остановки).
        assert_eq!(decide_outcome(None, None), AudioOutcome::Failed);
        // Ни одного блока: склейка не нужна.
        assert_eq!(
            decide_outcome(Some(summary(0)), None),
            AudioOutcome::NoSound
        );
        assert_eq!(
            decide_outcome(Some(summary(3)), Some(&ok)),
            AudioOutcome::Muxed
        );
        assert_eq!(
            decide_outcome(Some(summary(3)), Some(&failed)),
            AudioOutcome::Failed
        );
        // Звук есть, а склейки не было (например, нет момента первого кадра): не склеено.
        assert_eq!(decide_outcome(Some(summary(3)), None), AudioOutcome::Failed);
    }

    #[test]
    fn finite_offset_clamps_nan_and_infinity() {
        assert_eq!(finite_offset(0.25), 0.25);
        assert_eq!(finite_offset(-1.5), -1.5);
        assert_eq!(finite_offset(f64::NAN), 0.0);
        assert_eq!(finite_offset(f64::INFINITY), 0.0);
        assert_eq!(finite_offset(f64::NEG_INFINITY), 0.0);
    }

    // ---------- AudioSession: file outcomes with a fake audio source and a fake mux ----------

    use crate::audio::SampleSource;
    use std::cell::Cell;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Gives `blocks` then nothing; each `read` sleeps `delay`. `drained` is set once a read
    /// found no blocks left, i.e. every block has been handed to the recorder.
    struct Fake {
        blocks: Vec<Vec<f32>>,
        delay: Duration,
        drained: Arc<AtomicBool>,
    }

    impl SampleSource for Fake {
        fn read(&mut self, _timeout_ms: u32) -> Result<Vec<f32>, String> {
            std::thread::sleep(self.delay);
            if self.blocks.is_empty() {
                self.drained.store(true, Ordering::SeqCst);
                Ok(Vec::new())
            } else {
                Ok(self.blocks.remove(0))
            }
        }
    }

    fn start_fake(s: &mut AudioSession, blocks: Vec<Vec<f32>>, delay: Duration) -> Arc<AtomicBool> {
        let drained = Arc::new(AtomicBool::new(false));
        let flag = drained.clone();
        assert!(s.start_with(|wav| AudioRecorder::start_with(
            move || Ok(Fake {
                blocks,
                delay,
                drained: flag,
            }),
            wav
        )));
        drained
    }

    /// Waits until the fake has handed out all its blocks (at most 5 s).
    fn wait_drained(drained: &AtomicBool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !drained.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "fake source was never drained");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Per-test directory, removed on drop (also when an assertion panics).
    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Dir {
            let d = std::env::temp_dir()
                .join(format!("wincap-capaudio-{}-{name} з п", std::process::id()));
            let _ = fs::remove_dir_all(&d);
            fs::create_dir_all(&d).unwrap();
            Dir(d)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// A session for `<dir>/out file.mp4` with the video temp already written by "the encoder".
    /// Returns once the fake source has handed out all `blocks` (unless `delay` is long).
    fn session(dir: &Dir, blocks: Vec<Vec<f32>>, delay: Duration) -> (AudioSession, PathBuf) {
        let out = dir.0.join("out file.mp4");
        let (video, wav) = plan_outputs(&out, true);
        let mut s = AudioSession::new(&out, video.clone(), wav.unwrap());
        let drained = start_fake(&mut s, blocks, delay);
        s.video_started();
        fs::write(&video, b"VIDEO").unwrap();
        if delay < Duration::from_secs(1) {
            wait_drained(&drained);
        }
        (s, out)
    }

    fn names(dir: &Dir) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(&dir.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn finish_muxes_and_removes_temps() {
        let dir = Dir::new("muxed");
        let (s, out) = session(&dir, vec![vec![0.5; 960]], Duration::from_millis(5));
        let called = Cell::new(false);
        let outcome = s.finish(Instant::now(), |v, a, off, o| {
            called.set(true);
            assert_eq!(
                fs::read(v).unwrap(),
                b"VIDEO",
                "video is complete before mux"
            );
            assert!(
                fs::metadata(a).unwrap().len() > 44,
                "WAV finalised before mux"
            );
            assert!(off.is_finite());
            fs::write(o, b"MUXED").unwrap();
            Ok(())
        });
        assert!(called.get());
        assert_eq!(outcome, AudioOutcome::Muxed);
        assert_eq!(fs::read(&out).unwrap(), b"MUXED");
        assert_eq!(names(&dir), ["out file.mp4"]);
    }

    #[test]
    fn mux_failure_replaces_output_with_video_and_keeps_wav() {
        let dir = Dir::new("muxfail");
        let (s, out) = session(&dir, vec![vec![0.25; 960]], Duration::from_millis(5));
        fs::write(&out, b"OLD").unwrap();
        let outcome = s.finish(Instant::now(), |_, _, _, o| {
            // ffmpeg with `-y` clobbered the old file and left a partial one.
            fs::write(o, b"PARTIAL").unwrap();
            Err(MuxError::Failed(1))
        });
        assert_eq!(outcome, AudioOutcome::Failed);
        assert_eq!(fs::read(&out).unwrap(), b"VIDEO", "the video replaces -o");
        assert_eq!(names(&dir), ["out file.mp4", "out file.mp4.wav"]);
        let samples: Vec<f32> = hound::WavReader::open(kept_wav_path(&out))
            .unwrap()
            .into_samples::<f32>()
            .map(Result::unwrap)
            .collect();
        assert_eq!(samples, vec![0.25; 960]);
    }

    #[test]
    fn no_blocks_skips_mux() {
        let dir = Dir::new("nosound");
        let (s, out) = session(&dir, Vec::new(), Duration::from_millis(5));
        let outcome = s.finish(Instant::now(), |_, _, _, _| panic!("no mux without sound"));
        assert_eq!(outcome, AudioOutcome::NoSound);
        assert_eq!(fs::read(&out).unwrap(), b"VIDEO");
        assert_eq!(names(&dir), ["out file.mp4"]);
    }

    #[test]
    fn start_failure_keeps_video_only() {
        let dir = Dir::new("startfail");
        let out = dir.0.join("out file.mp4");
        let (video, wav) = plan_outputs(&out, true);
        let mut s = AudioSession::new(&out, video.clone(), wav.unwrap());
        assert!(!s.start_with(|_| Err(AudioError::Start("нет".into()))));
        s.video_started();
        fs::write(&video, b"VIDEO").unwrap();
        let outcome = s.finish(Instant::now(), |_, _, _, _| panic!("no mux"));
        assert_eq!(outcome, AudioOutcome::Failed);
        assert_eq!(fs::read(&out).unwrap(), b"VIDEO");
        assert_eq!(names(&dir), ["out file.mp4"]);
    }

    #[test]
    fn stuck_audio_thread_leaves_wav_and_keeps_video() {
        let dir = Dir::new("stuck");
        // One read takes longer than the 3 s join timeout of `AudioRecorder::stop`.
        let (s, out) = session(&dir, Vec::new(), Duration::from_secs(4));
        let outcome = s.finish(Instant::now(), |_, _, _, _| {
            panic!("unusable WAV is not muxed")
        });
        assert_eq!(outcome, AudioOutcome::Failed);
        assert_eq!(fs::read(&out).unwrap(), b"VIDEO");
        // The WAV is neither muxed nor deleted: it is left at its temp path.
        assert!(names(&dir).contains(&"out file.mp4.audio.tmp.wav".to_string()));
        // Let the detached thread finish before the directory is removed.
        std::thread::sleep(Duration::from_millis(1500));
    }

    #[test]
    fn drop_after_video_started_keeps_video_and_sound() {
        let dir = Dir::new("dropvideo");
        let (s, out) = session(&dir, vec![vec![0.5; 960]], Duration::from_millis(5));
        drop(s);
        assert_eq!(fs::read(&out).unwrap(), b"VIDEO");
        assert_eq!(names(&dir), ["out file.mp4", "out file.mp4.wav"]);
    }

    #[test]
    fn drop_with_empty_video_and_no_sound_leaves_nothing() {
        let dir = Dir::new("dropempty");
        let (s, out) = session(&dir, Vec::new(), Duration::from_millis(5));
        fs::write(plan_outputs(&out, true).0, b"").unwrap();
        drop(s);
        assert!(names(&dir).is_empty(), "{:?}", names(&dir));
    }

    #[test]
    fn drop_before_video_started_leaves_nothing() {
        let dir = Dir::new("dropearly");
        let out = dir.0.join("out file.mp4");
        let (video, wav) = plan_outputs(&out, true);
        // A stale temp video from an earlier run is not ours: it must not become -o.
        fs::write(&video, b"STALE").unwrap();
        let mut s = AudioSession::new(&out, video, wav.unwrap());
        let drained = start_fake(&mut s, vec![vec![0.5; 960]], Duration::from_millis(5));
        wait_drained(&drained);
        drop(s);
        assert!(!out.exists());
        assert_eq!(names(&dir), ["out file.mp4.video.tmp.mp4"]);
    }
}
