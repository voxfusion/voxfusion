//! Watches macOS memory pressure and system sleep so cached transcription
//! models can be evicted and their dirty Metal memory returned to the OS.

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::OnceLock;

use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2_app_kit::{NSWorkspace, NSWorkspaceWillSleepNotification};
use objc2_foundation::NSNotification;

use super::main_thread;

type DispatchSourceRef = *mut c_void;
type DispatchQueueRef = *mut c_void;

/// `DISPATCH_MEMORYPRESSURE_WARN | DISPATCH_MEMORYPRESSURE_CRITICAL`
const MEMORYPRESSURE_WARN_OR_CRITICAL: usize = 0x2 | 0x4;

#[repr(C)]
struct DispatchSourceTypeS {
    _opaque: [u8; 0],
}

unsafe extern "C" {
    static _dispatch_source_type_memorypressure: DispatchSourceTypeS;

    fn dispatch_source_create(
        source_type: *const DispatchSourceTypeS,
        handle: usize,
        mask: usize,
        queue: DispatchQueueRef,
    ) -> DispatchSourceRef;

    fn dispatch_source_set_event_handler_f(
        source: DispatchSourceRef,
        handler: unsafe extern "C" fn(*mut c_void),
    );

    fn dispatch_resume(object: DispatchSourceRef);
}

static ON_EVICT: OnceLock<fn(&'static str)> = OnceLock::new();

unsafe extern "C" fn on_memory_pressure(_context: *mut c_void) {
    if let Some(cb) = ON_EVICT.get() {
        cb("memory_pressure");
    }
}

/// Registers `on_evict` to fire whenever macOS reports memory pressure
/// (warning or critical) or the system is about to sleep. Only the first call
/// installs the observers.
pub fn watch(on_evict: fn(&'static str)) {
    if ON_EVICT.set(on_evict).is_err() {
        return;
    }

    // 1. GCD memory pressure source (background queue).
    unsafe {
        let queue = DispatchQueue::new("io.voxfusion.memory-pressure", None);
        let source = dispatch_source_create(
            &_dispatch_source_type_memorypressure,
            0,
            MEMORYPRESSURE_WARN_OR_CRITICAL,
            DispatchRetained::as_ptr(&queue).as_ptr().cast(),
        );
        if !source.is_null() {
            dispatch_source_set_event_handler_f(source, on_memory_pressure);
            dispatch_resume(source);
            // Both source and queue live for the lifetime of the app.
            std::mem::forget(queue);
        } else {
            log::warn!(target: "runtime", "memory_pressure_watch_failed");
        }
    }

    // 2. System sleep notification via NSWorkspace.
    main_thread::run(|| {
        let workspace = NSWorkspace::sharedWorkspace();
        let center = workspace.notificationCenter();
        let block = RcBlock::new(|_note: NonNull<NSNotification>| {
            if let Some(cb) = ON_EVICT.get() {
                cb("system_sleep");
            }
        });
        // SAFETY: `NSWorkspaceWillSleepNotification` is a constant notification name.
        let token = unsafe {
            center.addObserverForName_object_queue_usingBlock(
                Some(NSWorkspaceWillSleepNotification),
                None,
                None,
                &block,
            )
        };
        std::mem::forget(token);
    });
}
