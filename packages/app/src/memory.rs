//! Memory policy for local inference and the app's allocator.

pub const LOW_MEMORY_ERROR: &str = "Not enough memory for the speech model";

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Pressure {
    Normal,
    Warning,
    Critical,
    Unknown,
}

pub fn pressure() -> Pressure {
    #[cfg(target_os = "macos")]
    return crate::platform::memory_pressure::current();
    #[cfg(not(target_os = "macos"))]
    Pressure::Unknown
}

pub fn physical_gib() -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        use objc2_foundation::NSProcessInfo;
        static GIB: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        Some(*GIB.get_or_init(|| NSProcessInfo::processInfo().physicalMemory() >> 30))
    }
    #[cfg(not(target_os = "macos"))]
    None
}

impl Pressure {
    pub fn elevated(self) -> bool {
        matches!(self, Self::Warning | Self::Critical)
    }
}

/// A failed worker may have already released enough pages for the live
/// level to return to normal by the time its parent sees the broken pipe.
pub fn pressure_during(_interval: std::time::Duration) -> bool {
    #[cfg(target_os = "macos")]
    return pressure().elevated() || crate::platform::memory_pressure::warned_within(_interval);
    #[cfg(not(target_os = "macos"))]
    false
}

pub fn small_mac() -> bool {
    physical_gib().is_some_and(|gib| gib <= 8)
}

/// In the 8 GiB MacBook Air report, every input stall followed a cold
/// Whisper start with cleanup enabled. Some happened after warmup finished,
/// so keep both loads out of capture even when the live pressure is normal.
/// A pressure eviction on a larger Mac also warrants a warmup cooldown.
pub fn defer_warmup() -> bool {
    // One normal worker idle period after a warning.
    small_mac() || pressure_during(std::time::Duration::from_secs(120))
}

/// A warning still allows one necessary speech inference. Recheck before
/// starting a worker because pressure can change during a recording.
pub fn check_speech_memory() -> Result<(), String> {
    if pressure() == Pressure::Critical {
        return Err(LOW_MEMORY_ERROR.into());
    }
    Ok(())
}

/// Returns the pages the allocator keeps for later allocations. A
/// transcription frees its model and buffers, tens of megabytes to gigabytes,
/// at once. The allocator stops counting those pages in the app's footprint
/// but keeps them resident, so the app looks that much larger until the
/// system runs short of memory and takes them back.
#[cfg(target_os = "macos")]
pub fn release_free_pages() {
    unsafe extern "C" {
        fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
    }

    // Every zone, as much as possible.
    unsafe { malloc_zone_pressure_relief(std::ptr::null_mut(), 0) };
}

#[cfg(not(target_os = "macos"))]
pub fn release_free_pages() {}
