//! Hotkey strings: how they are stored, validated and shown.
//!
//! A hotkey is either modifier-only (`LeftControl+LeftOption`), which the
//! native key watcher observes, or a combination ending in a regular key
//! (`Command+Shift+K`), which is registered as a global shortcut.

use global_hotkey::hotkey::HotKey;

use crate::backend::SystemKey;

/// Modifier-only hotkey parts, in the order they are written.
const SYSTEM_HOTKEYS: [(&str, SystemKey); 9] = [
    ("Fn", SystemKey::Fn),
    ("LeftControl", SystemKey::LeftControl),
    ("RightControl", SystemKey::RightControl),
    ("LeftOption", SystemKey::LeftOption),
    ("RightOption", SystemKey::RightOption),
    ("LeftShift", SystemKey::LeftShift),
    ("RightShift", SystemKey::RightShift),
    ("LeftCommand", SystemKey::LeftCommand),
    ("RightCommand", SystemKey::RightCommand),
];

const COMBO_MODIFIER_NAMES: [&str; 13] = [
    "Command",
    "Cmd",
    "CommandOrControl",
    "CommandOrCtrl",
    "CmdOrCtrl",
    "CmdOrControl",
    "Control",
    "Ctrl",
    "Alt",
    "Option",
    "Shift",
    "CapsLock",
    "Fn",
];

/// The hotkey string for a set of held modifier keys.
pub fn system_hotkey_from_keys(keys: &[SystemKey]) -> String {
    SYSTEM_HOTKEYS
        .iter()
        .filter(|(_, key)| keys.contains(key))
        .map(|(name, _)| *name)
        .collect::<Vec<_>>()
        .join("+")
}

/// The modifier keys of a modifier-only hotkey, or `None` for a combination.
pub fn system_keys_from_hotkey(hotkey: &str) -> Option<Vec<SystemKey>> {
    hotkey
        .split('+')
        .map(|part| {
            SYSTEM_HOTKEYS
                .iter()
                .find(|(name, _)| *name == part)
                .map(|(_, key)| *key)
        })
        .collect()
}

pub fn is_system_only_hotkey(hotkey: &str) -> bool {
    system_keys_from_hotkey(hotkey).is_some()
}

/// Whether one of the two backends can register `hotkey`.
pub fn is_valid_hotkey(hotkey: &str) -> bool {
    if is_system_only_hotkey(hotkey) {
        return true;
    }

    let parts: Vec<&str> = hotkey
        .split('+')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();

    if parts.len() < 2 {
        return false;
    }
    if parts
        .iter()
        .any(|part| SYSTEM_HOTKEYS.iter().any(|(name, _)| name == part))
    {
        return false;
    }

    let (key, modifiers) = parts.split_last().expect("at least two parts");
    if COMBO_MODIFIER_NAMES.contains(key) {
        return false;
    }

    modifiers
        .iter()
        .all(|modifier| COMBO_MODIFIER_NAMES.contains(modifier))
}

/// A hotkey with its modifier names replaced by platform labels or symbols.
pub fn hotkey_display_name(hotkey: &str) -> String {
    if cfg!(target_os = "windows") {
        return hotkey
            .split('+')
            .map(|part| match part {
                "LeftControl" => "Left Ctrl",
                "RightControl" => "Right Ctrl",
                "LeftOption" => "Left Alt",
                "RightOption" => "Right Alt",
                "LeftShift" => "Left Shift",
                "RightShift" => "Right Shift",
                "LeftCommand" => "Left Win",
                "RightCommand" => "Right Win",
                "Command" | "Cmd" => "Win",
                "Control" | "Ctrl" => "Ctrl",
                "CommandOrControl" | "CommandOrCtrl" | "CmdOrCtrl" | "CmdOrControl" => "Ctrl",
                "Option" | "Alt" => "Alt",
                other => other,
            })
            .collect::<Vec<_>>()
            .join("+");
    }

    hotkey
        .replace("Command", "\u{2318}")
        .replace("Control", "\u{2303}")
        .replace("Option", "\u{2325}")
        .replace("Alt", "\u{2325}")
        .replace("Shift", "\u{21E7}")
}

/// Whether two hotkey strings name the same OS shortcut (for example
/// `Command+Shift+K` and `Shift+Command+K`, or `Command+K` and `Cmd+K`).
pub fn same_shortcut(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    if let (Some(a), Some(b)) = (system_keys_from_hotkey(a), system_keys_from_hotkey(b)) {
        return a.iter().all(|key| b.contains(key)) && b.iter().all(|key| a.contains(key));
    }
    if let (Ok(a), Ok(b)) = (a.parse::<HotKey>(), b.parse::<HotKey>()) {
        return a.id() == b.id();
    }
    false
}

/// Resolves the effective shortcuts for Hands-Free, Hold-to-Speak, and
/// Command Mode using the exact same fallback rules as registration: invalid
/// saved values fall back to their defaults, while empty optional triggers
/// stay unset. `command` is always resolved regardless of
/// `command_mode_enabled` so conflict checks and registration agree.
pub fn resolve_effective_hotkeys(
    settings: &crate::settings::Settings,
) -> (String, Option<String>, Option<String>) {
    use crate::settings::{DEFAULT_COMMAND_HOTKEY, DEFAULT_HOLD_TO_SPEAK_HOTKEY, DEFAULT_HOTKEY};

    let toggle = if is_valid_hotkey(&settings.hotkey) {
        settings.hotkey.clone()
    } else {
        DEFAULT_HOTKEY.to_string()
    };

    let hold = settings
        .hold_to_speak_hotkey
        .as_deref()
        .filter(|hotkey| !hotkey.trim().is_empty())
        .map(|hotkey| {
            if is_valid_hotkey(hotkey) {
                hotkey.to_string()
            } else {
                DEFAULT_HOLD_TO_SPEAK_HOTKEY.to_string()
            }
        });

    let command = settings
        .command_hotkey
        .as_deref()
        .filter(|hotkey| !hotkey.trim().is_empty())
        .map(|hotkey| {
            if is_valid_hotkey(hotkey) {
                hotkey.to_string()
            } else {
                DEFAULT_COMMAND_HOTKEY.to_string()
            }
        });

    (toggle, hold, command)
}

/// Returns `true` when the effective Command Mode shortcut duplicates the
/// effective Hands-Free or Hold-to-Speak shortcut and cannot be registered.
pub fn command_hotkey_conflicts(settings: &crate::settings::Settings) -> bool {
    let (toggle, hold, command) = resolve_effective_hotkeys(settings);
    let Some(cmd) = command.as_deref() else {
        return false;
    };
    if same_shortcut(cmd, &toggle) {
        return true;
    }
    hold.as_deref().is_some_and(|hold| same_shortcut(cmd, hold))
}

/// The reason `hotkey` cannot be the hands-free hotkey, if any.
pub fn validate_hands_free_hotkey(hotkey: &str) -> Option<&'static str> {
    (!is_valid_hotkey(hotkey)).then_some("Use modifier keys plus one regular key.")
}

/// The reason `hotkey` cannot be the hold-to-speak hotkey, if any. Fn alone
/// conflicts with what macOS uses it for.
pub fn validate_hold_to_speak_hotkey(hotkey: &str) -> Option<&'static str> {
    if hotkey == "Fn" {
        return Some("FN cannot be used as hold-to-speak hotkey");
    }

    validate_hands_free_hotkey(hotkey)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modifier_only_hotkeys_are_written_in_a_fixed_order() {
        assert_eq!(
            system_hotkey_from_keys(&[SystemKey::LeftOption, SystemKey::LeftControl]),
            "LeftControl+LeftOption"
        );
        assert_eq!(
            system_keys_from_hotkey("LeftControl+LeftOption"),
            Some(vec![SystemKey::LeftControl, SystemKey::LeftOption])
        );
        assert_eq!(system_keys_from_hotkey("Command+K"), None);
    }

    #[test]
    fn combinations_need_modifiers_and_one_regular_key() {
        assert!(is_valid_hotkey("RightCommand"));
        assert!(is_valid_hotkey("Command+Shift+K"));
        assert!(!is_valid_hotkey("K"));
        assert!(!is_valid_hotkey("Command+Shift"));
        assert!(!is_valid_hotkey("LeftControl+K"));
        assert!(!is_valid_hotkey(""));
    }

    #[test]
    fn display_names_use_modifier_symbols() {
        if cfg!(target_os = "windows") {
            assert_eq!(
                hotkey_display_name("LeftControl+LeftOption"),
                "Left Ctrl+Left Alt"
            );
            assert_eq!(hotkey_display_name("Command+Shift+K"), "Win+Shift+K");
            assert_eq!(hotkey_display_name("RightCommand"), "Right Win");
        } else {
            assert_eq!(hotkey_display_name("LeftControl+LeftOption"), "Left⌃+Left⌥");
            assert_eq!(hotkey_display_name("Command+Shift+K"), "⌘+⇧+K");
            assert_eq!(hotkey_display_name("RightCommand"), "Right⌘");
        }
    }

    #[test]
    fn fn_alone_cannot_be_held_to_speak() {
        assert!(validate_hold_to_speak_hotkey("Fn").is_some());
        assert!(validate_hands_free_hotkey("Fn").is_none());
        assert!(validate_hold_to_speak_hotkey("RightCommand").is_none());
    }
}
