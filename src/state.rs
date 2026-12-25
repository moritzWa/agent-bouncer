use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const LOG_ROTATE_BYTES: u64 = 20 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct Settings {
    pub slots: usize,
    pub min_free_gb: f64,
    pub min_disk_gb: f64,
    pub min_guest_disk_gb: f64,
    pub max_cpu_busy: f64,
    /// Milliseconds a new job gets to ramp up before another starts beside it.
    pub settle_ms: u64,
    /// One-minute load average, per core, above which no job is let in beside a running one.
    pub max_load_per_core: f64,
    /// MB per second written to swap above which no new job is let in.
    pub max_swapout_mb_s: f64,
    /// MB per second the kernel compresses memory above which no new job is let in.
    /// Swap-outs read 0 once swap is full, so this is the pressure signal then.
    pub max_compress_mb_s: f64,
    /// CPU cores the running jobs may be expected to use together.
    pub max_cores: f64,
    /// Jobs always allowed to run together as far as CPU and load go, so a busy machine
    /// never leaves the line stuck with one job running. RAM and swap still apply.
    pub min_running: usize,
    /// OpenRouter model that predicts a job's RAM and cores. None turns it off.
    pub model: Option<String>,
    /// Seconds to wait for the model before using what past runs say.
    pub model_timeout_secs: u64,
    /// Niceness given to every admitted job, so interactive apps keep the CPU
    /// when a job (an Xcode build, a test suite) spreads over every core. 0 turns it off.
    pub job_nice: i32,
    /// macOS only: QoS ceiling (`taskpolicy -c`) for every admitted job. Nice alone cannot
    /// protect long-lived daemons such as the OpenCode server, which run in the utility band;
    /// a job clamped to the same band loses to them by niceness. None turns it off.
    pub job_qos: Option<String>,
}

/// No limit on jobs at once: RAM, cores and load decide. Lock files are made as needed.
pub const UNCAPPED_SLOTS: usize = 1 << 20;

impl Settings {
    pub fn from_env() -> Self {
        let cores = crate::sysinfo::cores();
        let default_slots = UNCAPPED_SLOTS;
        Settings {
            slots: env_parse("AGENT_BOUNCER_SLOTS")
                .filter(|n: &usize| *n >= 1)
                .or_else(recorded_slots)
                .unwrap_or(default_slots),
            min_free_gb: env_parse("AGENT_BOUNCER_MIN_FREE_GB").unwrap_or(3.0),
            min_disk_gb: env_parse("AGENT_BOUNCER_MIN_DISK_GB")
                .filter(|v: &f64| v.is_finite() && *v >= 0.0)
                .unwrap_or(10.0),
            min_guest_disk_gb: env_parse("AGENT_BOUNCER_MIN_GUEST_DISK_GB")
                .filter(|v: &f64| v.is_finite() && *v >= 0.0)
                .unwrap_or(4.0),
            max_cpu_busy: env_parse("AGENT_BOUNCER_MAX_CPU").unwrap_or(90.0),
            settle_ms: env_parse("AGENT_BOUNCER_SETTLE_MS").unwrap_or(2000),
            max_load_per_core: env_parse("AGENT_BOUNCER_MAX_LOAD").unwrap_or(1.5),
            max_swapout_mb_s: env_parse("AGENT_BOUNCER_MAX_SWAPOUT").unwrap_or(25.0),
            max_compress_mb_s: env_parse("AGENT_BOUNCER_MAX_COMPRESS").unwrap_or(80.0),
            max_cores: env_parse("AGENT_BOUNCER_MAX_CORES")
                .unwrap_or((cores as f64 * 1.25).round()),
            min_running: env_parse("AGENT_BOUNCER_MIN_RUNNING").unwrap_or(2),
            model: match std::env::var("AGENT_BOUNCER_MODEL") {
                Ok(v) if matches!(v.trim(), "" | "off" | "none") => None,
                Ok(v) => Some(v.trim().to_string()),
                Err(_) => Some("google/gemini-3.1-flash-lite".to_string()),
            },
            model_timeout_secs: env_parse("AGENT_BOUNCER_MODEL_TIMEOUT").unwrap_or(6),
            job_nice: env_parse("AGENT_BOUNCER_NICE")
                .map(|n: i32| n.clamp(0, 19))
                .unwrap_or(10),
            job_qos: match std::env::var("AGENT_BOUNCER_QOS") {
                Ok(v) if matches!(v.trim(), "off" | "none" | "0") => None,
                Ok(v) if matches!(v.trim(), "utility" | "background" | "maintenance") => {
                    Some(v.trim().to_string())
                }
                _ => Some("utility".to_string()),
            },
        }
    }
}

fn recorded_slots() -> Option<usize> {
    let text = fs::read_to_string(root().join("slot-count")).ok()?;
    text.trim().parse().ok().filter(|n| *n >= 1)
}

/// Remember the slot count a job ran with, so `status` run from another shell
/// shows the same total even without the environment variable.
pub fn record_slots(root: &Path, slots: usize) {
    if std::env::var_os("AGENT_BOUNCER_SLOTS").is_some() {
        write_atomic(&root.join("slot-count"), slots.to_string().as_bytes());
    }
}

fn env_parse<T: std::str::FromStr>(key: &str) -> Option<T> {
    std::env::var(key).ok().and_then(|v| v.trim().parse().ok())
}

pub fn root() -> PathBuf {
    if let Ok(dir) = std::env::var("AGENT_BOUNCER_DIR") {
        return PathBuf::from(dir);
    }
    if let Ok(state) = std::env::var("XDG_STATE_HOME") {
        if !state.is_empty() {
            return PathBuf::from(state).join("agent-bouncer");
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".local/state/agent-bouncer")
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

pub fn local_day(ms: u64) -> String {
    let t = (ms / 1000) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&t, &mut tm);
    }
    format!(
        "{:04}-{:02}-{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday
    )
}

pub fn fmt_dur(ms: u64) -> String {
    let s = ms / 1000;
    match s {
        0 => format!("{ms}ms"),
        1..=59 => format!("{s}s"),
        60..=3599 => format!("{}m{:02}s", s / 60, s % 60),
        _ => format!("{}h{:02}m", s / 3600, (s % 3600) / 60),
    }
}

pub fn fmt_mb(mb: u64) -> String {
    if mb >= 1024 {
        format!("{:.1} GB", mb as f64 / 1024.0)
    } else {
        format!("{mb} MB")
    }
}

pub fn ensure_dirs(root: &Path) -> std::io::Result<()> {
    fs::create_dir_all(root.join("slots"))?;
    fs::create_dir_all(root.join("waiting"))
}

pub fn flock(file: &File, op: i32) -> bool {
    unsafe { libc::flock(file.as_raw_fd(), op) == 0 }
}

pub fn write_atomic(path: &Path, bytes: &[u8]) {
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    if fs::write(&tmp, bytes).is_ok() && fs::rename(&tmp, path).is_err() {
        let _ = fs::remove_file(&tmp);
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Event {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk: Option<crate::disk::Issue>,
    pub ts: u64,
    pub ev: String,
    pub job: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cmd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weight: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dur_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_rss_mb: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_cores: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub est_mb: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub est_cores: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub est_source: Option<String>,
    /// What the agent that launched the job said it would need.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint_mb: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint_cores: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leftover_mb: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_ms: Option<BTreeMap<String, u64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avail_gb: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swap_gb: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_busy: Option<f64>,
    /// The model's own answer before the sanity limits and history floor, and its latency.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_mb: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_cores: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_ms: Option<u64>,
    /// Lowest free RAM and highest swap seen while the job ran: did the machine suffer?
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_avail_gb: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_swap_gb: Option<f64>,
    /// MB per second being written to swap when the event was logged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swapout_mb_s: Option<f64>,
    /// MB per second being compressed when the event was logged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compress_mb_s: Option<f64>,
    /// MB the whole machine wrote to swap while the job ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swapped_out_mb: Option<f64>,
}

impl Event {
    pub fn new(ev: &str, job: &str) -> Self {
        Event {
            ts: now_ms(),
            ev: ev.into(),
            job: job.into(),
            ..Default::default()
        }
    }
}

pub fn log_event(root: &Path, event: &Event) {
    let path = root.join("events.jsonl");
    if fs::metadata(&path)
        .map(|m| m.len() > LOG_ROTATE_BYTES)
        .unwrap_or(false)
    {
        let _ = fs::rename(&path, root.join("events.1.jsonl"));
    }
    let Ok(mut line) = serde_json::to_string(event) else {
        return;
    };
    line.push('\n');
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = file.write_all(line.as_bytes());
    }
}

/// The newest events only, so a long log does not slow every `status` call.
pub fn read_recent_events(root: &Path) -> Vec<Event> {
    const TAIL_BYTES: u64 = 4 * 1024 * 1024;
    let mut out = Vec::new();
    for name in ["events.1.jsonl", "events.jsonl"] {
        let Ok(mut file) = File::open(root.join(name)) else {
            continue;
        };
        let len = file.metadata().map(|m| m.len()).unwrap_or(0);
        let start = len.saturating_sub(TAIL_BYTES);
        if start > 0 && file.seek(SeekFrom::Start(start)).is_err() {
            continue;
        }
        let mut bytes = Vec::new();
        if file.read_to_end(&mut bytes).is_err() {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        let skip = usize::from(start > 0);
        out.extend(
            text.lines()
                .skip(skip)
                .filter_map(|l| serde_json::from_str::<Event>(l).ok()),
        );
    }
    out
}

pub fn read_events(root: &Path) -> Vec<Event> {
    let mut out = Vec::new();
    for name in ["events.1.jsonl", "events.jsonl"] {
        if let Ok(text) = fs::read_to_string(root.join(name)) {
            out.extend(
                text.lines()
                    .filter_map(|l| serde_json::from_str::<Event>(l).ok()),
            );
        }
    }
    out
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SlotInfo {
    /// Explicit host paths remain checked by later admissions while this job runs.
    #[serde(default)]
    pub disk_paths: Vec<PathBuf>,
    #[serde(default)]
    pub disk_device: Option<u64>,
    #[serde(default)]
    pub disk_mb: u64,
    pub job: String,
    pub pid: u32,
    pub label: Option<String>,
    pub cmd: String,
    pub cwd: String,
    pub started_ms: u64,
    pub weight: usize,
    #[serde(default)]
    pub rss_mb: u64,
    /// What the job is expected to peak at, from how much the same kind of job used before.
    #[serde(default)]
    pub est_peak_mb: u64,
    /// CPU cores the job is expected to use at its busiest.
    #[serde(default)]
    pub est_cores: f64,
    /// Highest memory and CPU the job has actually used so far.
    #[serde(default)]
    pub peak_mb: u64,
    #[serde(default)]
    pub peak_cores: f64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct WaitInfo {
    pub job: String,
    pub pid: u32,
    pub label: Option<String>,
    pub cmd: String,
    pub cwd: String,
    pub since_ms: u64,
    pub weight: usize,
    pub reason: String,
}
