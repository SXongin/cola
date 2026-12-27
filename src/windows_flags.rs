//! Win32 process-creation flags shared by the main binary and the hidden
//! companion launcher. Plain `u32` values because this workspace forbids
//! `unsafe`, so the flags stay usable without `windows-sys` calls.

#![cfg_attr(not(windows), allow(dead_code))]

pub(crate) const CREATE_SUSPENDED: u32 = 0x0000_0004;
pub(crate) const DETACHED_PROCESS: u32 = 0x0000_0008;
pub(crate) const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
pub(crate) const CREATE_NO_WINDOW: u32 = 0x0800_0000;
pub(crate) const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;

/// Windowless restart successor (`/restart`/`/update`) in its own group,
/// keeping inherited stdio for the log redirect (#1348).
pub(crate) fn restart_spawn_flags() -> u32 {
    CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW
}

/// Detached `cola restart` successor: no console, own process group (#1348).
pub(crate) fn detached_spawn_flags() -> u32 {
    DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP
}
