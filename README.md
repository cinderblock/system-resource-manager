# System Resource Manager

A shared working computer needs one thing that nothing provides: a way to stop two test suites
starting at once. Overloading a machine doesn't only make it unpleasant to use, it makes results
wrong, because under contention an ordinary wait becomes a timeout, and a timeout reads exactly like
a regression.

This is a machine-wide budget for heavy work, plus the view of what's using it, and of the other
machines and devices on the network.

| Piece | What it is |
| --- | --- |
| `srmd` | The daemon: broker, process sampler, history, optional network face. The same binary on every machine. |
| `srmctl` | The command line. |
| `cpu-slots.mjs` | How JavaScript reaches the broker, importable by path. |
| Tray app | Tauri 2 + SvelteKit. One more client, so closing it changes nothing. |

## Using it

Wrap anything heavy. It waits for its turn, says who it's waiting for, and passes through the exit
code:

```
srmctl run --slots 3 --label "svdsa tests" --low -- bun run test
```

`--low` runs the whole process tree below normal priority, so it yields to anything interactive.

On Windows a run can't use more cores than the slots it was given, so claim what the command needs: with
the default of 1, a parallel build gets one core.

In an agent session (`CLAUDE_CODE_SESSION_ID` is set), a run that is still queued after 110 minutes
gives up before the harness's 2-hour limit kills it, and exits 75 (`EX_TEMPFAIL`) having run nothing.
Running the same command again keeps its place. `--max-wait <minutes>` sets the limit; `0` waits for
ever.

```
srmctl status             what's running, queued, and outside the budget
srmctl watch              the same, live
srmctl history            what work claimed against what it spent
srmctl daemon start|stop|reload|status
```

From JavaScript, when a tool already knows its own parallelism (`release.contended` and
`onContention` are below):

```js
const { acquire } = await import(pathToFileURL(join(homedir(), ".claude/bin/cpu-slots.mjs")).href);
const release = await acquire(workers, "myproject tests");
try { /* ... */ } finally { release(); }
```

The daemon needs no setup. Whichever client first finds it missing starts it, and it keeps running.
On Windows that's through the scheduled task `\srm\srmd`, which `install.ps1` registers (it also
starts at logon). Agent sessions run their commands in a job that kills everything inside when the
session's host exits, and nothing spawned from inside can leave it, so a daemon started from an agent
command would die with the session. Without the task, clients say so and start it directly. Private
daemons (`SRM_HOME`, `SRM_ENDPOINT`), and every daemon elsewhere, start through `srmd --detach`, which
exits at once, so killing the process tree of the command that started it (what agent harnesses do to
stop a command) leaves the daemon alone.
If it can't be reached, commands run anyway with a warning: a courtesy layer must never be the reason
a repo can't build.

## How it works

**A lease is a connection.** Clients talk to `srmd` over a named pipe (`\\.\pipe\srmd`, or a Unix
socket), one JSON object per line. There's no release message: when a client exits, crashes or is
killed, its connection closes and its slots come back at that moment. If the daemon itself restarts,
running work keeps going and rejoins the count, and queued work rejoins the queue in its old place.

**A place in line outlives its waiter.** A queued command killed for running too long (what agent
harnesses do) used to go to the back when run again. When a waiter leaves, its place is kept for 15
minutes under the same pool, session, directory and label, which is what running the same command
again gives, and the rerun takes it back.

**Holders hear who waits behind them.** A client that asks (`cpu-slots.mjs` always does) gets a
`contention` message whenever the queue behind its pool changes: how many wait, and since when. Long
work with natural pause points, like benchmark samples or test files, gives its slots back there and
asks again, and keeps its place by asking with the same label. Nothing is ever preempted: stopping
running work would corrupt its results, which is what the budget exists to prevent. `status` marks a
lease held for over an hour while someone has waited more than 30 minutes.

**The queue is fair, without wasting slots.** Requests are first come, first served, except that
smaller ones may pass a big one into free slots while the big one has waited less than the grace
period (30 s). After that it reserves: nothing behind it starts, and the running work drains. So a big
request can't starve, and slots don't sit idle during short waits.

**`srmctl run` wraps the command in a Windows Job Object.** Its priority limit reaches every process
in the tree, with no race against the ones started in the first milliseconds. It also gives an exact
process list and a CPU total that includes processes that have already exited, which a sampler can't
see, and short-lived compilers are most of a build. Nothing can leave the job: Cygwin and MSYS break
their children out of any job that permits it, which would lose everything run through `bash -c`. `srmctl history` compares this with what was
claimed, so wrong slot counts are visible.

**On Windows a claim is also a limit.** The same Job Object holds the whole tree to as many cores as it
has slots: a run that has used its share stops until Windows' next scheduling interval. A run inside
another shares the outer one's limit. When the command ends the limit is lifted, so a compiler server it
leaves behind isn't slowed for later builds. Only `srmctl run` on the `cpu` pool is limited. A lease taken
from JavaScript with `acquire` isn't, because that work runs in the caller's own processes. Nor is
anything on Linux yet.

On Linux `srmctl run` gets the same totals from the kernel's own counters, as `time` does: each
process's CPU in `/proc`, including its children's once it has waited for them, plus what its own
waited-for children spent. It makes itself a child subreaper, so a process whose parent exits stays
in the tree rather than going to init.

**Heavy commands outside the budget are stopped before they run.** `clients/compute-budget-hook.mjs`
is a Claude Code `PreToolUse` hook, installed to `~/.claude/hooks/`. It denies a shell command that
starts something heavy (`cargo test`, `bun test`, `playwright test`, `ctest`, …) outside `srmctl run`,
`cpu-slots.mjs run` or `rbuild`, and tells the agent how to wrap it. `# srm: small` in the command
lets a small one through. It does nothing on a machine without `srmctl`.

**Work outside the budget shows up anyway.** `srmctl status` shows how many cores the machine is
using beyond every lease, as one total. Under it, the sampler names build tools staying busy outside
any lease, with the tree they belong to. Each process counts from the first sample that sees it, with
all the CPU it has spent so far. The total is still usually bigger than the named part, because
processes that start and finish between two samples (a test runner's children, a simulator started
per test) are never seen at all.

**Holders that mostly wait are pointed out.** `status` shows each lease's average use since its grant
beside the live reading, and marks a holder that has averaged under a quarter of its claim for 10
minutes while others wait.

## Configuration

Everything lives in `~/.srm/`: `config.toml`, `srmd.log`, `history.sqlite`, and the installed
binaries in `bin/`. Every setting has a default, so the file can be absent. `srmctl daemon reload`
applies changes, apart from the network listener, which needs a restart.

```toml
[node]
site = "Workshop"

[resources.cpu]
capacity = 4                   # Default: physical cores minus two.

# Any other pool is the same mechanism. Capacity 1 is an exclusive lock:
#   srmctl run --pool camera-warehouse -- ...
[resources.camera-warehouse]
capacity = 1

[broker]
backfill_grace_secs = 30

# Printed once by `srmctl run` when a wait reaches `long_wait_mins` (default 10). Nothing is
# printed without it.
[hints]
long_wait = "Linux-safe? `rbuild` runs it on the build server instead."
long_wait_mins = 10
```

## Multi-system

A **node** is a machine running `srmd`. An **asset** is anything else on the network. There is one
daemon, not a thin variant: machines that do real work run it, and things that can't run it are probed
by any machine that can.

| Tier | For | Seen through | Installed on it |
| --- | --- | --- | --- |
| Agent | Machines that run builds | A full `srmd`, pulled by peers | `srmd` |
| Exporter | Servers | Their existing `node_exporter` | Nothing |
| Device | NAS, cameras, routers, switches | TCP or HTTP probes | Nothing |

**Nothing listens unless asked to.** Watching other machines takes no open ports; only being watched
does:

```toml
[network]
enabled = true                 # Serve GET /v1/snapshot and /metrics. Read-only.
listen = "100.64.0.1:7654"     # Bind the tailnet address: encryption and identity come with it.
mdns = true                    # Announce and browse on the local link.
poll_secs = 10

[[peer]]
url = "http://build-box.tailnet.example:7654"

[[peer]]                       # Behind a reverse proxy with TLS and basic auth.
url = "https://server.example.com/srm"
basic_auth = { username = "srm", password = "..." }

[[asset]]
id = "cam-yard"                # Two nodes using one id are merged, and up wins.
name = "Yard camera"
kind = "camera"                # server, nas, camera, router, switch, access_point, service, other
site = "Workshop"
probe = { type = "tcp", host = "10.0.0.5", port = 554 }

[[asset]]
id = "nas"
kind = "nas"
probe = { type = "http", url = "https://10.0.0.6/" }  # Below 500 is up, so 401 still counts.

[[asset]]
id = "storage"
kind = "server"
probe = { type = "node_exporter", url = "https://server.example.com/metrics", basic_auth = { username = "metrics", password = "..." } }
```

`enabled` generates a token at `~/.srm/network-token`. Copy it to the other nodes. Every request
needs it, as `X-Srm-Token` or as a bearer token, which is what Prometheus can send. `/metrics` gives
Prometheus per-pool gauges.

mDNS finds peers on the same link. It stops at the subnet and the tailnet, so `[[peer]]` reaches other
sites. State is pulled, and polling slows down sixfold when nobody is watching.

Remote leases, placing work on another machine, and SNMP or UniFi probes aren't built, though nothing
in the design prevents them. The network face stays read-only until there's a reason to change it.

## Developing

```
cargo test --workspace         # Rust, including real daemons over loopback
cargo build                    # `node --test clients/` needs the debug binaries
node --test clients/
cd app && bun install && bun run check
```

Tests use private daemons, through `SRM_HOME` and `SRM_ENDPOINT`, so they never touch one in real use.
The ignored mDNS test sends real multicast: `cargo test -p srmd -- --ignored mdns`.

`bun run dev` in `app/` shows the interface in a browser with made-up data. A debug Tauri build loads
that dev server, so the real app needs a release build:

```
powershell -File scripts/install.ps1
```

That builds everything and installs to `~/.srm/bin`, plus `cpu-slots.mjs` and the `compute-budget`
skill. The binaries can be replaced while they're running. Run `srm-tray.exe` to start the tray app;
no window opens, and Windows usually hides a new icon behind the `^` beside the clock. Drag it onto
the taskbar to keep it visible. Its right-click menu has "Start at login".

Windows first, with no WSL. Linux is supported for `srmd` and `srmctl`, because the servers run Ubuntu.

This repo is public, so examples, demo data, tests and plans use generic names only: `build-box`,
`office-server`, `storage`, `workstation`, `Workshop` and `*.tailnet.example`. Real hostnames, domains,
site names, usernames and project names stay in local config under `~/.srm/` and never go in a commit.

## License

MIT
