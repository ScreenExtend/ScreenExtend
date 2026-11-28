use std::ptr::NonNull;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool};
use objc2::{msg_send, sel};
use objc2_core_graphics::{
    CGDisplayCopyDisplayMode, CGDisplayMode, CGDisplayPixelsHigh, CGDisplayPixelsWide, CGError,
    CGGetActiveDisplayList, CGMainDisplayID,
};

use super::DisplayId;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGDisplayBounds(display: DisplayId) -> objc2_core_foundation::CGRect;
}

const MAX_DISPLAYS: usize = 16;

/// The registry ID of the GPU currently driving this display.
///
/// It is what `kVTVideoEncoderSpecification_PreferredEncoderGPURegistryID` takes. Without it
/// VideoToolbox picks an encoder by its own criteria, and on a Mac with more than one GPU that can
/// be a different one from the GPU WindowServer composites this display on, in which case every
/// frame's IOSurface migrates across the PCIe bridge before it can be encoded.
///
/// `CGDirectDisplayCopyCurrentMetalDevice` is CoreGraphics 10.11, below the floor. The returned
/// Metal object is only ever messaged, never linked against, so this adds no framework dependency.
pub fn metal_registry_id(display: DisplayId) -> Option<u64> {
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGDirectDisplayCopyCurrentMetalDevice(display: DisplayId) -> *mut AnyObject;
    }
    // SAFETY: a `Copy` function, so the result is +1 and `Retained::from_raw` takes that ownership.
    let device = unsafe { CGDirectDisplayCopyCurrentMetalDevice(display) };
    let device = unsafe { Retained::from_raw(NonNull::new(device)?.as_ptr()) }?;
    let responds: Bool = unsafe { msg_send![&*device, respondsToSelector: sel!(registryID)] };
    if !responds.as_bool() {
        return None;
    }
    let id: u64 = unsafe { msg_send![&*device, registryID] };
    (id != 0).then_some(id)
}

pub fn active_displays() -> Vec<DisplayId> {
    let mut ids = [0u32; MAX_DISPLAYS];
    let mut count: u32 = 0;
    let err = unsafe { CGGetActiveDisplayList(MAX_DISPLAYS as u32, ids.as_mut_ptr(), &mut count) };
    if err != CGError::Success {
        teprintln!("[display] CGGetActiveDisplayList failed: CGError {}", err.0);
        return Vec::new();
    }
    ids[..count as usize].to_vec()
}

pub fn select_display(monitor: u32) -> Option<DisplayId> {
    if monitor == 0 {
        return Some(unsafe { CGMainDisplayID() });
    }
    let displays = active_displays();
    displays
        .get((monitor - 1) as usize)
        .copied()
        .or_else(|| displays.first().copied())
}

pub fn display_by_name(device_name: &str) -> Option<DisplayId> {
    let id: DisplayId = device_name.trim().parse().ok()?;
    active_displays().into_iter().find(|&d| d == id)
}

pub fn display_name(display: DisplayId) -> String {
    display.to_string()
}

pub fn display_geometry(display: DisplayId) -> (u32, u32, u32) {
    let w = unsafe { CGDisplayPixelsWide(display) } as u32;
    let h = unsafe { CGDisplayPixelsHigh(display) } as u32;
    let refresh = display_refresh_hz(display);
    (w, h, refresh)
}

/// Geometry in **pixels** (the current mode's pixel size; a HiDPI mode is twice its points),
/// plus refresh. Falls back to the point size when the mode cannot be read.
pub fn pixel_geometry(display: DisplayId) -> (u32, u32, u32) {
    let (w, h, refresh) = display_geometry(display);
    let pixels = unsafe {
        CGDisplayCopyDisplayMode(display).map(|m| {
            (
                CGDisplayMode::pixel_width(Some(&m)) as u32,
                CGDisplayMode::pixel_height(Some(&m)) as u32,
            )
        })
    };
    match pixels {
        Some((pw, ph)) if pw > 0 && ph > 0 => (pw, ph, refresh),
        _ => (w, h, refresh),
    }
}

/// Global-space bounds of a display: (left, top, width, height), in points.
pub fn display_bounds(display: DisplayId) -> (i32, i32, u32, u32) {
    let b = unsafe { CGDisplayBounds(display) };
    (
        b.origin.x.round() as i32,
        b.origin.y.round() as i32,
        b.size.width.round() as u32,
        b.size.height.round() as u32,
    )
}

fn display_refresh_hz(display: DisplayId) -> u32 {
    unsafe {
        let mode: Option<objc2_core_foundation::CFRetained<CGDisplayMode>> =
            CGDisplayCopyDisplayMode(display);
        match mode {
            Some(m) => CGDisplayMode::refresh_rate(Some(&m)).round() as u32,
            None => 0,
        }
    }
}

pub fn device_names() -> Vec<String> {
    active_displays().into_iter().map(display_name).collect()
}

pub fn dimensions_by_name(device_name: &str) -> Option<(u32, u32)> {
    let display = display_by_name(device_name)?;
    let (w, h, _) = display_geometry(display);
    Some((w, h))
}

/// Keep a display changing for the duration of a capture measurement.
///
/// A still screen measures nothing: the delivery handlers drop frames with no dirty rects, and
/// WindowServer stops compositing a sleeping display (run `caffeinate -u -t 900 &` first, or
/// the tests report one frame). `CGDisplayMoveCursorToPoint` needs no Accessibility grant,
/// unlike `CGEventPost`, and both backends composite the cursor into the frame, so moving it is
/// the cheapest animation available over SSH.
#[cfg(test)]
pub struct CursorAnimation {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

#[cfg(test)]
impl CursorAnimation {
    pub fn start(display: DisplayId, w: u32, h: u32) -> Self {
        use objc2_core_foundation::CGPoint;
        use objc2_core_graphics::CGDisplayMoveCursorToPoint;

        // moving the pointer alone is not enough: macOS hides the cursor without real HID input,
        // and a hidden cursor composites nothing. The refcounted hide/show pair forces
        // WindowServer to recomposite the cursor rectangle either way: that makes the dirty rects
        unsafe extern "C" {
            fn CGDisplayHideCursor(display: DisplayId) -> i32;
            fn CGDisplayShowCursor(display: DisplayId) -> i32;
        }

        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            let mut i = 0u32;
            while !flag.load(std::sync::atomic::Ordering::Relaxed) {
                let x = f64::from(i.wrapping_mul(7) % w.max(2));
                let y = f64::from(i.wrapping_mul(11) % h.max(2));
                unsafe {
                    let _ = CGDisplayMoveCursorToPoint(display, CGPoint { x, y });
                    CGDisplayHideCursor(display);
                    CGDisplayShowCursor(display);
                }
                i = i.wrapping_add(1);
                std::thread::sleep(std::time::Duration::from_micros(2000));
            }
        });
        Self {
            stop,
            handle: Some(handle),
        }
    }
}

#[cfg(test)]
impl Drop for CursorAnimation {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}
