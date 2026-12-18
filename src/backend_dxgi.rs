//! Режим `dxgi`: Desktop Duplication монитора, на котором лежит окно, и вырезание прямоугольника
//! окна из каждого кадра.
//!
//! Быстро (копируется на GPU только область окна), без рамки захвата. Но пишется то, что реально
//! на экране: перекрытое другим окном окно покажет окно сверху, свёрнутое снять нельзя (кадры
//! пропускаются, остаётся последний). Курсор мыши в кадр не попадает. Кадры приходят только при
//! изменении экрана, поэтому на неподвижном окне новый кадр не публикуется (последний держится).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_UNSPECIFIED,
    DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
    IDXGIAdapter, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
};
use windows::Win32::Graphics::Gdi::{
    HMONITOR, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint,
    MonitorFromWindow,
};
use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, IsIconic, IsWindow};
use windows::core::Interface;

use crate::backend::{Shared, Source};
use crate::cursor::CursorReader;

/// Сколько раз пробуем заново открыть дублирование после потери доступа (смена режима экрана,
/// экран блокировки) до того, как сдаться.
const REOPEN_ATTEMPTS: u32 = 30;
const REOPEN_PAUSE: Duration = Duration::from_millis(100);

/// Целочисленный прямоугольник в экранных координатах.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RectI {
    pub(crate) left: i32,
    pub(crate) top: i32,
    pub(crate) right: i32,
    pub(crate) bottom: i32,
}

impl From<RECT> for RectI {
    fn from(r: RECT) -> Self {
        Self {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        }
    }
}

/// Область окна внутри монитора: `(x, y, ширина, высота)` в пикселях монитора. Окно срезается по
/// границам монитора; пусто, если окно целиком вне монитора.
pub(crate) fn window_region(window: RectI, monitor: RectI) -> Option<(u32, u32, u32, u32)> {
    let left = window.left.max(monitor.left);
    let top = window.top.max(monitor.top);
    let right = window.right.min(monitor.right);
    let bottom = window.bottom.min(monitor.bottom);
    if right <= left || bottom <= top {
        return None;
    }
    Some((
        (left - monitor.left) as u32,
        (top - monitor.top) as u32,
        (right - left) as u32,
        (bottom - top) as u32,
    ))
}

/// Копирует `height` строк по `width * 4` байт из буфера с шагом строки `pitch` в плотный `out`.
pub(crate) fn unpitch(src: &[u8], pitch: usize, width: usize, height: usize, out: &mut Vec<u8>) {
    out.clear();
    out.reserve(width * height * 4);
    for row in 0..height {
        let start = row * pitch;
        out.extend_from_slice(&src[start..start + width * 4]);
    }
}

fn hwnd_of(raw: isize) -> HWND {
    HWND(raw as *mut _)
}

/// Видимые границы окна: границы DWM, иначе `GetWindowRect`.
fn visible_rect(hwnd: HWND) -> Option<RectI> {
    let mut vr = RECT::default();
    // SAFETY: `vr` — выходной буфер ровно размера RECT; устаревший handle даёт ошибку.
    let dwm = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut vr as *mut RECT as *mut _,
            size_of::<RECT>() as u32,
        )
    };
    if dwm.is_ok() {
        return Some(vr.into());
    }
    let mut wr = RECT::default();
    // SAFETY: как выше.
    unsafe { GetWindowRect(hwnd, &mut wr) }.ok()?;
    Some(wr.into())
}

/// Дублирование одного монитора и поверхность для чтения области окна.
struct Duplication {
    /// Handle монитора (число, чтобы структуру можно было отдать в поток).
    monitor: isize,
    area: RectI,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    dup: IDXGIOutputDuplication,
    /// Промежуточная текстура для чтения на CPU и её размер.
    staging: Option<(ID3D11Texture2D, u32, u32)>,
}

impl Duplication {
    fn open(monitor: isize) -> Result<Duplication, String> {
        let monitor = HMONITOR(monitor as *mut _);
        // SAFETY: обычная инициализация DXGI/D3D11; все интерфейсы владеют своими счётчиками
        // ссылок, а выходные указатели ведут в локальные переменные.
        unsafe {
            let factory: IDXGIFactory1 =
                CreateDXGIFactory1().map_err(|e| format!("DXGI недоступен: {e}"))?;
            let mut adapter_index = 0;
            while let Ok(adapter) = factory.EnumAdapters1(adapter_index) {
                adapter_index += 1;
                let adapter: IDXGIAdapter = adapter.into();
                let mut output_index = 0;
                while let Ok(output) = adapter.EnumOutputs(output_index) {
                    output_index += 1;
                    let desc = output
                        .GetDesc()
                        .map_err(|e| format!("не удалось прочитать описание монитора: {e}"))?;
                    if desc.Monitor != monitor {
                        continue;
                    }
                    if desc.Rotation != DXGI_MODE_ROTATION_IDENTITY
                        && desc.Rotation != DXGI_MODE_ROTATION_UNSPECIFIED
                    {
                        return Err("повёрнутые мониторы режимом dxgi не поддерживаются".into());
                    }
                    let mut device = None;
                    let mut context = None;
                    D3D11CreateDevice(
                        &adapter,
                        D3D_DRIVER_TYPE_UNKNOWN,
                        HMODULE::default(),
                        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                        None,
                        D3D11_SDK_VERSION,
                        Some(&mut device),
                        None,
                        Some(&mut context),
                    )
                    .map_err(|e| format!("не удалось создать устройство D3D11: {e}"))?;
                    let (device, context) =
                        device.zip(context).ok_or("устройство D3D11 не создано")?;
                    let dup = output
                        .cast::<IDXGIOutput1>()
                        .and_then(|o| o.DuplicateOutput(&device))
                        .map_err(|e| format!("не удалось начать дублирование экрана: {e}"))?;
                    return Ok(Duplication {
                        monitor: monitor.0 as isize,
                        area: desc.DesktopCoordinates.into(),
                        device,
                        context,
                        dup,
                        staging: None,
                    });
                }
            }
        }
        Err("монитор окна не найден среди выходов DXGI".into())
    }

    /// Текстура для чтения области `w` x `h`; создаётся заново при смене размера.
    fn staging_for(&mut self, w: u32, h: u32) -> Result<&ID3D11Texture2D, String> {
        if self
            .staging
            .as_ref()
            .is_none_or(|&(_, sw, sh)| sw != w || sh != h)
        {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut tex = None;
            // SAFETY: `desc` и `tex` живут на время вызова.
            unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut tex)) }
                .map_err(|e| format!("не удалось создать текстуру чтения: {e}"))?;
            self.staging = Some((tex.ok_or("текстура чтения не создана")?, w, h));
        }
        Ok(&self.staging.as_ref().expect("just created").0)
    }

    /// Ждёт следующий кадр до `timeout` и копирует область окна в `out`. `Ok(None)` — нового
    /// кадра нет (или окно вне монитора), `Ok(Some((w, h)))` — кадр в `out`.
    fn next(
        &mut self,
        window: RectI,
        timeout_ms: u32,
        out: &mut Vec<u8>,
    ) -> Result<Option<(u32, u32)>, Access> {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        // SAFETY: выходные указатели ведут в локальные переменные.
        match unsafe {
            self.dup
                .AcquireNextFrame(timeout_ms, &mut info, &mut resource)
        } {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(None),
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => return Err(Access::Lost),
            Err(e) => return Err(Access::Fatal(format!("AcquireNextFrame: {e}"))),
        }
        // Кадр надо вернуть системе при любом исходе ниже.
        let result = self.copy_region(resource, window, out);
        // SAFETY: кадр получен выше.
        let _ = unsafe { self.dup.ReleaseFrame() };
        result.map_err(Access::Fatal)
    }

    fn copy_region(
        &mut self,
        resource: Option<IDXGIResource>,
        window: RectI,
        out: &mut Vec<u8>,
    ) -> Result<Option<(u32, u32)>, String> {
        let Some((x, y, w, h)) = window_region(window, self.area) else {
            return Ok(None);
        };
        let texture: ID3D11Texture2D = resource
            .ok_or("кадр без ресурса")?
            .cast()
            .map_err(|e| format!("кадр не является текстурой: {e}"))?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `desc` — выходной буфер.
        unsafe { texture.GetDesc(&mut desc) };
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
            return Err(format!(
                "формат кадра {:?} не поддерживается (режим HDR?); попробуйте --capture wgc",
                desc.Format
            ));
        }
        let region = D3D11_BOX {
            left: x,
            top: y,
            front: 0,
            right: x + w,
            bottom: y + h,
            back: 1,
        };
        let context = self.context.clone();
        let staging = self.staging_for(w, h)?.clone();
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: копия и чтение идут на одном контексте; указатель `pData` действителен до
        // `Unmap` и покрывает `RowPitch * h` байт.
        unsafe {
            context.CopySubresourceRegion(&staging, 0, 0, 0, 0, &texture, 0, Some(&region));
            context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| format!("не удалось прочитать кадр: {e}"))?;
            let bytes = std::slice::from_raw_parts(
                mapped.pData as *const u8,
                mapped.RowPitch as usize * h as usize,
            );
            unpitch(bytes, mapped.RowPitch as usize, w as usize, h as usize, out);
            context.Unmap(&staging, 0);
        }
        Ok(Some((w, h)))
    }
}

/// Почему не удалось получить кадр.
enum Access {
    /// Дублирование потеряно (смена режима экрана и т. п.): открыть заново.
    Lost,
    Fatal(String),
}

struct DxgiSource {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<Result<(), String>>>,
}

impl Source for DxgiSource {
    fn finished(&self) -> bool {
        self.thread.as_ref().is_none_or(JoinHandle::is_finished)
    }

    fn stop(mut self: Box<Self>) -> Result<(), String> {
        self.shutdown()
    }
}

impl DxgiSource {
    fn shutdown(&mut self) -> Result<(), String> {
        self.stop.store(true, Ordering::SeqCst);
        match self.thread.take() {
            Some(t) => t
                .join()
                .unwrap_or_else(|_| Err("поток захвата dxgi завершился аварийно".into())),
            None => Ok(()),
        }
    }
}

impl Drop for DxgiSource {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

fn monitor_of(hwnd: HWND) -> isize {
    // SAFETY: запрос по handle; устаревший handle даёт ближайший монитор.
    unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) }.0 as isize
}

/// Проверка для `doctor`: открывается ли дублирование основного монитора (может быть
/// недоступно, например, в удалённом сеансе без GPU или на экране блокировки).
pub(crate) fn probe_primary() -> Result<(), String> {
    // SAFETY: запрос по точке, без разыменования указателей.
    let monitor = unsafe { MonitorFromPoint(Default::default(), MONITOR_DEFAULTTOPRIMARY) };
    Duplication::open(monitor.0 as isize).map(|_| ())
}

/// Запускает дублирование монитора окна `hwnd`. Ошибка открытия (нет доступа, повёрнутый
/// монитор) возвращается сразу, до начала записи.
pub(crate) fn start(
    hwnd: isize,
    fps: u32,
    cursor: bool,
    shared: &Arc<Shared>,
) -> Result<Box<dyn Source>, String> {
    let target = hwnd_of(hwnd);
    // SAFETY: проверка handle ничего не разыменовывает.
    if !unsafe { IsWindow(Some(target)) }.as_bool() {
        return Err("окно не найдено или уже закрыто".into());
    }
    // Открываем здесь, чтобы ошибка пришла до начала записи; в поток дублирование уходит целиком.
    let first = Duplication::open(monitor_of(target))?;
    let timeout_ms = (1000 / fps.clamp(1, 240)).max(1);
    let stop = Arc::new(AtomicBool::new(false));
    let (flag, shared) = (stop.clone(), shared.clone());
    let thread = thread::Builder::new()
        .name("wincap-dxgi".into())
        .spawn(move || run(hwnd, timeout_ms, first, cursor, &flag, &shared))
        .map_err(|e| format!("не удалось запустить поток захвата dxgi: {e}"))?;
    Ok(Box::new(DxgiSource {
        stop,
        thread: Some(thread),
    }))
}

fn run(
    hwnd: isize,
    timeout_ms: u32,
    first: Duplication,
    cursor: bool,
    stop: &AtomicBool,
    shared: &Shared,
) -> Result<(), String> {
    let target = hwnd_of(hwnd);
    let mut duplication = Some(first);
    let mut pixels = Vec::new();
    let mut cursor = cursor.then(CursorReader::default);
    while !stop.load(Ordering::SeqCst) {
        // SAFETY: проверки состояния по handle.
        if !unsafe { IsWindow(Some(target)) }.as_bool() {
            shared.closed.store(true, Ordering::SeqCst);
            return Ok(());
        }
        // Окно перешло на другой монитор: дублирование нужно открыть для него.
        let monitor = monitor_of(target);
        if duplication.as_ref().is_some_and(|d| d.monitor != monitor) {
            duplication = None;
        }
        let dup = match duplication.as_mut() {
            Some(d) => d,
            None => {
                duplication = Some(reopen(monitor, stop)?);
                continue;
            }
        };
        // Свёрнутое окно снять нельзя: ждём, остаётся последний кадр.
        // SAFETY: проверка состояния по handle.
        if unsafe { IsIconic(target) }.as_bool() {
            thread::sleep(Duration::from_millis(u64::from(timeout_ms)));
            continue;
        }
        let Some(window) = visible_rect(target) else {
            thread::sleep(Duration::from_millis(u64::from(timeout_ms)));
            continue;
        };
        let began = Instant::now();
        match dup.next(window, timeout_ms, &mut pixels) {
            Ok(Some((w, h))) => {
                if let Some(c) = cursor.as_mut()
                    && let Some((x, y, _, _)) = window_region(window, dup.area)
                {
                    // Левый верхний угол кадра на рабочем столе: область окна на мониторе плюс
                    // смещение самого монитора.
                    let origin = (dup.area.left + x as i32, dup.area.top + y as i32);
                    c.overlay(&mut pixels, w as usize, h as usize, origin);
                }
                shared.publish(&pixels, w, h)
            }
            Ok(None) => {}
            Err(Access::Lost) => duplication = None,
            Err(Access::Fatal(e)) => return Err(e),
        }
        // `AcquireNextFrame` уже ждал; если вернулся сразу (например, окно вне монитора), не
        // крутим процессор вхолостую.
        if began.elapsed() < Duration::from_millis(1) {
            thread::sleep(Duration::from_millis(1));
        }
    }
    Ok(())
}

/// Открывает дублирование заново после потери доступа; сдаётся через [`REOPEN_ATTEMPTS`] попыток.
fn reopen(monitor: isize, stop: &AtomicBool) -> Result<Duplication, String> {
    let mut last = String::new();
    for _ in 0..REOPEN_ATTEMPTS {
        if stop.load(Ordering::SeqCst) {
            return Err("остановлено".into());
        }
        match Duplication::open(monitor) {
            Ok(d) => return Ok(d),
            Err(e) => last = e,
        }
        thread::sleep(REOPEN_PAUSE);
    }
    Err(format!(
        "дублирование экрана потеряно и не восстановилось: {last}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(left: i32, top: i32, right: i32, bottom: i32) -> RectI {
        RectI {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn region_is_relative_to_the_monitor() {
        // Второй монитор начинается в x = 1920.
        let monitor = r(1920, 0, 3840, 1080);
        assert_eq!(
            window_region(r(2000, 100, 2400, 400), monitor),
            Some((80, 100, 400, 300))
        );
    }

    #[test]
    fn region_is_clipped_to_the_monitor() {
        let monitor = r(0, 0, 1920, 1080);
        assert_eq!(
            window_region(r(-50, -20, 100, 100), monitor),
            Some((0, 0, 100, 100))
        );
        assert_eq!(
            window_region(r(1900, 1000, 2100, 1200), monitor),
            Some((1900, 1000, 20, 80))
        );
    }

    #[test]
    fn region_is_none_for_a_window_off_the_monitor() {
        let monitor = r(0, 0, 1920, 1080);
        assert_eq!(window_region(r(2000, 0, 2200, 100), monitor), None);
        assert_eq!(window_region(r(0, 0, 0, 100), monitor), None);
    }

    #[test]
    fn unpitch_drops_the_row_padding() {
        // 2x2 пикселя, шаг строки 12 байт (4 лишних).
        let mut src = Vec::new();
        for row in 0..2u8 {
            src.extend_from_slice(&[row * 10 + 1; 4]);
            src.extend_from_slice(&[row * 10 + 2; 4]);
            src.extend_from_slice(&[0xEE; 4]);
        }
        let mut out = vec![7];
        unpitch(&src, 12, 2, 2, &mut out);
        assert_eq!(
            out,
            [1, 1, 1, 1, 2, 2, 2, 2, 11, 11, 11, 11, 12, 12, 12, 12]
        );
    }
}
