//! Reaching the daemon, and starting it when it isn't there.

use crate::config;
use crate::wire::{read_message, write_message, Request, Response};
use anyhow::{anyhow, Context, Result};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{split, BufReader, ReadHalf, WriteHalf};

#[cfg(windows)]
pub type Stream = tokio::net::windows::named_pipe::NamedPipeClient;
#[cfg(unix)]
pub type Stream = tokio::net::UnixStream;

#[cfg(windows)]
async fn open(endpoint: &str) -> std::io::Result<Stream> {
    use tokio::net::windows::named_pipe::ClientOptions;
    /// ERROR_PIPE_BUSY: every instance is mid-accept. The server makes a new one
    /// immediately, so this resolves in moments.
    const PIPE_BUSY: i32 = 231;
    for _ in 0..100 {
        match ClientOptions::new().open(endpoint) {
            Err(e) if e.raw_os_error() == Some(PIPE_BUSY) => {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            other => return other,
        }
    }
    ClientOptions::new().open(endpoint)
}

#[cfg(unix)]
async fn open(endpoint: &str) -> std::io::Result<Stream> {
    tokio::net::UnixStream::connect(endpoint).await
}

pub struct Client {
    reader: BufReader<ReadHalf<Stream>>,
    writer: WriteHalf<Stream>,
}

impl Client {
    /// Connect to a running daemon, without starting one.
    pub async fn connect() -> std::io::Result<Self> {
        let (reader, writer) = split(open(&config::endpoint()).await?);
        Ok(Self {
            reader: BufReader::new(reader),
            writer,
        })
    }

    /// Connect, starting the daemon first if it isn't running.
    ///
    /// Any number of clients can race through this: the daemon claims its endpoint
    /// atomically, and the losers exit straight away.
    pub async fn connect_or_spawn() -> Result<Self> {
        if let Ok(client) = Self::connect().await {
            return Ok(client);
        }
        start_daemon()?;
        let mut last = None;
        // A direct start takes milliseconds and Task Scheduler well under a second. Waiting
        // long is only ever waiting for a daemon that isn't coming, and that delays the
        // real work.
        for _ in 0..100 {
            match Self::connect().await {
                Ok(client) => return Ok(client),
                Err(e) => last = Some(e),
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Err(anyhow!(
            "srmd did not come up at {}: {}",
            config::endpoint(),
            last.map(|e| e.to_string()).unwrap_or_default()
        ))
    }

    pub async fn send(&mut self, request: &Request) -> std::io::Result<()> {
        write_message(&mut self.writer, request).await
    }

    /// `None` means the daemon closed the connection.
    pub async fn recv(&mut self) -> std::io::Result<Option<Response>> {
        read_message(&mut self.reader).await
    }

    pub async fn call(&mut self, request: &Request) -> Result<Response> {
        self.send(request).await?;
        self.recv()
            .await?
            .context("srmd closed the connection without answering")
    }
}

/// Next to this executable first, so a build tree finds its own daemon; then the
/// install directory; then `PATH`.
fn daemon_path() -> PathBuf {
    let name = format!("srmd{}", std::env::consts::EXE_SUFFIX);
    let beside = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(&name)));
    if let Some(path) = beside.filter(|p| p.exists()) {
        return path;
    }
    let installed = config::home().join("bin").join(&name);
    if installed.exists() {
        return installed;
    }
    PathBuf::from(name)
}

/// Start the daemon through `srmd --detach`, which starts the real daemon and exits at
/// once.
///
/// The extra hop is what lets the daemon outlive the client that started it. Agent
/// harnesses stop a command by killing its process tree, found through parent links,
/// and a job breakaway does nothing against that. A daemon started straight from
/// `srmctl run` stays that run's child for hours, so stopping the run killed the daemon
/// too, and with it every lease's count and every waiter's place. Started through a
/// launcher that has already exited, the daemon has no living parent for a tree kill to
/// follow. (Ending the whole session is different: see `DAEMON_TASK`.)
fn spawn_daemon() -> Result<()> {
    let path = daemon_path();
    start_detached(&path, &["--detach"]).with_context(|| format!("starting {}", path.display()))
}

/// The scheduled task that starts this machine's daemon, registered by
/// `scripts/install.ps1`.
///
/// Agent sessions run their commands in a job that kills every process in it when the
/// session's host exits, and that refuses breakaway, so no way of spawning gets a daemon
/// out. Started that way, the daemon died at every restart of the agent host, and took
/// every lease's count and every waiter's place with it. Task Scheduler starts it from
/// outside any such job.
#[cfg(windows)]
pub const DAEMON_TASK: &str = r"\srm\srmd";

#[cfg(windows)]
fn start_daemon() -> Result<()> {
    // Tests and second daemons (`SRM_HOME`, `SRM_ENDPOINT`) are private, so they start
    // their own.
    if !config::is_the_machine_daemon() {
        return spawn_daemon();
    }
    match run_daemon_task() {
        Ok(()) => Ok(()),
        Err(e) => {
            eprintln!(
                "srm: {e:#}. Starting srmd directly instead, so it stops when this agent \
                 session's host exits. Run scripts/install.ps1 to register the task."
            );
            spawn_daemon()
        }
    }
}

#[cfg(unix)]
fn start_daemon() -> Result<()> {
    spawn_daemon()
}

#[cfg(windows)]
fn run_daemon_task() -> Result<()> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let output = std::process::Command::new("schtasks")
        .args(["/run", "/tn", DAEMON_TASK])
        .stdin(std::process::Stdio::null())
        // The tray app has no console, and schtasks would open one.
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .context("running schtasks")?;
    if !output.status.success() {
        return Err(anyhow!(
            "Task Scheduler couldn't run {DAEMON_TASK} ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(())
}

/// Start `program` with no console, no inherited handles, in its own process group, and
/// out of the caller's job where the job allows it. Doesn't wait for it.
///
/// Started by hand rather than with `Command`, because `Command` always asks for handle
/// inheritance, and `CreateProcess` then passes on *every* inheritable handle in the
/// process, not only the three it's given. A pipe reaches us that way without being our
/// stdout at all: a shell's pipe goes to node as stdout and on to us as a plain inherited
/// handle. Handing it to the daemon keeps it open for the daemon's whole life, so whatever
/// is reading that pipe (an agent's shell tool, say) waits forever for an end of file.
#[cfg(windows)]
pub fn start_detached(program: &Path, args: &[&str]) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        CreateProcessW, CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS,
        PROCESS_INFORMATION, STARTUPINFOW,
    };

    let directory: Vec<u16> = startup_dir()
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();

    let start = |flags: u32| -> std::io::Result<()> {
        // Our own arguments are plain words, so quoting the path is all this needs.
        let mut command: Vec<u16> = "\""
            .encode_utf16()
            .chain(program.as_os_str().encode_wide())
            .chain("\"".encode_utf16())
            .chain(
                args.iter()
                    .flat_map(|arg| " ".encode_utf16().chain(arg.encode_utf16())),
            )
            .chain(Some(0))
            .collect();
        // SAFETY: all-zero is valid for both structs once `cb` is set.
        let mut startup: STARTUPINFOW = unsafe { std::mem::zeroed() };
        startup.cb = size_of::<STARTUPINFOW>() as u32;
        let mut process: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: the strings are NUL-terminated and outlive the call, the command buffer
        // is writable as the API requires, and the out-struct is valid. Both returned
        // handles are closed below.
        let ok = unsafe {
            CreateProcessW(
                null(),
                command.as_mut_ptr(),
                null(),
                null(),
                0, // bInheritHandles: the point of doing this by hand.
                flags,
                null(),
                directory.as_ptr(),
                &startup,
                &mut process,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: both are valid after a successful create, and aren't used again.
        unsafe {
            CloseHandle(process.hThread);
            CloseHandle(process.hProcess);
        }
        Ok(())
    };

    let base = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
    // Agent sessions run in a job that kills everything in it when it closes and refuses
    // breakaway. Inside it is still better than not running; the daemon warns about it.
    start(base | CREATE_BREAKAWAY_FROM_JOB).or_else(|_| start(base))
}

#[cfg(unix)]
pub fn start_detached(program: &Path, args: &[&str]) -> std::io::Result<()> {
    use std::os::unix::process::CommandExt;

    let mut child = std::process::Command::new(program)
        .args(args)
        .current_dir(startup_dir())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn()?;
    // Reap it whenever it exits, so a launcher doesn't linger as a zombie under a
    // long-running client. A daemon outlives the launcher that waits on it, which is fine.
    std::thread::spawn(move || child.wait());
    Ok(())
}

/// A working directory is a lock on Windows. The daemon outlives whoever started it, and
/// must not stop a worktree from being deleted.
fn startup_dir() -> PathBuf {
    let home = config::home();
    let _ = std::fs::create_dir_all(&home);
    home
}
