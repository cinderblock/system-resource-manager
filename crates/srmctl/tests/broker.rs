//! The whole local stack against a real, private daemon.
//!
//! Each test gets its own `SRM_HOME` and endpoint, so these run in parallel and never
//! touch a daemon that's in real use. Needs `srmd` built alongside `srmctl`, which
//! `cargo test --workspace` does. Uses `node` as a portable child process.

mod common;

use common::Env;
use serde_json::Value;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

/// Long enough that a loaded machine can't finish it before a test has looked.
const SLEEP: &str = "setTimeout(()=>{},15000)";

fn capacity(n: u32) -> String {
    format!("[resources.cpu]\ncapacity = {n}\n")
}

#[test]
fn starting_the_daemon_doesnt_hold_our_pipes_open() {
    // `output()` reads to end of file. If the daemon inherited our stdout, this would
    // never return, which is exactly how an agent's shell tool would hang.
    let env = Env::new("");
    let mut child = env
        .ctl()
        .args(["run", "--", "node", "-e", "console.log('hello')"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        std::io::Read::read_to_string(&mut stdout, &mut text).unwrap();
        text
    });
    let deadline = Instant::now() + Duration::from_secs(15);
    while !reader.is_finished() {
        assert!(Instant::now() < deadline, "stdout never closed");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(reader.join().unwrap().trim(), "hello");
    child.wait().unwrap();
}

#[test]
fn a_daemon_started_through_a_chain_of_processes_holds_no_pipes() {
    // Our pipe reaches node as stdout and srmctl as a plain inherited handle, even though
    // srmctl's own stdio is ignored. That's the real path: a shell tool, the JavaScript
    // shim, srmctl, srmd. If the daemon inherits it, this never reaches end of file.
    let env = Env::new("");
    let ctl = env!("CARGO_BIN_EXE_srmctl").replace('\\', "/");
    let script = format!(
        r#"require("child_process").spawnSync("{ctl}", ["daemon", "start"], {{ stdio: "ignore", windowsHide: true }}); console.log("started")"#
    );
    let mut child = common::hidden("node")
        .args(["-e", &script])
        .env("SRM_HOME", &env.home)
        .env("SRM_ENDPOINT", &env.endpoint)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        std::io::Read::read_to_string(&mut stdout, &mut text).unwrap();
        text
    });
    let deadline = Instant::now() + Duration::from_secs(15);
    while !reader.is_finished() {
        assert!(Instant::now() < deadline, "the daemon is holding our pipe");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(reader.join().unwrap().trim(), "started");
    child.wait().unwrap();
    env.status();
}

#[test]
fn stopping_the_daemon_sticks_while_work_is_running() {
    let env = Env::new(&capacity(2));
    let mut holder = env.start(&["run", "--slots", "1", "--", "node", "-e", SLEEP]);
    env.wait_for_pool("the holder", |p| p["used"] == 1);

    env.run(&["daemon", "stop"]);
    std::thread::sleep(Duration::from_secs(4));

    let output = env.run(&["daemon", "status"]);
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "not running"
    );
    holder.kill().unwrap();
    holder.wait().unwrap();
}

/// Agent harnesses stop a command by killing its process tree, which follows parent
/// links. The daemon must not be in the tree of the run that happened to start it.
#[cfg(windows)]
#[test]
fn killing_the_tree_of_the_run_that_started_the_daemon_leaves_the_daemon() {
    let env = Env::new(&capacity(2));
    let mut holder = env.start(&["run", "--slots", "1", "--", "node", "-e", SLEEP]);
    env.wait_for_pool("the holder", |p| p["used"] == 1);
    let started_at = env.status()["local"]["node"]["started_at"].clone();

    let killed = common::hidden("taskkill")
        .args(["/T", "/F", "/PID", &holder.id().to_string()])
        .output()
        .unwrap();
    // The tree goes children first, and `srmctl` exits by itself once its child is gone, so
    // the kill can reach it mid-exit, which Windows refuses as "Access is denied". Either
    // way the tree was killed, which is what this is about.
    assert!(
        String::from_utf8_lossy(&killed.stdout).contains("SUCCESS"),
        "{killed:?}"
    );
    holder.wait().unwrap();
    std::thread::sleep(Duration::from_secs(1));

    // `daemon status` only looks; `status` would start a new daemon and hide the loss.
    let output = env.run(&["daemon", "status"]);
    assert!(
        String::from_utf8_lossy(&output.stdout).starts_with("running"),
        "{output:?}"
    );
    let pool = env.wait_for_pool("the slot back", |p| p["used"] == 0);
    assert_eq!(pool["capacity"], 2);
    assert_eq!(
        env.status()["local"]["node"]["started_at"],
        started_at,
        "the same daemon"
    );
}

#[test]
fn the_exit_code_comes_through() {
    let env = Env::new("");
    let output = env.run(&["run", "--", "node", "-e", "process.exit(7)"]);
    assert_eq!(output.status.code(), Some(7));
}

#[test]
fn arguments_survive_intact() {
    let env = Env::new("");
    let script = "console.log(JSON.stringify(process.argv.slice(1)))";
    let output = env.run(&["run", "--", "node", "-e", script, "a b", r#"c"d"#]);
    let printed: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(printed, serde_json::json!(["a b", r#"c"d"#]));
}

#[cfg(windows)]
#[test]
fn cmd_launchers_run() {
    // npm and bun install `.cmd` shims, which need help to start.
    let env = Env::new("");
    let dir = env.home.join("shims");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("fake-tool.cmd"),
        "@echo off\r\necho shim %1\r\nexit /b 3\r\n",
    )
    .unwrap();
    let path = format!(
        "{};{}",
        dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let output = env
        .ctl()
        .env("PATH", path)
        .args(["run", "--", "fake-tool", "arg"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "shim arg");
    assert_eq!(output.status.code(), Some(3));
}

#[test]
fn an_unstartable_command_is_a_failure_not_a_hang() {
    let env = Env::new("");
    let output = env.run(&["run", "--", "this-program-does-not-exist-anywhere"]);
    assert!(!output.status.success());
}

#[test]
fn a_full_pool_queues_and_says_who_holds_it() {
    let env = Env::new(&capacity(2));
    let mut holder = env.start(&[
        "run", "--slots", "2", "--label", "holder", "--", "node", "-e", SLEEP,
    ]);
    env.wait_for_pool("the holder", |p| p["used"] == 2);

    let waiter = env
        .ctl()
        .args(["run", "--label", "waiter", "--", "node", "-e", ""])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let pool = env.wait_for_pool("the queue", |p| p["waiters"].as_array().unwrap().len() == 1);
    assert_eq!(pool["waiters"][0]["label"], "waiter");

    let output = waiter.wait_with_output().unwrap();
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(said.contains("waiting for 1 cpu (0 of 2 free)"), "{said}");
    assert!(said.contains("\"holder\""), "{said}");
    assert!(output.status.success());
    holder.wait().unwrap();
}

#[test]
fn killing_a_holder_frees_its_slots_at_once() {
    let env = Env::new(&capacity(1));
    let mut holder = env.start(&["run", "--slots", "1", "--", "node", "-e", SLEEP]);
    env.wait_for_pool("the holder", |p| p["used"] == 1);

    holder.kill().unwrap();
    holder.wait().unwrap();

    // Bounded by how long `status` takes on a busy machine, not by any polling: the
    // daemon hears the connection close.
    let killed_at = Instant::now();
    env.wait_for_pool("the slot back", |p| p["used"] == 0);
    assert!(killed_at.elapsed() < Duration::from_secs(8));
}

#[cfg(windows)]
#[test]
fn killing_the_wrapper_while_it_starts_a_child_leaves_nothing_frozen() {
    // A child that exists outside its job while the wrapper is killed (started suspended,
    // say, and not yet added) stays frozen for ever, holding its inherited handles. Those
    // kept a test run's output pipe open for 30 minutes. The lease is granted just before
    // the spawn, so killing the moment it appears lands in that window.
    let env = Env::new(&capacity(1));
    let marker = format!("frozen-{}", std::process::id());
    let script = format!("setTimeout(()=>{{}},8000,'{marker}')");
    for _ in 0..12 {
        let mut holder = env.start(&["run", "--", "node", "-e", &script]);
        env.wait_for_pool("the holder", |p| p["used"] == 1);
        holder.kill().unwrap();
        holder.wait().unwrap();
        env.wait_for_pool("the slot back", |p| p["used"] == 0);
    }
    // Anything that really started is gone after its 8 seconds.
    std::thread::sleep(Duration::from_secs(10));
    let query = format!(
        "@(Get-CimInstance Win32_Process -Filter \"Name='node.exe'\" | Where-Object {{ $_.CommandLine -match '{marker}' }}).Count"
    );
    let output = common::hidden("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &query])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "0");
}

#[test]
fn a_stampede_of_clients_shares_one_daemon() {
    let env = Env::new(&capacity(4));
    let script = "setTimeout(()=>{},500)";
    let children: Vec<_> = (0..8)
        .map(|_| env.start(&["run", "--", "node", "-e", script]))
        .collect();
    for mut child in children {
        assert!(child.wait().unwrap().success());
    }
    let status = env.status();
    assert_eq!(status["local"]["pools"][0]["used"], 0);
    // Every winner of the race would have logged a start.
    let log = std::fs::read_to_string(env.home.join("srmd.log")).unwrap();
    assert_eq!(log.matches("starting").count(), 1, "{log}");
}

#[test]
fn work_survives_a_daemon_restart_and_rejoins_the_count() {
    let env = Env::new(&capacity(2));
    let mut holder = env.start(&[
        "run",
        "--slots",
        "2",
        "--label",
        "survivor",
        "--",
        "node",
        "-e",
        "setTimeout(()=>{},9000)",
    ]);
    env.wait_for_pool("the holder", |p| p["used"] == 2);

    env.run(&["daemon", "stop"]);

    // Asking for status starts a fresh daemon, which knows nothing until the client
    // comes back.
    let pool = env.wait_for_pool("the lease adopted", |p| p["used"] == 2);
    assert_eq!(pool["holders"][0]["label"], "survivor");
    assert!(holder.wait().unwrap().success());
}

#[test]
fn queued_work_keeps_waiting_through_a_daemon_restart() {
    // Treating a lost connection as "no broker" would start everything in the queue at
    // the moment of the restart.
    let env = Env::new(&capacity(1));
    let mut holder = env.start(&["run", "--label", "holder", "--", "node", "-e", SLEEP]);
    env.wait_for_pool("the holder", |p| p["used"] == 1);
    let mut waiter = env.start(&["run", "--label", "waiter", "--", "node", "-e", ""]);
    env.wait_for_pool("the queue", |p| p["waiters"].as_array().unwrap().len() == 1);

    env.run(&["daemon", "stop"]);

    let pool = env.wait_for_pool("both back", |p| {
        p["used"] == 1 && p["waiters"].as_array().unwrap().len() == 1
    });
    assert_eq!(pool["holders"][0]["label"], "holder");
    assert_eq!(pool["waiters"][0]["label"], "waiter");

    holder.kill().unwrap();
    holder.wait().unwrap();
    assert!(waiter.wait().unwrap().success());
}

#[test]
fn a_run_that_gives_up_in_line_gets_its_place_back_when_run_again() {
    let env = Env::new(&capacity(1));
    let mut holder = env.start(&["run", "--label", "holder", "--", "node", "-e", SLEEP]);
    env.wait_for_pool("the holder", |p| p["used"] == 1);

    let gave_up = env.run(&[
        "run",
        "--label",
        "tests",
        "--max-wait",
        "2s",
        "--",
        "node",
        "-e",
        "",
    ]);
    assert_eq!(gave_up.status.code(), Some(75), "{gave_up:?}");
    let said = String::from_utf8_lossy(&gave_up.stderr);
    assert!(said.contains("kills this; nothing ran"), "{said}");
    assert!(said.contains("Run the same command again"), "{said}");

    let mut newer = env.start(&["run", "--label", "lint", "--", "node", "-e", ""]);
    env.wait_for_pool("the newer one", |p| {
        p["waiters"].as_array().unwrap().len() == 1
    });
    let mut rerun = env.start(&["run", "--label", "tests", "--", "node", "-e", ""]);
    let pool = env.wait_for_pool("the rerun", |p| p["waiters"].as_array().unwrap().len() == 2);
    assert_eq!(pool["waiters"][0]["label"], "tests", "{pool:#}");

    holder.kill().unwrap();
    holder.wait().unwrap();
    assert!(rerun.wait().unwrap().success());
    assert!(newer.wait().unwrap().success());
}

#[test]
fn a_long_wait_passes_on_the_machines_advice() {
    let config = format!(
        "{}[hints]\nlong_wait = \"Try the build server.\"\nlong_wait_mins = 0\n",
        capacity(1)
    );
    let env = Env::new(&config);
    let mut holder = env.start(&["run", "--label", "holder", "--", "node", "-e", SLEEP]);
    env.wait_for_pool("the holder", |p| p["used"] == 1);

    let waited = env.run(&["run", "--max-wait", "2s", "--", "node", "-e", ""]);
    assert_eq!(waited.status.code(), Some(75), "{waited:?}");
    let said = String::from_utf8_lossy(&waited.stderr);
    assert!(said.contains("Try the build server."), "{said}");

    holder.kill().unwrap();
    holder.wait().unwrap();
}

#[test]
fn low_priority_reaches_grandchildren() {
    let env = Env::new("");
    // Node reports a process's priority class as a nice value: 10 is below normal.
    let grandchild = "require('os').getPriority()";
    let script = format!(
        r#"const out=require('child_process').execFileSync('node',['-p',"{grandchild}"]);console.log(String(out).trim())"#
    );
    let output = env.run(&["run", "--low", "--", "node", "-e", &script]);
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "10",
        "{output:?}"
    );
}

#[cfg(windows)]
#[test]
fn msys_children_stay_in_the_job() {
    // Cygwin and MSYS break their children away from any job that permits it, which is
    // how `bash -c` used to lose --low and all its accounting. Named by path, because a
    // bare `bash` can be WSL's, which is a different thing entirely.
    let bash = r"C:\Program Files\Git\usr\bin\bash.exe";
    if !Path::new(bash).exists() {
        return;
    }
    let env = Env::new("");
    let script = r#"node -p "require('os').getPriority()""#;
    let output = env.run(&["run", "--low", "--", bash, "-c", script]);
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "10",
        "{output:?}"
    );
}

/// Four threads spin for 3 s, then print how many cores they averaged.
#[cfg(windows)]
const SPIN: &str = "const {Worker}=require('worker_threads');\
    for(let i=0;i<4;i++)new Worker('for(;;);',{eval:true});\
    const t=process.hrtime.bigint(),c=process.cpuUsage();\
    setTimeout(()=>{const u=process.cpuUsage(c);\
    console.log((u.user+u.system)*1e3/Number(process.hrtime.bigint()-t));process.exit()},3000)";

#[cfg(windows)]
#[test]
fn a_run_cant_use_more_cores_than_it_claimed() {
    let env = Env::new(&capacity(2));
    let output = env.run(&["run", "--slots", "1", "--", "node", "-e", SPIN]);
    let cores: f64 = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .unwrap();
    assert!(cores < 1.4, "claimed 1, used {cores}");
}

/// Windows takes a nested job's rate as a portion of the outer job's, so the inner run has
/// to know the outer one's.
#[cfg(windows)]
#[test]
fn a_run_inside_a_run_is_told_the_outer_cap() {
    let env = Env::new(&capacity(3));
    let ctl = env!("CARGO_BIN_EXE_srmctl");
    let show = ["node", "-p", "process.env.SRMCTL_CPU_CAP"];
    let cap = |args: &[&str]| {
        let output = env.run(&[args, &show].concat());
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    };
    assert_eq!(cap(&["run", "--slots", "2", "--"]), "2");
    let inside = [
        "run", "--slots", "2", "--", ctl, "run", "--slots", "1", "--",
    ];
    assert_eq!(cap(&inside), "1");
}

#[test]
fn normal_runs_keep_the_priority_they_inherited() {
    let env = Env::new("");
    let probe = ["-p", "require('os').getPriority()"];
    // Relative to this test's own priority, which may itself have been lowered.
    let inherited = common::hidden("node").args(probe).output().unwrap();
    let output = env.run(&["run", "--", "node", probe[0], probe[1]]);
    assert_eq!(output.stdout, inherited.stdout);
}

#[test]
fn spending_is_measured_and_kept() {
    let env = Env::new(&capacity(2));
    // Burn a fixed amount of CPU time rather than wall time, so the expected total
    // doesn't depend on what else the machine is doing.
    let burn = "for(;;){const u=process.cpuUsage();if(u.user+u.system>2e6)break}";
    let output = env.run(&[
        "run", "--slots", "2", "--label", "burn", "--", "node", "-e", burn,
    ]);
    assert!(output.status.success());

    let deadline = Instant::now() + Duration::from_secs(10);
    let rows = loop {
        let output = env.run(&["history", "--json"]);
        let rows: Value = serde_json::from_slice(&output.stdout).unwrap();
        if !rows.as_array().unwrap().is_empty() {
            break rows;
        }
        assert!(Instant::now() < deadline, "nothing recorded");
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(rows[0]["label"], "burn");
    assert_eq!(rows[0]["avg_amount"], 2.0);
    let held = rows[0]["avg_held_ms"].as_f64().unwrap() / 1000.0;
    let spent = rows[0]["avg_cores"].as_f64().unwrap() * held;
    assert!(
        (1.9..3.5).contains(&spent),
        "2 s of CPU measured as {spent}"
    );
}

#[test]
fn a_running_lease_shows_its_live_process_usage() {
    let env = Env::new("");
    let burn = "for(;;){const u=process.cpuUsage();if(u.user+u.system>6e6)break}";
    let mut holder = env.start(&["run", "--label", "burn", "--", "node", "-e", burn]);
    let pool = env.wait_for_pool("usage", |p| {
        p["holders"][0]["usage"]["cores"].as_f64().unwrap_or(0.0) > 0.05
    });
    let usage = &pool["holders"][0]["usage"];
    assert!(usage["top"][0]["name"]
        .as_str()
        .unwrap()
        .starts_with("node"));
    holder.wait().unwrap();
}

#[test]
fn claiming_from_an_unknown_pool_warns_and_runs_anyway() {
    let env = Env::new("");
    let output = env.run(&[
        "run",
        "--pool",
        "nope",
        "--",
        "node",
        "-e",
        "console.log('ran')",
    ]);
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "ran");
    assert!(String::from_utf8_lossy(&output.stderr).contains("no pool named"));
}

#[test]
fn reload_applies_a_new_capacity_to_waiters() {
    let env = Env::new(&capacity(1));
    let mut holder = env.start(&["run", "--", "node", "-e", SLEEP]);
    env.wait_for_pool("the holder", |p| p["used"] == 1);
    let mut waiter = env.start(&["run", "--", "node", "-e", SLEEP]);
    env.wait_for_pool("the queue", |p| p["waiters"].as_array().unwrap().len() == 1);

    write_config(&env.home, &capacity(2));
    assert!(env.run(&["daemon", "reload"]).status.success());

    let pool = env.wait_for_pool("the waiter let in", |p| p["used"] == 2);
    assert_eq!(pool["capacity"], 2);
    holder.kill().unwrap();
    waiter.kill().unwrap();
    holder.wait().unwrap();
    waiter.wait().unwrap();
}

fn write_config(home: &Path, text: &str) {
    std::fs::write(home.join("config.toml"), text).unwrap();
}

#[test]
fn no_daemon_binary_still_runs_the_command() {
    // SRM_HOME and the daemon's location are unrelated here: the real test of "can't
    // reach a broker" is an endpoint nothing can ever bind.
    let env = Env::new("");
    let output = env
        .ctl()
        .env(
            "SRM_ENDPOINT",
            if cfg!(windows) {
                r"\\.\nope\srmd"
            } else {
                "/nonexistent/srmd.sock"
            },
        )
        .args(["run", "--", "node", "-e", "console.log('ran')"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "ran");
    assert!(String::from_utf8_lossy(&output.stderr).contains("running unbudgeted"));
}
