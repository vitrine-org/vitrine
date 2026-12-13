//! The wallpaper, painted beneath the widgets when a replacement shell runs
//! instead of Explorer.
//!
//! rustyfiles' shell mode draws its own opaque desktop over the `Progman` it
//! hosts for wallpaper apps, and turns it transparent on a monitor only while
//! a window inside that `Progman` covers at least half of the monitor (a
//! "live wallpaper"). Widgets alone never do, so they stay hidden. One
//! backplate per monitor is that live wallpaper: the user's wallpaper, at the
//! bottom of `Progman`'s children, with the widgets above it.

use vitrine_desktop::dcomp::CompositionSurface;
use vitrine_desktop::monitors::Monitor;
use vitrine_desktop::shell::DesktopLayer;
use vitrine_desktop::window;
use vitrine_render::backdrop::{MonitorSource, WallpaperImage, place_wallpaper};
use windows::Win32::Foundation::{GENERIC_READ, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Imaging::{
    GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory, WICBitmapDitherTypeNone,
    WICBitmapInterpolationModeFant, WICBitmapPaletteTypeMedianCut, WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, DestroyWindow, FindWindowExW, GW_HWNDPREV, GetWindow, HWND_BOTTOM, HWND_TOP,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos,
};
use windows::core::{HSTRING, PCWSTR, Result, w};

const CLASS: PCWSTR = w!("VitrineBackplate");

pub struct Backplate {
    hwnd: HWND,
    _surface: CompositionSurface,
}

impl Drop for Backplate {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

/// Only when the desktop layer is not Explorer's: under Explorer the wallpaper
/// is already there (and the shell window is no guide: rustyfiles leaves it to
/// `ShellAppRuntime`).
pub fn needed(layer: &DesktopLayer) -> bool {
    !owner_exe(layer.parent).is_some_and(|exe| exe.eq_ignore_ascii_case("explorer.exe"))
}

fn owner_exe(hwnd: HWND) -> Option<String> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut buf = [0u16; 260];
    let mut len = buf.len() as u32;
    let ok = unsafe {
        QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            windows::core::PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
    };
    unsafe {
        let _ = CloseHandle(process);
    }
    ok.ok()?;
    let path = String::from_utf16_lossy(&buf[..len as usize]);
    path.rsplit('\\').next().map(str::to_owned)
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

/// One backplate per monitor. Failures are logged; a monitor without one just
/// keeps the shell's own desktop over its widgets.
pub fn create(
    layer: &DesktopLayer,
    monitors: &[Monitor],
    hinst: HINSTANCE,
    wic: &IWICImagingFactory,
) -> Vec<Backplate> {
    if let Err(e) = window::register_class(hinst, CLASS, proc) {
        log::error!("backplate class: {e}");
        return Vec::new();
    }
    crate::glass::sources(monitors)
        .iter()
        .filter_map(|src| match one(layer, hinst, wic, src) {
            Ok(b) => Some(b),
            Err(e) => {
                log::error!("backplate for {}: {e}", src.monitor);
                None
            }
        })
        .collect()
}

fn one(
    layer: &DesktopLayer,
    hinst: HINSTANCE,
    wic: &IWICImagingFactory,
    src: &MonitorSource,
) -> Result<Backplate> {
    let (w, h) = (src.rect.w as i32, src.rect.h as i32);
    let pixels = paint(wic, src, w, h)?;
    let screen = RECT {
        left: src.rect.x as i32,
        top: src.rect.y as i32,
        right: src.rect.x as i32 + w,
        bottom: src.rect.y as i32 + h,
    };
    let hwnd = window::create_widget_window(layer, CLASS, hinst, screen)?;
    let built = (|| {
        // Beneath every widget (they sit right under the icon view) but above the
        // shell's own full-screen `WorkerW`, which would hide it.
        let worker = unsafe { FindWindowExW(Some(layer.parent), None, w!("WorkerW"), None) }
            .ok()
            .filter(|h| !h.is_invalid());
        let after = match worker {
            Some(wk) => unsafe { GetWindow(wk, GW_HWNDPREV) }
                .ok()
                .filter(|h| !h.is_invalid())
                .unwrap_or(HWND_TOP),
            None => HWND_BOTTOM,
        };
        if after != hwnd {
            unsafe {
                SetWindowPos(
                    hwnd,
                    Some(after),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                )?
            };
        }
        let surface = CompositionSurface::new(hwnd, w as u32, h as u32)?;
        surface.upload(&pixels)?;
        Ok(surface)
    })();
    match built {
        Ok(surface) => Ok(Backplate {
            hwnd,
            _surface: surface,
        }),
        Err(e) => {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            Err(e)
        }
    }
}

fn opaque(src: &MonitorSource) -> u32 {
    let c = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u32;
    0xFF00_0000 | c(src.background.r) << 16 | c(src.background.g) << 8 | c(src.background.b)
}

/// The monitor's wallpaper as premultiplied `0xAARRGGBB`, top row first.
fn paint(wic: &IWICImagingFactory, src: &MonitorSource, w: i32, h: i32) -> Result<Vec<u32>> {
    let mut out = vec![opaque(src); (w * h) as usize];
    let WallpaperImage::File { path, .. } = &src.image else {
        return Ok(out);
    };
    unsafe {
        let frame = wic
            .CreateDecoderFromFilename(
                &HSTRING::from(path.as_os_str()),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )?
            .GetFrame(0)?;
        let (mut iw, mut ih) = (0, 0);
        frame.GetSize(&mut iw, &mut ih)?;
        // A tiled wallpaper shows a single tile here.
        let place =
            place_wallpaper(src.position, (iw as f32, ih as f32), src.rect, src.desktop).rect;
        let (pw, ph) = (
            place.w.round().max(1.0) as u32,
            place.h.round().max(1.0) as u32,
        );
        let scaler = wic.CreateBitmapScaler()?;
        scaler.Initialize(&frame, pw, ph, WICBitmapInterpolationModeFant)?;
        let converter = wic.CreateFormatConverter()?;
        converter.Initialize(
            &scaler,
            &GUID_WICPixelFormat32bppPBGRA,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeMedianCut,
        )?;
        let mut image = vec![0u32; (pw * ph) as usize];
        converter.CopyPixels(
            std::ptr::null(),
            pw * 4,
            std::slice::from_raw_parts_mut(image.as_mut_ptr().cast(), image.len() * 4),
        )?;
        blit(
            &mut out,
            w,
            h,
            &image,
            pw as i32,
            ph as i32,
            place.x.round() as i32,
            place.y.round() as i32,
        );
    }
    Ok(out)
}

/// Copies `src` (`sw` × `sh`) into `dst` (`dw` × `dh`) at (`x`, `y`), clipped.
#[allow(clippy::too_many_arguments)]
fn blit(dst: &mut [u32], dw: i32, dh: i32, src: &[u32], sw: i32, sh: i32, x: i32, y: i32) {
    let (x0, x1) = (x.max(0), (x + sw).min(dw));
    if x0 >= x1 {
        return;
    }
    for row in y.max(0)..(y + sh).min(dh) {
        let s = ((row - y) * sw + (x0 - x)) as usize;
        let d = (row * dw + x0) as usize;
        let n = (x1 - x0) as usize;
        dst[d..d + n].copy_from_slice(&src[s..s + n]);
    }
}

#[cfg(test)]
mod tests {
    use super::blit;

    #[test]
    fn blit_clips_every_edge() {
        let mut dst = vec![0u32; 4 * 3];
        let src: Vec<u32> = (1..=9).collect(); // 3 × 3
        blit(&mut dst, 4, 3, &src, 3, 3, -1, 1);
        assert_eq!(dst, vec![0, 0, 0, 0, 2, 3, 0, 0, 5, 6, 0, 0]);
        let mut dst = vec![0u32; 4];
        blit(&mut dst, 2, 2, &src, 3, 3, 5, 5); // fully outside
        assert_eq!(dst, vec![0; 4]);
    }
}
