//! Inserts transcribed text into the focused application and captures
//! Command Mode target identity and selected text safely.
//!
//! On macOS, Enigo types ordinary dictation without touching the clipboard.
//! Terminal line breaks, text Enigo cannot type literally, and verified
//! Command Mode edits use `Cmd+V`.
//! Clipboard restoration checks both paste generation and pasteboard ownership
//! so it leaves newer copies alone.

#[cfg(not(target_os = "windows"))]
use enigo::{Enigo, Keyboard, Settings};

use crate::backend::{CommandContext, CommandPasteOutcome, TargetIdentity};
#[cfg(not(target_os = "windows"))]
use crate::platform::main_thread;

/// `dwExtraInfo` tag placed on keyboard events synthesized by [`type_text`]
/// on Windows so the low-level key watcher can ignore our own synthetic input.
#[cfg(target_os = "windows")]
pub(crate) const VOXFUSION_INPUT_MARKER: usize = 0x564F_5846;

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn fnv1a_hash_str(input: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in input.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Command Mode offers `[COPY]` for multiline output in these terminals.
/// macOS dictation uses paste so the shell can handle bracketed input.
#[cfg(any(target_os = "macos", target_os = "windows"))]
fn is_known_terminal(app_id: &str) -> bool {
    let lower = app_id.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "com.apple.terminal"
            | "com.googlecode.iterm2"
            | "com.mitchellh.ghostty"
            | "dev.warp.warp-stable"
            | "net.kovidgoyal.kitty"
            | "org.alacritty"
            | "com.github.wez.wezterm"
            | "co.zeit.hyper"
            | "org.tabby"
            | "windowsterminal.exe"
            | "cmd.exe"
            | "powershell.exe"
            | "pwsh.exe"
            | "conhost.exe"
            | "mintty.exe"
            | "wezterm-gui.exe"
            | "alacritty.exe"
            | "kitty.exe"
            | "warp.exe"
    )
}

/// Atomically captures the frontmost app, its target identity (PID, window,
/// focused element, and browser domain), and any selected text via
/// Accessibility without touching the clipboard.
#[cfg(not(target_os = "windows"))]
pub fn capture_command_context() -> Result<CommandContext, String> {
    #[cfg(target_os = "macos")]
    {
        macos::capture_command_context()
    }

    #[cfg(not(target_os = "macos"))]
    {
        Ok(CommandContext::default())
    }
}

/// Captures visible text context from the active window's Accessibility tree
/// for Command Mode after verifying `expected_target` is still focused.
#[cfg(not(target_os = "windows"))]
pub fn capture_command_screen_context(
    expected_target: &TargetIdentity,
    selected_text: Option<&str>,
) -> Result<Option<String>, String> {
    #[cfg(target_os = "macos")]
    {
        macos::capture_command_screen_context(expected_target, selected_text)
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = (expected_target, selected_text);
        Ok(None)
    }
}

/// Revalidates `expected_target` immediately before inserting Command Mode
/// output via literal paste only (never falling back to synthetic typing that
/// would turn newlines/tabs into Enter/Tab keypresses).
#[cfg(not(target_os = "windows"))]
pub fn paste_command_output(
    text: &str,
    expected_target: &TargetIdentity,
    cancel: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Result<CommandPasteOutcome, String> {
    if cancel.load(std::sync::atomic::Ordering::Acquire) {
        return Ok(CommandPasteOutcome::Cancelled);
    }
    if text.is_empty() {
        return Ok(CommandPasteOutcome::Pasted);
    }

    #[cfg(target_os = "macos")]
    {
        macos::paste_command_output(text, expected_target, cancel)
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = (expected_target, cancel);
        Ok(CommandPasteOutcome::Unavailable)
    }
}

/// Types or pastes `text` into the focused app, which macOS only lets through
/// with the Accessibility permission.
#[cfg(not(target_os = "windows"))]
pub fn type_text(text: &str) -> Result<(), String> {
    if text.is_empty() {
        return Ok(());
    }

    #[cfg(target_os = "macos")]
    if !super::permissions::check_accessibility() {
        return Err("Accessibility permission is required to insert text.".to_string());
    }

    // On the main thread: enigo's macOS backend looks keys up through Text
    // Input Sources, which abort the process on any other thread.
    main_thread::run(|| {
        #[cfg(target_os = "macos")]
        {
            if macos::is_secure_event_input_enabled() {
                log::warn!(target: "voice", "text_insert_blocked reason=secure_event_input");
                return Err("Cannot insert text while Secure Keyboard Entry is active.".to_string());
            }
            if text.contains(['\n', '\r', '\t']) {
                // Enigo 0.2.1 sends 20 characters per macOS event. At the
                // start of a chunk it prefixes line breaks with U+200B and
                // sends Tab as a keypress, which can move focus.
                let needs_literal_paste = text
                    .chars()
                    .step_by(20)
                    .any(|ch| matches!(ch, '\n' | '\r' | '\t'));
                // Never retry a failed terminal paste as keystrokes that
                // could submit a command. Treat unknown targets conservatively.
                if needs_literal_paste
                    || super::apps::get_frontmost_app_fast()
                        .is_none_or(|app| is_known_terminal(&app.bundle_id))
                {
                    return macos::paste_text(text);
                }
            }
        }

        let mut enigo = Enigo::new(&Settings::default()).map_err(|e| e.to_string())?;
        enigo.text(text).map_err(|e| e.to_string())?;
        Ok(())
    })
}

/// Captures frontmost app, target identity (including UI Automation element
/// runtime ID and browser document hash), and selected text via UI Automation
/// on Windows without touching the clipboard.
#[cfg(target_os = "windows")]
pub fn capture_command_context() -> Result<CommandContext, String> {
    win_command::capture_command_context()
}

/// Captures visible screen context for Command Mode on Windows.
#[cfg(target_os = "windows")]
pub fn capture_command_screen_context(
    _expected_target: &TargetIdentity,
    _selected_text: Option<&str>,
) -> Result<Option<String>, String> {
    Ok(None)
}

/// Revalidates `expected_target` and replaces the selection directly on the
/// verified Win32 edit control (`EM_REPLACESEL`) when supported, never touching
/// the clipboard or sending untargeted keystrokes. Targets without element-bound
/// replacement return `CommandPasteOutcome::Unavailable` so the overlay offers `[COPY]`.
#[cfg(target_os = "windows")]
pub fn paste_command_output(
    text: &str,
    expected_target: &TargetIdentity,
    cancel: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Result<CommandPasteOutcome, String> {
    win_command::paste_command_output(text, expected_target, cancel)
}

#[cfg(target_os = "windows")]
mod win_command {
    use std::ffi::c_void;

    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize,
    };
    use windows::Win32::System::Ole::{
        SafeArrayAccessData, SafeArrayDestroy, SafeArrayGetLBound, SafeArrayGetUBound,
        SafeArrayUnaccessData,
    };
    use windows::Win32::UI::Accessibility::{
        CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationTextPattern,
        IUIAutomationValuePattern, UIA_ButtonControlTypeId, UIA_CheckBoxControlTypeId,
        UIA_ComboBoxControlTypeId, UIA_DataGridControlTypeId, UIA_DocumentControlTypeId,
        UIA_EditControlTypeId, UIA_HeaderControlTypeId, UIA_HeaderItemControlTypeId,
        UIA_HyperlinkControlTypeId, UIA_ImageControlTypeId, UIA_ListControlTypeId,
        UIA_ListItemControlTypeId, UIA_MenuBarControlTypeId, UIA_MenuControlTypeId,
        UIA_MenuItemControlTypeId, UIA_RadioButtonControlTypeId, UIA_ScrollBarControlTypeId,
        UIA_SliderControlTypeId, UIA_StatusBarControlTypeId, UIA_TabControlTypeId,
        UIA_TabItemControlTypeId, UIA_TableControlTypeId, UIA_TextControlTypeId,
        UIA_TextPatternId, UIA_ToolBarControlTypeId, UIA_TreeControlTypeId,
        UIA_TreeItemControlTypeId, UIA_ValuePatternId,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
    use windows::Win32::UI::WindowsAndMessaging::{
        GUITHREADINFO, GWL_STYLE, GetClassNameW, GetForegroundWindow, GetGUIThreadInfo,
        GetWindowLongW, GetWindowThreadProcessId, IsChild, IsWindowUnicode, SMTO_ABORTIFHUNG,
        SendMessageTimeoutW,
    };
    use windows::core::Interface;

    use super::{fnv1a_hash_str, foreground_is_elevated_above_self};
    use crate::backend::{CommandContext, CommandPasteOutcome, TargetIdentity};

    const EM_GETSEL: u32 = 0x00B0;
    const EM_REPLACESEL: u32 = 0x00C2;
    const ES_PASSWORD: u32 = 0x0020;
    const ES_READONLY: u32 = 0x0800;

    /// Password managers and secret vaults whose selected text is never sent
    /// to Command Mode CLIs on Windows.
    const SENSITIVE_WINDOWS_APPS: &[&str] = &[
        "1password.exe",
        "bitwarden.exe",
        "keepassxc.exe",
        "keepass.exe",
        "lastpass.exe",
        "dashlane.exe",
        "enpass.exe",
        "nordpass.exe",
        "protonpass.exe",
        "keeperpasswordmanager.exe",
    ];

    fn is_sensitive_windows_app(app_id: &str) -> bool {
        let lower = app_id.to_ascii_lowercase();
        SENSITIVE_WINDOWS_APPS
            .iter()
            .any(|name| lower == *name || lower.ends_with(&format!("\\{name}")))
    }

    /// Classic Unicode Win32 edit control window classes that own a dedicated
    /// child `HWND` and support lossless, literal, element-bound `EM_REPLACESEL`.
    /// ANSI classes (such as `RichEdit20A`) are excluded and verified via
    /// `IsWindowUnicode` so Unicode payloads never lose characters to a code page.
    const DIRECT_EDIT_CLASSES: &[&str] = &[
        "Edit",
        "RichEdit20W",
        "RICHEDIT50W",
        "RichEditD2DPT",
    ];

    fn window_class_name(hwnd: HWND) -> String {
        if hwnd.0.is_null() {
            return String::new();
        }
        let mut cls = [0u16; 128];
        let len = unsafe { GetClassNameW(hwnd, &mut cls) };
        String::from_utf16_lossy(&cls[..len as usize])
    }

    fn is_direct_edit_control(hwnd: HWND) -> bool {
        let cls = window_class_name(hwnd);
        DIRECT_EDIT_CLASSES
            .iter()
            .any(|edit| cls.eq_ignore_ascii_case(edit))
    }

    /// Computes a stable 64-bit FNV-1a hash of the UI Automation element's
    /// `RuntimeId` so distinct editable fields sharing a single `HWND` (such as
    /// web inputs, Electron panes, or WPF controls) cannot collide.
    fn hash_uia_runtime_id(element: &IUIAutomationElement) -> Option<u64> {
        let psa = unsafe { element.GetRuntimeId() }.ok()?;
        if psa.is_null() {
            return None;
        }
        let result = (|| {
            let lbound = unsafe { SafeArrayGetLBound(psa, 1) }.ok()?;
            let ubound = unsafe { SafeArrayGetUBound(psa, 1) }.ok()?;
            if ubound < lbound {
                return None;
            }
            let count = (ubound - lbound + 1) as usize;
            let mut data_ptr: *mut c_void = std::ptr::null_mut();
            unsafe { SafeArrayAccessData(psa, &mut data_ptr) }.ok()?;
            let hash = if !data_ptr.is_null() {
                let slice = unsafe { std::slice::from_raw_parts(data_ptr as *const i32, count) };
                let mut h: u64 = 0xcbf2_9ce4_8422_2325;
                for &part in slice {
                    for b in part.to_le_bytes() {
                        h ^= u64::from(b);
                        h = h.wrapping_mul(0x0000_0100_0000_01b3);
                    }
                }
                Some(h)
            } else {
                None
            };
            let _ = unsafe { SafeArrayUnaccessData(psa) };
            hash
        })();
        let _ = unsafe { SafeArrayDestroy(psa) };
        result
    }

    #[derive(Default)]
    struct UiaFocusSnapshot {
        element_hash: Option<u64>,
        native_hwnd: Option<HWND>,
        selection_range: Option<(u64, u64)>,
        selected_text: Option<String>,
        selection_unverifiable: bool,
        accepts_paste: Option<bool>,
    }

    fn read_edit_selection_range(hwnd: HWND) -> Option<(u64, u64)> {
        if !is_direct_edit_control(hwnd) {
            return None;
        }
        let mut start: u32 = 0;
        let mut end: u32 = 0;
        let mut _result = 0usize;
        let sent = unsafe {
            SendMessageTimeoutW(
                hwnd,
                EM_GETSEL,
                WPARAM(&mut start as *mut u32 as usize),
                LPARAM(&mut end as *mut u32 as isize),
                SMTO_ABORTIFHUNG,
                150,
                Some(&mut _result),
            )
        };
        if sent.0 == 0 {
            return None;
        }
        let loc = u64::from(start.min(end));
        let len = u64::from(end.abs_diff(start));
        Some((loc, len))
    }

    fn uia_element_accepts_paste(
        focused: &IUIAutomationElement,
        app_id: Option<&str>,
    ) -> bool {
        if unsafe { focused.CurrentIsPassword() }.map_or(true, |b| b.as_bool()) {
            return false;
        }
        if unsafe { focused.CurrentIsEnabled() }.is_ok_and(|b| !b.as_bool()) {
            return false;
        }
        if let Ok(val_unk) = unsafe { focused.GetCurrentPattern(UIA_ValuePatternId) }
            && let Ok(val_pat) = val_unk.cast::<IUIAutomationValuePattern>()
            && let Ok(read_only) = unsafe { val_pat.CurrentIsReadOnly() }
        {
            return !read_only.as_bool();
        }
        if let Ok(ctrl_type) = unsafe { focused.CurrentControlType() } {
            if ctrl_type == UIA_EditControlTypeId {
                return true;
            }
            if ctrl_type == UIA_ComboBoxControlTypeId {
                // Selection-only combo boxes without a writable ValuePattern
                // or focused Edit child cannot accept arbitrary text paste.
                return false;
            }
            if ctrl_type == UIA_TextControlTypeId
                || ctrl_type == UIA_HyperlinkControlTypeId
                || ctrl_type == UIA_ImageControlTypeId
                || ctrl_type == UIA_ButtonControlTypeId
                || ctrl_type == UIA_ListControlTypeId
                || ctrl_type == UIA_ListItemControlTypeId
                || ctrl_type == UIA_TableControlTypeId
                || ctrl_type == UIA_DataGridControlTypeId
                || ctrl_type == UIA_TreeControlTypeId
                || ctrl_type == UIA_TreeItemControlTypeId
                || ctrl_type == UIA_CheckBoxControlTypeId
                || ctrl_type == UIA_RadioButtonControlTypeId
                || ctrl_type == UIA_SliderControlTypeId
                || ctrl_type == UIA_ScrollBarControlTypeId
                || ctrl_type == UIA_TabControlTypeId
                || ctrl_type == UIA_TabItemControlTypeId
                || ctrl_type == UIA_MenuBarControlTypeId
                || ctrl_type == UIA_MenuControlTypeId
                || ctrl_type == UIA_MenuItemControlTypeId
                || ctrl_type == UIA_ToolBarControlTypeId
                || ctrl_type == UIA_HeaderControlTypeId
                || ctrl_type == UIA_HeaderItemControlTypeId
                || ctrl_type == UIA_StatusBarControlTypeId
            {
                return false;
            }
            if ctrl_type == UIA_DocumentControlTypeId {
                // Read-only browser/PDF documents do not expose a writable
                // ValuePattern; allow known terminals and reject read-only
                // browser documents.
                if app_id.is_some_and(crate::backend::native::browser::is_known_browser) {
                    return false;
                }
            }
        }
        app_id.is_some_and(super::is_known_terminal)
    }

    /// Inspects the focused UI Automation element belonging to `expected_pid`,
    /// returning its unique runtime-ID hash, its native control `HWND` (if it
    /// owns one), its selection range/text (skipping password fields), and
    /// optionally whether it accepts text insertion — never touching the
    /// clipboard.
    fn inspect_uia_focused(
        expected_pid: u32,
        read_selection: bool,
        check_paste_capable: bool,
        app_id: Option<&str>,
    ) -> UiaFocusSnapshot {
        let unverifiable = || UiaFocusSnapshot {
            selection_unverifiable: true,
            ..UiaFocusSnapshot::default()
        };
        if expected_pid == 0 {
            return unverifiable();
        }

        struct ComGuard(bool);
        impl Drop for ComGuard {
            fn drop(&mut self) {
                if self.0 {
                    unsafe { CoUninitialize() };
                }
            }
        }

        let com_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
        let _com = ComGuard(com_ok);

        let Ok(automation): Result<IUIAutomation, _> =
            (unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) })
        else {
            return unverifiable();
        };
        let Ok(focused) = (unsafe { automation.GetFocusedElement() }) else {
            return unverifiable();
        };
        let Ok(elem_pid) = (unsafe { focused.CurrentProcessId() }) else {
            return unverifiable();
        };
        if elem_pid as u32 != expected_pid {
            return unverifiable();
        }

        let element_hash = hash_uia_runtime_id(&focused);
        let native_hwnd = unsafe { focused.CurrentNativeWindowHandle() }
            .ok()
            .filter(|hwnd| !hwnd.0.is_null());
        let is_password = unsafe { focused.CurrentIsPassword() }.map_or(true, |b| b.as_bool());
        let accepts_paste = check_paste_capable.then(|| uia_element_accepts_paste(&focused, app_id));

        if !read_selection || is_password {
            return UiaFocusSnapshot {
                element_hash,
                native_hwnd,
                selection_range: None,
                selected_text: None,
                selection_unverifiable: true,
                accepts_paste,
            };
        }

        /// Computes an exact document-relative endpoint offset (`Start` or `End`)
        /// for a UIA text range by walking that endpoint to the document start
        /// and verifying via `CompareEndpoints` that it actually reached index 0.
        fn uia_range_doc_endpoint_offset(
            range: &windows::Win32::UI::Accessibility::IUIAutomationTextRange,
            doc_range: &windows::Win32::UI::Accessibility::IUIAutomationTextRange,
            endpoint: windows::Win32::UI::Accessibility::TextPatternRangeEndpoint,
        ) -> Option<u64> {
            use windows::Win32::UI::Accessibility::{
                TextPatternRangeEndpoint_Start, TextUnit_Character,
            };

            const MAX_OFFSET_STEPS: i32 = 1_000_000;
            let cloned = unsafe { range.Clone() }.ok()?;
            let moved = unsafe {
                cloned.MoveEndpointByUnit(endpoint, TextUnit_Character, -MAX_OFFSET_STEPS)
            }
            .ok()?;
            if moved > 0 || moved.unsigned_abs() >= MAX_OFFSET_STEPS as u32 {
                return None;
            }
            let cmp = unsafe {
                cloned.CompareEndpoints(endpoint, doc_range, TextPatternRangeEndpoint_Start)
            }
            .ok()?;
            (cmp == 0).then_some(u64::from(moved.unsigned_abs()))
        }

        let mut selection_range = native_hwnd.and_then(read_edit_selection_range);
        let native_has_nonempty_selection = selection_range.is_some_and(|(_, len)| len > 0);
        let native_is_collapsed_caret = selection_range.is_some_and(|(_, len)| len == 0);
        let mut selection_unverifiable = false;
        let selected_text = (|| {
            use windows::Win32::UI::Accessibility::{
                TextPatternRangeEndpoint_End, TextPatternRangeEndpoint_Start,
            };

            let Ok(pattern_unk) = (unsafe { focused.GetCurrentPattern(UIA_TextPatternId) }) else {
                if !native_is_collapsed_caret {
                    selection_unverifiable = true;
                }
                return None;
            };
            let Ok(text_pattern): Result<IUIAutomationTextPattern, _> = pattern_unk.cast() else {
                if !native_is_collapsed_caret {
                    selection_unverifiable = true;
                }
                return None;
            };
            let Ok(ranges) = (unsafe { text_pattern.GetSelection() }) else {
                if !native_is_collapsed_caret {
                    selection_unverifiable = true;
                }
                return None;
            };
            let Ok(count) = (unsafe { ranges.Length() }) else {
                if !native_is_collapsed_caret {
                    selection_unverifiable = true;
                }
                return None;
            };
            if count <= 0 {
                if !native_is_collapsed_caret {
                    selection_unverifiable = true;
                }
                return None;
            }
            let doc_range = selection_range
                .is_none()
                .then(|| unsafe { text_pattern.DocumentRange() }.ok())
                .flatten();
            let mut out = String::new();
            let mut endpoints_hash: u64 = 0xcbf2_9ce4_8422_2325;
            let mut verified_ranges: u64 = 0;
            for idx in 0..count {
                let Ok(range) = (unsafe { ranges.GetElement(idx) }) else {
                    selection_unverifiable = true;
                    break;
                };
                let is_collapsed = unsafe {
                    range.CompareEndpoints(
                        TextPatternRangeEndpoint_Start,
                        &range,
                        TextPatternRangeEndpoint_End,
                    )
                }
                .map(|c| c == 0);
                let Ok(bstr) = (unsafe { range.GetText(-1) }) else {
                    // Never treat a failed UIA text read as an empty selection;
                    // mark the selection unverifiable so paste falls back to `[COPY]`.
                    selection_unverifiable = true;
                    break;
                };
                let part = bstr.to_string();
                if part.is_empty() && is_collapsed != Ok(true) {
                    // Non-collapsed (or indeterminate) range whose text came
                    // back empty cannot be trusted as an empty selection.
                    selection_unverifiable = true;
                    break;
                }
                // Always capture exact document-relative offsets, including for
                // collapsed carets, so moving the caret inside the same input
                // fails verification and offers `[COPY]`.
                if selection_range.is_none() {
                    let offsets = doc_range.as_ref().and_then(|doc| {
                        let start_offset = uia_range_doc_endpoint_offset(
                            &range,
                            doc,
                            TextPatternRangeEndpoint_Start,
                        )?;
                        let end_offset = if is_collapsed == Ok(true) {
                            start_offset
                        } else {
                            uia_range_doc_endpoint_offset(
                                &range,
                                doc,
                                TextPatternRangeEndpoint_End,
                            )?
                        };
                        Some((start_offset, end_offset))
                    });
                    if let Some((start_offset, end_offset)) = offsets {
                        verified_ranges += 1;
                        for val in [idx as u64, start_offset, end_offset] {
                            for b in val.to_le_bytes() {
                                endpoints_hash ^= u64::from(b);
                                endpoints_hash = endpoints_hash.wrapping_mul(0x0000_0100_0000_01b3);
                            }
                        }
                    } else {
                        selection_unverifiable = true;
                    }
                }
                if !part.is_empty() {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(&part);
                }
            }
            if (native_has_nonempty_selection && out.is_empty())
                || (native_is_collapsed_caret && !out.is_empty())
            {
                selection_unverifiable = true;
            }
            if selection_unverifiable {
                selection_range = None;
                return None;
            } else if selection_range.is_none() {
                if verified_ranges > 0 {
                    selection_range = Some((endpoints_hash, verified_ranges));
                } else {
                    selection_unverifiable = true;
                    return None;
                }
            }
            (!out.is_empty()).then_some(out)
        })();
        if selection_unverifiable {
            selection_range = None;
        }

        UiaFocusSnapshot {
            element_hash,
            native_hwnd,
            selection_range,
            selected_text,
            selection_unverifiable,
            accepts_paste,
        }
    }

    fn current_target_for_hwnd(
        fg: HWND,
        include_browser_url: bool,
    ) -> (TargetIdentity, Option<HWND>, Option<bool>) {
        if fg.0.is_null() {
            return (TargetIdentity::default(), None, None);
        }
        let mut pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(fg, Some(&mut pid));
        }
        if pid == 0 {
            return (TargetIdentity::default(), None, None);
        }
        // Resolve the executable directly from the captured `(fg, pid)` pair so
        // a concurrent focus switch cannot misattribute the foreground window.
        let frontmost = crate::backend::native::apps::get_app_for_window_fast(fg.0 as isize, pid);
        let app_id = frontmost
            .as_ref()
            .filter(|a| !a.bundle_id.is_empty())
            .map(|a| a.bundle_id.clone());
        let url = if include_browser_url
            && let Some(ref bundle) = app_id
            && crate::backend::native::browser::is_known_browser(bundle)
        {
            crate::backend::native::browser::get_frontmost_browser_url(bundle, fg.0 as isize)
        } else {
            None
        };
        let domain = url.as_deref().and_then(crate::backend::browser_domain);
        let document_hash = url.as_deref().map(fnv1a_hash_str);
        // Fail closed: omit selected text if the app identity could not be
        // verified or matches a known password manager.
        let allow_selection = app_id
            .as_deref()
            .is_some_and(|id| !is_sensitive_windows_app(id));
        if unsafe { GetForegroundWindow() } != fg {
            return (TargetIdentity::default(), None, None);
        }
        let snap = inspect_uia_focused(pid, allow_selection, true, app_id.as_deref());
        let selection_hash = snap.selected_text.as_deref().map(fnv1a_hash_str);
        (
            TargetIdentity {
                app_id,
                pid: Some(pid),
                window_id: Some(fg.0 as usize as u64),
                element_hash: snap.element_hash,
                domain,
                document_hash,
                selection_range: snap.selection_range,
                selection_marker_bytes: None,
                selection_hash,
                selection_unverifiable: snap.selection_unverifiable,
            },
            snap.native_hwnd,
            snap.accepts_paste,
        )
    }

    pub fn capture_command_context() -> Result<CommandContext, String> {
        let fg = unsafe { GetForegroundWindow() };
        if fg.0.is_null() {
            return Ok(CommandContext::default());
        }

        let mut pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(fg, Some(&mut pid));
        }
        // Resolve app identity directly from the captured `(fg, pid)` pair
        // instead of re-querying `GetForegroundWindow()`.
        let mut frontmost = if pid != 0 {
            crate::backend::native::apps::get_app_for_window_fast(fg.0 as isize, pid)
        } else {
            None
        };
        if pid == 0 || foreground_is_elevated_above_self(fg) {
            return Ok(CommandContext {
                frontmost,
                selected_text: None,
                target: TargetIdentity::default(),
            });
        }

        let app_id = frontmost
            .as_ref()
            .filter(|a| !a.bundle_id.is_empty())
            .map(|a| a.bundle_id.clone());
        let sensitive_app = app_id.as_deref().is_some_and(is_sensitive_windows_app);
        if sensitive_app {
            log::warn!(target: "command", "selection_read_skipped reason=sensitive_app");
        } else if app_id.is_none() {
            log::warn!(target: "command", "selection_read_skipped reason=unverified_app_id");
        }
        // Fail closed: require a verified, non-sensitive app identity before
        // reading any selected text via UI Automation.
        let allow_selection = app_id.is_some() && !sensitive_app;

        // Re-check foreground HWND right before UIA inspection so a switch into
        // another app cannot read its selection under the previous app ID.
        if unsafe { GetForegroundWindow() } != fg {
            log::warn!(target: "command", "command_context_discarded reason=target_changed_during_capture");
            return Ok(CommandContext {
                frontmost,
                selected_text: None,
                target: TargetIdentity::default(),
            });
        }

        // Use UI Automation exclusively for both focused-element identity and
        // selected text so we never read or overwrite the user's clipboard.
        let snap = inspect_uia_focused(pid, allow_selection, false, app_id.as_deref());
        let element_hash = snap.element_hash;
        let selection_range = snap.selection_range;
        let selected_text = snap.selected_text;
        let selection_unverifiable = snap.selection_unverifiable;
        let is_browser = app_id
            .as_deref()
            .is_some_and(crate::backend::native::browser::is_known_browser);

        let (domain, document_hash) = if is_browser {
            let bundle = app_id.as_deref().unwrap_or_default();
            // Read BOTH URL samples directly from the same `fg` HWND so
            // capture never mixes foreground metadata with an empty stub, and
            // distinguishes different tabs on the same domain.
            let url_before =
                crate::backend::native::browser::get_frontmost_browser_url(bundle, fg.0 as isize);

            let fg_after = unsafe { GetForegroundWindow() };
            let mut pid_after = 0u32;
            if !fg_after.0.is_null() {
                unsafe {
                    GetWindowThreadProcessId(fg_after, Some(&mut pid_after));
                }
            }
            // Verify foreground window and PID BEFORE reading any second-pass
            // selection so a focus switch to a password manager never reads it.
            if fg_after != fg || pid_after != pid {
                log::warn!(target: "command", "command_context_discarded reason=target_changed_during_capture");
                return Ok(CommandContext {
                    frontmost,
                    selected_text: None,
                    target: TargetIdentity::default(),
                });
            }
            let snap_after =
                inspect_uia_focused(pid_after, allow_selection, false, app_id.as_deref());
            let url_after = if url_before.is_some() {
                crate::backend::native::browser::get_frontmost_browser_url(
                    bundle,
                    fg_after.0 as isize,
                )
            } else {
                None
            };

            if snap_after.element_hash != element_hash
                || snap_after.selection_range != selection_range
                || snap_after.selected_text != selected_text
                || snap_after.selection_unverifiable != selection_unverifiable
                || (url_before.is_some() && url_after != url_before)
            {
                log::warn!(target: "command", "command_context_discarded reason=target_changed_during_capture");
                return Ok(CommandContext {
                    frontmost,
                    selected_text: None,
                    target: TargetIdentity::default(),
                });
            }
            let domain = url_before
                .as_deref()
                .and_then(crate::backend::browser_domain);
            let doc_hash = url_before.as_deref().map(fnv1a_hash_str);
            if let Some(ref mut app) = frontmost {
                app.url = url_before;
                app.domain = domain.clone();
            }
            (domain, doc_hash)
        } else {
            (None, None)
        };

        let selection_hash = selected_text.as_deref().map(fnv1a_hash_str);
        let target = TargetIdentity {
            app_id,
            pid: (pid != 0).then_some(pid),
            window_id: Some(fg.0 as usize as u64),
            element_hash,
            domain,
            document_hash,
            selection_range,
            selection_marker_bytes: None,
            selection_hash,
            selection_unverifiable,
        };

        Ok(CommandContext {
            frontmost,
            selected_text,
            target,
        })
    }

    pub fn paste_command_output(
        text: &str,
        expected_target: &TargetIdentity,
        cancel: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<CommandPasteOutcome, String> {
        if cancel.load(std::sync::atomic::Ordering::Acquire) {
            return Ok(CommandPasteOutcome::Cancelled);
        }
        if text.is_empty() {
            return Ok(CommandPasteOutcome::Pasted);
        }
        if text.contains('\0') {
            return Ok(CommandPasteOutcome::Unavailable);
        }
        if !expected_target.is_verifiable() {
            return Ok(CommandPasteOutcome::TargetChanged);
        }
        // Require verifiable selection/caret endpoints (Win32 edit offsets or
        // UIA document-relative start+end offsets across every selected range,
        // including collapsed carets) so moving the caret or unreadable
        // selections offer `[COPY]`.
        if !expected_target.has_verified_selection_location()
            || expected_target.selection_range.is_none()
        {
            log::warn!(target: "command", "command_paste_skipped reason=unverifiable_selection_location");
            return Ok(CommandPasteOutcome::Unavailable);
        }

        let is_known_browser = expected_target
            .app_id
            .as_deref()
            .is_some_and(crate::backend::native::browser::is_known_browser);
        if is_known_browser && expected_target.document_hash.is_none() {
            log::warn!(target: "command", "command_paste_skipped reason=unverifiable_browser_document");
            return Ok(CommandPasteOutcome::Unavailable);
        }

        let check_browser_url = is_known_browser
            || expected_target.domain.is_some()
            || expected_target.document_hash.is_some();

        let fg = unsafe { GetForegroundWindow() };
        if fg.0.is_null() {
            return Ok(CommandPasteOutcome::TargetChanged);
        }
        if foreground_is_elevated_above_self(fg) {
            return Ok(CommandPasteOutcome::Unavailable);
        }

        let (current, native_hwnd, accepts_paste) =
            current_target_for_hwnd(fg, check_browser_url);
        if cancel.load(std::sync::atomic::Ordering::Acquire) {
            return Ok(CommandPasteOutcome::Cancelled);
        }
        if current.selection_unverifiable {
            log::warn!(target: "command", "command_paste_skipped reason=unverifiable_current_selection");
            return Ok(CommandPasteOutcome::Unavailable);
        }
        if !expected_target.matches(&current) {
            return Ok(CommandPasteOutcome::TargetChanged);
        }
        // Enforce password-field and editability vetoes before element-bound
        // insertion.
        if accepts_paste != Some(true) {
            log::warn!(target: "command", "command_paste_skipped reason=target_not_editable");
            return Ok(CommandPasteOutcome::Unavailable);
        }

        // Single element-bound replacement on a verified Unicode Win32
        // Edit/RichEdit control HWND via `EM_REPLACESEL`. Targets without
        // element-bound replacement (where only untargeted global `SendInput`
        // would be available) return `Unavailable` so the overlay offers `[COPY]`.
        if let Some(hwnd_ctrl) = native_hwnd
            && is_direct_edit_control(hwnd_ctrl)
        {
            let mut ctrl_pid = 0u32;
            unsafe {
                GetWindowThreadProcessId(hwnd_ctrl, Some(&mut ctrl_pid));
            }
            let same_owner = Some(ctrl_pid) == expected_target.pid
                && (hwnd_ctrl == fg || unsafe { IsChild(fg, hwnd_ctrl) }.as_bool());
            let style = unsafe { GetWindowLongW(hwnd_ctrl, GWL_STYLE) } as u32;
            if (style & ES_PASSWORD) != 0 {
                log::warn!(target: "command", "command_paste_blocked reason=native_password_field");
                return Ok(CommandPasteOutcome::Unavailable);
            }
            if same_owner
                && unsafe { IsWindowEnabled(hwnd_ctrl) }.as_bool()
                && unsafe { IsWindowUnicode(hwnd_ctrl) }.as_bool()
                && (style & ES_READONLY) == 0
            {
                let mut wide: Vec<u16> = text.encode_utf16().collect();
                wide.push(0);
                if read_edit_selection_range(hwnd_ctrl) != expected_target.selection_range {
                    return Ok(CommandPasteOutcome::TargetChanged);
                }
                if unsafe { GetForegroundWindow() } != fg {
                    return Ok(CommandPasteOutcome::TargetChanged);
                }
                let mut fg_pid = 0u32;
                let fg_thread = unsafe { GetWindowThreadProcessId(fg, Some(&mut fg_pid)) };
                if fg_thread == 0 || Some(fg_pid) != expected_target.pid {
                    return Ok(CommandPasteOutcome::TargetChanged);
                }
                let mut gui_info = GUITHREADINFO {
                    cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
                    ..Default::default()
                };
                if unsafe { GetGUIThreadInfo(fg_thread, &mut gui_info) }.is_err()
                    || gui_info.hwndFocus != hwnd_ctrl
                {
                    return Ok(CommandPasteOutcome::TargetChanged);
                }
                if cancel.load(std::sync::atomic::Ordering::Acquire) {
                    return Ok(CommandPasteOutcome::Cancelled);
                }
                let mut _result = 0usize;
                let sent = unsafe {
                    SendMessageTimeoutW(
                        hwnd_ctrl,
                        EM_REPLACESEL,
                        WPARAM(1),
                        LPARAM(wide.as_ptr() as isize),
                        SMTO_ABORTIFHUNG,
                        500,
                        Some(&mut _result),
                    )
                };
                if sent.0 != 0 {
                    return Ok(CommandPasteOutcome::Pasted);
                }
            }
        }

        log::warn!(target: "command", "command_paste_fallback reason=no_element_bound_insertion_windows");
        Ok(CommandPasteOutcome::Unavailable)
    }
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
            send_console_msg(hwnd, WM_KEYUP, WPARAM(usize::from(vk.0)), up_lparam)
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
    use std::sync::mpsc::{self, SyncSender};
    use std::sync::{LazyLock, Mutex};
    use std::time::{Duration, Instant};

    use core_foundation_sys::base::CFRelease;
    use core_foundation_sys::data::{CFDataGetBytePtr, CFDataRef};
    use core_foundation_sys::string::CFStringRef;
    use objc2::rc::Retained;
    use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
    use objc2::{AnyThread, DefinedClass, define_class, msg_send};
    use objc2_app_kit::{
        NSPasteboard, NSPasteboardContentsOptions, NSPasteboardItem, NSPasteboardItemDataProvider,
        NSPasteboardType, NSPasteboardTypeString, NSPasteboardWriting, NSWorkspace,
    };
    use objc2_foundation::{NSArray, NSData, NSString};

    use super::fnv1a_hash_str;
    use crate::backend::{CommandContext, CommandPasteOutcome, FrontmostApp, TargetIdentity};
    use crate::platform::main_thread;

    /// Fallback ANSI virtual key code for `'v'` on QWERTY and non-Latin layouts
    /// (on macOS, Command shortcuts follow the physical/ANSI layout when a
    /// Cyrillic/CJK input source is active).
    const VK_ANSI_V: u16 = 9;

    /// An ignored Cmd+V (e.g. a read-only view) must not leave private
    /// dictation on the clipboard indefinitely.
    const PASTE_READ_TIMEOUT: Duration = Duration::from_secs(15);

    /// AppKit doesn't identify the reader. Keep a grace period after serving
    /// the text for multi-step pastes and observers such as clipboard managers.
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

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXUIElementGetTypeID() -> usize;
        fn AXValueGetTypeID() -> usize;
        fn AXTextMarkerGetTypeID() -> usize;
        fn AXTextMarkerRangeGetTypeID() -> usize;
        fn AXTextMarkerRangeCopyStartMarker(text_marker_range: *const c_void) -> *const c_void;
        fn AXTextMarkerRangeCopyEndMarker(text_marker_range: *const c_void) -> *const c_void;
        fn AXTextMarkerGetLength(marker: *const c_void) -> isize;
        fn AXTextMarkerGetBytePtr(marker: *const c_void) -> *const u8;
        fn AXValueGetValue(
            value: *const c_void,
            value_type: u32,
            value_ptr: *mut c_void,
        ) -> u8;
        fn AXUIElementCreateApplication(pid: i32) -> *mut c_void;
        fn AXUIElementSetMessagingTimeout(
            element: *const c_void,
            timeout_in_seconds: f32,
        ) -> i32;
        fn AXUIElementCopyAttributeValue(
            element: *const c_void,
            attribute: CFStringRef,
            value: *mut *const c_void,
        ) -> i32;
        fn AXUIElementCopyMultipleAttributeValues(
            element: *const c_void,
            attributes: *const c_void,
            options: u32,
            values: *mut *const c_void,
        ) -> i32;
        fn AXUIElementSetAttributeValue(
            element: *const c_void,
            attribute: CFStringRef,
            value: *const c_void,
        ) -> i32;
        fn AXUIElementIsAttributeSettable(
            element: *const c_void,
            attribute: CFStringRef,
            settable: *mut u8,
        ) -> i32;
        fn AXUIElementCopyParameterizedAttributeValue(
            element: *const c_void,
            parameterized_attribute: CFStringRef,
            parameter: *const c_void,
            result: *mut *const c_void,
        ) -> i32;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFBooleanTrue: *const c_void;
        fn CFRetain(cf: *const c_void) -> *const c_void;
        fn CFEqual(cf1: *const c_void, cf2: *const c_void) -> u8;
        fn CFGetTypeID(cf: *const c_void) -> usize;
        fn CFStringGetTypeID() -> usize;
        fn CFURLGetTypeID() -> usize;
        fn CFURLGetString(an_url: *const c_void) -> *const c_void;
        fn CFArrayGetTypeID() -> usize;
        fn CFArrayGetCount(the_array: *const c_void) -> isize;
        fn CFArrayGetValueAtIndex(the_array: *const c_void, idx: isize) -> *const c_void;
        fn CFHash(cf: *const c_void) -> usize;
    }

    pub fn is_secure_event_input_enabled() -> bool {
        unsafe { IsSecureEventInputEnabled() != 0 }
    }

    fn frontmost_app_and_pid() -> Option<(FrontmostApp, i32)> {
        let workspace = NSWorkspace::sharedWorkspace();
        let app = workspace.frontmostApplication()?;
        let pid = app.processIdentifier();
        let name = app
            .localizedName()
            .map(|s| s.to_string())
            .unwrap_or_default();
        let bundle_id = app
            .bundleIdentifier()
            .map(|s| s.to_string())
            .unwrap_or_default();
        if bundle_id.is_empty() {
            return None;
        }
        Some((
            FrontmostApp {
                name,
                bundle_id,
                url: None,
                domain: None,
            },
            pid,
        ))
    }

    /// Requests accessibility tree activation on an application element:
    /// `AXEnhancedUserInterface` wakes up Chrome, Safari, Firefox, and Zen
    /// Browser; `AXManualAccessibility` wakes up Electron apps.
    unsafe fn enable_app_accessibility(app_elem: *const c_void, deadline: Option<Instant>) {
        use core_foundation::base::TCFType as _;
        use core_foundation::string::CFString;

        for attr in ["AXEnhancedUserInterface", "AXManualAccessibility"] {
            if let Some(dl) = deadline
                && !unsafe { prepare_ax_call(app_elem, dl) }
            {
                return;
            }
            let key = CFString::from_static_string(attr);
            let _ = unsafe {
                AXUIElementSetAttributeValue(app_elem, key.as_concrete_TypeRef(), kCFBooleanTrue)
            };
        }
    }

    #[derive(Default)]
    struct AxFocusSnapshot {
        window_id: Option<u64>,
        element_hash: Option<u64>,
        selection_range: Option<(u64, u64)>,
        selection_marker_bytes: Option<(Vec<u8>, Vec<u8>)>,
        selected_text: Option<String>,
        selection_unverifiable: bool,
        ax_url: Option<String>,
        focused_accepts_paste: Option<bool>,
    }

    unsafe fn ax_is_attr_settable(
        elem: *const c_void,
        attr: &'static str,
        deadline: Instant,
    ) -> bool {
        use core_foundation::base::TCFType as _;
        use core_foundation::string::CFString;

        if !unsafe { prepare_ax_call(elem, deadline) } {
            return false;
        }
        let key = CFString::from_static_string(attr);
        let mut settable: u8 = 0;
        let err = unsafe {
            AXUIElementIsAttributeSettable(elem, key.as_concrete_TypeRef(), &mut settable)
        };
        err == 0 && settable != 0 && Instant::now() < deadline
    }

    unsafe fn ax_copy_bool(
        elem: *const c_void,
        attr: &'static str,
        deadline: Instant,
    ) -> Option<bool> {
        use core_foundation::base::TCFType as _;
        use core_foundation::boolean::CFBoolean;

        let val = unsafe { ax_copy_attr(elem, attr, deadline)? };
        if unsafe { CFGetTypeID(val.as_ptr()) } != CFBoolean::type_id() as usize {
            return None;
        }
        let cf_bool = unsafe { CFBoolean::wrap_under_get_rule(val.as_ptr().cast()) };
        Some(bool::from(cf_bool))
    }

    unsafe fn ax_copy_i64(
        elem: *const c_void,
        attr: &'static str,
        deadline: Instant,
    ) -> Option<i64> {
        use core_foundation::base::TCFType as _;
        use core_foundation::number::CFNumber;

        let val = unsafe { ax_copy_attr(elem, attr, deadline)? };
        if unsafe { CFGetTypeID(val.as_ptr()) } != CFNumber::type_id() as usize {
            return None;
        }
        let cf_num = unsafe { CFNumber::wrap_under_get_rule(val.as_ptr().cast()) };
        cf_num.to_i64()
    }

    /// Inspects the app's `AXMenuBar` for a `Cmd+V` Paste menu item and
    /// returns its `AXEnabled` state without opening any menu.
    unsafe fn ax_menu_bar_paste_enabled(app_elem: *const c_void, deadline: Instant) -> Option<bool> {
        let menu_bar = unsafe { ax_copy_element(app_elem, "AXMenuBar", deadline)? };
        let top_arr = unsafe { ax_copy_attr(menu_bar.as_ptr(), "AXChildren", deadline)? };
        if unsafe { CFGetTypeID(top_arr.as_ptr()) != CFArrayGetTypeID() } {
            return None;
        }
        let ax_type = unsafe { AXUIElementGetTypeID() };
        let top_count = unsafe { CFArrayGetCount(top_arr.as_ptr()) }.min(16);
        // Skip index 0 (Apple menu) and scan top-level menus for Cmd+V.
        for top_idx in 1..top_count {
            if Instant::now() >= deadline {
                return None;
            }
            let bar_item = unsafe { CFArrayGetValueAtIndex(top_arr.as_ptr(), top_idx) };
            if bar_item.is_null() || unsafe { CFGetTypeID(bar_item) != ax_type } {
                continue;
            }
            let Some(bar_ref) = (unsafe { CfRef::retain_borrowed(bar_item) }) else {
                continue;
            };
            let Some(sub_arr) = (unsafe { ax_copy_attr(bar_ref.as_ptr(), "AXChildren", deadline) })
            else {
                continue;
            };
            if unsafe { CFGetTypeID(sub_arr.as_ptr()) != CFArrayGetTypeID() }
                || unsafe { CFArrayGetCount(sub_arr.as_ptr()) } <= 0
            {
                continue;
            }
            let menu_ptr = unsafe { CFArrayGetValueAtIndex(sub_arr.as_ptr(), 0) };
            if menu_ptr.is_null() || unsafe { CFGetTypeID(menu_ptr) != ax_type } {
                continue;
            }
            let Some(menu_ref) = (unsafe { CfRef::retain_borrowed(menu_ptr) }) else {
                continue;
            };
            let Some(items_arr) =
                (unsafe { ax_copy_attr(menu_ref.as_ptr(), "AXChildren", deadline) })
            else {
                continue;
            };
            if unsafe { CFGetTypeID(items_arr.as_ptr()) != CFArrayGetTypeID() } {
                continue;
            }
            let item_count = unsafe { CFArrayGetCount(items_arr.as_ptr()) }.min(40);
            for idx in 0..item_count {
                if Instant::now() >= deadline {
                    return None;
                }
                let item_ptr = unsafe { CFArrayGetValueAtIndex(items_arr.as_ptr(), idx) };
                if item_ptr.is_null() || unsafe { CFGetTypeID(item_ptr) != ax_type } {
                    continue;
                }
                let Some(item_ref) = (unsafe { CfRef::retain_borrowed(item_ptr) }) else {
                    continue;
                };
                let Some(cmd_char) =
                    (unsafe { ax_copy_string(item_ref.as_ptr(), "AXMenuItemCmdChar", deadline) })
                else {
                    continue;
                };
                if !cmd_char.eq_ignore_ascii_case("v") {
                    continue;
                }
                // On macOS AX, modifier mask 0 means plain Command (`Cmd+V`).
                let mods =
                    unsafe { ax_copy_i64(item_ref.as_ptr(), "AXMenuItemCmdModifiers", deadline) }
                        .unwrap_or(0);
                if mods == 0 {
                    return unsafe { ax_copy_bool(item_ref.as_ptr(), "AXEnabled", deadline) };
                }
            }
        }
        None
    }

    /// Returns true when the currently focused destination can accept text
    /// insertion via `Cmd+V`. Rejects read-only web pages, non-editable static
    /// views, disabled controls, and secure fields so Command Mode offers the
    /// `[COPY]` fallback instead of silently discarding output.
    unsafe fn focused_element_accepts_paste(
        app_elem: *const c_void,
        focused: Option<&CfRef>,
        bundle_id: &str,
        deadline: Instant,
    ) -> bool {
        if let Some(f) = focused {
            let role = unsafe { ax_copy_string(f.as_ptr(), "AXRole", deadline) };
            let subrole = unsafe { ax_copy_string(f.as_ptr(), "AXSubrole", deadline) };
            if ax_role_is_secure(role.as_deref(), subrole.as_deref()) {
                return false;
            }
            if unsafe { ax_copy_bool(f.as_ptr(), "AXEnabled", deadline) } == Some(false) {
                return false;
            }
            if unsafe { ax_is_attr_settable(f.as_ptr(), "AXSelectedText", deadline) } {
                return true;
            }
            if unsafe { ax_copy_bool(f.as_ptr(), "AXEditable", deadline) } == Some(true) {
                return true;
            }
            let non_text_value_role = matches!(
                role.as_deref(),
                Some(
                    "AXSlider"
                        | "AXCheckBox"
                        | "AXRadioButton"
                        | "AXScrollBar"
                        | "AXSplitter"
                        | "AXPopUpButton"
                        | "AXIncrementor"
                        | "AXButton"
                        | "AXDisclosureTriangle"
                )
            );
            if !non_text_value_role
                && unsafe { ax_is_attr_settable(f.as_ptr(), "AXValue", deadline) }
            {
                return true;
            }
            // Known read-only or non-editable roles (including read-only
            // AXTextField/AXTextArea whose AXValue/AXSelectedText are not
            // settable, and read-only web/document selections).
            if matches!(
                role.as_deref(),
                Some(
                    "AXWebArea"
                        | "AXStaticText"
                        | "AXHeading"
                        | "AXLink"
                        | "AXImage"
                        | "AXDocument"
                        | "AXScrollArea"
                        | "AXList"
                        | "AXTable"
                        | "AXOutline"
                        | "AXRow"
                        | "AXColumn"
                        | "AXCell"
                        | "AXButton"
                        | "AXRadioButton"
                        | "AXCheckBox"
                        | "AXPopUpButton"
                        | "AXMenuButton"
                        | "AXTabGroup"
                        | "AXToolbar"
                        | "AXSlider"
                        | "AXScrollBar"
                        | "AXSplitter"
                        | "AXIncrementor"
                        | "AXDisclosureTriangle"
                        | "AXTextField"
                        | "AXTextArea"
                        | "AXComboBox"
                )
            ) {
                return false;
            }
        }

        // Terminals accept single-line Cmd+V even when exposing only a custom
        // canvas view (multiline output was already gated earlier).
        if super::is_known_terminal(bundle_id) {
            return true;
        }
        // In browsers, a bare window or non-editable container (AXGroup/etc.)
        // without settable text attributes is not an editable text destination.
        if crate::backend::native::browser::is_known_browser(bundle_id) {
            return false;
        }
        // Custom GPU/native editors (e.g. Zed) expose Paste via the Edit menu.
        (unsafe { ax_menu_bar_paste_enabled(app_elem, deadline) }) == Some(true)
    }

    /// Reads the focused window hash, focused UI element hash, selection
    /// range/text, (for browsers) active `AXWebArea.AXURL`, and (when pasting)
    /// destination editability via Accessibility for a specific application
    /// `pid`, without ever touching the clipboard.
    fn inspect_ax_for_pid(
        pid: i32,
        bundle_id: &str,
        read_selection: bool,
        read_browser_url: bool,
        check_paste_capable: bool,
    ) -> AxFocusSnapshot {
        use core_foundation::base::TCFType as _;
        use core_foundation::string::CFString;

        let unverifiable_snap = || AxFocusSnapshot {
            selection_unverifiable: true,
            ..AxFocusSnapshot::default()
        };

        if pid <= 0 || !crate::backend::native::permissions::check_accessibility() {
            return unverifiable_snap();
        }

        unsafe {
            let Some(app_elem) = CfRef::from_owned(AXUIElementCreateApplication(pid).cast()) else {
                return unverifiable_snap();
            };

            let read_once = |app_elem: *const c_void| -> AxFocusSnapshot {
                let deadline = Instant::now() + Duration::from_millis(120);
                let window_attr = CFString::from_static_string("AXFocusedWindow");
                let mut win_ref: *const c_void = std::ptr::null();
                let window = if prepare_ax_call(app_elem, deadline)
                    && AXUIElementCopyAttributeValue(
                        app_elem,
                        window_attr.as_concrete_TypeRef(),
                        &mut win_ref,
                    ) == 0
                    && !win_ref.is_null()
                {
                    CfRef::from_owned(win_ref)
                } else {
                    None
                };
                let window_id = window.as_ref().map(|w| CFHash(w.as_ptr()) as u64);

                let focused_attr = CFString::from_static_string("AXFocusedUIElement");
                let mut focused_raw: *const c_void = std::ptr::null();
                let focused = if prepare_ax_call(app_elem, deadline)
                    && AXUIElementCopyAttributeValue(
                        app_elem,
                        focused_attr.as_concrete_TypeRef(),
                        &mut focused_raw,
                    ) == 0
                    && !focused_raw.is_null()
                {
                    CfRef::from_owned(focused_raw)
                } else {
                    None
                };
                let element_hash = focused.as_ref().map(|f| CFHash(f.as_ptr()) as u64);
                let (selection_range, selection_marker_bytes, selected_text, selection_unverifiable) =
                    if read_selection {
                        focused
                            .as_ref()
                            .map(|f| read_selected_text_and_range_from_element(f.as_ptr(), deadline))
                            .unwrap_or((None, None, None, true))
                    } else {
                        (None, None, None, true)
                    };
                let ax_url = if read_browser_url {
                    window
                        .as_ref()
                        .and_then(|w| ax_web_area_url(focused.as_ref(), w, deadline))
                } else {
                    None
                };
                let focused_accepts_paste = check_paste_capable.then(|| {
                    let paste_deadline = Instant::now() + Duration::from_millis(100);
                    focused_element_accepts_paste(
                        app_elem,
                        focused.as_ref(),
                        bundle_id,
                        paste_deadline,
                    )
                });
                AxFocusSnapshot {
                    window_id,
                    element_hash,
                    selection_range,
                    selection_marker_bytes,
                    selected_text,
                    selection_unverifiable,
                    ax_url,
                    focused_accepts_paste,
                }
            };

            if read_browser_url {
                // Wake up Chrome / Zen / Firefox AX trees immediately so
                // `AXFocusedUIElement` and `AXWebArea.AXURL` populate, with a
                // tight messaging timeout so a hung browser never stalls capture.
                enable_app_accessibility(
                    app_elem.as_ptr(),
                    Some(Instant::now() + Duration::from_millis(120)),
                );
            }

            let mut result = read_once(app_elem.as_ptr());
            let needs_wakeup = |snap: &AxFocusSnapshot| -> bool {
                let focused_is_window = snap.window_id.is_some()
                    && snap.window_id == snap.element_hash;
                snap.element_hash.is_none()
                    || focused_is_window
                    || (read_browser_url && snap.ax_url.is_none())
            };

            // Electron/Chromium/Gecko apps lazily build their AX tree when
            // `AXEnhancedUserInterface` / `AXManualAccessibility` are set.
            if needs_wakeup(&result)
                || (read_selection && (result.selected_text.is_none() || result.selection_unverifiable))
            {
                enable_app_accessibility(
                    app_elem.as_ptr(),
                    Some(Instant::now() + Duration::from_millis(120)),
                );
                let max_attempts = if !check_paste_capable && needs_wakeup(&result) {
                    10
                } else {
                    1
                };
                for attempt in 0..max_attempts {
                    if attempt > 0 {
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    let retry = read_once(app_elem.as_ptr());
                    let retry_better = retry.element_hash.is_some()
                        && (result.element_hash.is_none()
                            || (result.window_id.is_some()
                                && result.window_id == result.element_hash
                                && retry.element_hash != retry.window_id)
                            || (read_browser_url && result.ax_url.is_none() && retry.ax_url.is_some())
                            || (read_selection
                                && result.selected_text.is_none()
                                && retry.selected_text.is_some())
                            || (read_selection
                                && result.selection_unverifiable
                                && !retry.selection_unverifiable)
                            || (read_selection
                                && result.selection_range.is_none()
                                && result.selection_marker_bytes.is_none()
                                && (retry.selection_range.is_some()
                                    || retry.selection_marker_bytes.is_some())));
                    if retry_better {
                        result = retry;
                    }
                    if !needs_wakeup(&result) {
                        break;
                    }
                }
            }

            result
        }
    }

    /// Reads exact start and end byte payloads from an `AXTextMarkerRangeRef`,
    /// returning `None` if the object is not a valid marker range or either
    /// marker is empty or oversized. Comparing raw marker bytes avoids
    /// `CFHash(AXTextMarkerRangeRef)` collisions across distinct offsets of
    /// equal length.
    unsafe fn copy_ax_marker_range_bytes(marker_range: *const c_void) -> Option<(Vec<u8>, Vec<u8>)> {
        const MAX_MARKER_BYTES: usize = 4096;

        if marker_range.is_null()
            || unsafe { CFGetTypeID(marker_range) != AXTextMarkerRangeGetTypeID() }
        {
            return None;
        }
        let start = unsafe { CfRef::from_owned(AXTextMarkerRangeCopyStartMarker(marker_range))? };
        let end = unsafe { CfRef::from_owned(AXTextMarkerRangeCopyEndMarker(marker_range))? };
        let marker_type = unsafe { AXTextMarkerGetTypeID() };
        if unsafe { CFGetTypeID(start.as_ptr()) != marker_type }
            || unsafe { CFGetTypeID(end.as_ptr()) != marker_type }
        {
            return None;
        }
        let start_len = unsafe { AXTextMarkerGetLength(start.as_ptr()) };
        let end_len = unsafe { AXTextMarkerGetLength(end.as_ptr()) };
        if start_len <= 0
            || end_len <= 0
            || (start_len as usize) > MAX_MARKER_BYTES
            || (end_len as usize) > MAX_MARKER_BYTES
        {
            return None;
        }
        let start_ptr = unsafe { AXTextMarkerGetBytePtr(start.as_ptr()) };
        let end_ptr = unsafe { AXTextMarkerGetBytePtr(end.as_ptr()) };
        if start_ptr.is_null() || end_ptr.is_null() {
            return None;
        }
        let start_bytes =
            unsafe { std::slice::from_raw_parts(start_ptr, start_len as usize) }.to_vec();
        let end_bytes = unsafe { std::slice::from_raw_parts(end_ptr, end_len as usize) }.to_vec();
        Some((start_bytes, end_bytes))
    }

    /// Reads `(AXSelectedTextRange, AXSelectedTextMarkerRange bytes, selected_text, selection_unverifiable)`
    /// from a focused AX element, failing closed for secure password fields,
    /// elements whose role or caret/selection location cannot be verified, or
    /// non-collapsed selections whose text could not be recovered.
    unsafe fn read_selected_text_and_range_from_element(
        focused: *const c_void,
        deadline: Instant,
    ) -> (
        Option<(u64, u64)>,
        Option<(Vec<u8>, Vec<u8>)>,
        Option<String>,
        bool,
    ) {
        use core_foundation::base::TCFType as _;
        use core_foundation::string::CFString;

        let Some(role) = (unsafe { ax_copy_string(focused, "AXRole", deadline) }) else {
            return (None, None, None, true);
        };
        let subrole = unsafe { ax_copy_string(focused, "AXSubrole", deadline) };
        if ax_role_is_secure(Some(role.as_str()), subrole.as_deref()) {
            log::warn!(target: "command", "selection_read_skipped reason=secure_field");
            return (None, None, None, true);
        }

        // 1. Read AXSelectedTextRange (covers both caret position and selection range).
        let range_ref = unsafe { ax_copy_attr(focused, "AXSelectedTextRange", deadline) };
        let selection_range = range_ref.as_ref().and_then(|r| {
            if unsafe { CFGetTypeID(r.as_ptr()) != AXValueGetTypeID() } {
                return None;
            }
            let mut range = AxRange::default();
            let ok = unsafe {
                AXValueGetValue(
                    r.as_ptr(),
                    K_AX_VALUE_TYPE_CF_RANGE,
                    (&mut range as *mut AxRange).cast(),
                ) != 0
            };
            (ok && range.location >= 0 && range.length >= 0)
                .then_some((range.location as u64, range.length as u64))
        });

        // 2. Direct AXSelectedText attribute.
        let mut selected_text = None;
        if unsafe { prepare_ax_call(focused, deadline) } {
            let selected_attr = CFString::from_static_string("AXSelectedText");
            let mut value: *const c_void = std::ptr::null();
            let err = unsafe {
                AXUIElementCopyAttributeValue(
                    focused,
                    selected_attr.as_concrete_TypeRef(),
                    &mut value,
                )
            };
            if err == 0 && !value.is_null() {
                if unsafe { CFGetTypeID(value) == CFStringGetTypeID() } {
                    let cf_str = unsafe { CFString::wrap_under_create_rule(value.cast()) };
                    let text = cf_str.to_string();
                    if !text.is_empty() {
                        selected_text = Some(text);
                    }
                } else {
                    unsafe { CFRelease(value) };
                }
            }
        }

        // 3. Parameterized AXStringForRange fallback using the already-copied
        // AXSelectedTextRange (covers WebKit, Safari, Chrome, and Electron).
        if selected_text.is_none()
            && selection_range.is_some_and(|(_, len)| len > 0)
            && let Some(ref r_ref) = range_ref
            && unsafe { prepare_ax_call(focused, deadline) }
        {
            let string_for_range = CFString::from_static_string("AXStringForRange");
            let mut ranged_text: *const c_void = std::ptr::null();
            let err = unsafe {
                AXUIElementCopyParameterizedAttributeValue(
                    focused,
                    string_for_range.as_concrete_TypeRef(),
                    r_ref.as_ptr(),
                    &mut ranged_text,
                )
            };
            if err == 0 && !ranged_text.is_null() {
                if unsafe { CFGetTypeID(ranged_text) == CFStringGetTypeID() } {
                    let cf_str = unsafe { CFString::wrap_under_create_rule(ranged_text.cast()) };
                    let text = cf_str.to_string();
                    if !text.is_empty() {
                        selected_text = Some(text);
                    }
                } else {
                    unsafe { CFRelease(ranged_text) };
                }
            }
        }

        // 4. If `AXSelectedTextRange` was unavailable on a web/contenteditable
        // element, capture the full start and end marker bytes from
        // `AXSelectedTextMarkerRange` (for both selections and collapsed carets)
        // so moving the caret or identical text elsewhere never collides.
        let selection_marker_bytes = if selection_range.is_none()
            && let Some(marker_range) =
                (unsafe { ax_copy_attr(focused, "AXSelectedTextMarkerRange", deadline) })
        {
            unsafe { copy_ax_marker_range_bytes(marker_range.as_ptr()) }
        } else {
            None
        };

        let non_collapsed_selection = selection_range.is_some_and(|(_, len)| len > 0)
            || selection_marker_bytes
                .as_ref()
                .is_some_and(|(start, end)| start != end);
        let collapsed_with_text = (selection_range.is_some_and(|(_, len)| len == 0)
            || selection_marker_bytes
                .as_ref()
                .is_some_and(|(start, end)| start == end))
            && selected_text.is_some();
        let selection_unverifiable = (selection_range.is_none() && selection_marker_bytes.is_none())
            || (non_collapsed_selection && selected_text.is_none())
            || collapsed_with_text;

        if selection_unverifiable {
            return (None, None, None, true);
        }

        (
            selection_range,
            selection_marker_bytes,
            selected_text,
            false,
        )
    }

    fn current_target_identity_for_paste(
        include_browser_url: bool,
    ) -> (TargetIdentity, Option<bool>) {
        let Some((frontmost, pid)) = frontmost_app_and_pid() else {
            return (TargetIdentity::default(), None);
        };
        let is_browser = include_browser_url
            && crate::backend::native::browser::is_known_browser(&frontmost.bundle_id);
        let allow_selection =
            !is_secure_event_input_enabled() && !is_sensitive_bundle(&frontmost.bundle_id);
        let mut snap = inspect_ax_for_pid(
            pid,
            &frontmost.bundle_id,
            allow_selection,
            is_browser,
            true,
        );
        let used_applescript = is_browser
            && snap.ax_url.is_none()
            && crate::backend::native::browser::supports_applescript_url(&frontmost.bundle_id);
        let url = if is_browser {
            snap.ax_url.clone().or_else(|| {
                used_applescript
                    .then(|| {
                        crate::backend::native::browser::get_frontmost_browser_url(
                            &frontmost.bundle_id,
                            pid,
                        )
                    })
                    .flatten()
            })
        } else {
            None
        };
        if used_applescript {
            // Re-verify frontmost app, window, focused field, and selection
            // after slow AppleScript URL lookup.
            let Some((frontmost_after, pid_after)) = frontmost_app_and_pid() else {
                return (TargetIdentity::default(), None);
            };
            if pid_after != pid || frontmost_after.bundle_id != frontmost.bundle_id {
                return (TargetIdentity::default(), None);
            }
            let allow_after = !is_secure_event_input_enabled()
                && !is_sensitive_bundle(&frontmost_after.bundle_id);
            snap = inspect_ax_for_pid(
                pid_after,
                &frontmost_after.bundle_id,
                allow_after,
                false,
                true,
            );
        }
        let domain = url.as_deref().and_then(crate::backend::browser_domain);
        let document_hash = url.as_deref().map(fnv1a_hash_str);
        let selection_hash = snap.selected_text.as_deref().map(fnv1a_hash_str);
        (
            TargetIdentity {
                app_id: Some(frontmost.bundle_id),
                pid: (pid > 0).then_some(pid as u32),
                window_id: snap.window_id,
                element_hash: snap.element_hash,
                domain,
                document_hash,
                selection_range: snap.selection_range,
                selection_marker_bytes: snap.selection_marker_bytes,
                selection_hash,
                selection_unverifiable: !allow_selection || snap.selection_unverifiable,
            },
            snap.focused_accepts_paste,
        )
    }

    enum FinalTargetCheck {
        Ready,
        TargetChanged,
        Unverifiable,
    }

    /// Single-shot, zero-sleep re-verification of app, PID, window, focused UI
    /// element, selection/caret, browser URL (when exposed via AX), and
    /// editability run directly on the main thread immediately before `Cmd+V`
    /// so no main-queue hop separates final focus verification from key
    /// synthesis. Returns `Unverifiable` whenever final focus cannot be proven
    /// (e.g. own-process target, AX timeout, missing focused element on a
    /// non-terminal, or read-only/secure control) so the overlay offers `[COPY]`.
    fn recheck_target_on_main_before_cmd_v(expected: &TargetIdentity) -> FinalTargetCheck {
        use core_foundation::base::TCFType as _;
        use core_foundation::string::CFString;

        if is_secure_event_input_enabled() {
            return FinalTargetCheck::Unverifiable;
        }
        let Some((frontmost, pid)) = frontmost_app_and_pid() else {
            return FinalTargetCheck::TargetChanged;
        };
        if pid <= 0
            || expected.pid != Some(pid as u32)
            || expected.app_id.as_deref() != Some(frontmost.bundle_id.as_str())
        {
            return FinalTargetCheck::TargetChanged;
        }
        // Never issue synchronous AX IPC against our own process from our own
        // main thread (AppKit services AX on the main thread and would deadlock).
        if pid == std::process::id() as i32
            || is_sensitive_bundle(&frontmost.bundle_id)
            || !crate::backend::native::permissions::check_accessibility()
        {
            return FinalTargetCheck::Unverifiable;
        }

        let Some(app_elem) = (unsafe { CfRef::from_owned(AXUIElementCreateApplication(pid).cast()) })
        else {
            return FinalTargetCheck::Unverifiable;
        };

        let deadline = Instant::now() + Duration::from_millis(80);
        let window_attr = CFString::from_static_string("AXFocusedWindow");
        let focused_attr = CFString::from_static_string("AXFocusedUIElement");
        let read_window_and_focus = || -> (Option<CfRef>, Option<u64>, Option<CfRef>, Option<u64>) {
            let mut win_ref: *const c_void = std::ptr::null();
            let window = unsafe {
                if prepare_ax_call(app_elem.as_ptr(), deadline)
                    && AXUIElementCopyAttributeValue(
                        app_elem.as_ptr(),
                        window_attr.as_concrete_TypeRef(),
                        &mut win_ref,
                    ) == 0
                    && !win_ref.is_null()
                {
                    CfRef::from_owned(win_ref)
                } else {
                    None
                }
            };
            let window_id = window.as_ref().map(|w| unsafe { CFHash(w.as_ptr()) } as u64);

            let mut focused_raw: *const c_void = std::ptr::null();
            let focused = unsafe {
                if prepare_ax_call(app_elem.as_ptr(), deadline)
                    && AXUIElementCopyAttributeValue(
                        app_elem.as_ptr(),
                        focused_attr.as_concrete_TypeRef(),
                        &mut focused_raw,
                    ) == 0
                    && !focused_raw.is_null()
                {
                    CfRef::from_owned(focused_raw)
                } else {
                    None
                }
            };
            let element_hash = focused.as_ref().map(|f| unsafe { CFHash(f.as_ptr()) } as u64);
            (window, window_id, focused, element_hash)
        };

        let (window, window_id, focused, element_hash) = read_window_and_focus();
        if window_id.is_none() {
            return if expected.window_id.is_some() {
                FinalTargetCheck::TargetChanged
            } else {
                FinalTargetCheck::Unverifiable
            };
        }
        if focused.is_none() {
            return if expected.element_hash.is_some() {
                FinalTargetCheck::TargetChanged
            } else {
                FinalTargetCheck::Unverifiable
            };
        }
        if window_id != expected.window_id || element_hash != expected.element_hash {
            return FinalTargetCheck::TargetChanged;
        }

        if !unsafe {
            focused_element_accepts_paste(
                app_elem.as_ptr(),
                focused.as_ref(),
                &frontmost.bundle_id,
                deadline,
            )
        } {
            return FinalTargetCheck::Unverifiable;
        }

        let is_known_browser = crate::backend::native::browser::is_known_browser(&frontmost.bundle_id);
        let (current_domain, current_document_hash) =
            if is_known_browser || expected.domain.is_some() || expected.document_hash.is_some() {
                if !is_known_browser {
                    return FinalTargetCheck::TargetChanged;
                }
                let Some(ref win) = window else {
                    return FinalTargetCheck::Unverifiable;
                };
                let Some(ax_url) = (unsafe { ax_web_area_url(focused.as_ref(), win, deadline) })
                else {
                    return FinalTargetCheck::Unverifiable;
                };
                (
                    crate::backend::browser_domain(&ax_url),
                    Some(fnv1a_hash_str(&ax_url)),
                )
            } else {
                (None, None)
            };

        // Re-read the focused window, focused element, and caret/selection
        // AFTER editability and browser URL queries finish so a field switch
        // or caret move during those AX calls cannot slip through before Cmd+V.
        let (_window_final, window_id_final, focused_final, element_hash_final) =
            read_window_and_focus();
        if window_id_final.is_none() || focused_final.is_none() {
            return FinalTargetCheck::Unverifiable;
        }
        if window_id_final != window_id || element_hash_final != element_hash {
            return FinalTargetCheck::TargetChanged;
        }

        let (selection_range, selection_marker_bytes, selected_text, selection_unverifiable) =
            focused_final
                .as_ref()
                .map(|f| unsafe { read_selected_text_and_range_from_element(f.as_ptr(), deadline) })
                .unwrap_or((None, None, None, true));

        if selection_unverifiable
            || (selection_range.is_none() && selection_marker_bytes.is_none())
        {
            return FinalTargetCheck::Unverifiable;
        }

        // Re-verify the focused window and element AFTER the selection read
        // itself (the prior element handle could still report its old selection
        // if focus moved to another field in the same app mid-read).
        let (_window_post_sel, window_id_post_sel, focused_post_sel, element_hash_post_sel) =
            read_window_and_focus();
        if window_id_post_sel.is_none() || focused_post_sel.is_none() {
            return FinalTargetCheck::Unverifiable;
        }
        if window_id_post_sel != window_id_final || element_hash_post_sel != element_hash_final {
            return FinalTargetCheck::TargetChanged;
        }

        let current = TargetIdentity {
            app_id: Some(frontmost.bundle_id.clone()),
            pid: Some(pid as u32),
            window_id: window_id_post_sel,
            element_hash: element_hash_post_sel,
            domain: current_domain,
            document_hash: current_document_hash,
            selection_range,
            selection_marker_bytes,
            selection_hash: selected_text.as_deref().map(fnv1a_hash_str),
            selection_unverifiable,
        };
        if !expected.matches(&current) {
            return FinalTargetCheck::TargetChanged;
        }
        if is_secure_event_input_enabled() {
            return FinalTargetCheck::Unverifiable;
        }
        if !frontmost_app_and_pid().is_some_and(|(app_after, pid_after)| {
            pid_after == pid && app_after.bundle_id == frontmost.bundle_id
        }) {
            return FinalTargetCheck::TargetChanged;
        }
        FinalTargetCheck::Ready
    }

    pub fn capture_command_context() -> Result<CommandContext, String> {
        let Some((mut frontmost, pid)) = frontmost_app_and_pid() else {
            return Ok(CommandContext::default());
        };
        let secure = is_secure_event_input_enabled();
        let sensitive_app = is_sensitive_bundle(&frontmost.bundle_id);
        if secure {
            log::warn!(target: "command", "selection_read_skipped reason=secure_event_input");
        } else if sensitive_app {
            log::warn!(
                target: "command",
                "selection_read_skipped reason=sensitive_app bundle={}",
                frontmost.bundle_id
            );
        }
        let allow_selection = !secure && !sensitive_app;

        let is_browser = crate::backend::native::browser::is_known_browser(&frontmost.bundle_id);
        // Capture focused identity, selection range/text, and (for browsers) AX
        // URL exclusively through Accessibility APIs without touching clipboard.
        let snap_before = inspect_ax_for_pid(
            pid,
            &frontmost.bundle_id,
            allow_selection,
            is_browser,
            false,
        );
        let window_id = snap_before.window_id;
        let element_hash = snap_before.element_hash;
        let selection_range = snap_before.selection_range;
        let selection_marker_bytes = snap_before.selection_marker_bytes;
        let selected_before = snap_before.selected_text;
        let selection_unverifiable_before = snap_before.selection_unverifiable;
        let ax_url_before = snap_before.ax_url;

        let (domain, document_hash) = if is_browser {
            let used_applescript = ax_url_before.is_none()
                && crate::backend::native::browser::supports_applescript_url(&frontmost.bundle_id);
            let url_before = ax_url_before.or_else(|| {
                used_applescript
                    .then(|| {
                        crate::backend::native::browser::get_frontmost_browser_url(
                            &frontmost.bundle_id,
                            pid,
                        )
                    })
                    .flatten()
            });

            // Re-verify focused app identity FIRST before any second-pass AX
            // selection read so a focus switch to a password manager never reads it.
            let Some((frontmost_after, pid_after)) = frontmost_app_and_pid() else {
                log::warn!(target: "command", "command_context_discarded reason=target_changed_during_capture");
                return Ok(CommandContext {
                    frontmost: Some(frontmost),
                    selected_text: None,
                    target: TargetIdentity::default(),
                });
            };
            if pid_after != pid || frontmost_after.bundle_id != frontmost.bundle_id {
                log::warn!(target: "command", "command_context_discarded reason=target_changed_during_capture");
                return Ok(CommandContext {
                    frontmost: Some(frontmost_after),
                    selected_text: None,
                    target: TargetIdentity::default(),
                });
            }
            let allow_selection_after = allow_selection
                && !is_secure_event_input_enabled()
                && !is_sensitive_bundle(&frontmost_after.bundle_id);
            let snap_after = inspect_ax_for_pid(
                pid_after,
                &frontmost_after.bundle_id,
                allow_selection_after,
                is_browser,
                false,
            );
            let url_after = if url_before.is_some() {
                snap_after.ax_url.or_else(|| {
                    used_applescript
                        .then(|| {
                            crate::backend::native::browser::get_frontmost_browser_url(
                                &frontmost.bundle_id,
                                pid_after,
                            )
                        })
                        .flatten()
                })
            } else {
                None
            };

            if snap_after.window_id != window_id
                || snap_after.element_hash != element_hash
                || snap_after.selection_range != selection_range
                || snap_after.selection_marker_bytes != selection_marker_bytes
                || snap_after.selected_text != selected_before
                || snap_after.selection_unverifiable != selection_unverifiable_before
                || (url_before.is_some() && url_after != url_before)
            {
                log::warn!(target: "command", "command_context_discarded reason=target_changed_during_capture");
                return Ok(CommandContext {
                    frontmost: Some(frontmost_after),
                    selected_text: None,
                    target: TargetIdentity::default(),
                });
            }
            let domain = url_before
                .as_deref()
                .and_then(crate::backend::browser_domain);
            let doc_hash = url_before.as_deref().map(fnv1a_hash_str);
            frontmost.url = url_before;
            (domain, doc_hash)
        } else {
            (None, None)
        };

        let selected_text = if allow_selection {
            selected_before
        } else {
            None
        };
        let selection_hash = selected_text.as_deref().map(fnv1a_hash_str);
        frontmost.domain = domain.clone();
        let target = TargetIdentity {
            app_id: Some(frontmost.bundle_id.clone()),
            pid: (pid > 0).then_some(pid as u32),
            window_id,
            element_hash,
            domain,
            document_hash,
            selection_range: allow_selection.then_some(selection_range).flatten(),
            selection_marker_bytes: allow_selection.then_some(selection_marker_bytes).flatten(),
            selection_hash,
            selection_unverifiable: !allow_selection || selection_unverifiable_before,
        };

        Ok(CommandContext {
            frontmost: Some(frontmost),
            selected_text,
            target,
        })
    }

    const SCREEN_CONTEXT_TIMEOUT: Duration = Duration::from_millis(1000);
    /// Budget reserved from `SCREEN_CONTEXT_TIMEOUT` for final target
    /// re-verification (including optional bounded browser URL lookup).
    const SCREEN_CONTEXT_VERIFY_RESERVE: Duration = Duration::from_millis(250);
    const SCREEN_CONTEXT_IPC_TIMEOUT_SECS: f32 = 0.15;
    const SCREEN_CONTEXT_MAX_NODES: usize = 1000;
    const SCREEN_CONTEXT_MAX_DEPTH: usize = 50;
    const SCREEN_CONTEXT_PARENT_HOPS: usize = 64;
    const SCREEN_CONTEXT_MAX_CHARS: usize = 8_000;
    const SCREEN_CONTEXT_MAX_DRAFT_CHARS: usize = 2_000;
    const SCREEN_CONTEXT_MAX_LEAF_CHARS: usize = 1_000;
    const SCREEN_CONTEXT_HEAD_CHILDREN: usize = 8;
    const SCREEN_CONTEXT_TAIL_CHILDREN: usize = 40;
    const SCREEN_CONTEXT_PASS1_MIN_CHARS: usize = 400;

    /// Bundle IDs / prefixes of password managers and secret vaults whose
    /// window contents are never read for Command Mode screen context.
    const SENSITIVE_BUNDLE_PREFIXES: &[&str] = &[
        "com.1password.",
        "com.agilebits.",
        "com.bitwarden.",
        "com.apple.keychainaccess",
        "com.apple.passwords",
        "org.keepassxc.",
        "com.lastpass.",
        "com.dashlane.",
        "in.sinew.enpass",
        "com.nordpass.",
        "me.proton.pass",
        "com.keepersecurity.",
    ];

    fn is_sensitive_bundle(bundle_id: &str) -> bool {
        let lower = bundle_id.to_ascii_lowercase();
        SENSITIVE_BUNDLE_PREFIXES
            .iter()
            .any(|prefix| lower == *prefix || lower.starts_with(prefix))
    }

    /// RAII guard for a retained CoreFoundation / AXUIElement reference.
    struct CfRef(*const c_void);

    impl CfRef {
        /// Takes ownership of an already-retained (`Copy` / `Create` rule) CF ref.
        unsafe fn from_owned(ptr: *const c_void) -> Option<Self> {
            (!ptr.is_null()).then_some(Self(ptr))
        }

        /// Retains a borrowed CF ref (such as an element inside a `CFArray`).
        unsafe fn retain_borrowed(ptr: *const c_void) -> Option<Self> {
            if ptr.is_null() {
                return None;
            }
            Some(Self(unsafe { CFRetain(ptr) }))
        }

        fn as_ptr(&self) -> *const c_void {
            self.0
        }

        fn equals(&self, other: &Self) -> bool {
            unsafe { CFEqual(self.0, other.0) != 0 }
        }
    }

    impl Drop for CfRef {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { CFRelease(self.0) };
            }
        }
    }

    const K_AX_VALUE_TYPE_CG_POINT: u32 = 1;
    const K_AX_VALUE_TYPE_CG_SIZE: u32 = 2;
    const K_AX_VALUE_TYPE_CG_RECT: u32 = 3;
    const K_AX_VALUE_TYPE_CF_RANGE: u32 = 4;

    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default)]
    struct AxPoint {
        x: f64,
        y: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default)]
    struct AxSize {
        width: f64,
        height: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default)]
    struct AxRect {
        origin: AxPoint,
        size: AxSize,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default)]
    struct AxRange {
        location: isize,
        length: isize,
    }

    impl AxRect {
        fn is_valid(self) -> bool {
            self.origin.x.is_finite()
                && self.origin.y.is_finite()
                && self.size.width.is_finite()
                && self.size.height.is_finite()
                && self.size.width > 0.0
                && self.size.height > 0.0
        }

        fn max_x(self) -> f64 {
            self.origin.x + self.size.width
        }

        fn max_y(self) -> f64 {
            self.origin.y + self.size.height
        }

        fn intersects(self, other: AxRect) -> bool {
            self.origin.x < other.max_x()
                && self.max_x() > other.origin.x
                && self.origin.y < other.max_y()
                && self.max_y() > other.origin.y
        }

        fn intersect(self, other: AxRect) -> Option<AxRect> {
            let x1 = self.origin.x.max(other.origin.x);
            let y1 = self.origin.y.max(other.origin.y);
            let x2 = self.max_x().min(other.max_x());
            let y2 = self.max_y().min(other.max_y());
            let rect = AxRect {
                origin: AxPoint { x: x1, y: y1 },
                size: AxSize {
                    width: x2 - x1,
                    height: y2 - y1,
                },
            };
            rect.is_valid().then_some(rect)
        }
    }

    /// Clamps `elem`'s AX messaging timeout to the remaining time before
    /// `deadline` (keeping it strictly positive so `0.0` never resets to the
    /// 6 s macOS global default). Returns `false` if less than 1 ms remains
    /// or if setting the AX timeout fails, so the caller skips the IPC.
    unsafe fn prepare_ax_call(elem: *const c_void, deadline: Instant) -> bool {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return false;
        };
        if remaining < Duration::from_millis(1) {
            return false;
        }
        let secs = remaining
            .as_secs_f32()
            .min(SCREEN_CONTEXT_IPC_TIMEOUT_SECS);
        unsafe { AXUIElementSetMessagingTimeout(elem, secs) == 0 }
    }

    unsafe fn ax_copy_attr(
        elem: *const c_void,
        attr: &'static str,
        deadline: Instant,
    ) -> Option<CfRef> {
        use core_foundation::base::TCFType as _;
        use core_foundation::string::CFString;

        if !unsafe { prepare_ax_call(elem, deadline) } {
            return None;
        }
        let name = CFString::from_static_string(attr);
        let mut raw: *const c_void = std::ptr::null();
        let err = unsafe {
            AXUIElementCopyAttributeValue(elem, name.as_concrete_TypeRef(), &mut raw)
        };
        if err != 0 || raw.is_null() {
            return None;
        }
        if Instant::now() >= deadline {
            unsafe { CFRelease(raw) };
            return None;
        }
        unsafe { CfRef::from_owned(raw) }
    }

    unsafe fn ax_copy_element(
        elem: *const c_void,
        attr: &'static str,
        deadline: Instant,
    ) -> Option<CfRef> {
        let value = unsafe { ax_copy_attr(elem, attr, deadline)? };
        if unsafe { CFGetTypeID(value.as_ptr()) == AXUIElementGetTypeID() } {
            Some(value)
        } else {
            None
        }
    }

    unsafe fn ax_copy_string(
        elem: *const c_void,
        attr: &'static str,
        deadline: Instant,
    ) -> Option<String> {
        use core_foundation::base::TCFType as _;
        use core_foundation::string::CFString;

        if !unsafe { prepare_ax_call(elem, deadline) } {
            return None;
        }
        let name = CFString::from_static_string(attr);
        let mut raw: *const c_void = std::ptr::null();
        let err = unsafe {
            AXUIElementCopyAttributeValue(elem, name.as_concrete_TypeRef(), &mut raw)
        };
        if err != 0 || raw.is_null() {
            return None;
        }
        if Instant::now() >= deadline {
            unsafe { CFRelease(raw) };
            return None;
        }
        if unsafe { CFGetTypeID(raw) != CFStringGetTypeID() } {
            unsafe { CFRelease(raw) };
            return None;
        }
        let cf_str = unsafe { CFString::wrap_under_create_rule(raw.cast()) };
        let s = cf_str.to_string();
        (!s.trim().is_empty()).then_some(s)
    }

    unsafe fn ax_copy_rect(elem: *const c_void, deadline: Instant) -> Option<AxRect> {
        let ax_val_type = unsafe { AXValueGetTypeID() };
        if let Some(frame_ref) = (unsafe { ax_copy_attr(elem, "AXFrame", deadline) })
            && unsafe { CFGetTypeID(frame_ref.as_ptr()) == ax_val_type }
        {
            let mut rect = AxRect::default();
            if unsafe {
                AXValueGetValue(
                    frame_ref.as_ptr(),
                    K_AX_VALUE_TYPE_CG_RECT,
                    (&mut rect as *mut AxRect).cast(),
                ) != 0
            } && rect.is_valid()
            {
                return Some(rect);
            }
        }

        let pos_ref = unsafe { ax_copy_attr(elem, "AXPosition", deadline)? };
        let size_ref = unsafe { ax_copy_attr(elem, "AXSize", deadline)? };
        if unsafe {
            CFGetTypeID(pos_ref.as_ptr()) != ax_val_type
                || CFGetTypeID(size_ref.as_ptr()) != ax_val_type
        } {
            return None;
        }
        let mut origin = AxPoint::default();
        let mut size = AxSize::default();
        let ok = unsafe {
            AXValueGetValue(
                pos_ref.as_ptr(),
                K_AX_VALUE_TYPE_CG_POINT,
                (&mut origin as *mut AxPoint).cast(),
            ) != 0
                && AXValueGetValue(
                    size_ref.as_ptr(),
                    K_AX_VALUE_TYPE_CG_SIZE,
                    (&mut size as *mut AxSize).cast(),
                ) != 0
        };
        if !ok {
            return None;
        }
        let rect = AxRect { origin, size };
        rect.is_valid().then_some(rect)
    }

    /// Reads an `AXURL` attribute (either `CFURLRef` or `CFStringRef`) from an
    /// `AXWebArea` or window element without spawning `osascript`.
    unsafe fn ax_copy_url(elem: *const c_void, deadline: Instant) -> Option<String> {
        use core_foundation::base::TCFType as _;
        use core_foundation::string::CFString;

        let val = unsafe { ax_copy_attr(elem, "AXURL", deadline)? };
        let ty = unsafe { CFGetTypeID(val.as_ptr()) };
        let s = if ty == unsafe { CFURLGetTypeID() } {
            let cf_str_ptr = unsafe { CFURLGetString(val.as_ptr()) };
            if cf_str_ptr.is_null() {
                return None;
            }
            unsafe { CFString::wrap_under_get_rule(cf_str_ptr.cast()) }.to_string()
        } else if ty == unsafe { CFStringGetTypeID() } {
            unsafe { CFString::wrap_under_get_rule(val.as_ptr().cast()) }.to_string()
        } else {
            return None;
        };
        let trimmed = s.trim();
        if trimmed.is_empty() || crate::backend::browser_domain(trimmed).is_none() {
            None
        } else {
            Some(trimmed.to_string())
        }
    }

    /// Reads the active top-level tab URL directly from Accessibility by
    /// walking all the way up from `focused` to `window` and keeping the
    /// **outermost** `AXWebArea` ancestor's `AXURL`.
    ///
    /// Never stops at an inner embedded iframe `AXWebArea`, and never guesses
    /// an arbitrary first `AXWebArea` child via window BFS (which can hit a
    /// sidebar, extension, or background tab). When `focused` is confirmed to
    /// be inside `window` with no `AXWebArea` ancestor (e.g. native browser
    /// toolbar chrome), falls back only to `window`'s own `AXURL`/`AXDocument`.
    unsafe fn ax_web_area_url(
        focused: Option<&CfRef>,
        window: &CfRef,
        deadline: Instant,
    ) -> Option<String> {
        let f = focused?;
        if Instant::now() >= deadline {
            return None;
        }

        let mut outermost_web_area_url: Option<String> = None;
        let mut saw_web_area = false;
        let mut reached_window = f.equals(window);

        if !reached_window {
            let f_role = unsafe { ax_copy_string(f.as_ptr(), "AXRole", deadline) }?;
            if f_role == "AXWebArea" {
                saw_web_area = true;
                outermost_web_area_url = unsafe { ax_copy_url(f.as_ptr(), deadline) };
            }
            const MAX_URL_PARENT_HOPS: usize = 256;
            let mut cursor = unsafe { ax_copy_element(f.as_ptr(), "AXParent", deadline) };
            for _ in 0..MAX_URL_PARENT_HOPS {
                if Instant::now() >= deadline {
                    return None;
                }
                let Some(node) = cursor else {
                    break;
                };
                if node.equals(window) {
                    reached_window = true;
                    break;
                }
                // Fail closed if any ancestor's AXRole cannot be read so an
                // outer `AXWebArea` can never be skipped in favor of an inner
                // embedded iframe.
                let role = unsafe { ax_copy_string(node.as_ptr(), "AXRole", deadline) }?;
                if role == "AXWebArea" {
                    saw_web_area = true;
                    // Always overwrite with the outermost `AXWebArea`'s URL so
                    // an embedded iframe URL never survives if the top-level
                    // tab `AXWebArea` fails to expose a valid URL.
                    outermost_web_area_url = unsafe { ax_copy_url(node.as_ptr(), deadline) };
                }
                cursor = unsafe { ax_copy_element(node.as_ptr(), "AXParent", deadline) };
            }
        }

        if !reached_window {
            return None;
        }

        if saw_web_area {
            return outermost_web_area_url;
        }

        // Focused element is inside `window` outside any web area (e.g. native
        // address bar); check only `window`'s own active document attributes.
        if let Some(url) = unsafe { ax_copy_url(window.as_ptr(), deadline) } {
            return Some(url);
        }
        if let Some(doc) = unsafe { ax_copy_string(window.as_ptr(), "AXDocument", deadline) }
            && crate::backend::browser_domain(&doc).is_some()
        {
            return Some(doc);
        }
        None
    }

    /// Reads `[AXRole, AXSubrole, AXFrame, AXPosition, AXSize]` in a single
    /// batched Mach IPC call (`AXUIElementCopyMultipleAttributeValues`),
    /// cutting per-node traversal latency ~4× on Chromium, Gecko/Zen, and
    /// Electron trees.
    unsafe fn ax_read_node_header(
        elem: *const c_void,
        deadline: Instant,
    ) -> Option<(String, Option<String>, Option<AxRect>)> {
        use core_foundation::array::CFArray;
        use core_foundation::base::TCFType as _;
        use core_foundation::string::CFString;

        if !unsafe { prepare_ax_call(elem, deadline) } {
            return None;
        }
        let attrs = CFArray::from_CFTypes(&[
            CFString::from_static_string("AXRole"),
            CFString::from_static_string("AXSubrole"),
            CFString::from_static_string("AXFrame"),
            CFString::from_static_string("AXPosition"),
            CFString::from_static_string("AXSize"),
        ]);
        let mut raw_values: *const c_void = std::ptr::null();
        let err = unsafe {
            AXUIElementCopyMultipleAttributeValues(
                elem,
                attrs.as_concrete_TypeRef().cast(),
                0,
                &mut raw_values,
            )
        };
        if err != 0 || raw_values.is_null() {
            // Fall back to single-attribute reads if an element doesn't support batching.
            let role = unsafe { ax_copy_string(elem, "AXRole", deadline)? };
            let subrole = unsafe { ax_copy_string(elem, "AXSubrole", deadline) };
            let rect = unsafe { ax_copy_rect(elem, deadline) };
            return Some((role, subrole, rect));
        }
        let Some(arr) = (unsafe { CfRef::from_owned(raw_values) }) else {
            return None;
        };
        if Instant::now() >= deadline
            || unsafe { CFGetTypeID(arr.as_ptr()) != CFArrayGetTypeID() }
            || unsafe { CFArrayGetCount(arr.as_ptr()) } < 5
        {
            return None;
        }

        let str_type = unsafe { CFStringGetTypeID() };
        let ax_val_type = unsafe { AXValueGetTypeID() };
        let read_str_at = |idx: isize| -> Option<String> {
            let item = unsafe { CFArrayGetValueAtIndex(arr.as_ptr(), idx) };
            if item.is_null() || unsafe { CFGetTypeID(item) != str_type } {
                return None;
            }
            let s = unsafe { CFString::wrap_under_get_rule(item.cast()) }.to_string();
            (!s.trim().is_empty()).then_some(s)
        };

        let role = read_str_at(0)?;
        let subrole = read_str_at(1);
        let mut rect = None;
        let frame_item = unsafe { CFArrayGetValueAtIndex(arr.as_ptr(), 2) };
        if !frame_item.is_null() && unsafe { CFGetTypeID(frame_item) == ax_val_type } {
            let mut r = AxRect::default();
            if unsafe {
                AXValueGetValue(
                    frame_item,
                    K_AX_VALUE_TYPE_CG_RECT,
                    (&mut r as *mut AxRect).cast(),
                ) != 0
            } && r.is_valid()
            {
                rect = Some(r);
            }
        }
        if rect.is_none() {
            let pos_item = unsafe { CFArrayGetValueAtIndex(arr.as_ptr(), 3) };
            let size_item = unsafe { CFArrayGetValueAtIndex(arr.as_ptr(), 4) };
            if !pos_item.is_null()
                && !size_item.is_null()
                && unsafe {
                    CFGetTypeID(pos_item) == ax_val_type && CFGetTypeID(size_item) == ax_val_type
                }
            {
                let mut origin = AxPoint::default();
                let mut size = AxSize::default();
                let ok = unsafe {
                    AXValueGetValue(
                        pos_item,
                        K_AX_VALUE_TYPE_CG_POINT,
                        (&mut origin as *mut AxPoint).cast(),
                    ) != 0
                        && AXValueGetValue(
                            size_item,
                            K_AX_VALUE_TYPE_CG_SIZE,
                            (&mut size as *mut AxSize).cast(),
                        ) != 0
                };
                if ok {
                    let candidate = AxRect { origin, size };
                    if candidate.is_valid() {
                        rect = Some(candidate);
                    }
                }
            }
        }
        Some((role, subrole, rect))
    }

    /// Reads visible text from a text-bearing element, honoring
    /// `AXVisibleCharacterRange` via `AXStringForRange` (or UTF-16 slice
    /// fallback) so scrolled-off text outside the viewport is never leaked.
    /// Scrollable text areas and documents without `AXVisibleCharacterRange`
    /// return `None` rather than falling back to their full offscreen `AXValue`.
    unsafe fn ax_read_visible_text(
        elem: *const c_void,
        role: Option<&str>,
        max_chars: usize,
        deadline: Instant,
    ) -> Option<String> {
        use core_foundation::base::TCFType as _;
        use core_foundation::string::CFString;

        if let Some(range_ref) = (unsafe { ax_copy_attr(elem, "AXVisibleCharacterRange", deadline) })
            && unsafe { CFGetTypeID(range_ref.as_ptr()) == AXValueGetTypeID() }
        {
            let mut range = AxRange::default();
            if unsafe {
                AXValueGetValue(
                    range_ref.as_ptr(),
                    K_AX_VALUE_TYPE_CF_RANGE,
                    (&mut range as *mut AxRange).cast(),
                ) != 0
            } {
                if range.location < 0 || range.length <= 0 {
                    return None;
                }
                if !unsafe { prepare_ax_call(elem, deadline) } {
                    return None;
                }
                let string_for_range = CFString::from_static_string("AXStringForRange");
                let mut ranged_raw: *const c_void = std::ptr::null();
                let err = unsafe {
                    AXUIElementCopyParameterizedAttributeValue(
                        elem,
                        string_for_range.as_concrete_TypeRef(),
                        range_ref.as_ptr(),
                        &mut ranged_raw,
                    )
                };
                if err == 0 && !ranged_raw.is_null() {
                    if Instant::now() >= deadline {
                        unsafe { CFRelease(ranged_raw) };
                        return None;
                    }
                    if unsafe { CFGetTypeID(ranged_raw) == CFStringGetTypeID() } {
                        let cf_str = unsafe { CFString::wrap_under_create_rule(ranged_raw.cast()) };
                        return normalize_ax_text(&cf_str.to_string(), max_chars);
                    }
                    unsafe { CFRelease(ranged_raw) };
                }
                // If `AXStringForRange` is unsupported, clamp `AXValue` to the
                // reported visible UTF-16 character range rather than leaking
                // offscreen text.
                let full = unsafe { ax_copy_string(elem, "AXValue", deadline)? };
                let utf16: Vec<u16> = full.encode_utf16().collect();
                let start = (range.location as usize).min(utf16.len());
                let end = start.saturating_add(range.length as usize).min(utf16.len());
                if start >= end {
                    return None;
                }
                let sliced = String::from_utf16_lossy(&utf16[start..end]);
                return normalize_ax_text(&sliced, max_chars);
            }
        }

        // Editable text fields and scrollable areas/documents that omit
        // `AXVisibleCharacterRange` may hold offscreen or horizontally scrolled
        // text in `AXValue`; never read full `AXValue` without a verifiable
        // visible range.
        if matches!(
            role,
            Some(
                "AXTextArea"
                    | "AXTextField"
                    | "AXComboBox"
                    | "AXWebArea"
                    | "AXDocument"
                    | "AXScrollArea"
            )
        ) {
            return None;
        }

        unsafe { ax_copy_string(elem, "AXValue", deadline) }
            .and_then(|s| normalize_ax_text(&s, max_chars))
    }

    /// Returns `Some(children)` when `attr` is supported (including an empty
    /// list), or `None` when the element does not expose `attr`.
    unsafe fn ax_copy_visible_children(
        elem: *const c_void,
        deadline: Instant,
    ) -> Option<Vec<CfRef>> {
        let arr = unsafe { ax_copy_attr(elem, "AXVisibleChildren", deadline)? };
        if unsafe { CFGetTypeID(arr.as_ptr()) != CFArrayGetTypeID() } {
            return None;
        }
        let count = unsafe { CFArrayGetCount(arr.as_ptr()) };
        if count <= 0 {
            return Some(Vec::new());
        }
        let count = count as usize;
        let ax_type = unsafe { AXUIElementGetTypeID() };
        let mut out = Vec::with_capacity(count.min(64));
        for idx in 0..count {
            if Instant::now() >= deadline {
                break;
            }
            let item = unsafe { CFArrayGetValueAtIndex(arr.as_ptr(), idx as isize) };
            if item.is_null() || unsafe { CFGetTypeID(item) != ax_type } {
                continue;
            }
            if let Some(retained) = unsafe { CfRef::retain_borrowed(item) } {
                out.push(retained);
            }
        }
        Some(out)
    }

    fn normalize_ax_text(raw: &str, max_chars: usize) -> Option<String> {
        let mut out = String::new();
        let mut prev_space = false;
        let mut count = 0usize;
        for ch in raw.chars() {
            if ch == '\0' {
                continue;
            }
            if ch == '\n' || ch == '\r' {
                if !out.ends_with('\n') && !out.is_empty() {
                    if count >= max_chars {
                        break;
                    }
                    out.push('\n');
                    count += 1;
                }
                prev_space = false;
                continue;
            }
            if ch.is_whitespace() {
                if !prev_space && !out.is_empty() && !out.ends_with('\n') {
                    if count >= max_chars {
                        break;
                    }
                    out.push(' ');
                    count += 1;
                    prev_space = true;
                }
                continue;
            }
            if ch.is_control() {
                continue;
            }
            if count >= max_chars {
                break;
            }
            out.push(ch);
            count += 1;
            prev_space = false;
        }
        let trimmed = out.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    }

    fn ax_role_is_secure(role: Option<&str>, subrole: Option<&str>) -> bool {
        matches!(role, Some("AXSecureTextField")) || matches!(subrole, Some("AXSecureTextField"))
    }

    fn ax_role_is_skipped_chrome(role: Option<&str>, subrole: Option<&str>) -> bool {
        if matches!(
            role,
            Some(
                "AXMenuBar"
                    | "AXMenu"
                    | "AXMenuItem"
                    | "AXScrollBar"
                    | "AXValueIndicator"
                    | "AXRuler"
                    | "AXGrowArea"
                    | "AXSplitter"
                    | "AXBusyIndicator"
                    | "AXProgressIndicator"
                    | "AXHelpTag"
                    | "AXImage"
                    | "AXToolbar"
            )
        ) {
            return true;
        }
        matches!(
            subrole,
            Some(
                "AXLandmarkNavigation"
                    | "AXLandmarkBanner"
                    | "AXLandmarkContentInfo"
                    | "AXCloseButton"
                    | "AXMinimizeButton"
                    | "AXFullScreenButton"
                    | "AXZoomButton"
            )
        )
    }

    /// Native AppKit virtualized containers that reliably populate
    /// `AXVisibleChildren`. Excludes `AXWebArea`, `AXGroup`, and `AXDocument`
    /// because Chromium/Electron and Gecko/Zen either omit or return empty
    /// `AXVisibleChildren` on web containers while exposing visible DOM nodes
    /// through viewport-filtered `AXChildren`.
    fn ax_role_prefers_visible_children(role: Option<&str>) -> bool {
        matches!(role, Some("AXList" | "AXTable" | "AXOutline"))
    }

    /// Structural non-clipping web/React wrappers (`display: contents`, flex
    /// containers) that may report no bounds while enclosing visible text nodes.
    fn ax_role_is_transparent_wrapper(role: Option<&str>) -> bool {
        matches!(
            role,
            Some(
                "AXGroup"
                    | "AXGenericElement"
                    | "AXUnknown"
                    | "AXSection"
                    | "AXMain"
                    | "AXArticle"
                    | "AXRegion"
                    | "AXHeading"
                    | "AXLink"
            )
        )
    }

    fn ax_role_is_leaf_text(role: Option<&str>) -> bool {
        matches!(
            role,
            Some(
                "AXStaticText"
                    | "AXTextField"
                    | "AXTextArea"
                    | "AXHeading"
                    | "AXLink"
                    | "AXCell"
                    | "AXRadioButton"
                    | "AXCheckBox"
                    | "AXPopUpButton"
            )
        )
    }

    fn ax_role_clips_viewport(role: Option<&str>) -> bool {
        matches!(
            role,
            Some(
                "AXWindow"
                    | "AXScrollArea"
                    | "AXWebArea"
                    | "AXList"
                    | "AXTable"
                    | "AXOutline"
                    | "AXDocument"
                    | "AXSplitGroup"
                    | "AXTabGroup"
            )
        )
    }

    /// Walks up `AXParent` from `focused` to find the primary content pane
    /// containing the focused input (e.g. the active chat pane inside an
    /// `AXSplitGroup`, or an `AXLandmarkMain` / `AXWebArea` / `AXDialog`) so
    /// sidebar channel lists never crowd out the active conversation. Requires
    /// a complete parent chain all the way to `window` and rejects any root
    /// behind an unverifiable or fully clipped ancestor.
    unsafe fn find_primary_content_root(
        focused: &CfRef,
        window: &CfRef,
        window_viewport: Option<AxRect>,
        deadline: Instant,
    ) -> Option<(CfRef, Option<AxRect>)> {
        let mut chain: Vec<(CfRef, Option<String>, Option<String>, Option<AxRect>)> = Vec::new();
        let mut reached_window = false;
        let mut cursor = unsafe { ax_copy_element(focused.as_ptr(), "AXParent", deadline) };
        for _ in 0..SCREEN_CONTEXT_PARENT_HOPS {
            if Instant::now() >= deadline {
                return None;
            }
            let Some(node) = cursor else {
                break;
            };
            if node.equals(window) {
                reached_window = true;
                break;
            }
            let (role, subrole, rect) = match unsafe { ax_read_node_header(node.as_ptr(), deadline) }
            {
                Some((r, sr, rc)) => (Some(r), sr, rc),
                None => (None, None, None),
            };
            let next_parent = unsafe { ax_copy_element(node.as_ptr(), "AXParent", deadline) };
            chain.push((node, role, subrole, rect));
            cursor = next_parent;
        }
        if !reached_window {
            return None;
        }

        let mut picked: Option<usize> = None;

        // Prefer the outermost pane that sits directly inside an `AXSplitGroup`
        // (e.g. Messages / Slack / Discord / Telegram / Mail conversation pane).
        for idx in (0..chain.len()).rev() {
            if idx + 1 < chain.len()
                && chain[idx + 1].1.as_deref() == Some("AXSplitGroup")
            {
                picked = Some(idx);
                break;
            }
        }

        // Next prefer an explicit main landmark, dialog/sheet, or web area.
        if picked.is_none() {
            for idx in (0..chain.len()).rev() {
                let role = chain[idx].1.as_deref();
                let subrole = chain[idx].2.as_deref();
                if subrole == Some("AXLandmarkMain")
                    || matches!(role, Some("AXWebArea" | "AXSheet" | "AXDialog"))
                {
                    picked = Some(idx);
                    break;
                }
            }
        }

        let idx = picked?;
        let mut root_viewport = window_viewport;
        for ancestor in chain[(idx + 1)..].iter().rev() {
            let role = ancestor.1.as_deref()?;
            if ax_role_clips_viewport(Some(role)) {
                let vp = root_viewport?;
                let rect = ancestor.3?;
                root_viewport = Some(vp.intersect(rect)?);
            }
        }
        Some((chain.swap_remove(idx).0, root_viewport))
    }

    struct AxWalker<'a> {
        deadline: Instant,
        visited: usize,
        char_budget: usize,
        lines: Vec<String>,
        focused: Option<&'a CfRef>,
        skip_subtree: Option<&'a CfRef>,
    }

    impl<'a> AxWalker<'a> {
        fn exhausted(&self) -> bool {
            self.visited >= SCREEN_CONTEXT_MAX_NODES
                || self.char_budget == 0
                || Instant::now() >= self.deadline
        }

        fn push_line(&mut self, text: String) {
            if self.char_budget == 0 || text.is_empty() {
                return;
            }
            if self.lines.last().is_some_and(|prev| prev == &text) {
                return;
            }
            let take_len = text.chars().count();
            if take_len > self.char_budget {
                let truncated: String = text.chars().take(self.char_budget).collect();
                let trimmed = truncated.trim_end().to_string();
                if !trimmed.is_empty() {
                    self.lines.push(trimmed);
                }
                self.char_budget = 0;
                return;
            }
            self.char_budget = self.char_budget.saturating_sub(take_len + 1);
            self.lines.push(text);
        }

        /// For long vertically scrolled child arrays (such as X.com feeds or
        /// chat timelines where children `0..k` are scrolled above `vp`), uses
        /// at most 10 binary-search probes to jump near the first child whose
        /// bottom edge enters `vp.origin.y`.
        unsafe fn find_scrolled_start_idx(
            &self,
            arr: *const c_void,
            count: isize,
            vp: AxRect,
            ax_type: usize,
        ) -> isize {
            if count <= 24 || self.exhausted() {
                return 0;
            }
            let rect_at = |idx: isize| -> Option<AxRect> {
                if Instant::now() >= self.deadline {
                    return None;
                }
                let item = unsafe { CFArrayGetValueAtIndex(arr, idx) };
                if item.is_null() || unsafe { CFGetTypeID(item) != ax_type } {
                    return None;
                }
                let child = unsafe { CfRef::retain_borrowed(item)? };
                unsafe { ax_copy_rect(child.as_ptr(), self.deadline) }
            };
            let (Some(first_r), Some(last_r)) = (rect_at(0), rect_at(count - 1)) else {
                return 0;
            };
            if first_r.max_y() > vp.origin.y || last_r.max_y() <= vp.origin.y {
                return 0;
            }
            let mut lo = 0isize;
            let mut hi = count - 1;
            for _ in 0..10 {
                if hi - lo <= 2 || Instant::now() >= self.deadline {
                    break;
                }
                let mid = lo + (hi - lo) / 2;
                match rect_at(mid) {
                    Some(r) if r.max_y() <= vp.origin.y => lo = mid,
                    Some(_) => hi = mid,
                    None => return 0,
                }
            }
            // Step back a couple items to account for variable-height rows.
            lo.saturating_sub(2)
        }

        /// Streams fallback `AXChildren` against a verified `vp`, reading each
        /// child's batched `[AXRole, AXSubrole, AXFrame, AXPosition, AXSize]`
        /// once and passing it straight into `walk_node` (1 IPC per child).
        unsafe fn walk_fallback_children(&mut self, elem: *const c_void, vp: AxRect, depth: usize) {
            let Some(arr) = (unsafe { ax_copy_attr(elem, "AXChildren", self.deadline) }) else {
                return;
            };
            if unsafe { CFGetTypeID(arr.as_ptr()) != CFArrayGetTypeID() } {
                return;
            }
            let count = unsafe { CFArrayGetCount(arr.as_ptr()) };
            if count <= 0 {
                return;
            }
            let ax_type = unsafe { AXUIElementGetTypeID() };
            let max_visible = SCREEN_CONTEXT_HEAD_CHILDREN + SCREEN_CONTEXT_TAIL_CHILDREN;
            let start_idx = unsafe { self.find_scrolled_start_idx(arr.as_ptr(), count, vp, ax_type) };
            let mut walked_visible = 0usize;
            for idx in start_idx..count {
                if self.exhausted() || walked_visible >= max_visible {
                    break;
                }
                let item = unsafe { CFArrayGetValueAtIndex(arr.as_ptr(), idx) };
                if item.is_null() || unsafe { CFGetTypeID(item) != ax_type } {
                    continue;
                }
                let Some(child) = (unsafe { CfRef::retain_borrowed(item) }) else {
                    continue;
                };
                let is_focused = self.focused.is_some_and(|f| child.equals(f));
                let Some(header) = (unsafe { ax_read_node_header(child.as_ptr(), self.deadline) })
                else {
                    continue;
                };
                let (ref role, ref subrole, elem_rect) = header;
                if ax_role_is_secure(Some(role.as_str()), subrole.as_deref())
                    || ax_role_is_skipped_chrome(Some(role.as_str()), subrole.as_deref())
                {
                    continue;
                }
                if !is_focused {
                    match elem_rect {
                        Some(rect) if rect.intersects(vp) => {}
                        // Allow non-clipping structural wrappers (e.g. React
                        // `display: contents` divs) whose own bounds are missing,
                        // since leaf text emission still requires verified bounds.
                        None if ax_role_is_transparent_wrapper(Some(role.as_str())) => {}
                        _ => continue,
                    }
                }
                walked_visible += 1;
                unsafe { self.walk_node(&child, depth + 1, Some(vp), false, Some(header)) };
            }
        }

        unsafe fn walk(&mut self, elem: &CfRef, depth: usize, viewport: Option<AxRect>) {
            unsafe { self.walk_node(elem, depth, viewport, false, None) };
        }

        unsafe fn walk_node(
            &mut self,
            elem: &CfRef,
            depth: usize,
            viewport: Option<AxRect>,
            from_visible_children: bool,
            prefetched: Option<(String, Option<String>, Option<AxRect>)>,
        ) {
            if depth > SCREEN_CONTEXT_MAX_DEPTH || self.exhausted() {
                return;
            }
            if self.skip_subtree.is_some_and(|skip| elem.equals(skip)) {
                return;
            }
            let is_focused_elem = self.focused.is_some_and(|f| elem.equals(f));
            self.visited += 1;

            let Some((role_str, subrole, elem_rect)) = prefetched.or_else(|| {
                unsafe { ax_read_node_header(elem.as_ptr(), self.deadline) }
            }) else {
                return;
            };
            let role = Some(role_str);
            if ax_role_is_secure(role.as_deref(), subrole.as_deref())
                || ax_role_is_skipped_chrome(role.as_deref(), subrole.as_deref())
            {
                return;
            }

            if !is_focused_elem
                && let (Some(vp), Some(rect)) = (viewport, elem_rect)
                && !rect.intersects(vp)
            {
                return;
            }

            // If a clipping container's bounds (or its ancestor's bounds) are
            // unavailable, keep `child_viewport` as `None` so fallback
            // `AXChildren` traversal is skipped rather than inheriting an
            // unclipped viewport.
            let child_viewport = if ax_role_clips_viewport(role.as_deref()) {
                match (viewport, elem_rect) {
                    (Some(vp), Some(rect)) => match vp.intersect(rect) {
                        Some(clipped) => Some(clipped),
                        None => return,
                    },
                    _ => None,
                }
            } else {
                viewport
            };

            // Only emit text from nodes whose visibility is verified (either
            // rect-intersecting the active viewport, or explicitly returned by
            // `AXVisibleChildren` without contradicting bounds).
            let can_emit_text = is_focused_elem
                || from_visible_children
                || (viewport.is_some() && elem_rect.is_some());

            let lines_before = self.lines.len();
            let is_leaf = ax_role_is_leaf_text(role.as_deref());

            // For the focused element itself, skip duplicating its own label
            // and value (already captured in the `Focused field` header), while
            // still descending into its visible children (e.g. focused `AXWebArea`).
            if is_leaf && !is_focused_elem && can_emit_text {
                let value = unsafe {
                    ax_read_visible_text(
                        elem.as_ptr(),
                        role.as_deref(),
                        SCREEN_CONTEXT_MAX_LEAF_CHARS,
                        self.deadline,
                    )
                };
                let title = if value.is_none() {
                    unsafe { ax_copy_string(elem.as_ptr(), "AXTitle", self.deadline) }
                        .and_then(|s| normalize_ax_text(&s, SCREEN_CONTEXT_MAX_LEAF_CHARS))
                } else {
                    None
                };
                let desc = if value.is_none() && title.is_none() {
                    unsafe { ax_copy_string(elem.as_ptr(), "AXDescription", self.deadline) }
                        .and_then(|s| normalize_ax_text(&s, SCREEN_CONTEXT_MAX_LEAF_CHARS))
                } else {
                    None
                };

                let primary = value.or(title).or(desc);
                if let Some(text) = primary {
                    if role.as_deref() == Some("AXHeading") {
                        self.push_line(format!("## {text}"));
                    } else {
                        self.push_line(text);
                    }
                }
            }

            if self.exhausted() {
                return;
            }

            // Honor `AXVisibleChildren` on native AppKit virtualized containers
            // (even when empty). Web containers (`AXWebArea`, `AXGroup`) and
            // other nodes walk viewport-filtered `AXChildren` when
            // `child_viewport` is verified.
            let visible_children = if ax_role_prefers_visible_children(role.as_deref()) {
                unsafe { ax_copy_visible_children(elem.as_ptr(), self.deadline) }
            } else {
                None
            };

            if let Some(mut children) = visible_children {
                let child_count = children.len();
                let slice_threshold = SCREEN_CONTEXT_HEAD_CHILDREN + SCREEN_CONTEXT_TAIL_CHILDREN;
                if child_count > slice_threshold {
                    let head: Vec<CfRef> =
                        children.drain(..SCREEN_CONTEXT_HEAD_CHILDREN).collect();
                    let tail_start = children.len().saturating_sub(SCREEN_CONTEXT_TAIL_CHILDREN);
                    let tail: Vec<CfRef> = children.drain(tail_start..).collect();
                    drop(children);

                    for child in &head {
                        if self.exhausted() {
                            break;
                        }
                        unsafe { self.walk_node(child, depth + 1, child_viewport, true, None) };
                    }
                    if !self.exhausted() {
                        self.push_line("...".to_string());
                    }
                    for child in &tail {
                        if self.exhausted() {
                            break;
                        }
                        unsafe { self.walk_node(child, depth + 1, child_viewport, true, None) };
                    }
                } else {
                    for child in &children {
                        if self.exhausted() {
                            break;
                        }
                        unsafe { self.walk_node(child, depth + 1, child_viewport, true, None) };
                    }
                }
            } else if let Some(vp) = child_viewport {
                unsafe { self.walk_fallback_children(elem.as_ptr(), vp, depth) };
            }

            // If a non-structural container emitted no text from its children
            // (for instance chat rows or buttons whose text lives only in
            // AXDescription or AXTitle), fall back to its own label.
            if !is_leaf
                && !is_focused_elem
                && can_emit_text
                && !ax_role_clips_viewport(role.as_deref())
                && self.lines.len() == lines_before
                && !self.exhausted()
            {
                let fallback = unsafe { ax_copy_string(elem.as_ptr(), "AXTitle", self.deadline) }
                    .or_else(|| {
                        unsafe { ax_copy_string(elem.as_ptr(), "AXDescription", self.deadline) }
                    })
                    .or_else(|| {
                        unsafe {
                            ax_read_visible_text(
                                elem.as_ptr(),
                                role.as_deref(),
                                SCREEN_CONTEXT_MAX_LEAF_CHARS,
                                self.deadline,
                            )
                        }
                    })
                    .and_then(|s| normalize_ax_text(&s, SCREEN_CONTEXT_MAX_LEAF_CHARS));
                if let Some(text) = fallback {
                    self.push_line(text);
                }
            }
        }
    }

    /// Strict identity locked at the start of screen-context capture and
    /// re-verified after traversal so no app, window, focus, secure-input, or
    /// browser-tab change can slip through — even in Gecko browsers (Zen /
    /// Firefox) or Chrome without macOS Automation permission.
    struct LockedScreenTarget {
        pid: i32,
        bundle_id: String,
        window_id: u64,
        /// `Some(hash)` when a distinct inner focused element was verified.
        element_hash: Option<u64>,
        is_browser: bool,
        browser_domain: Option<String>,
        browser_doc_hash: Option<u64>,
        /// Locked window title fallback for browsers when no URL was readable
        /// at start (detects tab switches immediately).
        window_title: Option<String>,
    }

    unsafe fn read_live_browser_url(
        focused: Option<&CfRef>,
        window: &CfRef,
        bundle_id: &str,
        pid: i32,
        deadline: Instant,
    ) -> Option<String> {
        if let Some(url) = unsafe { ax_web_area_url(focused, window, deadline) } {
            return Some(url);
        }
        if crate::backend::native::browser::supports_applescript_url(bundle_id) {
            return crate::backend::native::browser::get_frontmost_browser_url_until(
                bundle_id, pid, deadline,
            );
        }
        None
    }

    unsafe fn verify_locked_screen_target(
        locked: &LockedScreenTarget,
        app_elem: &CfRef,
        deadline: Instant,
    ) -> Result<(CfRef, Option<CfRef>), &'static str> {
        let read_verified_ax = || -> Result<(CfRef, Option<CfRef>), &'static str> {
            if Instant::now() >= deadline {
                return Err("deadline_expired");
            }
            if is_secure_event_input_enabled() {
                return Err("secure_input");
            }
            let Some((frontmost, pid)) = frontmost_app_and_pid() else {
                return Err("no_frontmost_app");
            };
            if pid != locked.pid || frontmost.bundle_id != locked.bundle_id {
                return Err("app_changed");
            }

            let window = unsafe { ax_copy_element(app_elem.as_ptr(), "AXFocusedWindow", deadline) }
                .ok_or("missing_focused_window")?;
            if (unsafe { CFHash(window.as_ptr()) } as u64) != locked.window_id {
                return Err("window_changed");
            }

            let focused =
                unsafe { ax_copy_element(app_elem.as_ptr(), "AXFocusedUIElement", deadline) };
            if let Some(expected_el) = locked.element_hash {
                let f = focused.as_ref().ok_or("missing_focused_element")?;
                if (unsafe { CFHash(f.as_ptr()) } as u64) != expected_el {
                    return Err("focused_element_changed");
                }
            }

            if Instant::now() >= deadline {
                return Err("deadline_expired");
            }
            if is_secure_event_input_enabled() {
                return Err("secure_input");
            }
            let Some((frontmost_after, pid_after)) = frontmost_app_and_pid() else {
                return Err("no_frontmost_app");
            };
            if pid_after != locked.pid || frontmost_after.bundle_id != locked.bundle_id {
                return Err("app_changed");
            }

            Ok((window, focused))
        };

        let (window, focused) = read_verified_ax()?;

        if locked.is_browser {
            if let (Some(expected_domain), Some(expected_doc)) =
                (locked.browser_domain.as_deref(), locked.browser_doc_hash)
            {
                let url = unsafe {
                    read_live_browser_url(
                        focused.as_ref(),
                        &window,
                        &locked.bundle_id,
                        locked.pid,
                        deadline,
                    )
                }
                .ok_or("browser_url_unavailable")?;
                let live_domain =
                    crate::backend::browser_domain(&url).ok_or("browser_domain_invalid")?;
                let live_doc = fnv1a_hash_str(&url);
                if live_domain != expected_domain || live_doc != expected_doc {
                    return Err("browser_tab_changed");
                }
                return read_verified_ax();
            } else if let Some(expected_title) = locked.window_title.as_deref() {
                let live_title = unsafe { ax_copy_string(window.as_ptr(), "AXTitle", deadline) }
                    .and_then(|s| normalize_ax_text(&s, 200));
                if live_title.as_deref() != Some(expected_title) {
                    return Err("browser_title_changed");
                }
                return read_verified_ax();
            }
        }

        Ok((window, focused))
    }

    pub fn capture_command_screen_context(
        expected_target: &TargetIdentity,
        selected_text: Option<&str>,
    ) -> Result<Option<String>, String> {
        if is_secure_event_input_enabled() {
            log::info!(target: "command", "screen_context_skipped reason=secure_input");
            return Ok(None);
        }
        if !crate::backend::native::permissions::check_accessibility() {
            log::info!(target: "command", "screen_context_skipped reason=no_accessibility");
            return Ok(None);
        }
        let Some(expected_win) = expected_target.window_id else {
            log::info!(target: "command", "screen_context_skipped reason=missing_window_id");
            return Ok(None);
        };
        if !expected_target.is_verifiable() {
            log::info!(target: "command", "screen_context_skipped reason=unverifiable_target");
            return Ok(None);
        }

        let Some((frontmost, pid)) = frontmost_app_and_pid() else {
            log::info!(target: "command", "screen_context_skipped reason=no_frontmost_app");
            return Ok(None);
        };
        if pid <= 0
            || pid as u32 == std::process::id()
            || expected_target.pid != Some(pid as u32)
            || expected_target.app_id.as_deref() != Some(frontmost.bundle_id.as_str())
        {
            log::info!(
                target: "command",
                "screen_context_skipped reason=pid_or_bundle_mismatch bundle={}",
                frontmost.bundle_id
            );
            return Ok(None);
        }
        if is_sensitive_bundle(&frontmost.bundle_id) {
            log::info!(
                target: "command",
                "screen_context_skipped reason=sensitive_app bundle={}",
                frontmost.bundle_id
            );
            return Ok(None);
        }

        let is_browser = expected_target.domain.is_some()
            || expected_target.document_hash.is_some()
            || crate::backend::native::browser::is_known_browser(&frontmost.bundle_id);

        let started = Instant::now();
        let total_deadline = started + SCREEN_CONTEXT_TIMEOUT;
        let walk_deadline = started + (SCREEN_CONTEXT_TIMEOUT - SCREEN_CONTEXT_VERIFY_RESERVE);

        unsafe {
            let Some(app_elem) = CfRef::from_owned(AXUIElementCreateApplication(pid).cast())
            else {
                return Ok(None);
            };
            // Always request AX tree activation for Chrome, Zen/Firefox, and Electron.
            enable_app_accessibility(app_elem.as_ptr(), Some(walk_deadline));

            // If we already captured a real inner focused element at hotkey
            // press, require it strictly. If focus was missing or still the
            // bare top-level window (before Chrome/Zen/Electron finished waking
            // up their AX bridge), allow it to resolve inside the verified
            // window and lock it in before walking.
            let initial_inner_el = expected_target
                .element_hash
                .filter(|&el| el != expected_win);

            let mut locked = LockedScreenTarget {
                pid,
                bundle_id: frontmost.bundle_id.clone(),
                window_id: expected_win,
                element_hash: initial_inner_el,
                is_browser,
                browser_domain: expected_target.domain.clone(),
                browser_doc_hash: expected_target.document_hash,
                window_title: None,
            };

            let (mut window, mut focused_elem) =
                match verify_locked_screen_target(&locked, &app_elem, walk_deadline) {
                    Ok(pair) => pair,
                    Err(reason) => {
                        log::warn!(
                            target: "command",
                            "screen_context_skipped reason=pre_verify_{reason} bundle={}",
                            frontmost.bundle_id
                        );
                        return Ok(None);
                    }
                };

            // Give freshly awakened browsers (Chrome / Zen / Firefox) or
            // Electron apps a brief bounded window (<= 240 ms) to finish
            // populating their inner AX tree if focus hasn't resolved yet.
            let needs_ax_wakeup = focused_elem
                .as_ref()
                .is_none_or(|f| f.equals(&window));
            if needs_ax_wakeup && (is_browser || initial_inner_el.is_none()) {
                let wake_until = (started + Duration::from_millis(240)).min(walk_deadline);
                while Instant::now() < wake_until {
                    std::thread::sleep(Duration::from_millis(30));
                    match verify_locked_screen_target(&locked, &app_elem, walk_deadline) {
                        Ok((w, f)) => {
                            window = w;
                            focused_elem = f;
                            if focused_elem.as_ref().is_some_and(|el| !el.equals(&window)) {
                                break;
                            }
                        }
                        Err(reason) => {
                            log::warn!(
                                target: "command",
                                "screen_context_skipped reason=wakeup_{reason} bundle={}",
                                frontmost.bundle_id
                            );
                            return Ok(None);
                        }
                    }
                }
            }

            if Instant::now() >= walk_deadline {
                log::warn!(
                    target: "command",
                    "screen_context_skipped reason=walk_deadline_before_read bundle={}",
                    frontmost.bundle_id
                );
                return Ok(None);
            }

            // Lock in the resolved inner focused element hash (if any) so
            // post-walk verification rejects any field change mid-traversal.
            if locked.element_hash.is_none()
                && let Some(ref f) = focused_elem
                && !f.equals(&window)
            {
                locked.element_hash = Some(CFHash(f.as_ptr()) as u64);
            }

            // Lock in the browser's live AX URL (or window title) if not
            // already locked at hotkey press, so post-walk verification still
            // catches any tab switch in Zen/Firefox or Chrome without Automation.
            let window_title = ax_copy_string(window.as_ptr(), "AXTitle", walk_deadline)
                .and_then(|s| normalize_ax_text(&s, 200));
            if is_browser && locked.browser_doc_hash.is_none() {
                if let Some(url) =
                    ax_web_area_url(focused_elem.as_ref(), &window, walk_deadline)
                    && let Some(dom) = crate::backend::browser_domain(&url)
                {
                    locked.browser_domain = Some(dom);
                    locked.browser_doc_hash = Some(fnv1a_hash_str(&url));
                } else {
                    locked.window_title = window_title.clone();
                }
            }

            // Never capture screen context around a password input.
            let focused_header = if let Some(ref f) = focused_elem {
                let f_role = ax_copy_string(f.as_ptr(), "AXRole", walk_deadline);
                let f_subrole = ax_copy_string(f.as_ptr(), "AXSubrole", walk_deadline);
                if Instant::now() >= walk_deadline {
                    log::warn!(
                        target: "command",
                        "screen_context_skipped reason=walk_deadline_on_focus bundle={}",
                        frontmost.bundle_id
                    );
                    return Ok(None);
                }
                if ax_role_is_secure(f_role.as_deref(), f_subrole.as_deref()) {
                    log::info!(target: "command", "screen_context_skipped reason=secure_field");
                    return Ok(None);
                }

                let f_label = ax_copy_string(f.as_ptr(), "AXPlaceholderValue", walk_deadline)
                    .or_else(|| ax_copy_string(f.as_ptr(), "AXDescription", walk_deadline))
                    .or_else(|| ax_copy_string(f.as_ptr(), "AXTitle", walk_deadline))
                    .and_then(|s| normalize_ax_text(&s, 160));
                let f_draft = ax_read_visible_text(
                    f.as_ptr(),
                    f_role.as_deref(),
                    SCREEN_CONTEXT_MAX_DRAFT_CHARS,
                    walk_deadline,
                )
                .filter(|draft| {
                    selected_text
                        .map(str::trim)
                        .is_none_or(|sel| sel != draft.as_str())
                });

                if f_label.is_some() || f_draft.is_some() {
                    let role_tag = f_role
                        .as_deref()
                        .map(|r| r.strip_prefix("AX").unwrap_or(r))
                        .unwrap_or("Input");
                    let mut line = match f_label {
                        Some(label) => format!("Focused field ({role_tag}, \"{label}\")"),
                        None => format!("Focused field ({role_tag})"),
                    };
                    if let Some(draft) = f_draft {
                        line.push_str(": ");
                        line.push_str(&draft);
                    }
                    Some(line)
                } else {
                    None
                }
            } else {
                None
            };

            let window_viewport = ax_copy_rect(window.as_ptr(), walk_deadline);

            let primary_root = if Instant::now() < walk_deadline
                && let Some(ref f) = focused_elem
            {
                find_primary_content_root(f, &window, window_viewport, walk_deadline)
            } else {
                None
            };

            let mut walker = AxWalker {
                deadline: walk_deadline,
                visited: 0,
                char_budget: SCREEN_CONTEXT_MAX_CHARS,
                lines: Vec::new(),
                focused: focused_elem.as_ref(),
                skip_subtree: None,
            };

            if Instant::now() < walk_deadline {
                if let Some((ref root, root_viewport)) = primary_root {
                    walker.walk(root, 0, root_viewport);
                    let collected_chars: usize = walker.lines.iter().map(String::len).sum();
                    if collected_chars < SCREEN_CONTEXT_PASS1_MIN_CHARS && !walker.exhausted() {
                        walker.skip_subtree = Some(root);
                        walker.walk(&window, 0, window_viewport);
                    }
                } else {
                    walker.walk(&window, 0, window_viewport);
                }
            }

            // Re-verify locked app, window, focused element, secure-input, and
            // browser tab identity within the remaining capture budget.
            if Instant::now() >= total_deadline {
                log::warn!(
                    target: "command",
                    "screen_context_discarded reason=deadline_expired_before_post_verify bundle={} nodes={} elapsed_ms={}",
                    frontmost.bundle_id,
                    walker.visited,
                    started.elapsed().as_millis()
                );
                return Ok(None);
            }
            if let Err(reason) = verify_locked_screen_target(&locked, &app_elem, total_deadline) {
                log::warn!(
                    target: "command",
                    "screen_context_discarded reason=post_verify_{reason} bundle={} nodes={} elapsed_ms={}",
                    frontmost.bundle_id,
                    walker.visited,
                    started.elapsed().as_millis()
                );
                return Ok(None);
            }
            if Instant::now() >= total_deadline {
                log::warn!(
                    target: "command",
                    "screen_context_discarded reason=deadline_expired_after_post_verify bundle={} nodes={} elapsed_ms={}",
                    frontmost.bundle_id,
                    walker.visited,
                    started.elapsed().as_millis()
                );
                return Ok(None);
            }

            let mut sections: Vec<String> = Vec::new();
            if let Some(title) = window_title {
                sections.push(format!("Window: {title}"));
            }
            if let Some(header) = focused_header {
                sections.push(header);
            }
            if !walker.lines.is_empty() {
                sections.push(format!("Visible content:\n{}", walker.lines.join("\n")));
            }
            if sections.is_empty() {
                log::info!(
                    target: "command",
                    "screen_context_empty bundle={} nodes={} elapsed_ms={}",
                    frontmost.bundle_id,
                    walker.visited,
                    started.elapsed().as_millis()
                );
                return Ok(None);
            }

            let combined = sections.join("\n");
            log::info!(
                target: "command",
                "screen_context_captured bundle={} nodes={} chars={} elapsed_ms={}",
                frontmost.bundle_id,
                walker.visited,
                combined.chars().count(),
                started.elapsed().as_millis()
            );
            Ok(Some(combined))
        }
    }

    struct SavedClipboard {
        items: Vec<Vec<(String, Vec<u8>)>>,
    }

    struct PasteText {
        text: Retained<NSString>,
        read: SyncSender<()>,
    }

    define_class!(
        #[unsafe(super(NSObject))]
        #[name = "VoxFusionPasteProvider"]
        #[ivars = PasteText]
        struct PasteProvider;

        unsafe impl NSObjectProtocol for PasteProvider {}

        unsafe impl NSPasteboardItemDataProvider for PasteProvider {
            #[unsafe(method(pasteboard:item:provideDataForType:))]
            fn provide_text(
                &self,
                _pb: Option<&NSPasteboard>,
                item: &NSPasteboardItem,
                ty: &NSPasteboardType,
            ) {
                let paste = self.ivars();
                if item.setString_forType(&paste.text, ty) {
                    let _ = paste.read.try_send(());
                }
            }
        }
    );

    /// Promise the string instead of publishing it eagerly. AppKit retains the
    /// provider until the item is read or replaced. Each paste has its own
    /// signal, so a late request cannot acknowledge a subsequent dictation.
    fn write_paste_text(pb: &NSPasteboard, text: &str, read: SyncSender<()>) -> bool {
        let provider = PasteProvider::alloc().set_ivars(PasteText {
            text: NSString::from_str(text),
            read,
        });
        let provider: Retained<PasteProvider> = unsafe { msg_send![super(provider), init] };
        let item = NSPasteboardItem::new();
        let types = NSArray::from_slice(&[unsafe { NSPasteboardTypeString }]);
        if !item.setDataProvider_forTypes(ProtocolObject::from_ref(&*provider), &types) {
            return false;
        }
        let empty = NSData::new();
        for marker in [
            "org.nspasteboard.TransientType",
            "org.nspasteboard.AutoGeneratedType",
        ] {
            item.setData_forType(&empty, &NSString::from_str(marker));
        }
        pb.writeObjects(&NSArray::from_slice(&[ProtocolObject::from_ref(&*item)]))
    }

    /// Snapshots existing pasteboard items unless lazy/file promises, unreadable
    /// formats, or very large payloads are present. A truly empty clipboard
    /// returns `Some(SavedClipboard { items: vec![] })`; `None` means the
    /// clipboard could not be completely captured, so the caller must abort
    /// the paste without modifying the pasteboard.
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

    /// Resolves the physical keycode for an ASCII letter in the active keyboard
    /// layout (e.g. `'v'` is 9 on QWERTY/Colemak, 47 on Dvorak). Must run on
    /// the main thread because TIS APIs require it.
    fn resolve_letter_keycode_on_main(lower: u8, upper: u8, fallback: u16) -> u16 {
        unsafe {
            let source = TISCopyCurrentKeyboardLayoutInputSource();
            if source.is_null() {
                return fallback;
            }
            let layout_data =
                TISGetInputSourceProperty(source, kTISPropertyUnicodeKeyLayoutData) as CFDataRef;
            if layout_data.is_null() {
                CFRelease(source);
                return fallback;
            }
            let layout_ptr = CFDataGetBytePtr(layout_data).cast::<c_void>();
            if layout_ptr.is_null() {
                CFRelease(source);
                return fallback;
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
                if status == 0
                    && actual_len == 1
                    && (chars[0] == lower as u16 || chars[0] == upper as u16)
                {
                    found = Some(keycode);
                    break;
                }
            }
            CFRelease(source);
            found.unwrap_or(fallback)
        }
    }

    fn resolve_v_keycode_on_main() -> u16 {
        resolve_letter_keycode_on_main(b'v', b'V', VK_ANSI_V)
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

    fn post_cmd_key(keycode: u16) -> Result<(), String> {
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
                return Err("Failed to create Cmd keyboard events".to_string());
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

    /// Inserts Command Mode output into the verified target app.
    ///
    /// 1. Validates Accessibility trust, Secure Event Input, and target identity
    ///    (same app, PID, window, focused element, caret/selection location, and
    ///    browser document URL for known browsers).
    /// 2. Blocks multiline pastes into known terminal emulators so AI output
    ///    cannot accidentally execute shell lines.
    /// 3. Inserts via `paste_text_verified` (clipboard snapshot + single-turn
    ///    main-thread AX verification + layout-aware `Cmd+V` + clipboard
    ///    restore), returning `CommandPasteOutcome::Unavailable` so the overlay
    ///    offers `[COPY]` whenever the target cannot be verified or the
    ///    clipboard cannot be snapshotted. We deliberately avoid writing
    ///    `AXSelectedText` directly because Electron/Chromium/WebKit rich
    ///    editors (T3 Code, VS Code, Slack, Notion, browsers) report
    ///    `AXSelectedText` as settable and return `kAXErrorSuccess` while
    ///    silently discarding the edit.
    pub fn paste_command_output(
        text: &str,
        expected_target: &TargetIdentity,
        cancel: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<CommandPasteOutcome, String> {
        if cancel.load(Ordering::Acquire) {
            return Ok(CommandPasteOutcome::Cancelled);
        }
        if text.is_empty() {
            return Ok(CommandPasteOutcome::Pasted);
        }
        if text.contains('\0') {
            log::warn!(target: "command", "command_paste_blocked reason=nul_byte");
            return Ok(CommandPasteOutcome::Unavailable);
        }
        if !crate::backend::native::permissions::check_accessibility() {
            log::warn!(target: "command", "command_paste_blocked reason=accessibility_not_trusted");
            return Ok(CommandPasteOutcome::Unavailable);
        }
        if is_secure_event_input_enabled() {
            log::warn!(target: "command", "command_paste_blocked reason=secure_event_input");
            return Ok(CommandPasteOutcome::Unavailable);
        }
        if !expected_target.is_verifiable() {
            log::warn!(target: "command", "command_paste_skipped reason=target_unverifiable");
            return Ok(CommandPasteOutcome::TargetChanged);
        }
        // Require a verified selection location (`AXSelectedTextRange` or full
        // `AXSelectedTextMarkerRange` start/end bytes) when replacing selected
        // text so another identical occurrence in the same field cannot be
        // overwritten.
        if !expected_target.has_verified_selection_location() {
            log::warn!(target: "command", "command_paste_skipped reason=unverifiable_selection_location");
            return Ok(CommandPasteOutcome::Unavailable);
        }

        let is_known_browser = expected_target
            .app_id
            .as_deref()
            .is_some_and(crate::backend::native::browser::is_known_browser);
        if is_known_browser && expected_target.document_hash.is_none() {
            log::warn!(target: "command", "command_paste_skipped reason=unverifiable_browser_document");
            return Ok(CommandPasteOutcome::Unavailable);
        }

        let check_browser_url = is_known_browser
            || expected_target.domain.is_some()
            || expected_target.document_hash.is_some();
        let (current, accepts_paste) = current_target_identity_for_paste(check_browser_url);
        if cancel.load(Ordering::Acquire) {
            return Ok(CommandPasteOutcome::Cancelled);
        }
        if current.selection_unverifiable {
            log::warn!(target: "command", "command_paste_skipped reason=unverifiable_current_selection");
            return Ok(CommandPasteOutcome::Unavailable);
        }
        if !expected_target.matches(&current) {
            log::warn!(
                target: "command",
                "command_paste_skipped reason=target_changed expected_app={:?} current_app={:?} expected_win={:?} current_win={:?} expected_el={:?} current_el={:?}",
                expected_target.app_id,
                current.app_id,
                expected_target.window_id,
                current.window_id,
                expected_target.element_hash,
                current.element_hash
            );
            return Ok(CommandPasteOutcome::TargetChanged);
        }
        if accepts_paste != Some(true) {
            log::warn!(target: "command", "command_paste_skipped reason=target_not_editable");
            return Ok(CommandPasteOutcome::Unavailable);
        }

        let Some(expected_pid) = expected_target.pid.and_then(|p| i32::try_from(p).ok()) else {
            return Ok(CommandPasteOutcome::TargetChanged);
        };
        let expected_app_id = expected_target.app_id.clone();

        if expected_target
            .app_id
            .as_deref()
            .is_some_and(super::is_known_terminal)
            && (text.contains('\n') || text.contains('\r'))
        {
            log::warn!(target: "command", "command_paste_blocked reason=multiline_terminal");
            return Ok(CommandPasteOutcome::Unavailable);
        }

        if !frontmost_app_and_pid().is_some_and(|(app, pid)| {
            pid == expected_pid
                && expected_app_id.as_deref() == Some(app.bundle_id.as_str())
        }) {
            log::warn!(target: "command", "command_paste_skipped reason=frontmost_changed_before_paste");
            return Ok(CommandPasteOutcome::TargetChanged);
        }

        let expected_for_main = expected_target.clone();
        match paste_text_verified(text, Some(cancel), move || {
            recheck_target_on_main_before_cmd_v(&expected_for_main)
        }) {
            Ok(VerifiedPaste::Pasted) => {
                log::info!(target: "command", "command_paste_ok method=cmd_v");
                Ok(CommandPasteOutcome::Pasted)
            }
            Ok(VerifiedPaste::TargetChanged) => {
                log::warn!(target: "command", "command_paste_skipped reason=target_changed_before_cmd_v");
                Ok(CommandPasteOutcome::TargetChanged)
            }
            Ok(VerifiedPaste::Unverifiable) => {
                log::warn!(target: "command", "command_paste_skipped reason=final_focus_unverifiable");
                Ok(CommandPasteOutcome::Unavailable)
            }
            Ok(VerifiedPaste::ClipboardChanged) => {
                log::warn!(target: "command", "command_paste_skipped reason=clipboard_changed_before_cmd_v");
                Ok(CommandPasteOutcome::Unavailable)
            }
            Ok(VerifiedPaste::Cancelled) => {
                log::info!(target: "command", "command_paste_cancelled");
                Ok(CommandPasteOutcome::Cancelled)
            }
            Err(err) => {
                log::warn!(target: "command", "command_paste_fallback reason=paste_text_failed error={err}");
                Ok(CommandPasteOutcome::Unavailable)
            }
        }
    }

    enum VerifiedPaste {
        Pasted,
        TargetChanged,
        Unverifiable,
        ClipboardChanged,
        Cancelled,
    }

    pub fn paste_text(text: &str) -> Result<(), String> {
        match paste_text_verified(text, None, || {
            if is_secure_event_input_enabled() {
                FinalTargetCheck::Unverifiable
            } else {
                FinalTargetCheck::Ready
            }
        })? {
            VerifiedPaste::Pasted => Ok(()),
            VerifiedPaste::TargetChanged
            | VerifiedPaste::Unverifiable
            | VerifiedPaste::ClipboardChanged
            | VerifiedPaste::Cancelled => {
                Err("Paste aborted because focus or clipboard changed.".to_string())
            }
        }
    }

    fn paste_text_verified(
        text: &str,
        cancel: Option<&std::sync::Arc<std::sync::atomic::AtomicBool>>,
        verify_on_main_before_key: impl FnOnce() -> FinalTargetCheck + Send,
    ) -> Result<VerifiedPaste, String> {
        if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return Ok(VerifiedPaste::Cancelled);
        }

        // Stage the clipboard, run the full final target/focus/selection check,
        // re-check pasteboard ownership and cancellation, post `Cmd+V`, and
        // only then advance `PASTE_GENERATION` inside a single `main_thread::run`
        // callback so no main-queue hop separates verification from key
        // synthesis and a cancelled queued paste never invalidates an earlier
        // paste's restore timer.
        let text_owned = text.to_string();
        let cancel_main = cancel.cloned();
        let (on_read, read) = mpsc::sync_channel(1);
        let outcome = main_thread::run(
            move || -> Result<(VerifiedPaste, Option<(u64, isize, Duration)>), String> {
                if cancel_main
                    .as_ref()
                    .is_some_and(|flag| flag.load(Ordering::Acquire))
                {
                    return Ok((VerifiedPaste::Cancelled, None));
                }

                let pb = NSPasteboard::generalPasteboard();
                let current_change_count = pb.changeCount();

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
                        "Clipboard holds file promises or large items; copy manually instead."
                            .to_string()
                    })?,
                };

                // Capture the exact change count allocated by `prepareForNewContentsWithOptions`
                // so a concurrent user Copy while writing text/markers is detected
                // instead of becoming our expected generation.
                let expected_change_count = pb
                    .prepareForNewContentsWithOptions(NSPasteboardContentsOptions::CurrentHostOnly);
                if !write_paste_text(&pb, &text_owned, on_read) {
                    if pb.changeCount() == expected_change_count {
                        restore_pasteboard(&pb, saved);
                    }
                    return Err("Failed to write text to NSPasteboard".to_string());
                }

                if pb.changeCount() != expected_change_count {
                    return Ok((VerifiedPaste::ClipboardChanged, None));
                }

                *PENDING_RESTORE.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some((expected_change_count, saved));

                let restore_if_ours = |pb: &NSPasteboard| {
                    let to_restore = {
                        let mut pending =
                            PENDING_RESTORE.lock().unwrap_or_else(|e| e.into_inner());
                        match pending.as_ref() {
                            Some((count, _))
                                if *count == expected_change_count
                                    && pb.changeCount() == expected_change_count =>
                            {
                                pending.take().map(|(_, saved)| saved)
                            }
                            Some((count, _)) if *count == expected_change_count => {
                                pending.take();
                                None
                            }
                            _ => None,
                        }
                    };
                    if let Some(saved) = to_restore {
                        restore_pasteboard(pb, saved);
                    }
                };

                let v_keycode = resolve_v_keycode_on_main();
                let frontmost_bundle = NSWorkspace::sharedWorkspace()
                    .frontmostApplication()
                    .and_then(|app| app.bundleIdentifier())
                    .map(|id| id.to_string());
                let restore_delay = restore_delay_for_bundle(frontmost_bundle.as_deref());

                match verify_on_main_before_key() {
                    FinalTargetCheck::Ready => {}
                    FinalTargetCheck::TargetChanged => {
                        restore_if_ours(&pb);
                        return Ok((VerifiedPaste::TargetChanged, None));
                    }
                    FinalTargetCheck::Unverifiable => {
                        restore_if_ours(&pb);
                        return Ok((VerifiedPaste::Unverifiable, None));
                    }
                }

                if pb.changeCount() != expected_change_count {
                    let mut pending = PENDING_RESTORE.lock().unwrap_or_else(|e| e.into_inner());
                    if pending
                        .as_ref()
                        .is_some_and(|(count, _)| *count == expected_change_count)
                    {
                        pending.take();
                    }
                    return Ok((VerifiedPaste::ClipboardChanged, None));
                }
                if cancel_main
                    .as_ref()
                    .is_some_and(|flag| flag.load(Ordering::Acquire))
                {
                    restore_if_ours(&pb);
                    return Ok((VerifiedPaste::Cancelled, None));
                }

                // `CGEventPost(CG_HID_EVENT_TAP, ...)` is required for Chromium,
                // Electron, and AppKit menu equivalents (`CGEventPostToPid` is
                // silently dropped by multi-process browsers), so we run the full
                // AX focus/selection/editability verification immediately above
                // inside the same main-thread turn.
                if let Err(err) = post_cmd_key(v_keycode) {
                    restore_if_ours(&pb);
                    return Err(err);
                }
                let generation = PASTE_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
                Ok((
                    VerifiedPaste::Pasted,
                    Some((generation, expected_change_count, restore_delay)),
                ))
            },
        )?;

        let (verified, restore_info) = outcome;
        let Some((generation, expected_change_count, restore_delay)) = restore_info else {
            return Ok(verified);
        };

        let _ = std::thread::Builder::new()
            .name("clipboard-restore".into())
            .spawn(move || {
                // The destination may not even have processed Cmd+V yet.
                // Never block the main thread that serves the promised data.
                let _ = read.recv_timeout(PASTE_READ_TIMEOUT);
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

        Ok(VerifiedPaste::Pasted)
    }
}
