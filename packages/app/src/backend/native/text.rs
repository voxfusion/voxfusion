//! Inserts transcribed text into the focused application.
//!
//! On macOS, uses `NSPasteboard` + synthesized `Cmd+V` from a private event
//! source: O(1) latency (~5–18 ms even for 500 words), no main-thread typing
//! freeze, no `\u{200B}` newline workaround, and safe bracketed paste in
//! terminals (so dictated newlines never execute commands). The user's previous
//! clipboard is restored asynchronously once the target app has read the paste,
//! guarded by `changeCount` and a monotonic paste generation so newer copies or
//! rapid back-to-back dictations are never clobbered.

#[cfg(not(target_os = "windows"))]
use enigo::{Enigo, Keyboard, Settings};

#[cfg(not(target_os = "windows"))]
use crate::platform::main_thread;

/// `dwExtraInfo` tag placed on keyboard events synthesized by [`type_text`] on
/// Windows so the low-level key watcher can ignore our own typed output.
#[cfg(target_os = "windows")]
pub(crate) const VOXFUSION_INPUT_MARKER: usize = 0x564F_5846;

/// Types or pastes `text` into the focused app, which macOS only lets through
/// with the Accessibility permission.
#[cfg(not(target_os = "windows"))]
pub fn type_text(text: &str) -> Result<(), String> {
    if text.is_empty() {
        return Ok(());
    }

    #[cfg(target_os = "macos")]
    {
        if !super::permissions::check_accessibility() {
            return Err("Accessibility permission is required to insert text.".to_string());
        }
        if macos::is_secure_event_input_enabled() {
            log::warn!(target: "voice", "text_insert_blocked reason=secure_event_input");
            return Err("Cannot insert text while Secure Keyboard Entry is active.".to_string());
        }
        match macos::paste_text(text) {
            Ok(()) => return Ok(()),
            Err(err) => {
                log::warn!(target: "voice", "fast_paste_fallback error={err}");
            }
        }
    }

    type_via_enigo(text)
}

#[cfg(not(target_os = "windows"))]
fn type_via_enigo(text: &str) -> Result<(), String> {
    // On the main thread: enigo's macOS backend looks keys up through Text
    // Input Sources, which abort the process on any other thread.
    main_thread::run(|| {
        let mut enigo = Enigo::new(&Settings::default()).map_err(|e| e.to_string())?;
        enigo.text(text).map_err(|e| e.to_string())?;
        Ok(())
    })
}

/// Types `text` into the focused Windows application via `SendInput`.
///
/// Uses `KEYEVENTF_UNICODE` by default (immune to Caps Lock, dead keys, and
/// per-window keyboard layouts). Classic Windows console windows
/// (`ConsoleWindowClass`, including PowerShell's `PSReadLine` and `cmd.exe`)
/// ignore `KEYEVENTF_UNICODE` events with `wVk == 0`, so characters targeted
/// at a console window are posted as `WM_CHAR` UTF-16 code units, which
/// `conhost` translates directly into console Unicode input events for ASCII,
/// AltGr, and non-ASCII text alike.
#[cfg(target_os = "windows")]
pub fn type_text(text: &str) -> Result<(), String> {
    use std::time::Duration;
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP,
        KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC, MapVirtualKeyW, SendInput, VIRTUAL_KEY, VK_RETURN,
        VK_TAB,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetClassNameW, GetForegroundWindow, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_CHAR,
        WM_KEYDOWN, WM_KEYUP,
    };

    if text.is_empty() {
        return Ok(());
    }

    const MAX_INPUTS_PER_BATCH: usize = 64;

    let fg = unsafe { GetForegroundWindow() };
    if !fg.0.is_null() && foreground_is_elevated_above_self(fg) {
        return Err(
            "Cannot type into an elevated Administrator window (blocked by Windows UIPI)".to_string(),
        );
    }

    // Detect classic conhost (`ConsoleWindowClass`), where PSReadLine discards
    // `KEYEVENTF_UNICODE` (`wVk == 0`) packets.
    let console_hwnd = unsafe {
        if !fg.0.is_null() {
            let mut cls = [0u16; 64];
            let len = GetClassNameW(fg, &mut cls);
            let name = String::from_utf16_lossy(&cls[..len as usize]);
            (name == "ConsoleWindowClass").then_some(fg)
        } else {
            None
        }
    };

    let make_vk = |vk: VIRTUAL_KEY, flags: KEYBD_EVENT_FLAGS| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: VOXFUSION_INPUT_MARKER,
            },
        },
    };

    let make_unicode = |unit: u16, key_up: bool| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: unit,
                dwFlags: if key_up {
                    KEYEVENTF_UNICODE | KEYEVENTF_KEYUP
                } else {
                    KEYEVENTF_UNICODE
                },
                time: 0,
                dwExtraInfo: VOXFUSION_INPUT_MARKER,
            },
        },
    };

    let flush = |batch: &mut Vec<INPUT>| -> Result<(), String> {
        if batch.is_empty() {
            return Ok(());
        }
        let sent = unsafe { SendInput(batch, std::mem::size_of::<INPUT>() as i32) };
        let expected = batch.len() as u32;
        batch.clear();
        if sent != expected {
            let err = std::io::Error::last_os_error();
            return Err(format!(
                "SendInput delivered {sent}/{expected} events (target window may be elevated / blocked by UIPI): {err}"
            ));
        }
        Ok(())
    };

    // Send console input synchronously via `SendMessageTimeoutW` so every
    // character and Enter/Tab separator is processed in strict call order
    // directly by conhost's window procedure without `PostMessageW` /
    // `TranslateMessage` queue reordering. Sending `WM_KEYDOWN` + `WM_CHAR` +
    // `WM_KEYUP` satisfies both PowerShell's PSReadLine and `cmd.exe`.
    const CONSOLE_SEND_TIMEOUT_MS: u32 = 500;
    let send_console_msg = |hwnd: windows::Win32::Foundation::HWND,
                            msg: u32,
                            wparam: WPARAM,
                            lparam: LPARAM|
     -> Result<(), String> {
        let ok = unsafe {
            SendMessageTimeoutW(
                hwnd,
                msg,
                wparam,
                lparam,
                SMTO_ABORTIFHUNG,
                CONSOLE_SEND_TIMEOUT_MS,
                None,
            )
        };
        if ok.0 == 0 {
            let err = std::io::Error::last_os_error();
            return Err(format!("Failed to send console input message: {err}"));
        }
        Ok(())
    };
    let send_console_vk =
        |hwnd: windows::Win32::Foundation::HWND, vk: VIRTUAL_KEY, ch: char| -> Result<(), String> {
            let scan = unsafe { MapVirtualKeyW(u32::from(vk.0), MAPVK_VK_TO_VSC) } as usize;
            let down_lparam = LPARAM((1usize | (scan << 16)) as isize);
            let up_lparam =
                LPARAM((1usize | (scan << 16) | (1usize << 30) | (1usize << 31)) as isize);
            send_console_msg(hwnd, WM_KEYDOWN, WPARAM(usize::from(vk.0)), down_lparam)?;
            send_console_msg(hwnd, WM_CHAR, WPARAM(ch as usize), down_lparam)?;
            send_console_msg(hwnd, WM_KEYUP, WPARAM(usize::from(vk.0)), up_lparam)?;
            Ok(())
        };

    let mut batch: Vec<INPUT> = Vec::with_capacity(MAX_INPUTS_PER_BATCH);
    let mut utf16 = [0u16; 2];
    let mut prev_console_unit: Option<u16> = None;

    for ch in text.chars() {
        match ch {
            '\0' => return Err("The text contained a NUL byte".to_string()),
            '\r' => continue,
            '\n' => {
                if let Some(hwnd) = console_hwnd {
                    send_console_vk(hwnd, VK_RETURN, '\r')?;
                    prev_console_unit = None;
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                flush(&mut batch)?;
                batch.push(make_vk(VK_RETURN, KEYBD_EVENT_FLAGS(0)));
                batch.push(make_vk(VK_RETURN, KEYEVENTF_KEYUP));
                flush(&mut batch)?;
                std::thread::sleep(Duration::from_millis(2));
                continue;
            }
            '\t' => {
                if let Some(hwnd) = console_hwnd {
                    send_console_vk(hwnd, VK_TAB, '\t')?;
                    prev_console_unit = None;
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                flush(&mut batch)?;
                batch.push(make_vk(VK_TAB, KEYBD_EVENT_FLAGS(0)));
                batch.push(make_vk(VK_TAB, KEYEVENTF_KEYUP));
                flush(&mut batch)?;
                std::thread::sleep(Duration::from_millis(2));
                continue;
            }
            _ => {}
        }

        let units = ch.encode_utf16(&mut utf16);

        if let Some(hwnd) = console_hwnd {
            for &unit in units.iter() {
                // Classic conhost + PSReadLine miscount coalesced consecutive
                // identical WM_CHAR records if the previous record is still
                // unread in the console input buffer; give the reader a moment
                // to drain before sending an identical consecutive code unit.
                if prev_console_unit == Some(unit) {
                    std::thread::sleep(Duration::from_millis(10));
                }
                send_console_msg(hwnd, WM_CHAR, WPARAM(unit as usize), LPARAM(1))?;
                prev_console_unit = Some(unit);
                std::thread::sleep(Duration::from_millis(2));
            }
            continue;
        }

        if batch.len() + units.len() * 2 > MAX_INPUTS_PER_BATCH {
            flush(&mut batch)?;
            std::thread::sleep(Duration::from_millis(2));
        }

        for &unit in units.iter() {
            batch.push(make_unicode(unit, false));
            batch.push(make_unicode(unit, true));
        }
    }

    flush(&mut batch)
}

/// Checks whether the foreground window belongs to a process running at a
/// higher integrity level than VoxFusion. On Windows, UIPI causes `SendInput`
/// to silently drop events targeted at an elevated window while still returning
/// the full event count.
#[cfg(target_os = "windows")]
fn foreground_is_elevated_above_self(fg: windows::Win32::Foundation::HWND) -> bool {
    use windows::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, HANDLE};
    use windows::Win32::Security::{
        GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_MANDATORY_LABEL,
        TOKEN_QUERY, TokenIntegrityLevel,
    };
    use windows::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;

    const HIGH_INTEGRITY_RID: u32 = 0x3000;

    unsafe fn token_integrity_rid(token: HANDLE) -> Option<u32> {
        let mut needed: u32 = 0;
        let _ = unsafe { GetTokenInformation(token, TokenIntegrityLevel, None, 0, &mut needed) };
        if needed == 0 {
            return None;
        }
        let mut buf = vec![0u8; needed as usize];
        unsafe {
            GetTokenInformation(
                token,
                TokenIntegrityLevel,
                Some(buf.as_mut_ptr().cast()),
                needed,
                &mut needed,
            )
            .ok()?;
            let label = &*(buf.as_ptr() as *const TOKEN_MANDATORY_LABEL);
            let sid = label.Label.Sid;
            let count = *GetSidSubAuthorityCount(sid);
            if count == 0 {
                return None;
            }
            Some(*GetSidSubAuthority(sid, (count - 1) as u32))
        }
    }

    let mut fg_pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(fg, Some(&mut fg_pid));
    }
    if fg_pid == 0 || fg_pid == std::process::id() {
        return false;
    }

    let mut self_token = HANDLE::default();
    let self_rid = unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut self_token).is_err() {
            return false;
        }
        let rid = token_integrity_rid(self_token);
        let _ = CloseHandle(self_token);
        rid
    };
    let Some(self_rid) = self_rid else {
        return false;
    };
    if self_rid >= HIGH_INTEGRITY_RID {
        return false;
    }

    let proc = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, fg_pid) } {
        Ok(handle) => handle,
        Err(err) => {
            return err.code() == ERROR_ACCESS_DENIED.to_hresult();
        }
    };

    let mut target_token = HANDLE::default();
    let blocked = match unsafe { OpenProcessToken(proc, TOKEN_QUERY, &mut target_token) } {
        Ok(()) => {
            let target_rid = unsafe { token_integrity_rid(target_token) };
            unsafe {
                let _ = CloseHandle(target_token);
            }
            target_rid.is_some_and(|rid| rid > self_rid)
        }
        Err(err) => err.code() == ERROR_ACCESS_DENIED.to_hresult(),
    };
    unsafe {
        let _ = CloseHandle(proc);
    }
    blocked
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{LazyLock, Mutex};
    use std::time::Duration;

    use core_foundation_sys::base::CFRelease;
    use core_foundation_sys::data::{CFDataGetBytePtr, CFDataRef};
    use core_foundation_sys::string::CFStringRef;
    use objc2::rc::Retained;
    use objc2::runtime::ProtocolObject;
    use objc2_app_kit::{
        NSPasteboard, NSPasteboardContentsOptions, NSPasteboardItem, NSPasteboardTypeString,
        NSPasteboardWriting, NSWorkspace,
    };
    use objc2_foundation::{NSArray, NSData, NSString};

    use crate::platform::main_thread;

    /// Fallback ANSI virtual key code for 'V' on QWERTY and non-Latin layouts
    /// (on macOS, Command shortcuts follow the physical/ANSI layout when a
    /// Cyrillic/CJK input source is active).
    const VK_ANSI_V: u16 = 9;

    /// Default wait before restoring the user's previous clipboard so slow
    /// Electron/WebKit targets finish reading the pasted string.
    const DEFAULT_RESTORE_DELAY: Duration = Duration::from_millis(220);

    /// Longer wait for remote desktop and VM viewers that sync the clipboard
    /// asynchronously to a guest OS.
    const REMOTE_RESTORE_DELAY: Duration = Duration::from_millis(1000);

    /// Maximum total bytes of existing clipboard payload to snapshot and
    /// restore. Larger items (e.g. uncompressed screenshots) are left untouched
    /// rather than stalling dictation.
    const MAX_SNAPSHOT_BYTES: usize = 10 * 1024 * 1024;

    /// Clipboard types that trigger expensive lazy/promised data generation
    /// (such as Finder file promises or large file drags). When any item on the
    /// clipboard advertises one of these, skip snapshot/restore.
    const LAZY_OR_FILE_TYPES: &[&str] = &[
        "com.apple.pasteboard.promised-file-content-type",
        "com.apple.pasteboard.promised-file-url",
        "NSFilesPromisePboardType",
        "public.file-url",
        "NSFilenamesPboardType",
        "CorePasteboardFlavorType 0x6675726C",
    ];

    /// Remote desktop & VM bundle prefixes that need a longer clipboard restore
    /// window so the guest receives the paste before the host restores.
    const REMOTE_BUNDLE_PREFIXES: &[&str] = &[
        "com.parallels.",
        "com.vmware.",
        "com.citrix.",
        "com.microsoft.rdc",
        "com.p5sys.jump.",
        "com.google.Chrome.app.",
        "com.teamviewer.",
        "com.philandro.anydesk",
        "com.realvnc.",
        "com.apple.ScreenSharing",
        "com.utmapp.UTM",
    ];

    /// Monotonic counter incremented on every paste so an earlier paste's
    /// delayed clipboard restore never clobbers a newer dictation.
    static PASTE_GENERATION: AtomicU64 = AtomicU64::new(0);

    /// Original user clipboard awaiting delayed restoration (`expected_change_count`,
    /// `saved`). Carrying this forward ensures back-to-back dictations within
    /// the restore window never snapshot VoxFusion's own first dictation and
    /// lose the user's original clipboard.
    static PENDING_RESTORE: LazyLock<Mutex<Option<(isize, SavedClipboard)>>> =
        LazyLock::new(|| Mutex::new(None));

    type CGEventSourceRef = *mut c_void;
    type CGEventRef = *mut c_void;
    type TISInputSourceRef = *const c_void;

    const CG_EVENT_SOURCE_STATE_PRIVATE: i32 = -1;
    const CG_HID_EVENT_TAP: u32 = 0;
    const CG_EVENT_FLAG_MASK_COMMAND: u64 = 0x0010_0000;

    const UC_KEY_ACTION_DISPLAY: u16 = 3;
    const UC_KEY_TRANSLATE_NO_DEAD_KEYS_BIT: u32 = 0;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventSourceCreate(state_id: i32) -> CGEventSourceRef;
        fn CGEventCreateKeyboardEvent(
            source: CGEventSourceRef,
            virtual_key: u16,
            key_down: bool,
        ) -> CGEventRef;
        fn CGEventSetFlags(event: CGEventRef, flags: u64);
        fn CGEventPost(tap: u32, event: CGEventRef);
    }

    #[link(name = "Carbon", kind = "framework")]
    unsafe extern "C" {
        fn IsSecureEventInputEnabled() -> u8;
        fn TISCopyCurrentKeyboardLayoutInputSource() -> TISInputSourceRef;
        static kTISPropertyUnicodeKeyLayoutData: CFStringRef;
        fn TISGetInputSourceProperty(
            input_source: TISInputSourceRef,
            property_key: CFStringRef,
        ) -> *const c_void;
        fn LMGetKbdType() -> u8;
        fn UCKeyTranslate(
            key_layout_ptr: *const c_void,
            virtual_key_code: u16,
            key_action: u16,
            modifier_key_state: u32,
            keyboard_type: u32,
            key_translate_options: u32,
            dead_key_state: *mut u32,
            max_string_length: usize,
            actual_string_length: *mut usize,
            unicode_string: *mut u16,
        ) -> i32;
    }

    pub fn is_secure_event_input_enabled() -> bool {
        unsafe { IsSecureEventInputEnabled() != 0 }
    }

    struct SavedClipboard {
        items: Vec<Vec<(String, Vec<u8>)>>,
    }

    /// Snapshots existing pasteboard items unless lazy/file promises, unreadable
    /// formats, or very large payloads are present. A truly empty clipboard
    /// returns `Some(SavedClipboard { items: vec![] })`; `None` means the
    /// clipboard could not be completely captured, so the caller must fall back
    /// to typing without modifying the pasteboard.
    fn snapshot_pasteboard(pb: &NSPasteboard) -> Option<SavedClipboard> {
        let items = match pb.pasteboardItems() {
            Some(items) => items,
            None => {
                // AppKit returns `nil` on retrieval failure; only treat as empty
                // if `types()` explicitly confirms zero types on the pasteboard.
                return pb
                    .types()
                    .is_some_and(|types| types.is_empty())
                    .then_some(SavedClipboard { items: Vec::new() });
            }
        };
        let mut saved_items = Vec::with_capacity(items.len());
        let mut total_bytes: usize = 0;

        for item in items.iter() {
            let types = item.types();
            for ty in types.iter() {
                let ty_str = ty.to_string();
                if LAZY_OR_FILE_TYPES.iter().any(|lazy| *lazy == ty_str) {
                    return None;
                }
            }
            let mut entries = Vec::with_capacity(types.len());
            for ty in types.iter() {
                let ty_str = ty.to_string();
                // Abort on any advertised format whose bytes cannot be read so
                // we never overwrite clipboard contents we cannot fully restore.
                let data = item.dataForType(&ty)?;
                let bytes = data.to_vec();
                total_bytes = total_bytes.saturating_add(bytes.len());
                if total_bytes > MAX_SNAPSHOT_BYTES {
                    return None;
                }
                entries.push((ty_str, bytes));
            }
            if !entries.is_empty() {
                saved_items.push(entries);
            }
        }

        Some(SavedClipboard { items: saved_items })
    }

    fn restore_pasteboard(pb: &NSPasteboard, saved: SavedClipboard) {
        pb.prepareForNewContentsWithOptions(NSPasteboardContentsOptions::CurrentHostOnly);
        if saved.items.is_empty() {
            return;
        }
        let mut objects: Vec<Retained<ProtocolObject<dyn NSPasteboardWriting>>> =
            Vec::with_capacity(saved.items.len());
        for entries in saved.items {
            let item = NSPasteboardItem::new();
            let mut wrote_any = false;
            for (ty_str, bytes) in entries {
                let ty = NSString::from_str(&ty_str);
                let data = NSData::with_bytes(&bytes);
                if item.setData_forType(&data, &ty) {
                    wrote_any = true;
                }
            }
            if wrote_any {
                objects.push(ProtocolObject::from_retained(item));
            }
        }
        if !objects.is_empty() {
            let array = NSArray::from_retained_slice(&objects);
            pb.writeObjects(&array);
        }
    }

    /// Resolves the physical keycode for `'v'` in the active keyboard layout
    /// (e.g. 9 on QWERTY/Colemak, 47 on Dvorak). Must run on the main thread
    /// because TIS APIs require it.
    fn resolve_v_keycode_on_main() -> u16 {
        unsafe {
            let source = TISCopyCurrentKeyboardLayoutInputSource();
            if source.is_null() {
                return VK_ANSI_V;
            }
            let layout_data =
                TISGetInputSourceProperty(source, kTISPropertyUnicodeKeyLayoutData) as CFDataRef;
            if layout_data.is_null() {
                CFRelease(source);
                return VK_ANSI_V;
            }
            let layout_ptr = CFDataGetBytePtr(layout_data).cast::<c_void>();
            if layout_ptr.is_null() {
                CFRelease(source);
                return VK_ANSI_V;
            }
            let kbd_type = LMGetKbdType() as u32;
            let mut found = None;
            for keycode in 0u16..128 {
                let mut dead_key_state: u32 = 0;
                let mut actual_len: usize = 0;
                let mut chars = [0u16; 4];
                let status = UCKeyTranslate(
                    layout_ptr,
                    keycode,
                    UC_KEY_ACTION_DISPLAY,
                    0,
                    kbd_type,
                    1u32 << UC_KEY_TRANSLATE_NO_DEAD_KEYS_BIT,
                    &mut dead_key_state,
                    chars.len(),
                    &mut actual_len,
                    chars.as_mut_ptr(),
                );
                if status == 0 && actual_len == 1 && (chars[0] == b'v' as u16 || chars[0] == b'V' as u16)
                {
                    found = Some(keycode);
                    break;
                }
            }
            CFRelease(source);
            found.unwrap_or(VK_ANSI_V)
        }
    }

    fn restore_delay_for_bundle(bundle_id: Option<&str>) -> Duration {
        match bundle_id {
            Some(id)
                if REMOTE_BUNDLE_PREFIXES
                    .iter()
                    .any(|prefix| id.starts_with(prefix)) =>
            {
                REMOTE_RESTORE_DELAY
            }
            _ => DEFAULT_RESTORE_DELAY,
        }
    }

    fn post_cmd_v(keycode: u16) -> Result<(), String> {
        unsafe {
            let source = CGEventSourceCreate(CG_EVENT_SOURCE_STATE_PRIVATE);
            if source.is_null() {
                return Err("Failed to create private CGEventSource".to_string());
            }
            let down = CGEventCreateKeyboardEvent(source, keycode, true);
            let up = CGEventCreateKeyboardEvent(source, keycode, false);
            if down.is_null() || up.is_null() {
                if !down.is_null() {
                    CFRelease(down);
                }
                if !up.is_null() {
                    CFRelease(up);
                }
                CFRelease(source);
                return Err("Failed to create Cmd+V keyboard events".to_string());
            }

            CGEventSetFlags(down, CG_EVENT_FLAG_MASK_COMMAND);
            CGEventSetFlags(up, CG_EVENT_FLAG_MASK_COMMAND);
            CGEventPost(CG_HID_EVENT_TAP, down);
            std::thread::sleep(Duration::from_millis(2));
            CGEventPost(CG_HID_EVENT_TAP, up);

            CFRelease(down);
            CFRelease(up);
            CFRelease(source);
        }
        Ok(())
    }

    pub fn paste_text(text: &str) -> Result<(), String> {
        let generation = PASTE_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;

        let (expected_change_count, v_keycode, restore_delay) = main_thread::run(|| {
            let pb = NSPasteboard::generalPasteboard();
            let current_change_count = pb.changeCount();

            // If an earlier VoxFusion paste is still waiting to restore and the
            // user has not touched the clipboard since, carry forward their
            // original snapshot instead of snapshotting our own previous text.
            let carried = {
                let mut pending = PENDING_RESTORE.lock().unwrap_or_else(|e| e.into_inner());
                match pending.take() {
                    Some((pending_count, saved)) if pending_count == current_change_count => {
                        Some(saved)
                    }
                    _ => None,
                }
            };

            let saved = match carried {
                Some(saved) => saved,
                None => snapshot_pasteboard(&pb).ok_or_else(|| {
                    "Clipboard holds file promises or large items; falling back to typing"
                        .to_string()
                })?,
            };

            // `CurrentHostOnly` keeps Universal Clipboard from syncing dictated
            // text to nearby Apple devices.
            pb.prepareForNewContentsWithOptions(NSPasteboardContentsOptions::CurrentHostOnly);
            let ns_text = NSString::from_str(text);
            let ok = unsafe { pb.setString_forType(&ns_text, NSPasteboardTypeString) };
            if !ok {
                restore_pasteboard(&pb, saved);
                return Err("Failed to write text to NSPasteboard".to_string());
            }

            // Hint clipboard managers (Raycast, Maccy, Paste, Alfred) to ignore
            // transient dictated text.
            let empty = NSData::new();
            for marker in [
                "org.nspasteboard.TransientType",
                "org.nspasteboard.AutoGeneratedType",
            ] {
                let marker_type = NSString::from_str(marker);
                pb.setData_forType(Some(&empty), &marker_type);
            }

            let expected_change_count = pb.changeCount();
            *PENDING_RESTORE.lock().unwrap_or_else(|e| e.into_inner()) =
                Some((expected_change_count, saved));

            let v_keycode = resolve_v_keycode_on_main();
            let frontmost_bundle = NSWorkspace::sharedWorkspace()
                .frontmostApplication()
                .and_then(|app| app.bundleIdentifier())
                .map(|id| id.to_string());
            let restore_delay = restore_delay_for_bundle(frontmost_bundle.as_deref());

            Ok((expected_change_count, v_keycode, restore_delay))
        })?;

        if let Err(err) = post_cmd_v(v_keycode) {
            main_thread::run(move || {
                let pb = NSPasteboard::generalPasteboard();
                let to_restore = {
                    let mut pending = PENDING_RESTORE.lock().unwrap_or_else(|e| e.into_inner());
                    match pending.as_ref() {
                        Some((count, _))
                            if *count == expected_change_count
                                && pb.changeCount() == expected_change_count =>
                        {
                            pending.take().map(|(_, saved)| saved)
                        }
                        _ => None,
                    }
                };
                if let Some(saved) = to_restore {
                    restore_pasteboard(&pb, saved);
                }
            });
            return Err(err);
        }

        let _ = std::thread::Builder::new()
            .name("clipboard-restore".into())
            .spawn(move || {
                std::thread::sleep(restore_delay);
                if PASTE_GENERATION.load(Ordering::SeqCst) != generation {
                    return;
                }
                main_thread::run(move || {
                    if PASTE_GENERATION.load(Ordering::SeqCst) != generation {
                        return;
                    }
                    let pb = NSPasteboard::generalPasteboard();
                    let to_restore = {
                        let mut pending =
                            PENDING_RESTORE.lock().unwrap_or_else(|e| e.into_inner());
                        match pending.take() {
                            Some((count, saved))
                                if count == expected_change_count
                                    && pb.changeCount() == expected_change_count =>
                            {
                                Some(saved)
                            }
                            _ => None,
                        }
                    };
                    if let Some(saved) = to_restore {
                        restore_pasteboard(&pb, saved);
                    }
                });
            });

        Ok(())
    }
}
