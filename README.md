# agent-bouncer

Stop your computer from freezing when too many agents run at once.

Ten coding agents each start a build, a test suite or a headless browser, and
the machine runs out of RAM and grinds to a halt. agent-bouncer is a bouncer for
your CPU and RAM: it lets only as many heavy jobs in as the machine can take. The
rest wait in line, first come, first served.

<img src="docs/assets/overview.svg" alt="Six agents send jobs to agent-bouncer. Jobs that fit run on the machine now; the others wait in line in arrival order." width="800">

**[How it works, with diagrams](https://moritzwa.github.io/agent-bouncer/how-it-works.html)**

```text
$ agent-bouncer status
2 running   cores 10/18 expected   free RAM 9.4 GB   swap 3.7 GB   CPU 41%

running
   4m12s   2.1 GB of ~2.4 GB   3.0 cores  cargo test            ~/Code/agentview
    48s    1.1 GB of ~5.3 GB   7.0 cores  pnpm playwright test  ~/Code/arca

waiting
  1.  0m31s   cargo build --release   ~/Code/agentview   (the running jobs are already expected to use all the CPU cores)
```

[agentview](https://github.com/moritzWa/agentview) lists the queue above its input and marks sessions stuck in line:

<img src="docs/assets/agentview-queue.gif" alt="agentview with a panel above the input listing two running and two waiting jobs and when the queue should clear" width="800">

No daemon. It uses file locks and a small state folder, so nothing runs in the
background and a crashed job can never leak a lock.

## Use

```sh
agent-bouncer run --wait -- cargo test
agent-bouncer run --wait -- pnpm playwright test
agent-bouncer run --max-wait 600 --label evals -- ./run-evals.sh
agent-bouncer run --wait --expect-disk 8gb --disk-path /path/to/existing/output -- ./build.sh
```

Without `--wait` it exits 75 straight away when busy. With `--wait` it queues.
`--max-wait SECONDS` gives up with 75 after that long (default 1800, 0 means
never).

```sh
agent-bouncer status          # machine load, running jobs, the line
agent-bouncer predict -- cargo test   # what it expects a command to need
agent-bouncer predict --show -- cargo test   # exactly what the model would be sent
agent-bouncer doctor          # tests the model and key with a real call
agent-bouncer stats --since 7d  # waits, refusals, heaviest commands
agent-bouncer log -n 50       # raw events as JSON lines
```

## What it does

- **Arrival order, with backfilling.** A job waiting for RAM does not hold up
  later jobs that fit the available memory and CPU budgets. Every admission
  still preserves the RAM floor, running-job reservations and pressure checks.
  Budget checks are serialized so jobs cannot reserve the same memory twice.
  A waiter that dies leaves the line on its own.
- **Admits by what a job needs, not a slot count.** A cheap model (Gemini Flash
  Lite via OpenRouter, about a second) predicts the job's peak RAM and cores from
  the closest past runs, which are measured for every job. A job starts when free
  RAM stays above a floor after reserving its estimate and the cores fit. The
  first job needs the same RAM headroom. Small jobs slip in beside big ones.
  With no key it falls back to past runs. Details in the
  [explainer](https://moritzwa.github.io/agent-bouncer/how-it-works.html).
- **Never kills a running job.** When the machine is full it stops admitting new
  jobs and nothing else.
  Swap-out and compression checks apply even with no tracked jobs and to small
  jobs too. High swap usage alone does not block admission: swap can remain
  allocated after pressure subsides. Bouncer does not track detached VM
  lifetimes or enforce a memory cap on jobs already running.
- **Checks disk headroom.** Every admission checks available bytes on the working
  directory, state directory and temporary directory filesystems, plus explicit
  `--disk-path` paths and host paths of running jobs. Shared devices count once.
  A missing or unreadable path blocks admission. Disk checks are inside the same
  lock as RAM checks and slot publication. `--expect-disk 8gb` reserves 8 GiB of
  additional space on the working directory's filesystem, separate from the floor.
  Only explicit hints reserve disk; the model never predicts disk use. Reservations
  are held in full until the job finishes, even after some space has been written.
  This is deliberately conservative and can delay later jobs.
  The existing two-second job sampler logs `disk-low` and `disk-recovered`
  transitions locally. New admissions recheck actual space; no daemon, cache
  deletion, pruning, pause or disk-triggered killing is involved. An already-running
  writer can still fill a disk. These checks do not cap its writes.
- **Cleans up after jobs.** Each job runs in its own process group; leftover dev
  servers and headless browsers are stopped when it ends (`--no-reap` turns that
  off).
- **Measures itself.** Every wait, refusal and run goes into an event log;
  `stats` shows waits, what blocked them and each command's peak RAM.
- **No deadlocks.** A job that calls `agent-bouncer` itself runs directly.
  Nested jobs inherit the outer guard's coverage. Explicit nested disk flags are
  rejected with exit 64; put disk paths, hints and probes on the outer guard.

## Settings

| Variable | Default | Meaning |
| --- | --- | --- |
| `AGENT_BOUNCER_MODEL` | `google/gemini-3.1-flash-lite` | OpenRouter model that predicts a job's RAM and cores (`off` uses past runs only) |
| `AGENT_BOUNCER_OPENROUTER_KEY` | | Key for it. Also read from `~/.config/agent-bouncer/openrouter-key`, then `OPENROUTER_API_KEY` |
| `AGENT_BOUNCER_MODEL_TIMEOUT` | 6 | Seconds to wait for the model before using past runs |
| `AGENT_BOUNCER_MAX_CORES` | 1.25 x cores | Cores the running jobs may be expected to use together |
| `AGENT_BOUNCER_SLOTS` | no limit | Optional hard cap on jobs at once; `--weight N` takes N of them |
| `AGENT_BOUNCER_MIN_FREE_GB` | 3 | RAM that must remain after the incoming estimate and running jobs' reservations, including for the first job |
| `AGENT_BOUNCER_MIN_DISK_GB` | 10 | Host GiB that must remain on each checked filesystem after explicit disk reservations (0 removes the floor, not reservations) |
| `AGENT_BOUNCER_MIN_GUEST_DISK_GB` | 4 | Guest GiB floor when an explicit trusted guest probe is supplied |
| `AGENT_BOUNCER_SETTLE_MS` | 2000 | Time a new job gets to ramp up before another starts beside it |
| `AGENT_BOUNCER_MIN_RUNNING` | 2 | Jobs that may always run together as far as CPU and load go, so a busy machine never leaves the line stuck behind one job (RAM and swap checks still apply) |
| `AGENT_BOUNCER_MAX_LOAD` | 1.5 | One-minute load average per core above which no job starts beside a running one (0 turns it off) |
| `AGENT_BOUNCER_MAX_COMPRESS` | 80 | MB per second the kernel compresses memory above which no new job starts, even if swap-outs are 0 (0 turns it off) |
| `AGENT_BOUNCER_MAX_SWAPOUT` | 25 | MB per second written to swap above which no new job starts (0 turns it off) |
| `AGENT_BOUNCER_MAX_CPU` | 90 | Busy CPU percent above which no job is admitted (100 turns the check off) |
| `AGENT_BOUNCER_QOS` | utility | macOS only: QoS ceiling (`taskpolicy -c`: utility, background, maintenance, or off) for every admitted job, so jobs sit in the same scheduler band as long-lived daemons and lose to them by niceness |
| `AGENT_BOUNCER_NICE` | 10 | Niceness (0 to 19) every admitted job runs at, so a build that spreads over all cores cannot starve the desktop (0 turns it off) |
| `AGENT_BOUNCER_DIR` | `~/.local/state/agent-bouncer` | State and event log |

**Setup:** nothing to configure. If `OPENROUTER_API_KEY` is already in your
environment it is used; otherwise put a key in `~/.config/agent-bouncer/openrouter-key`.
Run `agent-bouncer doctor` to check it. With no key it predicts from past runs.

### Explicit guest disk checks

Host free space does not prove a guest has space. For a guest-targeted job, supply
`--guest-disk-check /absolute/path/to/trusted-probe`. Bouncer runs that executable
directly, without shell evaluation or arguments. The probe must freshly read
available bytes from an **already-running** guest and print one unsigned integer
in bytes (optional surrounding whitespace). It must be read-only, never boot a
stopped VM, and exit nonzero when the guest is stopped or unavailable. This is a
trusted executable contract, not a sandbox for untrusted commands. Bouncer never
guesses a guest, VM manager, command or backing image path. Use `--disk-path` for
an existing host backing directory when it lives on another host filesystem.

Probes have a two-second process-group deadline and a 64-byte output limit.
Failure, invalid output or an expired local monotonic sample blocks the targeted
job. Guest reads happen outside the admission lock so a slow guest does not hold
up unrelated host jobs. Guest space can change between its read and host admission;
there is no atomic guest/host reservation. The guest floor applies only to jobs
that supply that probe, not unrelated targets. A running job checks its own probe
in its existing sampler and logs transitions, but is never killed for low disk.
Guest disk demand is not reserved by `--expect-disk`, which is host-cwd-only.

**Privacy:** with a key set, each job sends its command line, directory, the
package.json script it runs, machine load and the commands and peak numbers of a
few similar past runs to OpenRouter. `agent-bouncer predict --show -- <cmd>` prints it all. Set
`AGENT_BOUNCER_MODEL=off`, or leave the key unset, to keep everything on the machine.

Exit codes: the job's own, 75 busy or wait limit passed, 64 bad usage, 127 cannot
run the command, 128+N when stopped by signal N.

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/moritzWa/agent-bouncer/main/install.sh | bash
```

Or build it yourself: `cargo install --git https://github.com/moritzWa/agent-bouncer`.
macOS and Linux.

## License

MIT
