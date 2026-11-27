//! Whether this daemon will die with a job it can't leave.
//!
//! Agent sessions run their commands in a job that kills every process in it when it
//! closes, and refuses breakaway. A daemon an agent's command starts lands in that job,
//! and stops whenever that session's host exits, with no log line of its own to say why.

/// True when this process is in a job that kills it on close and allows no breakaway.
#[cfg(windows)]
pub fn dies_with_its_job() -> bool {
    use std::ptr::null_mut;
    use windows_sys::Win32::System::JobObjects::{
        IsProcessInJob, JobObjectExtendedLimitInformation, QueryInformationJobObject,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_BREAKAWAY_OK,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let mut in_job = 0;
    // SAFETY: the pseudo-handle is always valid, a null job means "any job", and the
    // out-parameter is a valid BOOL.
    if unsafe { IsProcessInJob(GetCurrentProcess(), null_mut(), &mut in_job) } == 0 || in_job == 0 {
        return false;
    }
    // SAFETY: all-zero is a valid value for this plain struct.
    let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a null job handle means this process's own job; the buffer is the size given.
    let ok = unsafe {
        QueryInformationJobObject(
            null_mut(),
            JobObjectExtendedLimitInformation,
            (&raw mut info).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            null_mut(),
        )
    };
    if ok == 0 {
        return false;
    }
    let flags = info.BasicLimitInformation.LimitFlags;
    let kills = flags & JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE != 0;
    let lets_go =
        flags & (JOB_OBJECT_LIMIT_BREAKAWAY_OK | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK) != 0;
    kills && !lets_go
}

#[cfg(not(windows))]
pub fn dies_with_its_job() -> bool {
    false
}
