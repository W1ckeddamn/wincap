# wincap audio (`--audio`) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** `wincap record <окно> --audio` пишет в один MP4 картинку окна и звук приложения-владельца окна.

**Architecture:** Отдельный поток создаёт `procear::Capture` (он не `Send`), читает f32-блоки и пишет их во временный WAV, запоминая момент первого блока. Видео пишется как раньше, но во временный `.video.tmp.mp4`. После остановки `ffmpeg` склеивает видео (`-c:v copy`) и звук (AAC) с поправкой на разницу стартов; временные файлы удаляются. Любой сбой звука оставляет видео целым.

**Tech Stack:** Rust, зависимость `procear` (path, без CLI-фич, с `wav`), `hound` (через procear или напрямую), внешний `ffmpeg`.

**Spec:** `D:\Rust\wincap\docs\superpowers\specs\2026-12-18-audio-design.md` (дополняет `2026-12-18-wincap-design.md`).

## Global Constraints

- Флаг `--audio` у `record`; без него поведение, файлы и вывод не меняются, временных файлов нет.
- Звук: приложение окна, PID берётся из `WindowInfo.pid`, формат procear (стерео f32, 48000 Гц), в MP4 кодируется AAC; видео `-c:v copy`.
- Зависимость: `procear = { path = "../procear", default-features = false, features = ["wav"] }`.
- Временные файлы рядом с выходным: `<выход>.video.tmp.mp4`, `<выход>.audio.tmp.wav`; после успешной склейки удаляются.
- Сбой звука при старте (Windows старше 11 build 20348, нет процесса, COM в STA): запись видео продолжается, одна русская строка, итог без звука.
- Сбой склейки: видео не теряется. Итог `-o` = видео без звука, звук остаётся как `<выход>.wav`, русское сообщение.
- Если звук не получен ни одного блока: склейка пропускается, итог `-o` = видео, русская строка «звука не было»; временный WAV удаляется.
- Остановка (Ctrl+C, `-d`, закрытие окна) идёт через ту же единую очистку: поток звука останавливается, затем склейка, затем удаление временных файлов; ни один путь не оставляет `ffmpeg`/поток/временные файлы.
- Весь текст и ошибки на русском. Коммиты: авторство только пользователя, без `Co-Authored-By` (git-идентичность уже настроена в репозитории).
- Проверить версии и API по реальным исходникам (`D:\Rust\procear\src`), не по памяти.

## Review Focus

1. Окно без звука: WAV пуст (0 блоков) — итог не падает, видео цело, сообщение понятное.
2. Звук начался позже старта видео (или раньше): смещение учтено в нужную сторону, звук не «уезжает» и по длине совпадает с видео (дополняется тишиной или обрезается).
3. Ctrl+C / закрытие окна во время записи с `--audio`: файл собран, временных файлов не осталось, `ffmpeg` и поток завершены.
4. Склейка упала (нет места, битый WAV, неверный путь): остаётся видео без звука и отдельный `.wav`, а не потеря обоих.
5. Выходной путь с пробелами/юникодом, выходной файл уже существует, расширение не `.mp4`: временные имена и склейка не ломаются.

---

### Task 1: Поток записи звука (`src/audio.rs`)

**Files:**
- Create: `src/audio.rs`
- Modify: `Cargo.toml` (зависимость procear), `src/lib.rs` (экспорт)
- Test: `tests/audio.rs`

**Interfaces:**
- Produces:
  - `pub trait SampleSource { fn read(&mut self, timeout_ms: u32) -> Result<Vec<f32>, String>; }` (тестируемый шов; реализация для `procear::Capture`).
  - `pub struct AudioSummary { pub blocks: u64, pub samples: u64, pub first_block_at: Option<std::time::Instant> }`
  - `pub struct AudioRecorder`; `AudioRecorder::start(pid: u32, wav_path: &Path) -> Result<AudioRecorder, AudioError>` — создаёт `procear::Capture` внутри своего потока и возвращается только после успешного старта захвата (иначе ошибка).
  - `AudioRecorder::start_with<S, F>(make: F, wav_path: &Path) -> Result<AudioRecorder, AudioError>` где `F: FnOnce() -> Result<S, String> + Send + 'static`, `S: SampleSource` (для тестов без устройства).
  - `AudioRecorder::stop(self) -> Result<AudioSummary, AudioError>` — просит поток остановиться, закрывает WAV (заголовок корректен), возвращает итог; `Drop` без `stop` делает то же без паники.
  - `pub fn compute_offset(video_first_frame: Instant, audio_first_block: Instant) -> f64` — секунды `audio - video` (положительное, если звук начался позже).
  - `pub enum AudioError` с русским `Display`: `Start(String)`, `Wav(io::Error)`, `Thread`.

- [ ] **Step 1: Write the failing tests** в `tests/audio.rs` (через `start_with` с фейковым источником): `writes_wav_with_all_samples` (источник отдаёт 3 блока, WAV содержит их сумму, стерео, 48000 Гц, f32), `no_blocks_gives_empty_summary` (0 блоков, `first_block_at == None`, WAV открывается), `first_block_instant_is_recorded`, `start_failure_is_reported` (фабрика возвращает ошибку → `AudioError::Start`), `drop_without_stop_closes_wav`, `compute_offset_positive_and_negative` (позже → >0, раньше → <0).
- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test --test audio`
Expected: FAIL, символы не определены.

- [ ] **Step 3: Implement** `SampleSource`, `AudioRecorder`, `compute_offset`, `AudioError` в `src/audio.rs`; реализация `SampleSource` для `procear::Capture` через `read(timeout_ms)`; формат WAV берётся из констант procear (`CHANNELS`, `SAMPLE_RATE`). Запись WAV через `hound`.
- [ ] **Step 4: Add dependency** `procear` в `Cargo.toml` как в Global Constraints; убедиться, что сборка не тянет CLI-зависимости procear (`cargo tree -e features`).
- [ ] **Step 5: Run tests**

Run: `cargo test --test audio`
Expected: PASS.
- [ ] **Step 6: Commit** (`add audio recorder`).

### Task 2: Склейка видео и звука (`src/mux.rs`)

**Files:**
- Create: `src/mux.rs`
- Modify: `src/lib.rs`
- Test: `tests/mux.rs`

**Interfaces:**
- Consumes: `find_ffmpeg() -> Result<PathBuf, EncodeError>` (существует).
- Produces:
  - `pub fn build_mux_args(video: &Path, audio: &Path, offset_secs: f64, output: &Path) -> Vec<String>` — чистая функция: входы `-i video` и `-i audio`; при `offset_secs > 0` перед аудиовходом `-itsoffset <offset>`, при `< 0` перед аудиовходом `-ss <-offset>`; `-map 0:v:0 -map 1:a:0 -c:v copy -c:a aac -af apad -shortest -y output`. (`apad` бесконечен, поэтому `-shortest` заканчивает выход по концу видео: звук дополняется тишиной или обрезается.)
  - `pub fn mux(ffmpeg: &Path, video: &Path, audio: &Path, offset_secs: f64, output: &Path) -> Result<(), MuxError>`; `MuxError` с русским `Display` (`Spawn`, `Failed(i32)`).
  - `pub fn temp_paths(output: &Path) -> (PathBuf, PathBuf)` — `<выход>.video.tmp.mp4` и `<выход>.audio.tmp.wav` рядом с выходным (работает для путей с пробелами/юникодом и для расширений не `.mp4`).

- [ ] **Step 1: Write the failing tests** в `tests/mux.rs`: `args_use_itsoffset_for_late_audio`, `args_trim_start_for_early_audio` (`-ss`), `args_map_and_codecs` (`-c:v copy`, `-c:a aac`, `-af apad`, `-shortest`, `-y`, выход последним), `zero_offset_has_no_offset_flag`, `temp_paths_unicode_and_spaces` (`D:\a b\запись.mkv` → два временных рядом), `mux_real_files` (пропуск, если `find_ffmpeg` не нашёл: сгенерировать тестовые видео (`ffmpeg -f lavfi -i testsrc`) и WAV (`-f lavfi -i sine`), склеить, `ffprobe` показывает видеопоток и аудиопоток AAC, длительность видео сохранена ±0.2 с), `mux_short_audio_is_padded` (звук короче видео → итоговая длительность = видео).
- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test --test mux`
Expected: FAIL.
- [ ] **Step 3: Implement** `build_mux_args`, `mux` (процесс без окна консоли: `CREATE_NO_WINDOW`; stderr наследуется, как в кодировщике), `temp_paths`, `MuxError`.
- [ ] **Step 4: Run tests**

Run: `cargo test --test mux`
Expected: PASS.
- [ ] **Step 5: Commit** (`add audio/video mux`).

### Task 3: Флаг `--audio` и связка в `record`

**Files:**
- Modify: `src/main.rs` (флаг, справка), `src/capture.rs` (`RecordOptions.audio: bool`, запуск/остановка звука, временные файлы, склейка, сообщения)
- Test: `tests/cli.rs`, `tests/record_e2e.rs`

**Interfaces:**
- Consumes: `AudioRecorder`, `AudioSummary`, `compute_offset` (Task 1); `mux`, `temp_paths` (Task 2); существующие `RecordOptions`, `record(opts, stop)`, `Encoder`, `KeepAlive`.
- Produces: `RecordOptions.audio: bool` (по умолчанию `false`); `RecordSummary` получает `audio: AudioOutcome` где `pub enum AudioOutcome { Off, Muxed, NoSound, Failed }` (`Failed` = звук не записан/не склеен, видео сохранено).

- [ ] **Step 1: Write the failing tests:**
  - `tests/cli.rs`: `record_help_mentions_audio`, `audio_flag_parses` (с несуществующим окном: ошибка про окно, а не про аргументы).
  - Юнит-тесты в `capture.rs` для чистых решений (вынести в функции): `plan_outputs(output, audio) -> (video_target, audio_wav: Option<PathBuf>)` (без `--audio` видео пишется прямо в `-o`; с `--audio` в `.video.tmp.mp4`), `decide_outcome(summary: Option<AudioSummary>, mux: Option<Result<..>>) -> AudioOutcome` (0 блоков → `NoSound`, склейка упала → `Failed`).
  - `tests/record_e2e.rs`: `audio_flag_on_silent_window` (своё окно без звука + `--audio` + `-d 3`: файл воспроизводится, видеопоток есть, временных файлов рядом нет, код выхода 0; допустим исход «звука не было» с русской строкой или аудиопоток из тишины), `audio_start_failure_keeps_video` (принудить сбой старта звука через тестовую переменную окружения или подмену источника, видео цело, одна русская строка), `no_audio_flag_leaves_no_temp_files`.
- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test --test cli audio` и `cargo test plan_outputs`
Expected: FAIL.
- [ ] **Step 3: Implement** флаг и ветку в `record()`: старт `AudioRecorder` после старта видеозахвата (сбой → предупреждение, продолжение без звука); `video_first_frame: Instant` берётся при первом кадре; единая очистка (RAII/один путь) останавливает звук, считает смещение через `compute_offset`, вызывает `mux`, удаляет временные файлы или применяет правила сбоя из Global Constraints; сообщения на русском (звук записан и склеен / звука не было / звук не удалось записать или склеить, видео сохранено).
- [ ] **Step 4: Manual/e2e checks** (выполнить самим, без человека): `wincap record <своё окно> --audio -d 3 -o x.mp4` → `ffprobe`; затем остановка через Ctrl+Break → временные файлы удалены; `-o` с пробелом и юникодом; существующий выходной файл перезаписывается. Если в окружении нет аудиоустройства, e2e звука пропускается с понятным сообщением (а не падает).
- [ ] **Step 5: Run full suite**

Run: `cargo test` и `cargo clippy --all-targets`
Expected: PASS без предупреждений.
- [ ] **Step 6: Commit** (`add --audio to record`).

### Task 4: README

**Files:**
- Modify: `README.md`

- [ ] **Step 1: Добавить раздел про `--audio`:** что пишется (звук приложения окна), требования (Windows 11 build 20348+), поведение при сбое и когда звука нет, временные файлы, как звук синхронизируется (по моменту первого кадра и первого блока звука, без обещаний точности свыше «десятков миллисекунд»), строку в таблицу флагов; убрать из «Ограничений» пункт «нет звука» и заменить на «звук только с `--audio`».
- [ ] **Step 2: Run** `cargo build --release` и `cargo test`
Expected: сборка без предупреждений, тесты PASS.
- [ ] **Step 3: Commit** (`document --audio`).
