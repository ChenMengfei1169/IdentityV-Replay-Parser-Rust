//! Windows wall-clock interop shared by log timestamps and replay date parsing.
//!
//! Only compiled on Windows; other hosts use the pure-Rust civil date math in
//! `core` and `log`.

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct SystemTimeParts {
    pub(crate) year: u16,
    pub(crate) month: u16,
    pub(crate) day_of_week: u16,
    pub(crate) day: u16,
    pub(crate) hour: u16,
    pub(crate) minute: u16,
    pub(crate) second: u16,
    pub(crate) milliseconds: u16,
}

impl SystemTimeParts {
    pub(crate) const ZERO: SystemTimeParts = SystemTimeParts {
        year: 0,
        month: 0,
        day_of_week: 0,
        day: 0,
        hour: 0,
        minute: 0,
        second: 0,
        milliseconds: 0,
    };
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct FiletimeParts {
    pub(crate) low: u32,
    pub(crate) high: u32,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    /// Writes the current local wall clock into `out`.
    pub(crate) fn GetLocalTime(out: *mut SystemTimeParts);
    /// Converts a local SYSTEMTIME to UTC; a null time zone asks for the
    /// current local zone.
    pub(crate) fn TzSpecificLocalTimeToSystemTime(
        time_zone: *const u8,
        local: *const SystemTimeParts,
        utc: *mut SystemTimeParts,
    ) -> i32;
    /// Converts a UTC SYSTEMTIME to a Windows FILETIME.
    pub(crate) fn SystemTimeToFileTime(
        system_time: *const SystemTimeParts,
        file_time: *mut FiletimeParts,
    ) -> i32;
}
