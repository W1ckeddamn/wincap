//! Режим `wgc`: Windows Graphics Capture через крейт `windows-capture` (только кадры).

use std::sync::Arc;
use std::sync::atomic::Ordering;

use windows_capture::capture::{
    CaptureControl, Context, GraphicsCaptureApiError, GraphicsCaptureApiHandler,
};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::{self, InternalCaptureControl};
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
    MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
};
use windows_capture::window::Window;

use crate::backend::{Shared, Source};

struct Handler {
    shared: Arc<Shared>,
    scratch: Vec<u8>,
}

impl GraphicsCaptureApiHandler for Handler {
    type Flags = Arc<Shared>;
    type Error = String;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        Ok(Self {
            shared: ctx.flags,
            scratch: Vec::new(),
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        _control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        // Ошибка из колбэка остановила бы захват, поэтому плохой кадр просто пропускаем.
        let Ok(buffer) = frame.buffer() else {
            return Ok(());
        };
        let (w, h) = (buffer.width(), buffer.height());
        let pixels = buffer.as_nopadding_buffer(&mut self.scratch);
        self.shared.publish(pixels, w, h);
        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        self.shared.closed.store(true, Ordering::SeqCst);
        Ok(())
    }
}

struct WgcSource(CaptureControl<Handler, String>);

impl Source for WgcSource {
    fn finished(&self) -> bool {
        self.0.is_finished()
    }

    fn stop(self: Box<Self>) -> Result<(), String> {
        self.0.stop().map_err(|e| e.to_string())
    }
}

/// Запускает захват окна `hwnd`. Без рамки захвата по умолчанию (`IsBorderRequired = false`,
/// только Windows 11). Если система не даёт её убрать (`BorderConfigUnsupported`), пишем с
/// рамкой; любая другая ошибка старта — ошибка захвата.
pub(crate) fn start(
    hwnd: isize,
    border: bool,
    cursor: bool,
    shared: &Arc<Shared>,
) -> Result<Box<dyn Source>, String> {
    let start = |border: DrawBorderSettings| {
        Handler::start_free_threaded(Settings::new(
            Window::from_raw_hwnd(hwnd as *mut _),
            if cursor {
                CursorCaptureSettings::Default
            } else {
                CursorCaptureSettings::WithoutCursor
            },
            border,
            SecondaryWindowSettings::Default,
            MinimumUpdateIntervalSettings::Default,
            DirtyRegionSettings::Default,
            ColorFormat::Bgra8,
            shared.clone(),
        ))
    };
    let control = if border {
        start(DrawBorderSettings::Default)
    } else {
        match start(DrawBorderSettings::WithoutBorder) {
            Err(GraphicsCaptureApiError::GraphicsCaptureApiError(
                graphics_capture_api::Error::BorderConfigUnsupported,
            )) => {
                println!(
                    "Рамку захвата скрыть не удалось (нужна Windows 11), запись пойдёт с рамкой."
                );
                start(DrawBorderSettings::Default)
            }
            other => other,
        }
    }
    .map_err(|e| e.to_string())?;
    Ok(Box::new(WgcSource(control)))
}
