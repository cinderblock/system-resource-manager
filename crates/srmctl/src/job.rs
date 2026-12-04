//! Running a child inside a container the OS accounts for.
//!
//! On Windows that is a Job Object, and it does three things nothing else can:
//!
//! - Its priority limit applies to every process in it, for its whole life. Setting a
//!   priority on the child races the processes it starts in its first milliseconds.
//! - It knows exactly which processes are in it, including ones whose parent has
//!   already exited, which breaks any walk of the parent/child tree.
//! - Its CPU total includes processes that have exited. A build's short-lived
//!   compilers are most of its work, and a sampler misses them.
//!
//! The wrapper joins the job itself before starting the child, so the child is born
//! inside it: nothing it starts in its first milliseconds escapes, and there is no moment
//! when it exists outside the job. (Starting it suspended and adding it afterwards left
//! that moment open: a wrapper killed inside it left the child frozen for ever, holding
//! every handle it inherited.)
//!
//! Once the child is running the job isn't kill-on-close. Build tools leave servers
//! behind on purpose (`sccache`, `mspdbsrv`), and ending the wrapper shouldn't end those.
//! It is until then, so a wrapper killed while starting the child takes the child with it.

use std::process::ExitStatus;
use tokio::process::{Child, Command};

pub struct Usage {
    pub pids: Vec<u32>,
    pub cpu_seconds: f64,
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::mem::{size_of, zeroed};
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::JobObjects::*;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, BELOW_NORMAL_PRIORITY_CLASS};

    /// More than any build has running at once. A list that doesn't fit is reported
    /// truncated rather than failed: accounting is still useful without the last few.
    const MAX_LISTED: usize = 4096;

    /// Never closed: this process is in the job, and while the job is kill-on-close,
    /// closing its last handle would end this process too. The handle goes when the
    /// process does, and one `srmctl` runs one job.
    pub struct Job {
        handle: HANDLE,
    }

    // SAFETY: a job handle is a process-wide kernel object reference; the calls made
    // on it here are safe from any thread.
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    /// Replaces every limit, so it states all of them.
    fn set_limits(job: &Job, low: bool, kill_on_close: bool) -> std::io::Result<()> {
        // SAFETY: the struct is plain data, for which all-zero is a valid "no limits".
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
        // Breakaway stays forbidden. Cygwin and MSYS start every child outside the job
        // whenever a job permits it, so allowing it would lose everything run through
        // `bash -c`: its priority limit, its accounting, the lot.
        if low {
            limits.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_PRIORITY_CLASS;
            limits.BasicLimitInformation.PriorityClass = BELOW_NORMAL_PRIORITY_CLASS;
        }
        if kill_on_close {
            limits.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        }
        // SAFETY: the pointer and size describe `limits`, which outlives the call.
        let ok = unsafe {
            SetInformationJobObject(
                job.handle,
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    fn create(low: bool) -> std::io::Result<Job> {
        // SAFETY: both arguments are optional and null asks for an anonymous job with
        // default security. The handle is checked before use and owned by `Job`.
        let handle = unsafe { CreateJobObjectW(null(), null()) };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let job = Job { handle };
        set_limits(&job, low, true)?;
        Ok(job)
    }

    impl Job {
        pub fn usage(&self) -> Option<Usage> {
            // SAFETY: the out-pointer and size describe a live, plain-data struct.
            let cpu_seconds = unsafe {
                let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = zeroed();
                let ok = QueryInformationJobObject(
                    self.handle,
                    JobObjectBasicAccountingInformation,
                    (&raw mut info).cast(),
                    size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                    null_mut(),
                );
                if ok == 0 {
                    return None;
                }
                // 100 ns ticks.
                (info.TotalUserTime + info.TotalKernelTime) as f64 / 1e7
            };

            // The struct ends in a flexible array, so build a buffer big enough for it.
            let bytes = size_of::<JOBOBJECT_BASIC_PROCESS_ID_LIST>()
                + (MAX_LISTED - 1) * size_of::<usize>();
            let mut buffer = vec![0usize; bytes / size_of::<usize>()];
            let list = buffer
                .as_mut_ptr()
                .cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>();
            // SAFETY: `buffer` is usize-aligned, as the struct needs, and at least
            // `bytes` long. An overflow reports ERROR_MORE_DATA and fills what fits.
            let pids = unsafe {
                QueryInformationJobObject(
                    self.handle,
                    JobObjectBasicProcessIdList,
                    list.cast(),
                    bytes as u32,
                    null_mut(),
                );
                let count = (*list).NumberOfProcessIdsInList as usize;
                std::slice::from_raw_parts(
                    (&raw const (*list).ProcessIdList).cast::<usize>(),
                    count.min(MAX_LISTED),
                )
                .iter()
                .map(|pid| *pid as u32)
                .collect()
            };
            Some(Usage { pids, cpu_seconds })
        }
    }

    pub fn spawn(command: &mut Command, low: bool) -> std::io::Result<(Child, Option<Job>)> {
        let job = match create(low) {
            Ok(job) => job,
            Err(e) => {
                eprintln!("srmctl: no job object ({e}); running without exact accounting");
                return command.spawn().map(|child| (child, None));
            }
        };

        // SAFETY: the job handle is live and owned above, and the pseudo-handle for this
        // process needs no closing.
        let joined = unsafe { AssignProcessToJobObject(job.handle, GetCurrentProcess()) };
        if joined == 0 {
            eprintln!(
                "srmctl: couldn't join job ({}); running without exact accounting",
                std::io::Error::last_os_error()
            );
            return command.spawn().map(|child| (child, None));
        }

        let child = command.spawn();
        // Whether or not it started: this process stays in the job, and must not end with
        // whatever the command leaves behind.
        if let Err(e) = set_limits(&job, low, false) {
            eprintln!("srmctl: anything left running will end with this command ({e})");
        }
        Ok((child?, Some(job)))
    }
}

#[cfg(unix)]
mod imp {
    use super::*;

    /// The kernel's process groups give no totals, so on Linux the daemon's tree walk
    /// does the accounting.
    pub struct Job;

    impl Job {
        pub fn usage(&self) -> Option<Usage> {
            None
        }
    }

    pub fn spawn(command: &mut Command, low: bool) -> std::io::Result<(Child, Option<Job>)> {
        if low {
            // SAFETY: `nice` is async-signal-safe, so it's allowed between fork and
            // exec. Failure leaves the priority unchanged, which is harmless.
            unsafe {
                command.pre_exec(|| {
                    libc::nice(10);
                    Ok(())
                });
            }
        }
        command.spawn().map(|child| (child, None))
    }
}

pub use imp::{spawn, Job};

/// A child's exit status as a process exit code.
pub fn exit_code(status: ExitStatus) -> i32 {
    status.code().unwrap_or(1)
}
