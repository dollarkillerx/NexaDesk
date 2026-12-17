//! The one table of physical keys and their platform codes (§7.1).
//!
//! Each row is a key on the HID keyboard page, keyed by usage. Columns follow
//! §7.1; the Windows and Linux columns are left empty until those platform
//! layers exist. Reverse lookups are computed from this table at compile time,
//! so a key can only ever be described here.

use crate::hid::Hid;

/// How a HID usage maps onto a macOS virtual keycode (`kVK_*`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MacKey {
    /// A one-to-one mapping: both directions use this keycode.
    Exact(u16),
    /// Injected as this keycode, but capturing that keycode reports the key
    /// that owns it. macOS does not distinguish the two (PrintScreen is F13,
    /// the ISO Non-US `#` key is Backslash), so they share a code.
    SendAs(u16),
    /// macOS has no keycode for this key.
    NoKey,
}

/// One physical key, one row of the §7.1 table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyRow {
    pub hid: Hid,
    /// Set-1 scancode, when the Windows layer is written.
    pub win_scancode: Option<u16>,
    /// Whether the scancode carries the `KEYEVENTF_EXTENDEDKEY` flag.
    pub win_extended: bool,
    pub mac: MacKey,
    pub linux_evdev: Option<u16>,
    pub name: &'static str,
}

const NO: Option<u16> = None;
const fn ev(code: u16) -> Option<u16> {
    Some(code)
}
use MacKey::{Exact, NoKey, SendAs};

macro_rules! key_table {
    ($(($usage:literal, $win:expr, $ext:literal, $mac:expr, $evdev:expr, $name:literal)),* $(,)?) => {
        /// Every key known to the platform layers, ordered by usage.
        pub const KEY_TABLE: &[KeyRow] = &[$(KeyRow {
            hid: Hid::key($usage),
            win_scancode: $win,
            win_extended: $ext,
            mac: $mac,
            linux_evdev: $evdev,
            name: $name,
        }),*];
    };
}

key_table! {
    // Letters.
    (0x04, NO, false, Exact(0x00), ev(30), "A"),
    (0x05, NO, false, Exact(0x0B), ev(48), "B"),
    (0x06, NO, false, Exact(0x08), ev(46), "C"),
    (0x07, NO, false, Exact(0x02), ev(32), "D"),
    (0x08, NO, false, Exact(0x0E), ev(18), "E"),
    (0x09, NO, false, Exact(0x03), ev(33), "F"),
    (0x0A, NO, false, Exact(0x05), ev(34), "G"),
    (0x0B, NO, false, Exact(0x04), ev(35), "H"),
    (0x0C, NO, false, Exact(0x22), ev(23), "I"),
    (0x0D, NO, false, Exact(0x26), ev(36), "J"),
    (0x0E, NO, false, Exact(0x28), ev(37), "K"),
    (0x0F, NO, false, Exact(0x25), ev(38), "L"),
    (0x10, NO, false, Exact(0x2E), ev(50), "M"),
    (0x11, NO, false, Exact(0x2D), ev(49), "N"),
    (0x12, NO, false, Exact(0x1F), ev(24), "O"),
    (0x13, NO, false, Exact(0x23), ev(25), "P"),
    (0x14, NO, false, Exact(0x0C), ev(16), "Q"),
    (0x15, NO, false, Exact(0x0F), ev(19), "R"),
    (0x16, NO, false, Exact(0x01), ev(31), "S"),
    (0x17, NO, false, Exact(0x11), ev(20), "T"),
    (0x18, NO, false, Exact(0x20), ev(22), "U"),
    (0x19, NO, false, Exact(0x09), ev(47), "V"),
    (0x1A, NO, false, Exact(0x0D), ev(17), "W"),
    (0x1B, NO, false, Exact(0x07), ev(45), "X"),
    (0x1C, NO, false, Exact(0x10), ev(21), "Y"),
    (0x1D, NO, false, Exact(0x06), ev(44), "Z"),
    // Digits.
    (0x1E, NO, false, Exact(0x12), ev(2), "1"),
    (0x1F, NO, false, Exact(0x13), ev(3), "2"),
    (0x20, NO, false, Exact(0x14), ev(4), "3"),
    (0x21, NO, false, Exact(0x15), ev(5), "4"),
    (0x22, NO, false, Exact(0x17), ev(6), "5"),
    (0x23, NO, false, Exact(0x16), ev(7), "6"),
    (0x24, NO, false, Exact(0x1A), ev(8), "7"),
    (0x25, NO, false, Exact(0x1C), ev(9), "8"),
    (0x26, NO, false, Exact(0x19), ev(10), "9"),
    (0x27, NO, false, Exact(0x1D), ev(11), "0"),
    // Editing and punctuation.
    (0x28, NO, false, Exact(0x24), ev(28), "Enter"),
    (0x29, NO, false, Exact(0x35), ev(1), "Esc"),
    (0x2A, NO, false, Exact(0x33), ev(14), "Backspace"),
    (0x2B, NO, false, Exact(0x30), ev(15), "Tab"),
    (0x2C, NO, false, Exact(0x31), ev(57), "Space"),
    (0x2D, NO, false, Exact(0x1B), ev(12), "Minus"),
    (0x2E, NO, false, Exact(0x18), ev(13), "Equal"),
    (0x2F, NO, false, Exact(0x21), ev(26), "BracketLeft"),
    (0x30, NO, false, Exact(0x1E), ev(27), "BracketRight"),
    (0x31, NO, false, Exact(0x2A), ev(43), "Backslash"),
    (0x32, NO, false, SendAs(0x2A), ev(43), "NonUsHash"),
    (0x33, NO, false, Exact(0x29), ev(39), "Semicolon"),
    (0x34, NO, false, Exact(0x27), ev(40), "Quote"),
    (0x35, NO, false, Exact(0x32), ev(41), "Grave"),
    (0x36, NO, false, Exact(0x2B), ev(51), "Comma"),
    (0x37, NO, false, Exact(0x2F), ev(52), "Period"),
    (0x38, NO, false, Exact(0x2C), ev(53), "Slash"),
    (0x39, NO, false, Exact(0x39), ev(58), "CapsLock"),
    // Function row.
    (0x3A, NO, false, Exact(0x7A), ev(59), "F1"),
    (0x3B, NO, false, Exact(0x78), ev(60), "F2"),
    (0x3C, NO, false, Exact(0x63), ev(61), "F3"),
    (0x3D, NO, false, Exact(0x76), ev(62), "F4"),
    (0x3E, NO, false, Exact(0x60), ev(63), "F5"),
    (0x3F, NO, false, Exact(0x61), ev(64), "F6"),
    (0x40, NO, false, Exact(0x62), ev(65), "F7"),
    (0x41, NO, false, Exact(0x64), ev(66), "F8"),
    (0x42, NO, false, Exact(0x65), ev(67), "F9"),
    (0x43, NO, false, Exact(0x6D), ev(68), "F10"),
    (0x44, NO, false, Exact(0x67), ev(87), "F11"),
    (0x45, NO, false, Exact(0x6F), ev(88), "F12"),
    // macOS reads the PC system keys as F13-F15.
    (0x46, NO, false, SendAs(0x69), ev(99), "PrintScreen"),
    (0x47, NO, false, SendAs(0x6B), ev(70), "ScrollLock"),
    (0x48, NO, false, SendAs(0x71), ev(119), "Pause"),
    (0x49, NO, false, Exact(0x72), ev(110), "Insert"), // kVK_Help
    (0x4A, NO, false, Exact(0x73), ev(102), "Home"),
    (0x4B, NO, false, Exact(0x74), ev(104), "PageUp"),
    (0x4C, NO, false, Exact(0x75), ev(111), "Delete"),
    (0x4D, NO, false, Exact(0x77), ev(107), "End"),
    (0x4E, NO, false, Exact(0x79), ev(109), "PageDown"),
    (0x4F, NO, false, Exact(0x7C), ev(106), "Right"),
    (0x50, NO, false, Exact(0x7B), ev(105), "Left"),
    (0x51, NO, false, Exact(0x7D), ev(108), "Down"),
    (0x52, NO, false, Exact(0x7E), ev(103), "Up"),
    // Numeric keypad (not named in hid.rs, but real keyboards have one).
    (0x53, NO, false, Exact(0x47), ev(69), "NumLock"), // kVK_ANSI_KeypadClear
    (0x54, NO, false, Exact(0x4B), ev(98), "KeypadDivide"),
    (0x55, NO, false, Exact(0x43), ev(55), "KeypadMultiply"),
    (0x56, NO, false, Exact(0x4E), ev(74), "KeypadMinus"),
    (0x57, NO, false, Exact(0x45), ev(78), "KeypadPlus"),
    (0x58, NO, false, Exact(0x4C), ev(96), "KeypadEnter"),
    (0x59, NO, false, Exact(0x53), ev(79), "Keypad1"),
    (0x5A, NO, false, Exact(0x54), ev(80), "Keypad2"),
    (0x5B, NO, false, Exact(0x55), ev(81), "Keypad3"),
    (0x5C, NO, false, Exact(0x56), ev(75), "Keypad4"),
    (0x5D, NO, false, Exact(0x57), ev(76), "Keypad5"),
    (0x5E, NO, false, Exact(0x58), ev(77), "Keypad6"),
    (0x5F, NO, false, Exact(0x59), ev(71), "Keypad7"),
    (0x60, NO, false, Exact(0x5B), ev(72), "Keypad8"),
    (0x61, NO, false, Exact(0x5C), ev(73), "Keypad9"),
    (0x62, NO, false, Exact(0x52), ev(82), "Keypad0"),
    (0x63, NO, false, Exact(0x41), ev(83), "KeypadDecimal"),
    (0x64, NO, false, Exact(0x0A), ev(86), "NonUsBackslash"), // kVK_ISO_Section / KEY_102ND
    (0x65, NO, false, Exact(0x6E), ev(127), "Application"), // kVK_ContextualMenu / KEY_COMPOSE
    (0x67, NO, false, Exact(0x51), ev(117), "KeypadEqual"),
    // F13-F24. macOS has keycodes up to F20.
    (0x68, NO, false, Exact(0x69), ev(183), "F13"),
    (0x69, NO, false, Exact(0x6B), ev(184), "F14"),
    (0x6A, NO, false, Exact(0x71), ev(185), "F15"),
    (0x6B, NO, false, Exact(0x6A), ev(186), "F16"),
    (0x6C, NO, false, Exact(0x40), ev(187), "F17"),
    (0x6D, NO, false, Exact(0x4F), ev(188), "F18"),
    (0x6E, NO, false, Exact(0x50), ev(189), "F19"),
    (0x6F, NO, false, Exact(0x5A), ev(190), "F20"),
    (0x70, NO, false, NoKey, ev(191), "F21"),
    (0x71, NO, false, NoKey, ev(192), "F22"),
    (0x72, NO, false, NoKey, ev(193), "F23"),
    (0x73, NO, false, NoKey, ev(194), "F24"),
    // Volume keys (keyboard-page usages).
    (0x7F, NO, false, Exact(0x4A), ev(113), "Mute"),
    (0x80, NO, false, Exact(0x48), ev(115), "VolumeUp"),
    (0x81, NO, false, Exact(0x49), ev(114), "VolumeDown"),
    (0x85, NO, false, Exact(0x5F), ev(121), "KeypadComma"), // kVK_JIS_KeypadComma
    // JIS keys (§7.1).
    (0x87, NO, false, Exact(0x5E), ev(89), "Intl1"), // kVK_JIS_Underscore / KEY_RO
    (0x88, NO, false, NoKey, ev(93), "Intl2"), // KEY_KATAKANAHIRAGANA
    (0x89, NO, false, Exact(0x5D), ev(124), "Intl3"), // kVK_JIS_Yen / KEY_YEN
    (0x8A, NO, false, NoKey, ev(92), "Intl4"), // KEY_HENKAN
    (0x8B, NO, false, NoKey, ev(94), "Intl5"), // KEY_MUHENKAN
    (0x90, NO, false, Exact(0x68), ev(122), "Lang1"), // kVK_JIS_Kana / KEY_HANGEUL
    (0x91, NO, false, Exact(0x66), ev(123), "Lang2"), // kVK_JIS_Eisu / KEY_HANJA
    // Modifiers.
    (0xE0, NO, false, Exact(0x3B), ev(29), "LCtrl"),
    (0xE1, NO, false, Exact(0x38), ev(42), "LShift"),
    (0xE2, NO, false, Exact(0x3A), ev(56), "LAlt"),
    (0xE3, NO, false, Exact(0x37), ev(125), "LGui"),
    (0xE4, NO, false, Exact(0x3E), ev(97), "RCtrl"),
    (0xE5, NO, false, Exact(0x3C), ev(54), "RShift"),
    (0xE6, NO, false, Exact(0x3D), ev(100), "RAlt"),
    (0xE7, NO, false, Exact(0x36), ev(126), "RGui"),
}

const MAC_KEYCODES: usize = 128;
const EVDEV_KEYCODES: usize = 256;
const NO_HID: u32 = 0;
const NO_MAC: u16 = u16::MAX;
const NO_EVDEV: u16 = u16::MAX;

const fn build_mac_to_hid() -> [u32; MAC_KEYCODES] {
    let mut out = [NO_HID; MAC_KEYCODES];
    let mut i = 0;
    while i < KEY_TABLE.len() {
        let row = KEY_TABLE[i];
        if let Exact(code) = row.mac {
            assert!((code as usize) < MAC_KEYCODES, "keycode out of range");
            assert!(out[code as usize] == NO_HID, "duplicate macOS keycode");
            out[code as usize] = row.hid.0;
        }
        i += 1;
    }
    out
}

const fn build_hid_to_mac() -> [u16; 256] {
    let mut out = [NO_MAC; 256];
    let mut i = 0;
    while i < KEY_TABLE.len() {
        let row = KEY_TABLE[i];
        let usage = row.hid.usage() as usize;
        assert!(usage < 256, "usage out of range");
        out[usage] = match row.mac {
            Exact(code) | SendAs(code) => code,
            NoKey => NO_MAC,
        };
        i += 1;
    }
    out
}

const fn build_evdev_to_hid() -> [u32; EVDEV_KEYCODES] {
    let mut out = [NO_HID; EVDEV_KEYCODES];
    let mut i = 0;
    while i < KEY_TABLE.len() {
        let row = KEY_TABLE[i];
        if let Some(code) = row.linux_evdev {
            assert!((code as usize) < EVDEV_KEYCODES, "evdev keycode out of range");
            // Linux hid-input maps both Backslash (0x31) and NonUsHash (0x32) to KEY_BACKSLASH (43).
            if out[code as usize] == NO_HID {
                out[code as usize] = row.hid.0;
            } else {
                assert!(row.hid.usage() == 0x32 && code == 43, "unexpected duplicate evdev keycode");
            }
        }
        i += 1;
    }
    out
}

const fn build_hid_to_evdev() -> [u16; 256] {
    let mut out = [NO_EVDEV; 256];
    let mut i = 0;
    while i < KEY_TABLE.len() {
        let row = KEY_TABLE[i];
        let usage = row.hid.usage() as usize;
        assert!(usage < 256, "usage out of range");
        out[usage] = match row.linux_evdev {
            Some(code) => code,
            None => NO_EVDEV,
        };
        i += 1;
    }
    out
}

static MAC_TO_HID: [u32; MAC_KEYCODES] = build_mac_to_hid();
static HID_TO_MAC: [u16; 256] = build_hid_to_mac();
static EVDEV_TO_HID: [u32; EVDEV_KEYCODES] = build_evdev_to_hid();
static HID_TO_EVDEV: [u16; 256] = build_hid_to_evdev();

/// The macOS virtual keycode to inject for `hid`.
pub fn hid_to_mac(hid: Hid) -> Option<u16> {
    if hid.page() != Hid::key(0).page() || hid.usage() >= 256 {
        return None;
    }
    match HID_TO_MAC[hid.usage() as usize] {
        NO_MAC => None,
        code => Some(code),
    }
}

/// The HID usage of a key pressed on a Mac.
pub fn mac_to_hid(keycode: u16) -> Option<Hid> {
    match MAC_TO_HID.get(keycode as usize) {
        Some(&raw) if raw != NO_HID => Some(Hid(raw)),
        _ => None,
    }
}

/// The Linux evdev keycode (`KEY_*`) to inject for `hid`.
pub fn hid_to_evdev(hid: Hid) -> Option<u16> {
    if hid.page() != Hid::key(0).page() || hid.usage() >= 256 {
        return None;
    }
    match HID_TO_EVDEV[hid.usage() as usize] {
        NO_EVDEV => None,
        code => Some(code),
    }
}

/// The HID usage of a key pressed on Linux (evdev `KEY_*`).
pub fn evdev_to_hid(keycode: u16) -> Option<Hid> {
    match EVDEV_TO_HID.get(keycode as usize) {
        Some(&raw) if raw != NO_HID => Some(Hid(raw)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::key;

    #[test]
    fn every_row_round_trips_on_its_own_terms() {
        for row in KEY_TABLE {
            match row.mac {
                Exact(code) => {
                    assert_eq!(hid_to_mac(row.hid), Some(code), "{}", row.name);
                    assert_eq!(mac_to_hid(code), Some(row.hid), "{}", row.name);
                }
                SendAs(code) => {
                    assert_eq!(hid_to_mac(row.hid), Some(code), "{}", row.name);
                    let owner = mac_to_hid(code).expect("SendAs must name an owned keycode");
                    assert_ne!(owner, row.hid, "{}", row.name);
                }
                NoKey => assert_eq!(hid_to_mac(row.hid), None, "{}", row.name),
            }
        }
    }

    #[test]
    fn all_mac_keycodes_round_trip() {
        for code in 0..=u16::from(u8::MAX) {
            if let Some(hid) = mac_to_hid(code) {
                assert_eq!(hid_to_mac(hid), Some(code), "keycode {code:#x}");
            }
        }
    }

    #[test]
    fn every_key_named_in_hid_rs_has_a_row() {
        for usage in 0u16..256 {
            let hid = Hid::key(usage);
            let name = hid.to_string();
            if name.starts_with("0x") {
                continue;
            }
            let row = KEY_TABLE
                .iter()
                .find(|r| r.hid == hid)
                .unwrap_or_else(|| panic!("{name} has no key-table row"));
            assert_eq!(row.name, name, "row name differs from hid.rs");
        }
    }

    #[test]
    fn rows_are_sorted_and_unique() {
        for pair in KEY_TABLE.windows(2) {
            assert!(
                pair[0].hid < pair[1].hid,
                "{} before {}",
                pair[0].name,
                pair[1].name
            );
        }
    }

    #[test]
    fn jis_keys_follow_the_design_table() {
        assert_eq!(hid_to_mac(key::INTL1), Some(0x5E));
        assert_eq!(hid_to_mac(key::INTL3), Some(0x5D));
        assert_eq!(hid_to_mac(key::LANG1), Some(0x68));
        assert_eq!(hid_to_mac(key::LANG2), Some(0x66));
        // No Mac keyboard or keycode has these three.
        assert_eq!(hid_to_mac(key::INTL2), None);
        assert_eq!(hid_to_mac(key::INTL4), None);
        assert_eq!(hid_to_mac(key::INTL5), None);
    }

    #[test]
    fn keys_macos_cannot_tell_apart_share_a_code() {
        assert_eq!(hid_to_mac(key::NON_US_HASH), hid_to_mac(key::BACKSLASH));
        assert_eq!(mac_to_hid(0x2A), Some(key::BACKSLASH));
        assert_eq!(hid_to_mac(key::PRINT_SCREEN), hid_to_mac(key::F13));
        assert_eq!(hid_to_mac(key::SCROLL_LOCK), hid_to_mac(key::F14));
        assert_eq!(hid_to_mac(key::PAUSE), hid_to_mac(key::F15));
        assert_eq!(mac_to_hid(0x69), Some(key::F13));
    }

    #[test]
    fn unknown_input_maps_to_nothing() {
        assert_eq!(mac_to_hid(0x3F), None, "Fn has no keyboard-page usage");
        assert_eq!(mac_to_hid(0xFFFF), None);
        assert_eq!(hid_to_mac(Hid(0x000C_00E9)), None, "consumer page");
    }

    #[test]
    fn linux_evdev_round_trips_and_covers_all_rows() {
        for row in KEY_TABLE {
            let code = row
                .linux_evdev
                .unwrap_or_else(|| panic!("{} missing linux_evdev", row.name));
            assert_eq!(hid_to_evdev(row.hid), Some(code), "{}", row.name);
            if row.hid == key::NON_US_HASH {
                assert_eq!(evdev_to_hid(code), Some(key::BACKSLASH));
            } else {
                assert_eq!(evdev_to_hid(code), Some(row.hid), "{}", row.name);
            }
        }
        assert_eq!(hid_to_evdev(key::A), Some(30));
        assert_eq!(hid_to_evdev(key::LCTRL), Some(29));
        assert_eq!(hid_to_evdev(key::LGUI), Some(125));
        assert_eq!(evdev_to_hid(999), None);
    }

    #[test]
    fn windows_columns_are_reserved_and_empty() {
        for row in KEY_TABLE {
            assert_eq!(row.win_scancode, None, "{}", row.name);
            assert!(!row.win_extended, "{}", row.name);
        }
    }
}
