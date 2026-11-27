# Issues

## `srmctl status` shows zeros straight after the daemon starts

Run `srmctl daemon stop`, `daemon start`, then `status` at once: it prints
`CPU 0% of 0 cores, 0 MiB of 0 MiB memory`. Clients can connect before the first sample
lands, which takes a second or two. Harmless, but it reads as a broken daemon.

## Watch the daemon's handle count over days

`srmd` held about 870 handles after start, mostly `sysinfo`'s per-process handles, and 901
after a minute. That isn't evidence of a leak, but it was only measured for a minute.
Check `Get-Process srmd | Select HandleCount` after a few days of real use.

## Fleet view repeats a disk reading

A degraded asset shows `disk 93% full · disk 93% · cpu 12%`: the probe's warning and the
gauge say the same thing (`app/src/lib/FleetView.svelte`).

## Tray app stopped without a trace

`srm-tray` started 2026-10-30 5:35 PM PDT (00:35Z) and was gone by 2026-10-31 2:31 PM PDT
(21:31Z). There was no reboot, Application log entry or WER report. A Rust panic exits quietly,
and `srm-tray` writes no log, so its next exit would be just as blank.

(`srmd` died the same way, several times. That was a process-tree kill of the agent command that
had started it, and is fixed by starting it through `srmd --detach`.)

## `install.ps1` would roll back the installed skill

The installed `~/.claude/skills/compute-budget/SKILL.md` has been edited in place since the last
install (per-machine budgets, a "Heavy work can leave this machine" section), and the repo's
`skills/compute-budget/SKILL.md` hasn't. `install.ps1` copies the repo's copy over it, so the
next install loses those edits. The installed version names real machines, which this public
repo leaves out, so the two can't simply be made the same. Seen 2026-11-27; installed by hand
that day without the skill.

## Nothing starts the tray app for you

`scripts/install.ps1` copies `srm-tray.exe` but doesn't start it, there's no Start Menu entry,
and "Start at login" is off by default. So after any exit the only way back is running
`~/.srm/bin/srm-tray.exe` by hand, and an app with no icon gives no hint that it's missing.

## "Outside the budget" may list long-running agent hosts

Right after cutover it showed `node bin.js`, pid 17116, 155 processes, 11.3 GiB, 1.5 cores.
That looks like an agent host rather than a build. The rule is any build-tool name staying
above one core (`BUILD_TOOLS` in `crates/srmd/src/sampler.rs`), so `node` and `bun` match
long-lived servers. It went away by itself, but expect some noise until the rule is tuned.

## The frozen-child test still leaves a frozen child sometimes

`killing_the_wrapper_while_it_starts_a_child_leaves_nothing_frozen` (`crates/srmctl/tests/broker.rs`)
failed 2 of 4 runs on Noook on 2026-11-07 (master `51ffb62`, run inside `srmctl run`), with
`left: "1" right: "0"`. Each failure left a `node.exe -e setTimeout(...,'frozen-<pid>')` behind with
its thread `Suspended`, holding the test's inherited stdout open, so the `cargo test` pipe never
closed until that process was killed by hand. So the window that `93e8f2b` closed can still be hit.
CI skips this test until it's fixed.

## A daemon restart can drop a `status` call

`queued_work_keeps_waiting_through_a_daemon_restart` (`crates/srmctl/tests/broker.rs`) failed 1 of 2
runs on GitHub's `windows-latest` (PR #1, 2026-11-07), and passed every local run. Straight after
`daemon stop`, `wait_for_pool` calls `status`, which failed with
`Error: srmd closed the connection without answering`. Either `status` needs to ride out a restart
the way `run` does, or the test helper does. CI skips this test until it's settled.

## Lease CPU use reads as nearly zero on Linux

On GitHub's `ubuntu-latest` (PR #1, 2026-11-07), two tests in `crates/srmctl/tests/broker.rs` fail
every run, and pass on Windows:

- `spending_is_measured_and_kept`: `2 s of CPU measured as 0.050480869073781964` (and `0.0701...`).
- `a_running_lease_shows_its_live_process_usage`: the top process isn't `node`
  (`usage["top"][0]["name"].starts_with("node")` fails).

So on Linux `srmd` doesn't attribute a lease's child processes to it, which matters for the servers'
history and the "using N cores" display. CI skips both tests on Linux until it's fixed.
