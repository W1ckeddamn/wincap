//! Курсор мыши поверх кадра для режимов `gdi` и `dxgi` (WGC рисует его сам).
//!
//! `PrintWindow` и дублирование рабочего стола отдают картинку без курсора, поэтому его снимают
//! отдельно (`GetCursorInfo`) и накладывают на кадр. Спрайт рисуется через `DrawIconEx` дважды,
//! на чёрный и на белый фон: по разнице восстанавливается прозрачность любого курсора, в том
//! числе старых, двухцветных. Курсор с инверсией (текстовый «I») получится белым.

use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetObjectW, HGDIOBJ, SelectObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, DI_NORMAL, DrawIconEx, GetCursorInfo, GetIconInfo, HICON, ICONINFO,
};

/// Готовый курсор: BGRA с независимой от цвета прозрачностью и точка «горячего пятна».
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Sprite {
    pub(crate) width: usize,
    pub(crate) height: usize,
    pub(crate) hot_x: i32,
    pub(crate) hot_y: i32,
    pub(crate) bgra: Vec<u8>,
}

/// Накладывает `sprite` на кадр `dst` (`dw x dh`, BGRA) так, что левый верхний угол спрайта
/// попадает в `(x, y)` кадра. Части за краем кадра отбрасываются. Непрозрачность кадра не
/// меняется.
pub(crate) fn blend(dst: &mut [u8], dw: usize, dh: usize, sprite: &Sprite, x: i32, y: i32) {
    if dst.len() < dw * dh * 4 || sprite.bgra.len() < sprite.width * sprite.height * 4 {
        return;
    }
    for sy in 0..sprite.height {
        let dy = y + sy as i32;
        if dy < 0 || dy >= dh as i32 {
            continue;
        }
        for sx in 0..sprite.width {
            let dx = x + sx as i32;
            if dx < 0 || dx >= dw as i32 {
                continue;
            }
            let s = (sy * sprite.width + sx) * 4;
            let a = u32::from(sprite.bgra[s + 3]);
            if a == 0 {
                continue;
            }
            let d = (dy as usize * dw + dx as usize) * 4;
            for c in 0..3 {
                let over = u32::from(sprite.bgra[s + c]);
                let under = u32::from(dst[d + c]);
                dst[d + c] = ((over * a + under * (255 - a) + 127) / 255) as u8;
            }
        }
    }
}

/// Восстанавливает цвет и прозрачность по рисункам спрайта на чёрном и на белом фоне
/// (BGRA, `bgr = a * C` на чёрном и `a * C + (255 - a)` на белом).
pub(crate) fn unmatte(on_black: &[u8], on_white: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; on_black.len()];
    for (i, px) in out.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let b = &on_black[i * 4..i * 4 + 3];
        let w = &on_white[i * 4..i * 4 + 3];
        // Прозрачность по каждому каналу; берём наибольшую, чтобы не терять тонкие линии.
        let a = (0..3)
            .map(|c| 255 - (i32::from(w[c]) - i32::from(b[c])).clamp(0, 255))
            .max()
            .unwrap_or(0) as u32;
        if a == 0 {
            continue;
        }
        for c in 0..3 {
            px[c] = ((u32::from(b[c]) * 255 / a).min(255)) as u8;
        }
        px[3] = a as u8;
    }
    out
}

/// Текущее положение и вид курсора; рисунок кэшируется, пока курсор тот же.
#[derive(Default)]
pub(crate) struct CursorReader {
    cached: Option<(isize, Sprite)>,
}

/// Курсор на экране: точка «горячего пятна» в координатах рабочего стола.
pub(crate) struct Shown<'a> {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) sprite: &'a Sprite,
}

impl CursorReader {
    /// Курсор, если он сейчас показан и его удалось снять.
    pub(crate) fn read(&mut self) -> Option<Shown<'_>> {
        let mut info = CURSORINFO {
            cbSize: size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: `info` — выходной буфер с заполненным cbSize.
        unsafe { GetCursorInfo(&mut info) }.ok()?;
        if info.flags.0 & CURSOR_SHOWING.0 == 0 || info.hCursor.is_invalid() {
            return None;
        }
        let handle = info.hCursor.0 as isize;
        if self.cached.as_ref().is_none_or(|(h, _)| *h != handle) {
            let sprite = render(HICON(info.hCursor.0))?;
            self.cached = Some((handle, sprite));
        }
        let (_, sprite) = self.cached.as_ref()?;
        Some(Shown {
            x: info.ptScreenPos.x,
            y: info.ptScreenPos.y,
            sprite,
        })
    }

    /// Накладывает курсор на кадр, левый верхний угол которого лежит в `origin` (координаты
    /// рабочего стола). Возвращает, рисовался ли курсор.
    pub(crate) fn overlay(
        &mut self,
        pixels: &mut [u8],
        width: usize,
        height: usize,
        origin: (i32, i32),
    ) -> bool {
        let Some(c) = self.read() else {
            return false;
        };
        let x = c.x - c.sprite.hot_x - origin.0;
        let y = c.y - c.sprite.hot_y - origin.1;
        blend(pixels, width, height, c.sprite, x, y);
        true
    }
}

/// Размер рисунка курсора и точка «горячего пятна»; `None`, если система его не отдала.
fn icon_geometry(icon: HICON) -> Option<(usize, usize, i32, i32)> {
    let mut ii = ICONINFO::default();
    // SAFETY: `ii` — выходной буфер; ниже обе битовые карты освобождаются.
    unsafe { GetIconInfo(icon, &mut ii) }.ok()?;
    let (color, mask) = (ii.hbmColor, ii.hbmMask);
    let mut bm = BITMAP::default();
    let source = if color.is_invalid() { mask } else { color };
    // SAFETY: `bm` — буфер ровно размера BITMAP.
    let got = unsafe {
        GetObjectW(
            HGDIOBJ(source.0),
            size_of::<BITMAP>() as i32,
            Some(&mut bm as *mut BITMAP as *mut _),
        )
    };
    // SAFETY: освобождаем только карты, выданные GetIconInfo.
    unsafe {
        if !color.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(color.0));
        }
        if !mask.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(mask.0));
        }
    }
    if got == 0 {
        return None;
    }
    // У двухцветного курсора в одной карте лежат маски «И» и «XOR»: высота вдвое больше.
    let h = if color.is_invalid() {
        bm.bmHeight / 2
    } else {
        bm.bmHeight
    };
    if bm.bmWidth <= 0 || h <= 0 || bm.bmWidth > 512 || h > 512 {
        return None;
    }
    Some((
        bm.bmWidth as usize,
        h as usize,
        ii.xHotspot as i32,
        ii.yHotspot as i32,
    ))
}

fn render(icon: HICON) -> Option<Sprite> {
    let (w, h, hot_x, hot_y) = icon_geometry(icon)?;
    let draw = |fill: u8| -> Option<Vec<u8>> {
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
                    biWidth: w as i32,
                    biHeight: -(h as i32),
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
                let _ = DeleteObject(HGDIOBJ(bmp.0));
                let _ = DeleteDC(dc);
                return None;
            }
            let old = SelectObject(dc, HGDIOBJ(bmp.0));
            let pixels = std::slice::from_raw_parts_mut(bits as *mut u8, w * h * 4);
            pixels.fill(fill);
            let drawn = DrawIconEx(dc, 0, 0, icon, w as i32, h as i32, 0, None, DI_NORMAL).is_ok();
            let out = drawn.then(|| pixels.to_vec());
            SelectObject(dc, old);
            let _ = DeleteObject(HGDIOBJ(bmp.0));
            let _ = DeleteDC(dc);
            out
        }
    };
    let on_black = draw(0)?;
    let on_white = draw(255)?;
    let bgra = unmatte(&on_black, &on_white);
    // Совсем прозрачный рисунок — значит, снять не вышло.
    bgra.as_chunks::<4>()
        .0
        .iter()
        .any(|p| p[3] != 0)
        .then_some(Sprite {
            width: w,
            height: h,
            hot_x,
            hot_y,
            bgra,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sprite(w: usize, h: usize, px: &[[u8; 4]]) -> Sprite {
        Sprite {
            width: w,
            height: h,
            hot_x: 0,
            hot_y: 0,
            bgra: px.concat(),
        }
    }

    #[test]
    fn opaque_pixels_replace_and_transparent_ones_leave_the_frame() {
        let mut frame = vec![10u8; 3 * 4];
        let s = sprite(2, 1, &[[200, 100, 50, 255], [1, 2, 3, 0]]);
        blend(&mut frame, 3, 1, &s, 1, 0);
        assert_eq!(&frame[0..4], &[10, 10, 10, 10]);
        assert_eq!(
            &frame[4..8],
            &[200, 100, 50, 10],
            "alpha of the frame is kept"
        );
        assert_eq!(&frame[8..12], &[10, 10, 10, 10]);
    }

    #[test]
    fn half_transparent_pixels_mix() {
        let mut frame = vec![0u8, 0, 0, 255];
        blend(&mut frame, 1, 1, &sprite(1, 1, &[[200, 100, 0, 128]]), 0, 0);
        assert_eq!(&frame[..3], &[100, 50, 0]);
    }

    #[test]
    fn parts_outside_the_frame_are_cut_not_wrapped() {
        let mut frame = vec![0u8; 2 * 2 * 4];
        let s = sprite(2, 2, &[[255, 255, 255, 255]; 4]);
        blend(&mut frame, 2, 2, &s, -1, -1);
        // Only the sprite's bottom-right pixel lands, on the frame's top-left one.
        assert_eq!(&frame[0..3], &[255, 255, 255]);
        assert!(frame[4..8].iter().all(|&b| b == 0));
        assert!(frame[8..].iter().all(|&b| b == 0));
        // Fully outside: nothing happens, no panic.
        blend(&mut frame, 2, 2, &s, 5, 5);
        blend(&mut frame, 2, 2, &s, -9, 0);
    }

    #[test]
    fn short_buffers_are_ignored() {
        let mut frame = vec![7u8; 4];
        blend(&mut frame, 4, 4, &sprite(1, 1, &[[1, 1, 1, 255]]), 0, 0);
        assert_eq!(frame, [7; 4]);
    }

    #[test]
    fn unmatte_recovers_colour_and_alpha() {
        // Opaque red-ish pixel: same on black and white.
        // Half-transparent pixel of colour 200: black -> 100, white -> 100 + 127.
        // Fully transparent: black 0, white 255.
        let black = [0, 0, 255, 0, 100, 100, 100, 0, 0, 0, 0, 0];
        let white = [0, 0, 255, 0, 227, 227, 227, 0, 255, 255, 255, 0];
        let out = unmatte(&black, &white);
        assert_eq!(&out[0..4], &[0, 0, 255, 255]);
        assert_eq!(out[7], 128);
        assert!((197..=203).contains(&out[4]), "{}", out[4]);
        assert_eq!(&out[8..12], &[0, 0, 0, 0]);
    }
}
