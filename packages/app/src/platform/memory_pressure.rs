//! Watches macOS memory pressure and system sleep so cached transcription
//! models can be evicted and their dirty Metal memory returned to the OS.

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2_app_kit::{NSWorkspace, NSWorkspaceWillSleepNotification};
use objc2_foundation::NSNotification;

use super::main_thread;
use crate::memory::Pressure;

type DispatchSourceRef = *mut c_void;
type DispatchQueueRef = *mut c_void;

const NORMAL: u32 = 0x1;
const WARN: u32 = 0x2;
const CRITICAL: u32 = 0x4;

/// The kernel returns DISPATCH_MEMORYPRESSURE_* flags. Read the live level
/// even at startup, before this process has received any notifications.
pub fn current() -> Pressure {
    unsafe extern "C" {
        fn sysctlbyname(
            name: *const std::ffi::c_char,
            oldp: *mut c_void,
            oldlenp: *mut usize,
            newp: *const c_void,
            newlen: usize,
        ) -> i32;
    }
    let mut level = 0u32;
    let mut len = size_of::<u32>();
    // SAFETY: the output buffer is a writable u32 and no new value is supplied.
    let result = unsafe {
        sysctlbyname(
            c"kern.memorystatus_vm_pressure_level".as_ptr(),
            (&mut level as *mut u32).cast(),
            &mut len,
            std::ptr::null(),
            0,
        )
    };
    if result != 0 || len != size_of::<u32>() {
        return Pressure::Unknown;
    }
    match level {
        NORMAL => Pressure::Normal,
        WARN => Pressure::Warning,
        CRITICAL => Pressure::Critical,
        _ => Pressure::Unknown,
    }
}

static LAST_WARNING: Mutex<Option<Instant>> = Mutex::new(None);

pub fn warned_within(interval: Duration) -> bool {
    LAST_WARNING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_some_and(|at| at.elapsed() <= interval)
}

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
    *LAST_WARNING.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    if let Some(cb) = ON_EVICT.get() {
        cb(if current() == Pressure::Critical {
            "memory_critical"
        } else {
            "memory_pressure"
        });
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
            (WARN | CRITICAL) as usize,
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
