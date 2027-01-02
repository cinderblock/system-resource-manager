//! Running a child inside a container the OS accounts for.
//!
//! On Windows that is a Job Object, and it does four things nothing else can:
//!
//! - Its priority limit applies to every process in it, for its whole life. Setting a
//!   priority on the child races the processes it starts in its first milliseconds.
//! - It knows exactly which processes are in it, including ones whose parent has
//!   already exited, which breaks any walk of the parent/child tree.
//! - Its CPU total includes processes that have exited. A build's short-lived
//!   compilers are most of its work, and a sampler misses them.
//! - Its CPU rate is a hard limit on all of them together, so a command can't spend more
//!   cores than it claimed, however many threads it starts.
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
//! The CPU limit is lifted when the command ends, for the same reason: a server left behind
//! works for later builds too. (One left by a killed wrapper keeps its limit.)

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
    use windows_sys::Win32::System::Threading::{
        GetActiveProcessorCount, GetCurrentProcess, ALL_PROCESSOR_GROUPS,
        BELOW_NORMAL_PRIORITY_CLASS,
    };

    /// Tells an `srmctl run` inside this one how many cores it's sharing. Windows takes a
    /// nested job's rate as a portion of the outer job's, not of the machine.
    const CAP_VAR: &str = "SRMCTL_CPU_CAP";

    /// `CpuRate` counts cycles per this many.
    const WHOLE: u32 = 10_000;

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

    /// The `CpuRate` that gives `cores` out of `available`, or `None` if that's all of them.
    fn rate(cores: u32, available: u32) -> Option<u32> {
        (cores < available).then(|| (cores * WHOLE / available).max(1))
    }

    /// The cores this process can use: an outer run's cap, or the whole machine.
    fn available_cores() -> std::io::Result<u32> {
        if let Some(cap) = std::env::var(CAP_VAR).ok().and_then(|v| v.parse().ok()) {
            return Ok(cap);
        }
        // SAFETY: a plain integer argument; no memory of ours is touched.
        match unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) } {
            0 => Err(std::io::Error::last_os_error()),
            count => Ok(count),
        }
    }

    fn set_rate(job: &Job, rate: u32) -> std::io::Result<()> {
        let limit = JOBOBJECT_CPU_RATE_CONTROL_INFORMATION {
            ControlFlags: JOB_OBJECT_CPU_RATE_CONTROL_ENABLE | JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP,
            Anonymous: JOBOBJECT_CPU_RATE_CONTROL_INFORMATION_0 { CpuRate: rate },
        };
        // SAFETY: the pointer and size describe `limit`, which outlives the call.
        let ok = unsafe {
            SetInformationJobObject(
                job.handle,
                JobObjectCpuRateControlInformation,
                (&raw const limit).cast(),
                size_of::<JOBOBJECT_CPU_RATE_CONTROL_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    /// Hold everything in the job to `cores` between them, and tell `command` so.
    fn cap(job: &Job, command: &mut Command, cores: u32) -> std::io::Result<()> {
        if let Some(rate) = rate(cores, available_cores()?) {
            set_rate(job, rate)?;
            command.env(CAP_VAR, cores.to_string());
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
        /// Once the command has ended, so what it leaves behind isn't held to its claim.
        pub fn uncap(&self) {
            if let Err(e) = set_rate(self, WHOLE) {
                eprintln!("srmctl: anything left running keeps this command's CPU limit ({e})");
            }
        }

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

    pub fn spawn(
        command: &mut Command,
        low: bool,
        cores: Option<u32>,
    ) -> std::io::Result<(Child, Option<Job>)> {
        let job = match create(low) {
            Ok(job) => job,
            Err(e) => {
                eprintln!(
                    "srmctl: no job object ({e}); running without exact accounting or a CPU limit"
                );
                return command.spawn().map(|child| (child, None));
            }
        };

        // SAFETY: the job handle is live and owned above, and the pseudo-handle for this
        // process needs no closing.
        let joined = unsafe { AssignProcessToJobObject(job.handle, GetCurrentProcess()) };
        if joined == 0 {
            eprintln!(
                "srmctl: couldn't join job ({}); running without exact accounting or a CPU limit",
                std::io::Error::last_os_error()
            );
            return command.spawn().map(|child| (child, None));
        }

        if let Some(cores) = cores {
            if let Err(e) = cap(&job, command, cores) {
                eprintln!("srmctl: couldn't limit CPU to {cores} cores ({e}); running without");
            }
        }

        let child = command.spawn();
        // Whether or not it started: this process stays in the job, and must not end with
        // whatever the command leaves behind.
        if let Err(e) = set_limits(&job, low, false) {
            eprintln!("srmctl: anything left running will end with this command ({e})");
        }
        Ok((child?, Some(job)))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_rate_is_the_claims_share_of_whats_available() {
            assert_eq!(rate(3, 12), Some(2_500));
            // Inside a run capped at 2, 1 core is half of it, not a twelfth.
            assert_eq!(rate(1, 2), Some(5_000));
            assert_eq!(rate(2, 2), None);
            assert_eq!(rate(4, 2), None);
        }
    }
}

#[cfg(unix)]
fn lower_priority(command: &mut Command, low: bool) {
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
}

/// On Linux the totals come from the kernel's own counters, as `time` gets them:
///
/// - Each process in the tree, from `/proc/<pid>/stat`: its own CPU time, and its
///   children's once it has waited for them.
/// - This process's waited-for children, from `getrusage`: the command itself once it
///   exits, and anything orphaned under it.
///
/// A process that dies moves its time to whoever waits for it, so the sum holds as the
/// tree changes. This process is a child subreaper, so a process whose parent exits
/// comes to it rather than to init: it stays in the tree, and this process waits for it,
/// so its time is counted too.
#[cfg(target_os = "linux")]
mod imp {
    use super::*;
    use std::collections::{HashMap, HashSet};

    pub struct Job {
        this: u32,
        /// The command. Tokio waits for it, so it must never be reaped here.
        command: u32,
        /// Children this process had before the command, such as a daemon it started.
        /// They aren't the command's.
        before: HashSet<u32>,
        /// What this process's waited-for children had spent before the command.
        reaped_before: f64,
        ticks_per_second: f64,
    }

    struct Stat {
        parent: u32,
        zombie: bool,
        /// Its own time and its waited-for children's, in clock ticks.
        ticks: u64,
    }

    /// One `/proc/<pid>/stat` line. The name is in parentheses and may hold spaces and
    /// parentheses itself, so the fields are counted from the last `)`.
    fn parse_stat(text: &str) -> Option<Stat> {
        let fields: Vec<&str> = text
            .get(text.rfind(')')? + 1..)?
            .split_whitespace()
            .collect();
        // Fields 3 (state), 4 (ppid), and 14 to 17 (utime, stime, cutime, cstime).
        let number = |field: usize| fields.get(field - 3)?.parse::<i64>().ok();
        let ticks = (14..=17).map(number).sum::<Option<i64>>()?;
        Some(Stat {
            parent: u32::try_from(number(4)?).ok()?,
            zombie: fields.first() == Some(&"Z"),
            ticks: u64::try_from(ticks).ok()?,
        })
    }

    /// Every process, by pid. One that exits while this reads is left out; its time is
    /// with its parent.
    fn processes() -> std::io::Result<HashMap<u32, Stat>> {
        let mut stats = HashMap::new();
        for entry in std::fs::read_dir("/proc")? {
            let entry = entry?;
            let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse().ok()) else {
                continue;
            };
            if let Some(stat) = std::fs::read_to_string(entry.path().join("stat"))
                .ok()
                .as_deref()
                .and_then(parse_stat)
            {
                stats.insert(pid, stat);
            }
        }
        Ok(stats)
    }

    fn children_of(this: u32, stats: &HashMap<u32, Stat>) -> HashSet<u32> {
        stats
            .iter()
            .filter(|(_, stat)| stat.parent == this)
            .map(|(pid, _)| *pid)
            .collect()
    }

    /// CPU seconds spent by every child this process has waited for.
    fn reaped_seconds() -> f64 {
        // SAFETY: all-zero is a valid `rusage`, and the pointer is to a live one.
        let usage = unsafe {
            let mut usage: libc::rusage = std::mem::zeroed();
            libc::getrusage(libc::RUSAGE_CHILDREN, &mut usage);
            usage
        };
        let seconds = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
        seconds(usage.ru_utime) + seconds(usage.ru_stime)
    }

    impl Job {
        pub fn uncap(&self) {}

        pub fn usage(&self) -> Option<Usage> {
            let mut stats = processes().ok()?;
            let mut tree: HashMap<u32, Vec<u32>> = HashMap::new();
            for (pid, stat) in &stats {
                tree.entry(stat.parent).or_default().push(*pid);
            }

            // Orphans that have died under this process. Waiting for them moves their
            // time into `reaped_seconds`, so they leave the sum over the tree.
            for pid in tree.get(&self.this).into_iter().flatten() {
                if stats[pid].zombie && *pid != self.command && !self.before.contains(pid) {
                    // SAFETY: a plain wait on a child that only this code waits for.
                    let done =
                        unsafe { libc::waitpid(*pid as i32, std::ptr::null_mut(), libc::WNOHANG) };
                    if done == *pid as i32 {
                        stats.remove(pid);
                    }
                }
            }

            let mut pids = vec![self.this];
            let mut ticks = 0;
            let mut stack: Vec<u32> = tree
                .get(&self.this)
                .into_iter()
                .flatten()
                .filter(|pid| !self.before.contains(pid))
                .copied()
                .collect();
            while let Some(pid) = stack.pop() {
                let Some(stat) = stats.get(&pid) else {
                    continue;
                };
                pids.push(pid);
                ticks += stat.ticks;
                stack.extend(tree.get(&pid).into_iter().flatten());
            }
            let cpu_seconds =
                ticks as f64 / self.ticks_per_second + (reaped_seconds() - self.reaped_before);
            Some(Usage { pids, cpu_seconds })
        }
    }

    /// The children this process already has, and the clock tick, before the command.
    fn prepare(this: u32) -> Result<(HashSet<u32>, f64), String> {
        let before = processes()
            .map(|stats| children_of(this, &stats))
            .map_err(|e| format!("can't read /proc ({e})"))?;
        // SAFETY: plain integer arguments; no memory of ours is touched.
        if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } != 0 {
            let e = std::io::Error::last_os_error();
            return Err(format!("can't become a subreaper ({e})"));
        }
        // SAFETY: as above.
        let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        if ticks <= 0 {
            return Err("can't read the clock tick".into());
        }
        Ok((before, ticks as f64))
    }

    pub fn spawn(
        command: &mut Command,
        low: bool,
        _cores: Option<u32>,
    ) -> std::io::Result<(Child, Option<Job>)> {
        lower_priority(command, low);
        let this = std::process::id();
        let prepared = prepare(this);
        let reaped_before = reaped_seconds();
        let child = command.spawn()?;
        let (before, ticks_per_second) = match prepared {
            Ok(prepared) => prepared,
            Err(e) => {
                eprintln!("srmctl: {e}; running without exact accounting");
                return Ok((child, None));
            }
        };
        let job = child.id().map(|command| Job {
            this,
            command,
            before,
            reaped_before,
            ticks_per_second,
        });
        Ok((child, job))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_stat_line_is_read_past_a_name_with_spaces_and_parentheses() {
            let line = "4242 (a (b) c) Z 17 4242 4242 0 -1 4194560 100 0 0 0 \
                        30 12 5 7 20 0 1 0 999 0 0";
            let stat = parse_stat(line).unwrap();
            assert_eq!(stat.parent, 17);
            assert!(stat.zombie);
            assert_eq!(stat.ticks, 30 + 12 + 5 + 7);
        }
    }
}

/// Elsewhere the daemon's tree walk does the accounting.
#[cfg(all(unix, not(target_os = "linux")))]
mod imp {
    use super::*;

    pub struct Job;

    impl Job {
        pub fn uncap(&self) {}

        pub fn usage(&self) -> Option<Usage> {
            None
        }
    }

    pub fn spawn(
        command: &mut Command,
        low: bool,
        _cores: Option<u32>,
    ) -> std::io::Result<(Child, Option<Job>)> {
        lower_priority(command, low);
        command.spawn().map(|child| (child, None))
    }
}

pub use imp::{spawn, Job};

/// A child's exit status as a process exit code.
pub fn exit_code(status: ExitStatus) -> i32 {
    status.code().unwrap_or(1)
}
