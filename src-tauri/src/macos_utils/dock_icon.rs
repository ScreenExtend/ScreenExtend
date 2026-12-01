//! The running app's Dock icon.
//!
//! macOS 26 draws a bundle icon with transparent edges shrunk inside a grey squircle, and the
//! Icon Composer icon in `Assets.car` is a squircle by design. An image set with
//! `-[NSApplication setApplicationIconImage:]` is drawn as given, so while the desktop app runs
//! the Dock tile and the Cmd-Tab switcher show the transparent mark with no plate. Finder,
//! Spotlight, Launchpad and notifications still read the bundle; the tile of a quit app comes
//! from `macos/ScreenExtendDockTile` (the Dock tile plug-in), which draws the same images.
//!
//! Before 26 the image is `icon.png`, the same artwork as `icon.icns`, so nothing visible
//! changes. From 26 the light-appearance image adds a thin rim to the pale back screen so it
//! holds its shape on a light Dock, and the image follows the system appearance. There is no API
//! that reports whether the system plates bundle icons, hence the version check.
//! `NSImage`, `NSApplication` and the distributed notification all predate the 10.15 floor, and
//! the classes are looked up at runtime.

use std::ptr::NonNull;
use std::sync::Once;

use objc2::msg_send;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject};
use objc2_foundation::{NSOperatingSystemVersion, NSProcessInfo, NSString};

static ICON_PNG: &[u8] = include_bytes!("../../icons/icon.png");
static ICON_LIGHT_PNG: &[u8] = include_bytes!("../../icons/dock-light.png");

/// Sets the Dock image and, from macOS 26, keeps it in step with the system appearance. Must
/// run on the main thread (the Tauri `setup` closure does); on any failure it logs and the bundle
/// icon stays.
pub fn apply() {
    let follows_appearance = system_plates_bundle_icons();
    set_icon(choose(follows_appearance));
    if follows_appearance {
        static OBSERVE: Once = Once::new();
        OBSERVE.call_once(observe_appearance);
    }
}

fn system_plates_bundle_icons() -> bool {
    let tahoe = NSOperatingSystemVersion {
        majorVersion: 26,
        minorVersion: 0,
        patchVersion: 0,
    };
    // SAFETY: a read-only query on the shared process info, available from 10.10
    unsafe { NSProcessInfo::processInfo().isOperatingSystemAtLeastVersion(tahoe) }
}

fn choose(follows_appearance: bool) -> &'static [u8] {
    if follows_appearance && !system_is_dark() {
        ICON_LIGHT_PNG
    } else {
        ICON_PNG
    }
}

/// The system (Dock) appearance, not the app's: the global `AppleInterfaceStyle` preference is
/// "Dark" in dark mode and absent in light mode. Read-only.
fn system_is_dark() -> bool {
    let Some(class) = AnyClass::get(c"NSUserDefaults") else {
        return false;
    };
    // SAFETY: NSUserDefaults is thread-safe; the returned string is checked before use
    unsafe {
        let defaults: *mut AnyObject = msg_send![class, standardUserDefaults];
        if defaults.is_null() {
            return false;
        }
        let key = NSString::from_str("AppleInterfaceStyle");
        let style: *mut AnyObject = msg_send![defaults, stringForKey: &*key];
        match (style as *const NSString).as_ref() {
            Some(style) => style.to_string().eq_ignore_ascii_case("dark"),
            None => false,
        }
    }
}

fn set_icon(png: &'static [u8]) {
    let (Some(ns_data), Some(ns_image), Some(ns_app)) = (
        AnyClass::get(c"NSData"),
        AnyClass::get(c"NSImage"),
        AnyClass::get(c"NSApplication"),
    ) else {
        teprintln!("[dock-icon] AppKit classes missing; keeping the bundle icon");
        return;
    };
    // SAFETY: plain AppKit calls on the main thread; every object is checked before use and the
    // image we allocate is released here (NSApplication retains the image it is given)
    unsafe {
        let data: *mut AnyObject = msg_send![
            ns_data,
            dataWithBytes: png.as_ptr().cast::<std::ffi::c_void>(),
            length: png.len()
        ];
        if data.is_null() {
            teprintln!("[dock-icon] NSData failed; keeping the bundle icon");
            return;
        }
        let alloc: *mut AnyObject = msg_send![ns_image, alloc];
        let image: *mut AnyObject = msg_send![alloc, initWithData: data];
        if image.is_null() {
            teprintln!("[dock-icon] NSImage could not decode the icon; keeping the bundle icon");
            return;
        }
        let app: *mut AnyObject = msg_send![ns_app, sharedApplication];
        if !app.is_null() {
            let _: () = msg_send![app, setApplicationIconImage: image];
        }
        let _: () = msg_send![image, release];
    }
}

/// Re-sets the image when the system switches between light and dark, on the main queue. The
/// observer lives for the process.
fn observe_appearance() {
    let (Some(center_class), Some(queue_class)) = (
        AnyClass::get(c"NSDistributedNotificationCenter"),
        AnyClass::get(c"NSOperationQueue"),
    ) else {
        return;
    };
    // SAFETY: the block only touches AppKit and runs on the main queue; the observer token is
    // kept alive for the process lifetime, so the center never calls a freed block
    unsafe {
        let center: Option<Retained<AnyObject>> = msg_send![center_class, defaultCenter];
        let main_queue: Option<Retained<AnyObject>> = msg_send![queue_class, mainQueue];
        let (Some(center), Some(main_queue)) = (center, main_queue) else {
            return;
        };
        let block = block2::RcBlock::new(|_note: NonNull<AnyObject>| {
            let _ = std::panic::catch_unwind(|| set_icon(choose(true)));
        });
        let name = NSString::from_str("AppleInterfaceThemeChangedNotification");
        let token: Option<Retained<AnyObject>> = msg_send![
            &*center,
            addObserverForName: &*name,
            object: std::ptr::null::<AnyObject>(),
            queue: &*main_queue,
            usingBlock: &*block
        ];
        match token {
            Some(token) => std::mem::forget(token),
            None => teprintln!("[dock-icon] could not follow the system appearance"),
        }
    }
}
