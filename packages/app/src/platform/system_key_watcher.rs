#[cfg(target_os = "macos")]
mod macos {
use std::collections::BTreeSet;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use block2::RcBlock;
use objc2_app_kit::{NSEvent, NSEventMask, NSEventType};
use objc2_core_graphics::{CGEventSource, CGEventSourceStateID};

use crate::backend::{AppEvent, EventSender, SystemKey};
use crate::platform::main_thread;

static EVENTS: OnceLock<EventSender> = OnceLock::new();
static PRESSED_KEYS: OnceLock<Mutex<BTreeSet<SystemKey>>> = OnceLock::new();
static WATCHER_RUNNING: AtomicBool = AtomicBool::new(false);

// Virtual key codes for the modifier keys we track. These are stable,
// hardware-independent key codes shared by Core Graphics and AppKit.
const KEYCODE_FN: u16 = 0x3F;
const KEYCODE_LEFT_CONTROL: u16 = 0x3B;
const KEYCODE_RIGHT_CONTROL: u16 = 0x3E;
const KEYCODE_LEFT_OPTION: u16 = 0x3A;
const KEYCODE_RIGHT_OPTION: u16 = 0x3D;
const KEYCODE_LEFT_SHIFT: u16 = 0x38;
const KEYCODE_RIGHT_SHIFT: u16 = 0x3C;
const KEYCODE_LEFT_COMMAND: u16 = 0x37;
const KEYCODE_RIGHT_COMMAND: u16 = 0x36;

// NX_DEVICE*KEYMASK and NX_SECONDARYFNMASK from IOKit/hidsystem/IOLLEvent.h.
// Keep the device-dependent bits: the public Command/Control/Option/Shift
// flags each combine both sides of the keyboard.
const SYSTEM_KEY_FLAGS: [(SystemKey, u64); 9] = [
    (SystemKey::Fn, 0x0080_0000),
    (SystemKey::LeftControl, 0x0000_0001),
    (SystemKey::RightControl, 0x0000_2000),
    (SystemKey::LeftOption, 0x0000_0020),
    (SystemKey::RightOption, 0x0000_0040),
    (SystemKey::LeftShift, 0x0000_0002),
    (SystemKey::RightShift, 0x0000_0004),
    (SystemKey::LeftCommand, 0x0000_0008),
    (SystemKey::RightCommand, 0x0000_0010),
];

fn pressed_keys() -> &'static Mutex<BTreeSet<SystemKey>> {
    PRESSED_KEYS.get_or_init(|| Mutex::new(BTreeSet::new()))
}

fn key_from_keycode(keycode: u16) -> Option<SystemKey> {
    match keycode {
        KEYCODE_FN => Some(SystemKey::Fn),
        KEYCODE_LEFT_CONTROL => Some(SystemKey::LeftControl),
        KEYCODE_RIGHT_CONTROL => Some(SystemKey::RightControl),
        KEYCODE_LEFT_OPTION => Some(SystemKey::LeftOption),
        KEYCODE_RIGHT_OPTION => Some(SystemKey::RightOption),
        KEYCODE_LEFT_SHIFT => Some(SystemKey::LeftShift),
        KEYCODE_RIGHT_SHIFT => Some(SystemKey::RightShift),
        KEYCODE_LEFT_COMMAND => Some(SystemKey::LeftCommand),
        KEYCODE_RIGHT_COMMAND => Some(SystemKey::RightCommand),
        _ => None,
    }
}

fn pressed_keys_from_flags(flags: u64) -> BTreeSet<SystemKey> {
    SYSTEM_KEY_FLAGS
        .iter()
        .filter_map(|(key, mask)| (flags & mask != 0).then_some(*key))
        .collect()
}

fn current_pressed_keys() -> BTreeSet<SystemKey> {
    pressed_keys_from_flags(
        CGEventSource::flags_state(CGEventSourceStateID::CombinedSessionState).bits(),
    )
}

fn pressed_keys_for_event(event: &NSEvent) -> BTreeSet<SystemKey> {
    // Read the snapshot attached to this event, not the live keycode table.
    // CGEventSourceKeyState can report right Command as left Command, and
    // polling at delivery time can see later transitions already queued up.
    pressed_keys_from_flags(event.modifierFlags().bits() as u64)
}

/// A flags-changed event normally toggles exactly the key identified by its
/// keycode. Any other difference means AppKit skipped at least one transition
/// (for example across sleep, screen lock, or an agent-app lifecycle change).
fn transition_is_contiguous(
    previous: &BTreeSet<SystemKey>,
    current: &BTreeSet<SystemKey>,
    event_key: SystemKey,
) -> bool {
    let is_down = current.contains(&event_key);
    if previous.contains(&event_key) == is_down {
        return false;
    }

    let mut expected = previous.clone();
    if is_down {
        expected.insert(event_key);
    } else {
        expected.remove(&event_key);
    }

    expected == *current
}

fn emit_system_key_event(event: &NSEvent) {
    let Some(events) = EVENTS.get() else {
        return;
    };

    let Some(key) = key_from_keycode(event.keyCode()) else {
        return;
    };

    // Rebuild the complete state on every event instead of accumulating
    // transitions. The event's side-specific flags also repair stale keys
    // immediately after a missed release.
    let current = pressed_keys_for_event(event);
    let mut pressed = pressed_keys()
        .lock()
        .expect("system key pressed state mutex poisoned");
    let previous = pressed.clone();
    let was_resynchronized = !transition_is_contiguous(&previous, &current, key);

    if was_resynchronized {
        log::warn!(
            target: "hotkey",
            "system_key_state_resynchronized event_key={key:?} previous={previous:?} current={current:?}"
        );
        // Reset the per-hotkey held state before delivering the corrected
        // snapshot. This also recovers when the missed transition was the
        // release of the same key that is being pressed again now.
        events.emit(AppEvent::SystemKeysReleased);
    }

    *pressed = current.clone();
    drop(pressed);

    if current.contains(&key) {
        events.emit(AppEvent::SystemKeyPressed {
            key,
            pressed_keys: current.iter().copied().collect(),
        });
        return;
    }

    events.emit(AppEvent::SystemKeyReleased {
        key,
        pressed_keys: current.iter().copied().collect(),
    });

    if current.is_empty() && !was_resynchronized {
        events.emit(AppEvent::SystemKeysReleased);
    }
}

fn emit_keyboard_key_pressed(event: &NSEvent) {
    let Some(events) = EVENTS.get() else {
        return;
    };

    if event.isARepeat() {
        return;
    }

    let key_code = event.keyCode() as i64;
    events.emit(AppEvent::KeyboardKeyPressed { key_code });
}

fn handle_event(event: &NSEvent) {
    match event.r#type() {
        NSEventType::FlagsChanged => emit_system_key_event(event),
        NSEventType::KeyDown => emit_keyboard_key_pressed(event),
        _ => {}
    }
}

pub fn setup(events: &EventSender) {
    EVENTS.set(events.clone()).ok();

    if WATCHER_RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }

    let initial_keys = current_pressed_keys();
    *pressed_keys()
        .lock()
        .expect("system key pressed state mutex poisoned") = initial_keys.clone();
    log::info!(target: "hotkey", "system_key_watcher_started pressed_keys={initial_keys:?}");

    // NSEvent monitors must be installed on the main thread, where the
    // application run loop dispatches them. Observing `FlagsChanged` (for
    // modifier-only hotkeys) via NSEvent — rather than a Core Graphics event
    // tap — means we no longer require the macOS Input Monitoring permission.
    main_thread::run(|| {
        let mask = NSEventMask::FlagsChanged | NSEventMask::KeyDown;

        // Events delivered to *other* applications — the usual case while
        // dictating into another app.
        let global_block = RcBlock::new(|event: NonNull<NSEvent>| {
            handle_event(unsafe { event.as_ref() });
        });
        let global_monitor =
            NSEvent::addGlobalMonitorForEventsMatchingMask_handler(mask, &global_block);

        // Events delivered to our own windows — e.g. while recording a hotkey
        // in Settings. The handler observes only and passes every event
        // through unchanged.
        let local_block = RcBlock::new(|event: NonNull<NSEvent>| -> *mut NSEvent {
            handle_event(unsafe { event.as_ref() });
            event.as_ptr()
        });
        // SAFETY: the block returns the event pointer it was given, so the
        // event is always forwarded unchanged.
        let local_monitor =
            unsafe { NSEvent::addLocalMonitorForEventsMatchingMask_handler(mask, &local_block) };

        // The monitors live for the entire lifetime of the app; leak the
        // returned tokens so the monitors are never torn down.
        std::mem::forget(global_monitor);
        std::mem::forget(local_monitor);
    });
}

/// Rebuilds the pressed-key state after the app was reopened or resumed,
/// when key transitions may have gone unobserved.
pub fn resynchronize(reason: &str) {
    // Nothing tracks keys until the watcher starts, and starting it reads
    // the current state.
    let Some(events) = EVENTS.get() else {
        return;
    };

    let current = current_pressed_keys();
    let mut pressed = pressed_keys()
        .lock()
        .expect("system key pressed state mutex poisoned");
    let previous = std::mem::replace(&mut *pressed, current.clone());
    drop(pressed);

    log::info!(
        target: "hotkey",
        "system_key_state_lifecycle_resynchronized reason={reason} previous={previous:?} current={current:?}"
    );
    // Lifecycle changes can also strand the interface's per-hotkey held
    // state even when Core Graphics already reports no keys down.
    events.emit(AppEvent::SystemKeysReleased);
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2::rc::Retained;
    use objc2_app_kit::NSEventModifierFlags;
    use objc2_foundation::{NSPoint, ns_string};

    fn keys(keys: &[SystemKey]) -> BTreeSet<SystemKey> {
        keys.iter().copied().collect()
    }

    fn event(keycode: u16, flags: u64) -> Retained<NSEvent> {
        NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
            NSEventType::FlagsChanged,
            NSPoint::new(0.0, 0.0),
            NSEventModifierFlags::from_bits_retain(flags as usize),
            0.0,
            0,
            None,
            ns_string!(""),
            ns_string!(""),
            false,
            keycode,
        )
        .expect("flags-changed event")
    }

    #[test]
    fn right_command_press_and_release_use_the_event_snapshot() {
        // These events are not posted to the OS. The live keycode table
        // cannot describe them, just as it cannot describe a queued event.
        let pressed = event(KEYCODE_RIGHT_COMMAND, 0x0010_0010);
        let released = event(KEYCODE_RIGHT_COMMAND, 0);

        assert_eq!(
            key_from_keycode(pressed.keyCode()),
            Some(SystemKey::RightCommand)
        );
        assert_eq!(
            pressed_keys_for_event(&pressed),
            keys(&[SystemKey::RightCommand])
        );
        assert_eq!(pressed_keys_for_event(&released), keys(&[]));
        // Constructing a later release must not alter the earlier press.
        assert_eq!(
            pressed_keys_for_event(&pressed),
            keys(&[SystemKey::RightCommand])
        );
    }

    #[test]
    fn releasing_right_command_preserves_a_held_left_command() {
        let both = pressed_keys_for_event(&event(KEYCODE_RIGHT_COMMAND, 0x0010_0018));
        let left = pressed_keys_for_event(&event(KEYCODE_RIGHT_COMMAND, 0x0010_0008));

        assert_eq!(
            both,
            keys(&[SystemKey::LeftCommand, SystemKey::RightCommand])
        );
        assert_eq!(left, keys(&[SystemKey::LeftCommand]));
        assert!(transition_is_contiguous(
            &both,
            &left,
            SystemKey::RightCommand
        ));
    }

    #[test]
    fn flags_distinguish_every_supported_modifier() {
        for (flags, key) in [
            (0x0080_0000, SystemKey::Fn),
            (0x0004_0001, SystemKey::LeftControl),
            (0x0004_2000, SystemKey::RightControl),
            (0x0008_0020, SystemKey::LeftOption),
            (0x0008_0040, SystemKey::RightOption),
            (0x0002_0002, SystemKey::LeftShift),
            (0x0002_0004, SystemKey::RightShift),
            (0x0010_0008, SystemKey::LeftCommand),
            (0x0010_0010, SystemKey::RightCommand),
        ] {
            assert_eq!(pressed_keys_from_flags(flags), keys(&[key]));
        }
    }

    #[test]
    fn queued_chord_events_preserve_their_own_modifier_state() {
        let control = event(KEYCODE_LEFT_CONTROL, 0x0004_0001);
        let option = event(KEYCODE_LEFT_OPTION, 0x000c_0021);
        let shift = event(KEYCODE_LEFT_SHIFT, 0x000e_0023);
        let command = event(KEYCODE_LEFT_COMMAND, 0x001e_002b);

        let mut previous = keys(&[]);
        for event in [control, option, shift, command] {
            let current = pressed_keys_for_event(&event);
            let key = key_from_keycode(event.keyCode()).unwrap();
            assert!(transition_is_contiguous(&previous, &current, key));
            previous = current;
        }
        assert_eq!(
            previous,
            keys(&[
                SystemKey::LeftControl,
                SystemKey::LeftOption,
                SystemKey::LeftShift,
                SystemKey::LeftCommand,
            ])
        );
    }

    #[test]
    fn event_snapshot_removes_a_stale_modifier_before_right_command() {
        let current = pressed_keys_for_event(&event(KEYCODE_RIGHT_COMMAND, 0x0010_0010));
        assert_eq!(current, keys(&[SystemKey::RightCommand]));
        assert!(!transition_is_contiguous(
            &keys(&[SystemKey::Fn]),
            &current,
            SystemKey::RightCommand,
        ));
    }

    #[test]
    fn unrelated_flags_do_not_create_a_modifier_hotkey() {
        // Caps Lock, numeric pad, help and event-coalescing flags.
        assert_eq!(pressed_keys_from_flags(0x0061_0100), keys(&[]));
    }

    #[test]
    fn accepts_a_normal_press_and_release_sequence() {
        assert!(transition_is_contiguous(
            &keys(&[]),
            &keys(&[SystemKey::LeftControl]),
            SystemKey::LeftControl,
        ));
        assert!(transition_is_contiguous(
            &keys(&[SystemKey::LeftControl]),
            &keys(&[]),
            SystemKey::LeftControl,
        ));
    }

    #[test]
    fn detects_a_missed_release_before_the_same_key_is_pressed_again() {
        assert!(!transition_is_contiguous(
            &keys(&[SystemKey::LeftControl]),
            &keys(&[SystemKey::LeftControl]),
            SystemKey::LeftControl,
        ));
    }

    #[test]
    fn detects_an_unrelated_stale_modifier() {
        assert!(!transition_is_contiguous(
            &keys(&[SystemKey::Fn]),
            &keys(&[SystemKey::LeftControl]),
            SystemKey::LeftControl,
        ));
    }
}
}

#[cfg(target_os = "macos")]
pub use macos::{resynchronize, setup};

#[cfg(target_os = "windows")]
mod windows_impl {
    use std::collections::{BTreeMap, BTreeSet, HashSet};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_PACKET, VK_RCONTROL,
        VK_RMENU, VK_RSHIFT, VK_RWIN,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, DispatchMessageW, GetMessageW, HC_ACTION, KBDLLHOOKSTRUCT, MSG,
        SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_KEYDOWN,
        WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
    };

    use crate::backend::{AppEvent, EventSender, SystemKey};

    static EVENTS: OnceLock<EventSender> = OnceLock::new();
    static PRESSED_KEYS: OnceLock<Mutex<BTreeMap<SystemKey, Instant>>> = OnceLock::new();
    static PRESSED_REGULAR_KEYS: OnceLock<Mutex<HashSet<u32>>> = OnceLock::new();
    static WATCHER_RUNNING: AtomicBool = AtomicBool::new(false);

    /// Grace window before trusting `GetAsyncKeyState` to discard another
    /// tracked modifier as stale, avoiding races on simultaneous chords.
    const STALE_KEY_GRACE: Duration = Duration::from_millis(200);

    const MODIFIER_VKS: [(SystemKey, u32); 8] = [
        (SystemKey::LeftControl, VK_LCONTROL.0 as u32),
        (SystemKey::RightControl, VK_RCONTROL.0 as u32),
        (SystemKey::LeftOption, VK_LMENU.0 as u32),
        (SystemKey::RightOption, VK_RMENU.0 as u32),
        (SystemKey::LeftShift, VK_LSHIFT.0 as u32),
        (SystemKey::RightShift, VK_RSHIFT.0 as u32),
        (SystemKey::LeftCommand, VK_LWIN.0 as u32),
        (SystemKey::RightCommand, VK_RWIN.0 as u32),
    ];

    fn pressed_keys() -> &'static Mutex<BTreeMap<SystemKey, Instant>> {
        PRESSED_KEYS.get_or_init(|| Mutex::new(BTreeMap::new()))
    }

    fn pressed_regular_keys() -> &'static Mutex<HashSet<u32>> {
        PRESSED_REGULAR_KEYS.get_or_init(|| Mutex::new(HashSet::new()))
    }

    fn key_from_vk(vk: u32) -> Option<SystemKey> {
        MODIFIER_VKS
            .iter()
            .find(|(_, code)| *code == vk)
            .map(|(key, _)| *key)
    }

    fn vk_from_key(key: SystemKey) -> Option<u32> {
        MODIFIER_VKS
            .iter()
            .find(|(candidate, _)| *candidate == key)
            .map(|(_, code)| *code)
    }

    fn is_vk_down(vk: u32) -> bool {
        unsafe { GetAsyncKeyState(vk as i32) < 0 }
    }

    fn current_pressed_keys() -> BTreeSet<SystemKey> {
        MODIFIER_VKS
            .iter()
            .filter_map(|(key, vk)| is_vk_down(*vk).then_some(*key))
            .collect()
    }

    fn prune_stale_other_keys(
        pressed: &mut BTreeMap<SystemKey, Instant>,
        event_key: SystemKey,
        now: Instant,
    ) -> bool {
        let mut removed = false;
        pressed.retain(|&key, &mut pressed_at| {
            if key == event_key {
                return true;
            }
            if now.saturating_duration_since(pressed_at) >= STALE_KEY_GRACE
                && vk_from_key(key).is_some_and(|vk| !is_vk_down(vk))
            {
                removed = true;
                return false;
            }
            true
        });
        removed
    }

    fn handle_modifier_event(key: SystemKey, is_down: bool) {
        let Some(events) = EVENTS.get() else {
            return;
        };

        let now = Instant::now();
        let mut pressed = pressed_keys()
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let previous: Vec<SystemKey> = pressed.keys().copied().collect();
        let stale_pruned = prune_stale_other_keys(&mut pressed, key, now);

        if is_down {
            if pressed.contains_key(&key) {
                if !stale_pruned {
                    // Key auto-repeat while modifier is held.
                    return;
                }
            } else {
                pressed.insert(key, now);
            }

            let current: Vec<SystemKey> = pressed.keys().copied().collect();
            drop(pressed);

            if stale_pruned {
                log::warn!(
                    target: "hotkey",
                    "system_key_state_resynchronized event_key={key:?} previous={previous:?} current={current:?}"
                );
                events.emit(AppEvent::SystemKeysReleased);
            }
            events.emit(AppEvent::SystemKeyPressed {
                key,
                pressed_keys: current,
            });
            return;
        }

        let was_present = pressed.remove(&key).is_some();
        let current: Vec<SystemKey> = pressed.keys().copied().collect();
        drop(pressed);

        let was_resynchronized = stale_pruned || !was_present;
        if was_resynchronized {
            log::warn!(
                target: "hotkey",
                "system_key_state_resynchronized event_key={key:?} previous={previous:?} current={current:?}"
            );
            events.emit(AppEvent::SystemKeysReleased);
        }

        events.emit(AppEvent::SystemKeyReleased {
            key,
            pressed_keys: current.clone(),
        });

        if current.is_empty() && !was_resynchronized {
            events.emit(AppEvent::SystemKeysReleased);
        }
    }

    fn handle_regular_key_event(vk: u32, is_down: bool) {
        let Some(events) = EVENTS.get() else {
            return;
        };

        let mut regular = pressed_regular_keys()
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if is_down {
            if regular.insert(vk) {
                drop(regular);
                events.emit(AppEvent::KeyboardKeyPressed {
                    key_code: i64::from(vk),
                });
            }
        } else {
            regular.remove(&vk);
        }
    }

    unsafe extern "system" fn low_level_keyboard_proc(
        code: i32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if code == HC_ACTION as i32 && lparam.0 != 0 {
            let kb = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
            // Ignore our own synthesized dictation typing and Unicode packets.
            if kb.dwExtraInfo != crate::backend::native::text::VOXFUSION_INPUT_MARKER
                && kb.vkCode != VK_PACKET.0 as u32
            {
                let msg = wparam.0 as u32;
                let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
                let is_up = msg == WM_KEYUP || msg == WM_SYSKEYUP;
                if is_down || is_up {
                    if let Some(key) = key_from_vk(kb.vkCode) {
                        handle_modifier_event(key, is_down);
                    } else {
                        handle_regular_key_event(kb.vkCode, is_down);
                    }
                }
            }
        }
        unsafe { CallNextHookEx(None, code, wparam, lparam) }
    }

    pub fn setup(events: &EventSender) {
        EVENTS.set(events.clone()).ok();

        if WATCHER_RUNNING.swap(true, Ordering::SeqCst) {
            return;
        }

        let now = Instant::now();
        let initial_keys = current_pressed_keys();
        {
            let mut pressed = pressed_keys()
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            pressed.clear();
            for &key in &initial_keys {
                pressed.insert(key, now);
            }
        }
        log::info!(target: "hotkey", "system_key_watcher_started pressed_keys={initial_keys:?}");

        let spawned = std::thread::Builder::new()
            .name("system-key-watcher".into())
            .spawn(|| {
                let hook = unsafe {
                    SetWindowsHookExW(WH_KEYBOARD_LL, Some(low_level_keyboard_proc), None, 0)
                };
                let hook = match hook {
                    Ok(hook) => hook,
                    Err(err) => {
                        log::error!(target: "hotkey", "system_key_watcher_hook_failed error={err}");
                        crate::analytics::capture_error(
                            "system_key_watcher_hook_failed",
                            &err.to_string(),
                            &[],
                        );
                        WATCHER_RUNNING.store(false, Ordering::SeqCst);
                        return;
                    }
                };

                let mut msg = MSG::default();
                while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
                    unsafe {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }

                unsafe {
                    let _ = UnhookWindowsHookEx(hook);
                }
                WATCHER_RUNNING.store(false, Ordering::SeqCst);
            });

        if let Err(err) = spawned {
            log::error!(target: "hotkey", "system_key_watcher_spawn_failed error={err}");
            crate::analytics::capture_error(
                "system_key_watcher_spawn_failed",
                &err.to_string(),
                &[],
            );
            WATCHER_RUNNING.store(false, Ordering::SeqCst);
        }
    }

    pub fn resynchronize(reason: &str) {
        let Some(events) = EVENTS.get() else {
            return;
        };

        let now = Instant::now();
        let current = current_pressed_keys();
        let previous: BTreeSet<SystemKey> = {
            let mut pressed = pressed_keys()
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            let prev = pressed.keys().copied().collect();
            pressed.clear();
            for &key in &current {
                pressed.insert(key, now);
            }
            prev
        };
        if let Ok(mut regular) = pressed_regular_keys().lock() {
            regular.clear();
        }

        log::info!(
            target: "hotkey",
            "system_key_state_lifecycle_resynchronized reason={reason} previous={previous:?} current={current:?}"
        );
        events.emit(AppEvent::SystemKeysReleased);
    }
}

#[cfg(target_os = "windows")]
pub use windows_impl::{resynchronize, setup};
