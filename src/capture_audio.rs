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
//! Если поток звука не завершился вовремя (`AudioError::Thread`), WAV может быть ещё открыт и
//! недописан: он не склеивается и не трогается, а остаётся на месте как `<выход>.audio.tmp.wav`.
//! Если переименовать временное видео в `-o` не удалось, оно остаётся под временным именем, и
//! итог сообщает этот путь (запись не считается успешной).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use crate::audio::{AudioError, AudioRecorder, AudioSummary, compute_offset};
use crate::mux::{MuxError, temp_paths};

/// Только для тестов: `1` имитирует сбой старта записи звука (проверка ветки «видео без
/// звука» без зависимости от версии Windows). В справке и README не упоминается.
const FAIL_FOR_TEST_ENV: &str = "WINCAP_AUDIO_FAIL_FOR_TEST";

/// Сколько раз пробовать переименовать файл (антивирус или индексатор может ненадолго держать
/// только что закрытый файл) и пауза между попытками.
const RENAME_ATTEMPTS: u32 = 5;
const RENAME_PAUSE: Duration = Duration::from_millis(100);

/// Итог звука в записи.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioOutcome {
    /// `--audio` не задан.
    Off,
    /// Звук записан и склеен с видео в `-o`.
    Muxed,
    /// Звук склеен, но в нём только нули: приложение ничего не воспроизводило.
    Silent,
    /// Приложение не отдало ни одного блока звука: `-o` — видео без звуковой дорожки.
    NoSound,
    /// Звук не записан (старт не удался); видео сохранено.
    Failed,
    /// Звук записан, но не склеен (сбой склейки или потока звука); видео сохранено, звук рядом.
    NotMuxed,
}

/// Итог [`AudioSession::finish`]: что со звуком и где в итоге лежит видео.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioFinish {
    pub outcome: AudioOutcome,
    /// `-o`, если всё на месте; временное видео, если переименовать его не удалось.
    pub video: PathBuf,
    /// С `--split`: итоговые файлы кусков по порядку (где каждый лежит на самом деле); иначе пусто.
    pub segments: Vec<PathBuf>,
}

/// Кусок записи с `--split` и `--audio`: временное видео, итоговое имя и момент первого кадра.
struct SplitSegment {
    tmp: PathBuf,
    out: PathBuf,
    first_frame: Option<Instant>,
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

/// Итог по результату записи звука (`None` — звук не записан: старт не удался) и склейки
/// (`None` — склейка не выполнялась).
pub fn decide_outcome(
    summary: Option<&AudioSummary>,
    mux: Option<&Result<(), MuxError>>,
) -> AudioOutcome {
    match (summary, mux) {
        (None, _) => AudioOutcome::Failed,
        (Some(s), _) if s.blocks == 0 => AudioOutcome::NoSound,
        (Some(s), Some(Ok(()))) if !s.nonzero => AudioOutcome::Silent,
        (Some(_), Some(Ok(()))) => AudioOutcome::Muxed,
        (Some(_), Some(Err(_)) | None) => AudioOutcome::NotMuxed,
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

/// Заменяет `to` файлом `from`. `rename` в Windows заменяет существующий файл, поэтому
/// прежний `to` (например, старый `-o` или `<выход>.wav` пользователя) не удаляется заранее:
/// до [`RENAME_ATTEMPTS`] попыток с паузой (только что закрытый файл может быть ненадолго
/// занят), и только если все они не удались — крайняя мера: удалить `to` и переименовать ещё
/// раз (например, `to` помечен только для чтения).
fn replace_file(from: &Path, to: &Path) -> io::Result<()> {
    replace_file_with(from, to, |a, b| fs::rename(a, b))
}

/// [`replace_file`] с подменяемым `rename` (шов для тестов).
fn replace_file_with(
    from: &Path,
    to: &Path,
    mut rename: impl FnMut(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    let mut attempt = 1;
    loop {
        match rename(from, to) {
            Ok(()) => return Ok(()),
            Err(_) if attempt < RENAME_ATTEMPTS => {
                attempt += 1;
                thread::sleep(RENAME_PAUSE);
            }
            Err(e) => {
                if fs::remove_file(to).is_err() {
                    return Err(e);
                }
                return rename(from, to);
            }
        }
    }
}

/// Расширения `-o`, в которые с `--audio` склеиваются видео (H.264 и др.) и AAC.
const AUDIO_CONTAINERS: [&str; 4] = ["mp4", "mov", "mkv", "m4v"];

/// С `--audio` выходной файл должен быть контейнером, принимающим видео и AAC: `.mp4`,
/// `.mov`, `.mkv` или `.m4v` (регистр не важен). Иначе `Err` с текстом для пользователя.
pub fn check_audio_container(output: &Path) -> Result<(), String> {
    let ext = output.extension().and_then(|e| e.to_str()).unwrap_or("");
    if AUDIO_CONTAINERS.iter().any(|c| c.eq_ignore_ascii_case(ext)) {
        Ok(())
    } else {
        Err(format!(
            "с --audio выходной файл должен иметь расширение .mp4, .mov, .mkv или .m4v, а «{}» — нет",
            output.display()
        ))
    }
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
pub(crate) struct AudioSession {
    output: PathBuf,
    video_tmp: PathBuf,
    wav_tmp: PathBuf,
    recorder: Option<AudioRecorder>,
    /// `Encoder` запущен: временное видео наше (а не остаток прошлого запуска).
    video_started: bool,
    done: bool,
    /// Перенос временного видео в `-o` (шов для тестов).
    place: fn(&Path, &Path) -> io::Result<()>,
    /// С `--split`: куски по порядку (звук один на всю запись, режется при склейке). Пусто без
    /// `--split`: тогда видео одно, `video_tmp`.
    splits: Vec<SplitSegment>,
}

impl AudioSession {
    /// `video_tmp` и `wav_tmp` — пути из [`plan_outputs`] для `output`.
    pub(crate) fn new(output: &Path, video_tmp: PathBuf, wav_tmp: PathBuf) -> AudioSession {
        AudioSession {
            output: output.to_path_buf(),
            video_tmp,
            wav_tmp,
            recorder: None,
            video_started: false,
            done: false,
            place: replace_file,
            splits: Vec::new(),
        }
    }

    /// `--split`: `Encoder` начал очередной кусок, временное видео `tmp` станет файлом `out`.
    pub(crate) fn add_segment(&mut self, tmp: PathBuf, out: PathBuf) {
        self.splits.push(SplitSegment {
            tmp,
            out,
            first_frame: None,
        });
    }

    /// В последний кусок записан первый кадр (в `at` его нулевое время); без `--split` не
    /// делает ничего.
    pub(crate) fn segment_first_frame(&mut self, at: Instant) {
        if let Some(s) = self.splits.last_mut() {
            s.first_frame.get_or_insert(at);
        }
    }

    /// Начинает запись звука процесса `pid` (и его дочерних). При сбое печатает одну строку и
    /// возвращает `false`: запись видео продолжается без звука.
    pub(crate) fn start(&mut self, pid: u32) -> bool {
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
    pub(crate) fn start_with(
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
    pub(crate) fn video_started(&mut self) {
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

    /// Временное видео становится `-o`. Возвращает, где видео в итоге лежит: `-o` или (с
    /// сообщением) временный файл, если переименовать не вышло.
    fn place_video(&self) -> PathBuf {
        match (self.place)(&self.video_tmp, &self.output) {
            Ok(()) => self.output.clone(),
            Err(e) => {
                eprintln!(
                    "Ошибка: не удалось переименовать «{}» в «{}»: {e}. Видео осталось в «{}».",
                    self.video_tmp.display(),
                    self.output.display(),
                    self.video_tmp.display()
                );
                self.video_tmp.clone()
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
    pub(crate) fn finish(
        mut self,
        video_first_frame: Instant,
        mut mux: impl FnMut(&Path, &Path, f64, &Path) -> Result<(), MuxError>,
    ) -> AudioFinish {
        self.done = true;
        if !self.splits.is_empty() {
            return self.finish_split(&mut mux);
        }
        let done = |outcome, video| AudioFinish {
            outcome,
            video,
            segments: Vec::new(),
        };
        match self.stop_audio() {
            Stopped::NotRecorded => {
                // Сбой старта уже объяснён одной строкой.
                done(AudioOutcome::Failed, self.place_video())
            }
            Stopped::Unusable(e) => {
                let video = self.place_video();
                eprintln!(
                    "Предупреждение: {e}; звук не склеен. Видео без звука — «{}»; файл звука мог \
                     остаться недописанным: «{}».",
                    video.display(),
                    self.wav_tmp.display()
                );
                done(AudioOutcome::NotMuxed, video)
            }
            Stopped::Broken(e) => {
                let video = self.place_video();
                let kept = self.keep_wav();
                eprintln!(
                    "Предупреждение: {e}. Видео без звука — «{}», записанный звук (возможно, \
                     неполный) — «{}».",
                    video.display(),
                    kept.display()
                );
                done(AudioOutcome::NotMuxed, video)
            }
            Stopped::Done(s) => {
                if let Some(e) = &s.read_error {
                    eprintln!(
                        "Предупреждение: звук прервался: {e}; склеивается звук до этого момента."
                    );
                }
                let mux_result = s.first_block_at.map(|first| {
                    let offset = finite_offset(compute_offset(video_first_frame, first));
                    println!("Склеиваю видео и звук…");
                    mux(&self.video_tmp, &self.wav_tmp, offset, &self.output)
                });
                let outcome = decide_outcome(Some(&s), mux_result.as_ref());
                let video = match outcome {
                    AudioOutcome::Muxed | AudioOutcome::Silent => {
                        remove_if_exists(&self.video_tmp);
                        remove_if_exists(&self.wav_tmp);
                        if outcome == AudioOutcome::Muxed {
                            println!("Звук записан и склеен с видео.");
                        } else {
                            println!(
                                "Звук записан, но приложение ничего не воспроизводило (дорожка \
                                 беззвучная)."
                            );
                        }
                        self.output.clone()
                    }
                    AudioOutcome::NoSound => {
                        remove_if_exists(&self.wav_tmp);
                        let video = self.place_video();
                        println!(
                            "Звука не было: приложение не отдало ни одного блока звука, видео без \
                             звуковой дорожки."
                        );
                        video
                    }
                    _ => {
                        // ffmpeg мог недописать или уже затереть `-o` (`-y`): видео заменяет его.
                        let video = self.place_video();
                        let kept = self.keep_wav();
                        let why = match &mux_result {
                            Some(Err(e)) => e.to_string(),
                            _ => "звук не удалось склеить с видео".into(),
                        };
                        eprintln!(
                            "Предупреждение: {why}. Видео без звука — «{}», звук — «{}».",
                            video.display(),
                            kept.display()
                        );
                        video
                    }
                };
                done(outcome, video)
            }
        }
    }

    /// Временное видео куска становится его итоговым файлом; возвращает, где оно в итоге лежит.
    fn place_segment(&self, s: &SplitSegment) -> PathBuf {
        match (self.place)(&s.tmp, &s.out) {
            Ok(()) => s.out.clone(),
            Err(e) => {
                eprintln!(
                    "Ошибка: не удалось переименовать «{}» в «{}»: {e}. Видео осталось в «{}».",
                    s.tmp.display(),
                    s.out.display(),
                    s.tmp.display()
                );
                s.tmp.clone()
            }
        }
    }

    /// Куски с кадрами: пустые или несозданные временные файлы выбрасываются.
    fn usable_segments(&mut self) -> Vec<SplitSegment> {
        let (usable, empty): (Vec<_>, Vec<_>) = std::mem::take(&mut self.splits)
            .into_iter()
            .partition(|s| fs::metadata(&s.tmp).is_ok_and(|m| m.is_file() && m.len() > 0));
        for s in &empty {
            remove_if_exists(&s.tmp);
        }
        usable
    }

    /// [`finish`](Self::finish) для `--split`: один WAV на всю запись, каждый кусок склеивается
    /// со своим отрезком звука (смещение считается от первого кадра куска; `-ss` отрезает звук,
    /// записанный до него). Сбой одного куска не трогает остальные: его видео без звука
    /// становится итоговым файлом, а весь звук остаётся рядом как `<выход>.wav`.
    fn finish_split(
        &mut self,
        mux: &mut impl FnMut(&Path, &Path, f64, &Path) -> Result<(), MuxError>,
    ) -> AudioFinish {
        let stopped = self.stop_audio();
        let splits = self.usable_segments();
        let done = |outcome, segments: Vec<PathBuf>| AudioFinish {
            outcome,
            video: segments.first().cloned().unwrap_or_default(),
            segments,
        };
        let place_all = |this: &Self| -> Vec<PathBuf> {
            splits.iter().map(|s| this.place_segment(s)).collect()
        };
        match stopped {
            Stopped::NotRecorded => done(AudioOutcome::Failed, place_all(self)),
            Stopped::Unusable(e) => {
                let segments = place_all(self);
                eprintln!(
                    "Предупреждение: {e}; звук не склеен. Файл звука мог остаться недописанным:                      «{}».",
                    self.wav_tmp.display()
                );
                done(AudioOutcome::NotMuxed, segments)
            }
            Stopped::Broken(e) => {
                let segments = place_all(self);
                let kept = self.keep_wav();
                eprintln!(
                    "Предупреждение: {e}. Видео без звука, записанный звук (возможно, неполный) —                      «{}».",
                    kept.display()
                );
                done(AudioOutcome::NotMuxed, segments)
            }
            Stopped::Done(s) => {
                if let Some(e) = &s.read_error {
                    eprintln!(
                        "Предупреждение: звук прервался: {e}; склеивается звук до этого момента."
                    );
                }
                let Some(first) = s.first_block_at else {
                    remove_if_exists(&self.wav_tmp);
                    let segments = place_all(self);
                    println!(
                        "Звука не было: приложение не отдало ни одного блока звука, видео без \
                         звуковой дорожки."
                    );
                    return done(AudioOutcome::NoSound, segments);
                };
                println!("Склеиваю видео и звук (файлов: {})…", splits.len());
                let mut segments = Vec::new();
                let mut failed = 0;
                for seg in &splits {
                    let offset =
                        finite_offset(compute_offset(seg.first_frame.unwrap_or(first), first));
                    match mux(&seg.tmp, &self.wav_tmp, offset, &seg.out) {
                        Ok(()) => {
                            remove_if_exists(&seg.tmp);
                            segments.push(seg.out.clone());
                        }
                        Err(e) => {
                            failed += 1;
                            // ffmpeg мог недописать или затереть файл: видео заменяет его.
                            segments.push(self.place_segment(seg));
                            eprintln!(
                                "Предупреждение: «{}»: {e}. Этот файл остался без звука.",
                                seg.out.display()
                            );
                        }
                    }
                }
                if failed > 0 {
                    let kept = self.keep_wav();
                    eprintln!("Звук всей записи сохранён отдельно: «{}».", kept.display());
                    return done(AudioOutcome::NotMuxed, segments);
                }
                remove_if_exists(&self.wav_tmp);
                if s.nonzero {
                    println!("Звук записан и склеен с видео.");
                    done(AudioOutcome::Muxed, segments)
                } else {
                    println!(
                        "Звук записан, но приложение ничего не воспроизводило (дорожка беззвучная)."
                    );
                    done(AudioOutcome::Silent, segments)
                }
            }
        }
    }

    /// Выход из `record` с ошибкой или паникой: без склейки, но видео с кадрами становится
    /// `-o`, записанный звук остаётся рядом, временных файлов не остаётся.
    fn abort(&mut self) {
        let stopped = self.stop_audio();
        if !self.splits.is_empty() {
            let splits = self.usable_segments();
            for seg in &splits {
                let _ = self.place_segment(seg);
            }
            self.settle_audio_after_abort(stopped, !splits.is_empty());
            return;
        }
        let has_video = self.video_started
            && fs::metadata(&self.video_tmp).is_ok_and(|m| m.is_file() && m.len() > 0);
        if self.video_started && !has_video {
            remove_if_exists(&self.video_tmp);
        }
        if has_video {
            let _ = self.place_video();
        }
        self.settle_audio_after_abort(stopped, has_video);
    }

    /// Что делать со звуком при выходе с ошибкой: записанный звук остаётся рядом с видео.
    fn settle_audio_after_abort(&self, stopped: Stopped, has_video: bool) {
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
            nonzero: blocks > 0,
            read_error: None,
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
        let silent = AudioSummary {
            nonzero: false,
            ..summary(3)
        };
        // Звук не записан (старт не удался).
        assert_eq!(decide_outcome(None, None), AudioOutcome::Failed);
        // Ни одного блока: склейка не нужна.
        assert_eq!(
            decide_outcome(Some(&summary(0)), None),
            AudioOutcome::NoSound
        );
        assert_eq!(
            decide_outcome(Some(&summary(3)), Some(&ok)),
            AudioOutcome::Muxed
        );
        // Блоки были, но только нули: склеено, но дорожка беззвучная.
        assert_eq!(
            decide_outcome(Some(&silent), Some(&ok)),
            AudioOutcome::Silent
        );
        assert_eq!(
            decide_outcome(Some(&summary(3)), Some(&failed)),
            AudioOutcome::NotMuxed
        );
        assert_eq!(
            decide_outcome(Some(&silent), Some(&failed)),
            AudioOutcome::NotMuxed
        );
        // Звук есть, а склейки не было (например, нет момента первого кадра): не склеено.
        assert_eq!(
            decide_outcome(Some(&summary(3)), None),
            AudioOutcome::NotMuxed
        );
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
            // Flag first, then sleep: a slow source is then known to be inside a read already.
            if self.blocks.is_empty() {
                self.drained.store(true, Ordering::SeqCst);
            }
            std::thread::sleep(self.delay);
            if self.blocks.is_empty() {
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
        wait_drained(&drained);
        (s, out)
    }

    /// Interleaved stereo samples that differ inside the block (L != R, a ramp).
    fn ramp(base: f32, n: usize) -> Vec<f32> {
        (0..n)
            .map(|i| {
                let step = (i / 2 + 1) as f32 / 10_000.0;
                if i % 2 == 0 { base + step } else { base - step }
            })
            .collect()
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
        let f = s.finish(Instant::now(), |v, a, off, o| {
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
        assert_eq!(f.outcome, AudioOutcome::Muxed);
        assert_eq!(f.video, out);
        assert_eq!(fs::read(&out).unwrap(), b"MUXED");
        assert_eq!(names(&dir), ["out file.mp4"]);
    }

    #[test]
    fn mux_failure_replaces_output_with_video_and_keeps_wav() {
        let dir = Dir::new("muxfail");
        let sound = ramp(0.25, 960);
        let (s, out) = session(&dir, vec![sound.clone()], Duration::from_millis(5));
        fs::write(&out, b"OLD").unwrap();
        // An existing `<out>.wav` of the user is replaced by the new sound, not lost first.
        fs::write(kept_wav_path(&out), b"OLD WAV").unwrap();
        let f = s.finish(Instant::now(), |_, _, _, o| {
            // ffmpeg with `-y` clobbered the old file and left a partial one.
            fs::write(o, b"PARTIAL").unwrap();
            Err(MuxError::Failed(1))
        });
        assert_eq!(f.outcome, AudioOutcome::NotMuxed);
        assert_eq!(f.video, out);
        assert_eq!(fs::read(&out).unwrap(), b"VIDEO", "the video replaces -o");
        assert_eq!(names(&dir), ["out file.mp4", "out file.mp4.wav"]);
        let samples: Vec<f32> = hound::WavReader::open(kept_wav_path(&out))
            .unwrap()
            .into_samples::<f32>()
            .map(Result::unwrap)
            .collect();
        assert_eq!(samples, sound);
    }

    #[test]
    fn no_blocks_skips_mux() {
        let dir = Dir::new("nosound");
        let (s, out) = session(&dir, Vec::new(), Duration::from_millis(5));
        let f = s.finish(Instant::now(), |_, _, _, _| panic!("no mux without sound"));
        assert_eq!(f.outcome, AudioOutcome::NoSound);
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
        let f = s.finish(Instant::now(), |_, _, _, _| panic!("no mux"));
        assert_eq!(f.outcome, AudioOutcome::Failed);
        assert_eq!(fs::read(&out).unwrap(), b"VIDEO");
        assert_eq!(names(&dir), ["out file.mp4"]);
    }

    #[test]
    fn stuck_audio_thread_leaves_wav_and_keeps_video() {
        let dir = Dir::new("stuck");
        // One read takes longer than the 3 s join timeout of `AudioRecorder::stop`.
        let (s, out) = session(&dir, Vec::new(), Duration::from_secs(4));
        let f = s.finish(Instant::now(), |_, _, _, _| {
            panic!("unusable WAV is not muxed")
        });
        assert_eq!(f.outcome, AudioOutcome::NotMuxed);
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

    #[test]
    fn all_zero_track_is_muxed_as_silent() {
        let dir = Dir::new("silent");
        let (s, out) = session(&dir, vec![vec![0.0; 960]; 3], Duration::from_millis(5));
        let f = s.finish(Instant::now(), |_, _, _, o| {
            fs::write(o, b"MUXED").unwrap();
            Ok(())
        });
        assert_eq!(f.outcome, AudioOutcome::Silent);
        assert_eq!(
            fs::read(&out).unwrap(),
            b"MUXED",
            "a silent track is still muxed"
        );
        assert_eq!(names(&dir), ["out file.mp4"]);
    }

    #[test]
    fn failed_placement_reports_the_temp_video() {
        let dir = Dir::new("noplace");
        let (mut s, out) = session(&dir, Vec::new(), Duration::from_millis(5));
        s.place = |_, _| Err(io::Error::other("файл занят"));
        let f = s.finish(Instant::now(), |_, _, _, _| panic!("no mux without sound"));
        let video_tmp = plan_outputs(&out, true).0;
        assert_eq!(f.video, video_tmp, "the real location of the video");
        assert_eq!(fs::read(&video_tmp).unwrap(), b"VIDEO");
        assert!(!out.exists());
    }

    #[test]
    fn failed_placement_after_mux_failure_keeps_both() {
        let dir = Dir::new("noplace2");
        let (mut s, out) = session(&dir, vec![vec![0.5; 960]], Duration::from_millis(5));
        s.place = |_, _| Err(io::Error::other("файл занят"));
        let f = s.finish(Instant::now(), |_, _, _, _| Err(MuxError::Failed(1)));
        assert_eq!(f.outcome, AudioOutcome::NotMuxed);
        assert_eq!(f.video, plan_outputs(&out, true).0);
        assert_eq!(
            names(&dir),
            ["out file.mp4.video.tmp.mp4", "out file.mp4.wav"]
        );
    }

    /// A split session: two segments whose temp videos are already written by "the encoder".
    /// The first frame of segment 2 is `gap` after the first frame of segment 1.
    fn split_session(dir: &Dir, gap: Duration) -> (AudioSession, Instant, [PathBuf; 2]) {
        let out = dir.0.join("out file.mp4");
        let (video, wav) = plan_outputs(&out, true);
        let mut s = AudioSession::new(&out, video.clone(), wav.unwrap());
        let drained = start_fake(&mut s, vec![vec![0.5; 960]], Duration::from_millis(5));
        s.video_started();
        let finals = [
            dir.0.join("out file-001.mp4"),
            dir.0.join("out file-002.mp4"),
        ];
        let t0 = Instant::now();
        for (i, fin) in finals.iter().enumerate() {
            let tmp = dir
                .0
                .join(format!("out file.mp4.video.tmp-00{}.mp4", i + 1));
            fs::write(&tmp, format!("VIDEO{}", i + 1)).unwrap();
            s.add_segment(tmp, fin.clone());
            s.segment_first_frame(t0 + gap * i as u32);
        }
        wait_drained(&drained);
        (s, t0, finals)
    }

    #[test]
    fn split_muxes_every_segment_with_its_own_offset() {
        let dir = Dir::new("splitmux");
        let (s, _t0, finals) = split_session(&dir, Duration::from_secs(5));
        let offsets = std::cell::RefCell::new(Vec::new());
        let f = s.finish(Instant::now(), |v, a, off, o| {
            assert!(a.ends_with("out file.mp4.audio.tmp.wav"), "one WAV for all");
            offsets.borrow_mut().push(off);
            fs::write(o, fs::read(v).unwrap()).unwrap();
            Ok(())
        });
        assert_eq!(f.outcome, AudioOutcome::Muxed);
        assert_eq!(f.segments, finals);
        assert_eq!(f.video, finals[0]);
        let offsets = offsets.into_inner();
        // The audio began about when segment 1 did and 5 s before segment 2: cut that much.
        assert!(offsets[0].abs() < 1.0, "{offsets:?}");
        assert!(
            (offsets[1] - offsets[0] + 5.0).abs() < 0.05,
            "segment 2 starts 5 s later in the audio: {offsets:?}"
        );
        assert_eq!(fs::read(&finals[1]).unwrap(), b"VIDEO2");
        assert_eq!(names(&dir), ["out file-001.mp4", "out file-002.mp4"]);
    }

    #[test]
    fn split_mux_failure_keeps_that_video_and_the_whole_sound() {
        let dir = Dir::new("splitfail");
        let (s, _t0, finals) = split_session(&dir, Duration::from_secs(5));
        let calls = Cell::new(0);
        let f = s.finish(Instant::now(), |v, _, _, o| {
            calls.set(calls.get() + 1);
            if calls.get() == 2 {
                fs::write(o, b"PARTIAL").unwrap();
                return Err(MuxError::Failed(1));
            }
            fs::write(o, fs::read(v).unwrap()).unwrap();
            Ok(())
        });
        assert_eq!(calls.get(), 2, "the other segments are still muxed");
        assert_eq!(f.outcome, AudioOutcome::NotMuxed);
        assert_eq!(f.segments, finals);
        assert_eq!(fs::read(&finals[0]).unwrap(), b"VIDEO1");
        assert_eq!(
            fs::read(&finals[1]).unwrap(),
            b"VIDEO2",
            "video replaces partial"
        );
        assert_eq!(
            names(&dir),
            ["out file-001.mp4", "out file-002.mp4", "out file.mp4.wav"]
        );
    }

    #[test]
    fn dropping_a_split_session_keeps_every_segment_and_the_sound() {
        let dir = Dir::new("splitdrop");
        let (s, _t0, _finals) = split_session(&dir, Duration::from_secs(5));
        drop(s);
        assert_eq!(
            names(&dir),
            ["out file-001.mp4", "out file-002.mp4", "out file.mp4.wav"]
        );
    }

    #[test]
    fn split_without_a_started_recorder_just_places_the_segments() {
        let dir = Dir::new("splitnosound");
        let out = dir.0.join("out file.mp4");
        let (video, wav) = plan_outputs(&out, true);
        let mut s = AudioSession::new(&out, video, wav.unwrap());
        assert!(!s.start_with(|_| Err(AudioError::Start("нет".into()))));
        let fin = dir.0.join("out file-001.mp4");
        let tmp = dir.0.join("t.tmp.mp4");
        fs::write(&tmp, b"V").unwrap();
        s.add_segment(tmp, fin.clone());
        s.segment_first_frame(Instant::now());
        let f = s.finish(Instant::now(), |_, _, _, _| panic!("no mux"));
        assert_eq!(f.outcome, AudioOutcome::Failed);
        assert_eq!(f.segments, [fin]);
        assert_eq!(names(&dir), ["out file-001.mp4"]);
    }

    #[test]
    fn replace_file_retries_while_the_target_is_busy() {
        let dir = Dir::new("retry");
        let (from, to) = (dir.0.join("a"), dir.0.join("b"));
        fs::write(&from, b"NEW").unwrap();
        // `b` is open without sharing for ~250 ms: rename and delete fail until it is closed.
        let busy = {
            use std::os::windows::fs::OpenOptionsExt;
            fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .share_mode(0)
                .open(&to)
                .unwrap()
        };
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(250));
            drop(busy);
        });
        replace_file(&from, &to).expect("retried until the file was free");
        release.join().unwrap();
        assert_eq!(fs::read(&to).unwrap(), b"NEW");
        assert!(!from.exists());
    }
}

#[cfg(test)]
mod replace_tests {
    use super::*;
    use std::cell::Cell;

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Dir {
            let d =
                std::env::temp_dir().join(format!("wincap-replace-{}-{name}", std::process::id()));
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

    #[test]
    fn transient_rename_failures_never_delete_the_existing_target() {
        let dir = Dir::new("transient");
        let (from, to) = (dir.0.join("new"), dir.0.join("old"));
        fs::write(&from, b"NEW").unwrap();
        fs::write(&to, b"USER FILE").unwrap();
        let calls = Cell::new(0);
        replace_file_with(&from, &to, |a, b| {
            calls.set(calls.get() + 1);
            assert_eq!(
                fs::read(b).unwrap(),
                b"USER FILE",
                "the existing file is still there at attempt {}",
                calls.get()
            );
            if calls.get() < 3 {
                Err(io::Error::other("busy"))
            } else {
                fs::rename(a, b)
            }
        })
        .unwrap();
        assert_eq!(calls.get(), 3);
        assert_eq!(fs::read(&to).unwrap(), b"NEW");
    }

    #[test]
    fn target_is_removed_only_after_every_rename_failed() {
        let dir = Dir::new("lastresort");
        let (from, to) = (dir.0.join("new"), dir.0.join("old"));
        fs::write(&from, b"NEW").unwrap();
        fs::write(&to, b"STUCK").unwrap();
        let calls = Cell::new(0);
        // Rename refuses while the target exists (like a read-only target).
        replace_file_with(&from, &to, |a, b| {
            calls.set(calls.get() + 1);
            if b.exists() {
                Err(io::Error::other("target exists"))
            } else {
                fs::rename(a, b)
            }
        })
        .unwrap();
        assert_eq!(calls.get(), RENAME_ATTEMPTS + 1);
        assert_eq!(fs::read(&to).unwrap(), b"NEW");
    }

    #[test]
    fn audio_container_check() {
        for ok in [
            "a.mp4",
            "a.MP4",
            "a.mov",
            "a.mkv",
            "a.m4v",
            r"C:\з п\out.Mkv",
        ] {
            assert!(check_audio_container(Path::new(ok)).is_ok(), "{ok}");
        }
        for bad in ["a.webm", "a.zzz", "a", "a.mp4.", "a.wav", ".mp4x"] {
            let e = check_audio_container(Path::new(bad)).unwrap_err();
            assert!(e.contains("--audio") && e.contains(".mp4"), "{bad}: {e}");
        }
    }
}
