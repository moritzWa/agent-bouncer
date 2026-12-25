use crate::state::*;
use crate::sysinfo;
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::os::unix::io::AsRawFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

static SIGNAL: AtomicI32 = AtomicI32::new(0);

extern "C" fn on_signal(sig: libc::c_int) {
    SIGNAL.store(sig, Ordering::SeqCst);
}

pub struct RunOpts {
    pub command: Vec<String>,
    pub wait: bool,
    pub max_wait_secs: u64,
    pub weight: usize,
    pub label: Option<String>,
    pub reap: bool,
    pub hint: crate::predict::Hint,
    pub disk_paths: Vec<PathBuf>,
    pub disk_mb: Option<u64>,
    pub guest_disk_check: Option<PathBuf>,
}

pub const EXIT_BUSY: i32 = 75;
pub const EXIT_USAGE: i32 = 64;

#[derive(Default, Clone)]
struct Snapshot {
    disk: Option<Box<crate::disk::Issue>>,
    avail_gb: Option<f64>,
    swap_gb: Option<f64>,
    cpu: Option<f64>,
    swapout: Option<f64>,
    compress: Option<f64>,
}

type Admitted = (Vec<(usize, File)>, Snapshot);

pub struct Waiter {
    dir: PathBuf,
    name: String,
    _lock: File,
    info: WaitInfo,
}

impl Waiter {
    fn create(root: &Path, info: WaitInfo) -> std::io::Result<Self> {
        let dir = root.join("waiting");
        let name = format!("{:020}-{}", now_nanos(), std::process::id());
        let lock = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(dir.join(format!("{name}.lock")))?;
        flock(&lock, libc::LOCK_EX);
        let waiter = Waiter {
            dir,
            name,
            _lock: lock,
            info,
        };
        waiter.write_info();
        Ok(waiter)
    }

    fn write_info(&self) {
        if let Ok(json) = serde_json::to_vec(&self.info) {
            write_atomic(&self.dir.join(format!("{}.json", self.name)), &json);
        }
    }

    fn set_reason(&mut self, reason: &str) {
        self.info.reason = reason.into();
        self.write_info();
    }

    fn head_info(&self) -> Option<WaitInfo> {
        let mine = format!("{}.lock", self.name);
        let mut names: Vec<String> = fs::read_dir(&self.dir)
            .ok()?
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.ends_with(".lock"))
            .collect();
        names.sort();
        for name in names {
            if name == mine {
                return None;
            }
            if waiter_alive(&self.dir, &name) {
                let json = fs::read(self.dir.join(name.replace(".lock", ".json"))).ok()?;
                return serde_json::from_slice(&json).ok();
            }
        }
        None
    }

    fn is_head(&self) -> bool {
        let mine = format!("{}.lock", self.name);
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return true;
        };
        let mut names: Vec<String> = entries
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.ends_with(".lock"))
            .collect();
        names.sort();
        for name in names {
            if name == mine {
                return true;
            }
            if waiter_alive(&self.dir, &name) {
                return false;
            }
        }
        true
    }
}

impl Drop for Waiter {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.dir.join(format!("{}.json", self.name)));
        let _ = fs::remove_file(self.dir.join(format!("{}.lock", self.name)));
    }
}

fn waiter_alive(dir: &Path, lock_name: &str) -> bool {
    let born: u128 = lock_name
        .split('-')
        .next()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if now_nanos().saturating_sub(born) < 1_000_000_000 {
        return true;
    }
    let path = dir.join(lock_name);
    let Ok(file) = File::open(&path) else {
        return false;
    };
    if flock(&file, libc::LOCK_EX | libc::LOCK_NB) {
        let _ = fs::remove_file(dir.join(lock_name.replace(".lock", ".json")));
        let _ = fs::remove_file(&path);
        false
    } else {
        true
    }
}

pub fn slot_lock_path(root: &Path, i: usize) -> PathBuf {
    root.join("slots").join(format!("slot-{i}.lock"))
}

pub fn slot_info_path(root: &Path, i: usize) -> PathBuf {
    root.join("slots").join(format!("slot-{i}.json"))
}

fn try_acquire(root: &Path, slots: usize, weight: usize) -> Option<Vec<(usize, File)>> {
    let mut held = Vec::new();
    for i in 0..slots {
        if held.len() == weight {
            break;
        }
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(slot_lock_path(root, i))
            .ok()?;
        if flock(&file, libc::LOCK_EX | libc::LOCK_NB) {
            held.push((i, file));
        }
    }
    (held.len() == weight).then_some(held)
}

/// Jobs expected to stay under this need no ramp-up time before the next one starts.
const LIGHT_JOB_MB: u64 = 300;

fn last_admit_path(root: &Path) -> PathBuf {
    root.join("last-admit")
}

fn settling(root: &Path, settle_ms: u64) -> bool {
    fs::metadata(last_admit_path(root))
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age < Duration::from_millis(settle_ms))
}

fn machine_check(
    root: &Path,
    settings: &Settings,
    pred: &crate::predict::Prediction,
    paths: &[PathBuf],
    disk_device: Option<u64>,
    disk_mb: u64,
) -> Result<Snapshot, (&'static str, Snapshot)> {
    let mut snap = Snapshot::default();
    let (running, _) = crate::status::running_jobs(root, settings.slots);
    let others_running = !running.is_empty();
    if let Some(mem) = sysinfo::memory() {
        snap.avail_gb = Some(mem.avail_gb);
        snap.swap_gb = Some(mem.swap_used_gb);
        let reserved = crate::headroom::reserved_mb(&running, now_ms());
        if !crate::headroom::fits(mem.avail_gb, settings.min_free_gb, reserved, pred.ram_mb) {
            return Err(("ram", snap));
        }
    }
    let crowded = running.len() >= settings.min_running;
    if !crate::headroom::cores_fit(
        settings.max_cores,
        crate::headroom::committed_cores(&running, now_ms()),
        pred.cores,
        crowded,
    ) {
        return Err(("cores", snap));
    }
    if crowded && settings.max_load_per_core > 0.0 {
        let limit = settings.max_load_per_core * sysinfo::cores() as f64;
        if sysinfo::load_average().is_some_and(|load| load > limit) {
            return Err(("load", snap));
        }
    }
    if settings.max_swapout_mb_s > 0.0 {
        snap.swapout = sysinfo::swapout_rate_mb_s();
    }
    if settings.max_compress_mb_s > 0.0 {
        snap.compress = sysinfo::compress_rate_mb_s();
    }
    if let Some(reason) = memory_pressure_reason(
        snap.swapout,
        snap.compress,
        settings.max_swapout_mb_s,
        settings.max_compress_mb_s,
    ) {
        return Err((reason, snap));
    }
    if others_running && pred.ram_mb >= LIGHT_JOB_MB && settling(root, settings.settle_ms) {
        return Err(("settle", snap));
    }
    if crowded && settings.max_cpu_busy < 100.0 {
        if let Some(cpu) = sysinfo::cpu_busy_pct() {
            snap.cpu = Some(cpu);
            if cpu > settings.max_cpu_busy {
                return Err(("cpu", snap));
            }
        }
    }
    if let Err(issue) =
        crate::disk::check(paths, settings.min_disk_gb, disk_device, disk_mb, &running)
    {
        let reason = issue.reason();
        snap.disk = Some(Box::new(issue));
        return Err((reason, snap));
    }
    Ok(snap)
}

/// Pressure belongs to the whole machine, not just tracked jobs. Check both
/// signals independently: swap-outs can stop when swap cannot grow any more.
fn memory_pressure_reason(
    swapout: Option<f64>,
    compress: Option<f64>,
    max_swapout: f64,
    max_compress: f64,
) -> Option<&'static str> {
    if max_swapout > 0.0 && swapout.is_some_and(|rate| rate > max_swapout) {
        Some("swap")
    } else if max_compress > 0.0 && compress.is_some_and(|rate| rate > max_compress) {
        Some("thrash")
    } else {
        None
    }
}

const BACKFILL_MAX_MB: u64 = 1500;
const BACKFILL_MAX_CORES: f64 = 2.0;
const BACKFILL_HEAD_PATIENCE_MS: u64 = 15 * 60_000;
const TINY_MAX_MB: u64 = 700;
const TINY_MAX_CORES: f64 = 1.0;

/// A small job may pass a big one that is stuck waiting for RAM or cores, so a
/// 15-second test does not sit behind a 4 GB build. Tiny jobs take too little
/// to delay the big one, so they always pass. A head stuck on RAM is only
/// waiting for memory, so any job may try the actual machine budget, however many
/// cores it uses (its own check still guards the CPU budget) and however long
/// the head has waited: a 6 GB build that cannot start while long jobs run
/// (Nov 2026: 26 minutes, with 3 of 23 cores busy) must not hold the whole line.
/// A Playwright e2e stuck 1h33m on RAM held 2 GB cargo tests the same way.
/// A fixed size cutoff leaves usable memory idle and strands jobs whose estimates
/// exceed that cutoff, even if they fit. machine_check still enforces the floor,
/// running-job reservations, CPU budget and memory-pressure gates for every job.
/// Behind a head stuck on cores, mid-size jobs pass only for the first 15 minutes.
fn may_backfill(head: &WaitInfo, now: u64, ram_mb: u64, cores: f64) -> bool {
    // A target-specific guest problem says nothing about another guest/host.
    // Every backfill candidate still passes its own probe and host budgets.
    if matches!(head.reason.as_str(), "guest-disk" | "guest-disk-check") {
        return true;
    }
    if !matches!(head.reason.as_str(), "ram" | "cores") {
        return false;
    }
    if ram_mb <= TINY_MAX_MB && cores <= TINY_MAX_CORES {
        return true;
    }
    if head.reason == "ram" {
        return true;
    }
    ram_mb <= BACKFILL_MAX_MB
        && cores <= BACKFILL_MAX_CORES
        && now.saturating_sub(head.since_ms) < BACKFILL_HEAD_PATIENCE_MS
}

fn explain(reason: &str) -> &'static str {
    match reason {
        "queue" => "other jobs are ahead in line",
        "admission" => "another job is checking the resource budget",
        "slots" => "the AGENT_BOUNCER_SLOTS cap is reached",
        "ram" => "free RAM is below the floor",
        "disk" => "available host disk space is below the floor plus reservations",
        "disk-check" => "a required host filesystem could not be checked",
        "guest-disk" => "available guest disk space is below the floor",
        "guest-disk-check" => "the trusted guest disk probe failed or returned stale data",
        "cpu" => "the CPU is saturated",
        "settle" => "the last job is still starting up",
        "cores" => "the running jobs are already expected to use all the CPU cores",
        "load" => "the machine is overloaded",
        "swap" => "the machine is writing memory out to disk",
        "thrash" => "the machine is compressing memory heavily (short of RAM, swap full)",
        _ => "busy",
    }
}

fn install_signal_handlers() {
    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        unsafe {
            libc::signal(
                sig,
                on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t,
            );
        }
    }
}

const TASKPOLICY: &str = "/usr/sbin/taskpolicy";

fn qos_wrapper(settings: &Settings) -> Option<(&'static str, &str)> {
    let clamp = settings.job_qos.as_deref()?;
    (cfg!(target_os = "macos") && Path::new(TASKPOLICY).exists()).then_some((TASKPOLICY, clamp))
}

fn exec_directly(command: &[String]) -> i32 {
    let err = Command::new(&command[0]).args(&command[1..]).exec();
    eprintln!("agent-bouncer: cannot run {}: {err}", command[0]);
    127
}

fn group_alive(pgid: i32) -> bool {
    unsafe { libc::kill(-pgid, 0) == 0 }
}

fn reap_group(pgid: i32) {
    if !group_alive(pgid) {
        return;
    }
    unsafe {
        libc::kill(-pgid, libc::SIGTERM);
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && group_alive(pgid) {
        std::thread::sleep(Duration::from_millis(100));
    }
    if group_alive(pgid) {
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
}

fn write_slots(root: &Path, held: &[(usize, File)], info: &SlotInfo) {
    if let Ok(json) = serde_json::to_vec(info) {
        for (i, _) in held {
            write_atomic(&slot_info_path(root, *i), &json);
        }
    }
}

pub fn run(opts: RunOpts) -> i32 {
    if std::env::var_os("AGENT_BOUNCER_JOB").is_some() {
        if !opts.disk_paths.is_empty() || opts.disk_mb.is_some() || opts.guest_disk_check.is_some()
        {
            eprintln!("agent-bouncer: nested disk requests are unsupported; put disk flags on the outer guard");
            return EXIT_USAGE;
        }
        return exec_directly(&opts.command);
    }
    let settings = Settings::from_env();
    if opts.weight == 0 || opts.weight > settings.slots {
        eprintln!(
            "agent-bouncer: --weight must be between 1 and the AGENT_BOUNCER_SLOTS cap ({})",
            settings.slots
        );
        return EXIT_USAGE;
    }
    let root = root();
    if let Err(err) = ensure_dirs(&root) {
        eprintln!("agent-bouncer: cannot create {}: {err}", root.display());
        return 1;
    }
    record_slots(&root, settings.slots);
    install_signal_handlers();

    let pid = std::process::id();
    let job = format!("{:x}-{pid}", now_ms());
    let cmd_text = opts.command.join(" ");
    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    if opts
        .guest_disk_check
        .as_ref()
        .is_some_and(|p| !p.is_absolute())
    {
        eprintln!("agent-bouncer: --guest-disk-check must be an absolute executable path");
        return EXIT_USAGE;
    }
    let paths: Vec<PathBuf> = [PathBuf::from(&cwd), root.clone(), std::env::temp_dir()]
        .into_iter()
        .chain(opts.disk_paths.iter().cloned())
        // Another caller can inspect these paths from a different directory.
        // Capture state/temp overrides and explicit paths in this caller's cwd.
        .map(|p| Path::new(&cwd).join(p))
        .collect();
    let disk_device = crate::disk::device(Path::new(&cwd));
    let running_now = crate::status::running_jobs(&root, settings.slots).0;
    let pred = crate::predict::predict(
        &root,
        &settings,
        opts.label.as_deref(),
        &cmd_text,
        &cwd,
        &running_now,
        &opts.hint,
    );
    let mut waiter = match Waiter::create(
        &root,
        WaitInfo {
            job: job.clone(),
            pid,
            label: opts.label.clone(),
            cmd: cmd_text.clone(),
            cwd: cwd.clone(),
            since_ms: now_ms(),
            weight: opts.weight,
            reason: "queue".into(),
        },
    ) {
        Ok(w) => w,
        Err(err) => {
            eprintln!("agent-bouncer: cannot enqueue: {err}");
            return 1;
        }
    };

    let event = |name: &str| {
        let mut e = Event::new(name, &job);
        e.label = opts.label.clone();
        e.cmd = Some(cmd_text.clone());
        e.cwd = Some(cwd.clone());
        e.weight = Some(opts.weight);
        e
    };
    log_event(&root, &event("enqueue"));

    let started = Instant::now();
    let mut last_tick = Instant::now();
    let mut blocked: BTreeMap<String, u64> = BTreeMap::new();
    let mut reason = String::new();

    // Serialize budget checks through publishing slot metadata. Otherwise two
    // backfill candidates can both spend the same free memory before either
    // becomes visible to running_jobs. This lock is never inherited by children.
    let admission = match OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(root.join("admission.lock"))
    {
        Ok(file) => file,
        Err(err) => {
            eprintln!("agent-bouncer: cannot open admission lock: {err}");
            return 1;
        }
    };
    let (held, admit_snap) = loop {
        let tick = last_tick.elapsed().as_millis() as u64;
        last_tick = Instant::now();
        if !reason.is_empty() {
            *blocked.entry(reason.clone()).or_default() += tick;
        }
        let sig = SIGNAL.load(Ordering::SeqCst);
        if sig != 0 {
            return 128 + sig;
        }

        let mut snap = Snapshot::default();
        let behind_head = !waiter.is_head()
            && !waiter
                .head_info()
                .is_some_and(|head| may_backfill(&head, now_ms(), pred.ram_mb, pred.cores));
        // External probes never hold up the host admission lock. The probe is
        // explicitly trusted to inspect an already-running guest, never boot it.
        if !behind_head && opts.guest_disk_check.is_some() {
            waiter.set_reason("guest-disk-check");
        }
        let guest = if behind_head {
            Ok(None)
        } else {
            crate::disk::guest_check(opts.guest_disk_check.as_deref(), settings.min_guest_disk_gb)
        };
        let locked =
            !behind_head && guest.is_ok() && flock(&admission, libc::LOCK_EX | libc::LOCK_NB);
        let attempt: Result<Admitted, &'static str> = if behind_head {
            Err("queue")
        } else if let Err(why) = guest {
            Err(why)
        } else if !locked {
            Err("admission")
        } else if guest
            .ok()
            .flatten()
            .is_some_and(|at| at.elapsed() > Duration::from_secs(2))
        {
            Err("guest-disk-check")
        } else {
            match try_acquire(&root, settings.slots, opts.weight) {
                None => Err("slots"),
                Some(held) => {
                    match machine_check(
                        &root,
                        &settings,
                        &pred,
                        &paths,
                        disk_device,
                        opts.disk_mb.unwrap_or(0),
                    ) {
                        Ok(s) => {
                            // Host checks may sample CPU/pressure. Do not publish a
                            // guest admission whose probe aged out during those reads.
                            if guest
                                .ok()
                                .flatten()
                                .is_some_and(|at| at.elapsed() > Duration::from_secs(2))
                            {
                                snap = s;
                                Err("guest-disk-check")
                            } else {
                                Ok((held, s))
                            }
                        }
                        Err((why, s)) => {
                            snap = s;
                            Err(why)
                        }
                    }
                }
            }
        };
        match attempt {
            Ok(pair) => break pair,
            Err(why) => {
                if locked {
                    flock(&admission, libc::LOCK_UN);
                }
                // Restore the actual resource reason after a temporary guest
                // probe marker, even when the previous attempt had this reason.
                if why != "admission" && waiter.info.reason != why {
                    waiter.set_reason(why);
                }
                if reason != why {
                    reason = why.into();
                    // Contending for the budget lock is transient, not the
                    // head's resource bottleneck. Keep its last real reason
                    // visible so backfill does not flip back to strict FIFO.
                    let mut e = event("block");
                    e.disk = snap.disk.as_deref().cloned();
                    e.avail_gb = snap.avail_gb;
                    e.swap_gb = snap.swap_gb;
                    e.cpu_busy = snap.cpu;
                    e.swapout_mb_s = snap.swapout.map(|v| (v * 10.0).round() / 10.0);
                    e.compress_mb_s = snap.compress.map(|v| (v * 10.0).round() / 10.0);
                    e.reason = Some(why.into());
                    log_event(&root, &e);
                    if opts.wait {
                        eprintln!("agent-bouncer: waiting, {}", explain(why));
                    }
                }
                let waited = started.elapsed();
                if !opts.wait || (opts.max_wait_secs > 0 && waited.as_secs() >= opts.max_wait_secs)
                {
                    let mut e = event("timeout");
                    e.wait_ms = Some(waited.as_millis() as u64);
                    e.blocked_ms = Some(blocked.clone());
                    log_event(&root, &e);
                    eprintln!(
                        "agent-bouncer: busy, {} (exit {EXIT_BUSY}){}",
                        explain(why),
                        if opts.wait {
                            format!(" after {}s", waited.as_secs())
                        } else {
                            String::new()
                        }
                    );
                    return EXIT_BUSY;
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        }
    };

    let wait_ms = started.elapsed().as_millis() as u64;

    let mut info = SlotInfo {
        disk_paths: paths.clone(),
        disk_device,
        disk_mb: opts.disk_mb.unwrap_or(0),
        job: job.clone(),
        pid,
        label: opts.label.clone(),
        cmd: cmd_text.clone(),
        cwd: cwd.clone(),
        started_ms: now_ms(),
        weight: opts.weight,
        rss_mb: 0,
        est_peak_mb: pred.ram_mb,
        est_cores: pred.cores,
        peak_mb: 0,
        peak_cores: 0.0,
    };
    write_slots(&root, &held, &info);
    write_atomic(&last_admit_path(&root), b"");
    drop(waiter);
    drop(admission);

    let mut admit = event("admit");
    admit.wait_ms = Some(wait_ms);
    admit.blocked_ms = Some(blocked.clone());
    admit.avail_gb = admit_snap.avail_gb;
    admit.swap_gb = admit_snap.swap_gb;
    admit.cpu_busy = admit_snap.cpu;
    admit.swapout_mb_s = admit_snap.swapout.map(|v| (v * 10.0).round() / 10.0);
    admit.compress_mb_s = admit_snap.compress.map(|v| (v * 10.0).round() / 10.0);
    admit.est_mb = Some(pred.ram_mb);
    admit.est_cores = Some(pred.cores);
    admit.est_source = Some(pred.source.to_string());
    if let Some((mb, cores, ms)) = pred.raw {
        admit.model_mb = Some(mb);
        admit.model_cores = Some(cores);
        admit.model_ms = Some(ms);
    }
    admit.hint_mb = opts.hint.ram_mb;
    admit.hint_cores = opts.hint.cores;
    admit.hint_secs = opts.hint.secs;
    log_event(&root, &admit);

    let fds: Vec<i32> = held.iter().map(|(_, f)| f.as_raw_fd()).collect();
    let nice = settings.job_nice;
    let mut command = match qos_wrapper(&settings) {
        Some((taskpolicy, clamp)) => {
            let mut c = Command::new(taskpolicy);
            c.args(["-c", clamp, "--"]).arg(&opts.command[0]);
            c
        }
        None => Command::new(&opts.command[0]),
    };
    command
        .args(&opts.command[1..])
        .env("AGENT_BOUNCER_JOB", &job);
    unsafe {
        command.pre_exec(move || {
            libc::setsid();
            if nice > 0 {
                libc::setpriority(libc::PRIO_PROCESS, 0, nice);
            }
            for fd in &fds {
                let flags = libc::fcntl(*fd, libc::F_GETFD);
                if flags >= 0 {
                    libc::fcntl(*fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
                }
            }
            Ok(())
        });
    }
    let run_started = Instant::now();
    let swapped_out_before = sysinfo::swapped_out_mb();
    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(err) => {
            eprintln!("agent-bouncer: cannot run {}: {err}", opts.command[0]);
            let mut e = event("finish");
            e.exit = Some(127);
            e.dur_ms = Some(0);
            log_event(&root, &e);
            for (i, _) in &held {
                let _ = fs::remove_file(slot_info_path(&root, *i));
            }
            return 127;
        }
    };

    let pgid = child.id() as i32;
    let mut peak: u64 = 0;
    let mut peak_cores: f64 = 0.0;
    let mut min_avail: Option<f64> = None;
    let mut max_swap: Option<f64> = None;
    let mut cpu_ref: Option<(f64, Instant)> = None;
    let mut last_sample = Instant::now() - Duration::from_millis(1500);
    let mut signalled: Option<Instant> = None;
    let mut disk_reason = None;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(_) => std::process::exit(1),
        }
        let sig = SIGNAL.load(Ordering::SeqCst);
        if sig != 0 && signalled.is_none() {
            unsafe {
                libc::kill(-pgid, sig);
            }
            signalled = Some(Instant::now());
        }
        if signalled.is_some_and(|t| t.elapsed() > Duration::from_secs(5)) {
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
        if last_sample.elapsed() >= Duration::from_secs(2) {
            last_sample = Instant::now();
            // Monitor only this job's paths/guest. New admissions independently
            // recheck all live host paths under the publication lock.
            let issue = crate::disk::check(&paths, settings.min_disk_gb, None, 0, &[]).err();
            let current = issue.as_ref().map(|i| i.reason()).or_else(|| {
                crate::disk::guest_check(
                    opts.guest_disk_check.as_deref(),
                    settings.min_guest_disk_gb,
                )
                .err()
            });
            if current != disk_reason {
                let mut e = event(if current.is_some() {
                    "disk-low"
                } else {
                    "disk-recovered"
                });
                e.reason = current.map(str::to_string);
                e.disk = issue;
                log_event(&root, &e);
                disk_reason = current;
            }
            if let Some(mem) = sysinfo::memory() {
                min_avail = Some(min_avail.map_or(mem.avail_gb, |m| m.min(mem.avail_gb)));
                max_swap = Some(max_swap.map_or(mem.swap_used_gb, |m| m.max(mem.swap_used_gb)));
            }
            if let Some(usage) = sysinfo::group_usage(pgid) {
                peak = peak.max(usage.rss_mb);
                info.rss_mb = usage.rss_mb;
                info.peak_mb = peak;
                write_slots(&root, &held, &info);
                // CPU time ticks in whole seconds on some systems, so measure over 4 s windows.
                match cpu_ref {
                    None => cpu_ref = Some((usage.cpu_secs, Instant::now())),
                    Some((cpu, at)) if at.elapsed() >= Duration::from_secs(4) => {
                        let cores = (usage.cpu_secs - cpu).max(0.0) / at.elapsed().as_secs_f64();
                        peak_cores = peak_cores.max(cores);
                        info.peak_cores = peak_cores;
                        cpu_ref = Some((usage.cpu_secs, Instant::now()));
                    }
                    Some(_) => {}
                }
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    };

    let leftover = sysinfo::group_rss_mb(pgid).filter(|mb| *mb > 0);
    if opts.reap {
        reap_group(pgid);
    }
    let code = status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0));
    let mut fin = event("finish");
    fin.dur_ms = Some(run_started.elapsed().as_millis() as u64);
    fin.exit = Some(code);
    fin.peak_rss_mb = Some(peak);
    fin.peak_cores = (peak_cores > 0.0).then(|| (peak_cores * 10.0).round() / 10.0);
    fin.leftover_mb = leftover;
    fin.min_avail_gb = min_avail.map(|v| (v * 10.0).round() / 10.0);
    fin.max_swap_gb = max_swap.map(|v| (v * 10.0).round() / 10.0);
    fin.swapped_out_mb = swapped_out_before
        .zip(sysinfo::swapped_out_mb())
        .map(|(before, after)| (after - before).max(0.0).round());
    log_event(&root, &fin);
    if opts.reap || leftover.is_none() {
        for (i, _) in &held {
            let _ = fs::remove_file(slot_info_path(&root, *i));
        }
    }
    code
}

#[cfg(test)]
mod backfill_tests {
    use super::*;

    #[test]
    fn pressure_blocks_even_without_tracked_jobs_or_large_estimates() {
        // The decision has no running-job count or job-size exemption.
        assert_eq!(
            memory_pressure_reason(Some(26.0), Some(0.0), 25.0, 80.0),
            Some("swap")
        );
        // A full swap device may report no new swap-outs but keep compressing.
        assert_eq!(
            memory_pressure_reason(Some(0.0), Some(81.0), 25.0, 80.0),
            Some("thrash")
        );
        assert_eq!(
            memory_pressure_reason(None, Some(81.0), 25.0, 80.0),
            Some("thrash")
        );
    }

    #[test]
    fn pressure_limits_allow_quiet_jobs_and_respect_disabled_checks() {
        assert_eq!(
            memory_pressure_reason(Some(25.0), Some(80.0), 25.0, 80.0),
            None
        );
        assert_eq!(
            memory_pressure_reason(Some(0.0), Some(0.0), 25.0, 80.0),
            None
        );
        assert_eq!(
            memory_pressure_reason(Some(100.0), Some(100.0), 0.0, 0.0),
            None
        );
        assert_eq!(memory_pressure_reason(None, None, 25.0, 80.0), None);
    }

    fn head(reason: &str, waited_ms: u64) -> WaitInfo {
        WaitInfo {
            job: "h".into(),
            pid: 1,
            label: None,
            cmd: "x".into(),
            cwd: "/".into(),
            since_ms: 1_000_000 - waited_ms,
            weight: 1,
            reason: reason.into(),
        }
    }

    #[test]
    fn small_jobs_pass_a_head_stuck_on_ram_or_cores() {
        assert!(may_backfill(&head("ram", 10_000), 1_000_000, 900, 1.2));
        assert!(may_backfill(&head("cores", 10_000), 1_000_000, 900, 1.2));
    }

    #[test]
    fn core_limits_and_other_reasons_keep_the_line_strict() {
        assert!(may_backfill(&head("ram", 10_000), 1_000_000, 4_000, 1.0));
        assert!(!may_backfill(&head("cores", 10_000), 1_000_000, 900, 6.0));
        assert!(!may_backfill(&head("slots", 10_000), 1_000_000, 900, 1.0));
        assert!(!may_backfill(&head("queue", 10_000), 1_000_000, 900, 1.0));
    }

    #[test]
    fn a_core_stuck_head_that_waited_long_is_not_passed_again() {
        assert!(may_backfill(
            &head("cores", 6 * 60_000),
            1_000_000,
            900,
            1.2
        ));
        assert!(!may_backfill(
            &head("cores", 16 * 60_000),
            1_000_000,
            900,
            1.2
        ));
    }

    #[test]
    fn a_ram_stuck_head_lets_every_job_try_the_actual_budget() {
        // Nov 2026: a 6.5 GB ship job waited 26 minutes for RAM and the
        // ffmpeg (669 MB, 8.5 cores) and pip jobs behind it waited with it.
        // Nov 26: a Playwright e2e waited 1h33m and 2 GB cargo tests waited too.
        let waited = 900_000;
        assert!(may_backfill(&head("ram", waited), 1_000_000, 669, 8.5));
        assert!(may_backfill(&head("ram", waited), 1_000_000, 988, 2.4));
        assert!(may_backfill(&head("ram", waited), 1_000_000, 2_000, 1.0));
        assert!(may_backfill(&head("ram", 900_000), 1_000_000, 3_000, 2.3));
        assert!(may_backfill(&head("ram", waited), 1_000_000, 3_100, 1.0));
        assert!(may_backfill(&head("ram", waited), 1_000_000, 6_000, 4.0));
    }

    #[test]
    fn a_core_stuck_head_still_only_passes_jobs_under_1_5_gb() {
        assert!(!may_backfill(&head("cores", 10_000), 1_000_000, 2_000, 1.0));
    }

    #[test]
    fn tiny_jobs_pass_however_long_the_head_has_waited() {
        assert!(may_backfill(
            &head("cores", 16 * 60_000),
            1_000_000,
            512,
            0.5
        ));
        assert!(!may_backfill(
            &head("cores", 16 * 60_000),
            1_000_000,
            1_200,
            1.5
        ));
        assert!(!may_backfill(&head("queue", 1_000), 1_000_000, 512, 0.5));
    }
}
