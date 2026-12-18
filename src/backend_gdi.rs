//! Режим `gdi`: `PrintWindow(PW_RENDERFULLCONTENT)` одного окна в DIB-секцию.
//!
//! Работает на любой Windows, без рамки захвата, снимает и перекрытое другими окно. Минусы:
//! медленно (кадр целиком копируется на CPU), у окон с GPU-отрисовкой бывают чёрные кадры,
//! свёрнутое окно снять нельзя (кадр пропускается, остаётся прежний).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
    DeleteDC, DeleteObject, HBITMAP, HDC, SelectObject,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, IsIconic, IsWindow};

use crate::backend::{Shared, Source};
use crate::cursor::CursorReader;

/// `PW_RENDERFULLCONTENT`: рисовать окно целиком вместе с содержимым DWM (Windows 8.1+).
const PW_RENDERFULLCONTENT: PRINT_WINDOW_FLAGS = PRINT_WINDOW_FLAGS(2);
/// Верхняя граница частоты опроса: быстрее `PrintWindow` всё равно не успевает.
const MAX_GDI_FPS: u32 = 60;

/// Прямоугольник кадра внутри снимка окна: `(x, y, ширина, высота)`.
pub(crate) type Crop = (usize, usize, usize, usize);

/// Какая часть снимка (размером всего окна `window`) видима: границы DWM `visible` в тех же
/// экранных координатах. Невидимые рамки окна (тени, до 8 px) срезаются, как их не пишет WGC.
/// Нет границ DWM или они не пересекаются с окном — берётся всё окно.
pub(crate) fn visible_crop(window: RectI, visible: Option<RectI>) -> Option<Crop> {
    let (ww, wh) = (window.width(), window.height());
    if ww <= 0 || wh <= 0 {
        return None;
    }
    let full = (0, 0, ww as usize, wh as usize);
    let Some(v) = visible else {
        return Some(full);
    };
    let left = v.left.max(window.left);
    let top = v.top.max(window.top);
    let right = v.right.min(window.right);
    let bottom = v.bottom.min(window.bottom);
    if right <= left || bottom <= top {
        return Some(full);
    }
    Some((
        (left - window.left) as usize,
        (top - window.top) as usize,
        (right - left) as usize,
        (bottom - top) as usize,
    ))
}

/// Целочисленный прямоугольник (как `RECT`, но без привязки к windows для тестов).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RectI {
    pub(crate) left: i32,
    pub(crate) top: i32,
    pub(crate) right: i32,
    pub(crate) bottom: i32,
}

impl RectI {
    fn width(self) -> i32 {
        self.right - self.left
    }
    fn height(self) -> i32 {
        self.bottom - self.top
    }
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

/// Вырезает `crop` из BGRA-снимка шириной `src_w` пикселей (без отступов строк) в `out`.
pub(crate) fn crop_into(src: &[u8], src_w: usize, crop: Crop, out: &mut Vec<u8>) {
    let (x, y, w, h) = crop;
    out.clear();
    out.reserve(w * h * 4);
    for row in y..y + h {
        let start = (row * src_w + x) * 4;
        out.extend_from_slice(&src[start..start + w * 4]);
    }
}

fn hwnd_of(raw: isize) -> HWND {
    HWND(raw as *mut _)
}

/// DIB-секция и контекст памяти под снимок окна заданного размера.
struct Surface {
    dc: HDC,
    bmp: HBITMAP,
    bits: *const u8,
    width: usize,
    height: usize,
}

impl Surface {
    fn new(width: usize, height: usize) -> Option<Surface> {
        // SAFETY: создаются и освобождаются только собственные объекты GDI; при любой ошибке
        // уже созданное удаляется до возврата.
        unsafe {
            let dc = CreateCompatibleDC(None);
            if dc.is_invalid() {
                return None;
            }
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width as i32,
                    // Отрицательная высота: строки сверху вниз, как ждёт кодировщик.
                    biHeight: -(height as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            let Ok(bmp) = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)
            else {
                let _ = DeleteDC(dc);
                return None;
            };
            if bits.is_null() {
                let _ = DeleteObject(bmp.into());
                let _ = DeleteDC(dc);
                return None;
            }
            SelectObject(dc, bmp.into());
            Some(Surface {
                dc,
                bmp,
                bits: bits as *const u8,
                width,
                height,
            })
        }
    }

    /// Пиксели BGRA, `width * height * 4` байт.
    fn pixels(&self) -> &[u8] {
        // SAFETY: `bits` указывает на секцию размером `width * height * 4`, живущую, пока жива
        // `Surface`; запись в неё идёт только из `PrintWindow` в том же потоке.
        unsafe { std::slice::from_raw_parts(self.bits, self.width * self.height * 4) }
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        // SAFETY: объекты созданы в `new` и больше нигде не используются.
        unsafe {
            let _ = DeleteObject(self.bmp.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

/// Снимает окно `hwnd` целиком; повторно использует поверхность, пока размер не меняется.
#[derive(Default)]
struct Grabber {
    surface: Option<Surface>,
    cropped: Vec<u8>,
    /// Рисовать курсор на кадре (`None` — не рисовать).
    cursor: Option<CursorReader>,
}

impl Grabber {
    /// Кадр BGRA окна и его размер; `None` — снять не удалось (кадр пропускается).
    fn grab(&mut self, hwnd: HWND) -> Option<(&[u8], u32, u32)> {
        let mut wr = RECT::default();
        // SAFETY: буферы на стеке; устаревший handle даёт ошибку.
        if unsafe { GetWindowRect(hwnd, &mut wr) }.is_err() {
            return None;
        }
        let window = RectI::from(wr);
        let mut vr = RECT::default();
        // SAFETY: как выше; `vr` — выходной буфер ровно размера RECT.
        let visible = unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                &mut vr as *mut RECT as *mut _,
                size_of::<RECT>() as u32,
            )
        }
        .is_ok()
        .then(|| RectI::from(vr));
        let crop = visible_crop(window, visible)?;
        let (w, h) = (window.width() as usize, window.height() as usize);
        if self
            .surface
            .as_ref()
            .is_none_or(|s| s.width != w || s.height != h)
        {
            self.surface = Some(Surface::new(w, h)?);
        }
        let surface = self.surface.as_ref()?;
        // SAFETY: `dc` — контекст памяти с выбранной DIB-секцией; окно только читается.
        if !unsafe { PrintWindow(hwnd, surface.dc, PW_RENDERFULLCONTENT) }.as_bool() {
            return None;
        }
        crop_into(surface.pixels(), w, crop, &mut self.cropped);
        if let Some(cursor) = self.cursor.as_mut() {
            // Левый верхний угол кадра на рабочем столе: окно плюс срезанная невидимая рамка.
            let origin = (window.left + crop.0 as i32, window.top + crop.1 as i32);
            cursor.overlay(&mut self.cropped, crop.2, crop.3, origin);
        }
        Some((&self.cropped, crop.2 as u32, crop.3 as u32))
    }
}

struct GdiSource {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Source for GdiSource {
    fn finished(&self) -> bool {
        self.thread.as_ref().is_none_or(JoinHandle::is_finished)
    }

    fn stop(mut self: Box<Self>) -> Result<(), String> {
        self.shutdown()
    }
}

impl GdiSource {
    fn shutdown(&mut self) -> Result<(), String> {
        self.stop.store(true, Ordering::SeqCst);
        match self.thread.take() {
            Some(t) => t
                .join()
                .map_err(|_| "поток захвата gdi завершился аварийно".to_string()),
            None => Ok(()),
        }
    }
}

impl Drop for GdiSource {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

/// Запускает опрос окна `hwnd` примерно `fps` раз в секунду (не чаще [`MAX_GDI_FPS`]).
pub(crate) fn start(
    hwnd: isize,
    fps: u32,
    cursor: bool,
    shared: &Arc<Shared>,
) -> Result<Box<dyn Source>, String> {
    // SAFETY: проверка handle ничего не разыменовывает.
    if !unsafe { IsWindow(Some(hwnd_of(hwnd))) }.as_bool() {
        return Err("окно не найдено или уже закрыто".into());
    }
    let interval = Duration::from_secs(1) / fps.clamp(1, MAX_GDI_FPS);
    let stop = Arc::new(AtomicBool::new(false));
    let (flag, shared) = (stop.clone(), shared.clone());
    let thread = thread::Builder::new()
        .name("wincap-gdi".into())
        .spawn(move || {
            let target = hwnd_of(hwnd);
            let mut grabber = Grabber {
                cursor: cursor.then(CursorReader::default),
                ..Default::default()
            };
            while !flag.load(Ordering::SeqCst) {
                let began = Instant::now();
                // SAFETY: проверки состояния по handle.
                if !unsafe { IsWindow(Some(target)) }.as_bool() {
                    shared.closed.store(true, Ordering::SeqCst);
                    break;
                }
                // Свёрнутое окно снять нельзя: остаётся последний кадр.
                if !unsafe { IsIconic(target) }.as_bool()
                    && let Some((pixels, w, h)) = grabber.grab(target)
                {
                    shared.publish(pixels, w, h);
                }
                if let Some(rest) = interval.checked_sub(began.elapsed()) {
                    thread::sleep(rest);
                }
            }
        })
        .map_err(|e| format!("не удалось запустить поток захвата gdi: {e}"))?;
    Ok(Box::new(GdiSource {
        stop,
        thread: Some(thread),
    }))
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
    fn crop_cuts_the_invisible_frame() {
        // Окно 100x50 с невидимой рамкой 7 px слева/справа/снизу.
        let window = r(0, 0, 100, 50);
        let visible = r(7, 0, 93, 43);
        assert_eq!(visible_crop(window, Some(visible)), Some((7, 0, 86, 43)));
    }

    #[test]
    fn crop_without_dwm_bounds_takes_the_whole_window() {
        assert_eq!(
            visible_crop(r(10, 10, 110, 60), None),
            Some((0, 0, 100, 50))
        );
    }

    #[test]
    fn crop_ignores_bounds_that_do_not_overlap_the_window() {
        let v = Some(r(500, 500, 600, 600));
        assert_eq!(visible_crop(r(0, 0, 100, 50), v), Some((0, 0, 100, 50)));
    }

    #[test]
    fn crop_clamps_bounds_that_stick_out() {
        let v = Some(r(-5, -5, 120, 70));
        assert_eq!(visible_crop(r(0, 0, 100, 50), v), Some((0, 0, 100, 50)));
    }

    #[test]
    fn crop_of_an_empty_window_is_none() {
        assert_eq!(visible_crop(r(0, 0, 0, 50), None), None);
        assert_eq!(visible_crop(r(0, 0, 10, -1), None), None);
    }

    #[test]
    fn crop_into_copies_the_right_pixels() {
        // 3x2 снимок, пиксель = его номер в каждом из четырёх байт.
        let src: Vec<u8> = (0..6u8).flat_map(|p| [p; 4]).collect();
        let mut out = vec![9; 3];
        crop_into(&src, 3, (1, 0, 2, 2), &mut out);
        assert_eq!(out, [1, 1, 1, 1, 2, 2, 2, 2, 4, 4, 4, 4, 5, 5, 5, 5]);
    }
}
