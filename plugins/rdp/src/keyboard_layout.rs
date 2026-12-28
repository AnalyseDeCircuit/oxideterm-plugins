// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

// RDP takes a Windows KLID, not a locale or an HKL handle. Zero requests
// the server user's default when the local mapping is ambiguous.
#[cfg(windows)]
pub(super) fn current() -> u32 {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetKeyboardLayoutNameW(name: *mut u16) -> i32;
    }
    let mut name = [0_u16; 9];
    // SAFETY: KL_NAMELENGTH includes the trailing NUL.
    if unsafe { GetKeyboardLayoutNameW(name.as_mut_ptr()) } == 0 {
        return 0;
    }
    u32::from_str_radix(&String::from_utf16_lossy(&name[..8]), 16).unwrap_or(0)
}

#[cfg(target_os = "macos")]
static LAYOUT: std::sync::OnceLock<u32> = std::sync::OnceLock::new();

#[cfg(target_os = "macos")]
pub(super) fn current() -> u32 {
    LAYOUT.get().copied().unwrap_or(0)
}

#[cfg(target_os = "macos")]
pub(super) fn capture_on_main_thread() {
    use std::ffi::{CStr, c_char, c_void};
    type Ref = *const c_void;
    #[link(name = "Carbon", kind = "framework")]
    unsafe extern "C" {
        fn TISCopyCurrentKeyboardLayoutInputSource() -> Ref;
        fn TISCopyCurrentASCIICapableKeyboardLayoutInputSource() -> Ref;
        fn TISGetInputSourceProperty(source: Ref, key: Ref) -> Ref;
        static kTISPropertyInputSourceID: Ref;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringGetCString(s: Ref, buf: *mut c_char, len: isize, encoding: u32) -> u8;
        fn CFRelease(object: Ref);
    }
    // SAFETY: TIS runs on the helper's main thread. The source owns the
    // borrowed CFString until the copy completes; only release the source.
    for copy in [
        TISCopyCurrentKeyboardLayoutInputSource,
        TISCopyCurrentASCIICapableKeyboardLayoutInputSource,
    ] {
        let mut buf = [0; 128];
        let copied = unsafe {
            let source = copy();
            if source.is_null() {
                return;
            }
            let id = TISGetInputSourceProperty(source, kTISPropertyInputSourceID);
            let ok = !id.is_null()
                && CFStringGetCString(id, buf.as_mut_ptr(), buf.len() as isize, 0x0800_0100) != 0;
            CFRelease(source);
            ok
        };
        if !copied {
            return;
        }
        // SAFETY: CFStringGetCString guarantees a terminator on success.
        let id = unsafe { CStr::from_ptr(buf.as_ptr()) };
        let Some(layout) = id
            .to_str()
            .ok()
            .and_then(|s| s.strip_prefix("com.apple.keylayout."))
        else {
            return;
        };
        // Pinyin is an input method, not the physical layout for RDP scan codes.
        if layout != "PinyinKeyboard" {
            let _ = LAYOUT.set(klid(layout));
            return;
        }
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
pub(super) fn current() -> u32 {
    // Do not guess the active group of a multi-layout XKB configuration.
    let layout = std::env::var("XKB_DEFAULT_LAYOUT").ok();
    let variant = std::env::var("XKB_DEFAULT_VARIANT").ok();
    #[cfg(target_os = "linux")]
    if layout.is_none()
        && variant.is_none()
        && let Ok(defaults) = std::fs::read_to_string("/etc/default/keyboard")
    {
        // Read only literal assignments. Never source a shell configuration.
        let field = |key: &str| {
            defaults
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once('=')?;
                    (name.trim() == key).then(|| value.trim().trim_matches(['"', '\'']))
                })
                .unwrap_or_default()
        };
        return xkb(field("XKBLAYOUT"), field("XKBVARIANT"));
    }
    xkb(
        layout.as_deref().unwrap_or_default(),
        variant.as_deref().unwrap_or_default(),
    )
}

#[cfg(not(any(windows, target_os = "macos")))]
fn xkb(layout: &str, variant: &str) -> u32 {
    match (layout, variant) {
        ("us", "intl") => 0x0002_0409,
        ("us", "dvorak") => 0x0001_0409,
        ("ch", "fr") => 0x100c,
        (layout, "") => klid(layout),
        _ => 0,
    }
}

#[cfg(not(windows))]
fn klid(layout: &str) -> u32 {
    match layout {
        "ABC" | "US" | "us" => 0x0409,
        "Dvorak" => 0x0001_0409,
        "USInternational-PC" => 0x0002_0409,
        "British" | "British-PC" | "gb" => 0x0809,
        "French" | "French-PC" | "fr" => 0x040c,
        "German" | "German-DIN-2137" | "de" => 0x0407,
        "SwissGerman" | "ch" => 0x0807,
        "SwissFrench" => 0x100c,
        "Italian" | "it" => 0x0410,
        "Spanish" | "Spanish-ISO" | "es" => 0x040a,
        "Portuguese" | "pt" => 0x0816,
        "Russian" | "RussianWin" | "ru" => 0x0419,
        "Swedish" | "se" => 0x041d,
        "Norwegian" | "no" => 0x0414,
        "Finnish" | "fi" => 0x040b,
        "Danish" | "dk" => 0x0406,
        "Japanese" | "jp" => 0x0411,
        "kr" => 0x0412,
        "cn" => 0x0804,
        _ => 0,
    }
}
