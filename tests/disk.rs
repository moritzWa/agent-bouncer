use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn bouncer(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agent-bouncer"));
    cmd.env("AGENT_BOUNCER_DIR", root)
        .env("AGENT_BOUNCER_MODEL", "off")
        .env("AGENT_BOUNCER_MIN_FREE_GB", "0")
        .env("AGENT_BOUNCER_MIN_DISK_GB", "0")
        .env("AGENT_BOUNCER_MAX_SWAPOUT", "0")
        .env("AGENT_BOUNCER_MAX_COMPRESS", "0")
        .env("AGENT_BOUNCER_MAX_LOAD", "0")
        .env("AGENT_BOUNCER_MAX_CPU", "100")
        .env("AGENT_BOUNCER_SETTLE_MS", "0")
        .env_remove("AGENT_BOUNCER_JOB");
    cmd
}

fn probe(root: &Path, body: &str) -> std::path::PathBuf {
    let path = root.join("probe");
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    path
}

fn wait_until(mut check: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !check() {
        assert!(Instant::now() < end, "checkpoint timed out");
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn first_small_job_obeys_host_floor_and_explicit_hint() {
    let root = tempfile::tempdir().unwrap();
    for (env, hint) in [("1000000000", None), ("0", Some("999999999gb"))] {
        let mut cmd = bouncer(root.path());
        cmd.env("AGENT_BOUNCER_MIN_DISK_GB", env)
            .args(["run", "--expect-ram", "1mb"]);
        if let Some(hint) = hint {
            cmd.args(["--expect-disk", hint]);
        }
        let marker = root.path().join("must-not-start");
        let out = cmd.args(["--", "touch"]).arg(&marker).output().unwrap();
        assert_eq!(out.status.code(), Some(75), "{:?}", out);
        assert!(!marker.exists());
        assert!(String::from_utf8_lossy(&out.stderr).contains("disk"));
    }
}

#[test]
fn relative_state_temp_and_explicit_paths_survive_a_different_callers_cwd() {
    let root = tempfile::tempdir().unwrap();
    let work = root.path().join("work");
    let other = root.path().join("other/deeper");
    for path in [
        &work,
        &other,
        &root.path().join("tmpdir"),
        &work.join("artifacts"),
    ] {
        std::fs::create_dir_all(path).unwrap();
    }
    let started = root.path().join("started");
    let stop = root.path().join("stop");
    let mut running = bouncer(Path::new("../state"))
        .current_dir(&work)
        .env("TMPDIR", "../tmpdir")
        .args(["run", "--disk-path", "artifacts", "--", "sh", "-c"])
        .arg(format!(
            "touch '{}'; while [ ! -e '{}' ]; do sleep 0.1; done",
            started.display(),
            stop.display()
        ))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_until(|| started.exists());
    let status = bouncer(Path::new("../../state"))
        .current_dir(&other)
        .env("TMPDIR", "../../tmpdir")
        .args(["status", "--json"])
        .output()
        .unwrap();
    let report: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    let all_absolute = report["running"][0]["disk_paths"]
        .as_array()
        .unwrap()
        .iter()
        .all(|p| Path::new(p.as_str().unwrap()).is_absolute());
    let out = bouncer(Path::new("../../state"))
        .current_dir(&other)
        .env("TMPDIR", "../../tmpdir")
        .args(["run", "--", "true"])
        .output()
        .unwrap();
    std::fs::write(stop, "").unwrap();
    assert!(running.wait().unwrap().success());
    assert!(all_absolute, "{report}");
    assert!(out.status.success(), "{out:?}");
}

#[test]
fn explicit_missing_path_fails_closed() {
    let root = tempfile::tempdir().unwrap();
    let out = bouncer(root.path())
        .args(["run", "--disk-path"])
        .arg(root.path().join("missing"))
        .args(["--", "true"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(75));
    let events = std::fs::read_to_string(root.path().join("events.jsonl")).unwrap();
    assert!(events.contains("disk-check"));
    assert!(events.contains("missing"));
}

#[test]
fn explicit_nested_disk_requests_are_rejected_not_bypassed() {
    let root = tempfile::tempdir().unwrap();
    let marker = root.path().join("must-not-start");
    for args in [
        vec!["--expect-disk", "1gb"],
        vec!["--disk-path", "/"],
        vec!["--guest-disk-check", "/missing"],
    ] {
        let out = bouncer(root.path())
            .env("AGENT_BOUNCER_JOB", "outer")
            .arg("run")
            .args(args)
            .args(["--", "touch"])
            .arg(&marker)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(64));
        assert!(!marker.exists());
        assert!(String::from_utf8_lossy(&out.stderr).contains("outer guard"));
    }
    assert!(bouncer(root.path())
        .env("AGENT_BOUNCER_JOB", "outer")
        .args(["run", "--", "true"])
        .output()
        .unwrap()
        .status
        .success());
}

#[test]
fn concurrent_disk_reservations_cannot_spend_the_same_space() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let root = tempfile::tempdir().unwrap();
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let name = CString::new(root.path().as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::statvfs(name.as_ptr(), &mut stat) }, 0);
    let free_mb = stat.f_bavail as u64 * stat.f_frsize as u64 / 1024 / 1024;
    // No allocation: each caller reserves 60% of the actual filesystem's free
    // space. Either fits alone; both cannot fit together.
    let hint = format!("{}mb", free_mb * 3 / 5);
    let stop = root.path().join("stop");
    let script = format!("while [ ! -e '{}' ]; do sleep 0.1; done", stop.display());
    let mut jobs: Vec<_> = (0..2)
        .map(|_| {
            bouncer(root.path())
                .current_dir(root.path())
                .args([
                    "run",
                    "--wait",
                    "--max-wait",
                    "2",
                    "--expect-disk",
                    &hint,
                    "--",
                    "sh",
                    "-c",
                    &script,
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect();
    wait_until(|| jobs.iter_mut().any(|j| j.try_wait().unwrap().is_some()));
    let ended: Vec<_> = jobs
        .iter_mut()
        .filter_map(|j| j.try_wait().unwrap())
        .collect();
    assert_eq!(ended.len(), 1);
    assert_eq!(ended[0].code(), Some(75));
    let events = std::fs::read_to_string(root.path().join("events.jsonl")).unwrap();
    assert_eq!(events.matches("\"ev\":\"admit\"").count(), 1);
    assert!(events.contains("\"reason\":\"disk\""));
    std::fs::write(stop, "").unwrap();
    for job in &mut jobs {
        let _ = job.wait().unwrap();
    }
}

#[test]
fn trusted_guest_exact_boundary_and_invalid_outputs() {
    let root = tempfile::tempdir().unwrap();
    for (body, code) in [
        ("echo 4294967296", 0),
        ("echo 4294967295", 75),
        ("echo +4294967296", 75),
        ("echo not-a-number", 75),
        ("echo 18446744073709551616", 75),
        ("exit 1", 75),
        ("printf '%080d' 1", 75),
    ] {
        let path = probe(root.path(), body);
        let out = bouncer(root.path())
            .args(["run", "--guest-disk-check"])
            .arg(path)
            .args(["--", "true"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(code), "{body}: {out:?}");
    }
    let out = bouncer(root.path())
        .args(["run", "--guest-disk-check", "relative", "--", "true"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(64));
}

#[test]
fn hung_probe_is_bounded_and_does_not_hold_admission_lock() {
    let root = tempfile::tempdir().unwrap();
    let marker = root.path().join("probe-started");
    let path = probe(
        root.path(),
        &format!("touch '{}'; sleep 30", marker.display()),
    );
    let started = Instant::now();
    let mut blocked = bouncer(root.path())
        .args(["run", "--guest-disk-check"])
        .arg(path)
        .args(["--", "true"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_until(|| marker.exists());
    let out = bouncer(root.path())
        .args(["run", "--", "true"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(blocked.wait().unwrap().code(), Some(75));
    assert!(started.elapsed() < Duration::from_secs(6));
}

#[test]
fn guest_low_recovers_without_killing_running_work_or_blocking_other_targets() {
    let root = tempfile::tempdir().unwrap();
    let value = root.path().join("available");
    std::fs::write(&value, "4294967296\n").unwrap();
    let path = probe(root.path(), &format!("cat '{}'", value.display()));
    let marker = root.path().join("started");
    let stop = root.path().join("stop");
    let mut running = bouncer(root.path())
        .args(["run", "--guest-disk-check"])
        .arg(&path)
        .args(["--", "sh", "-c"])
        .arg(format!(
            "touch '{}'; while [ ! -e '{}' ]; do sleep 0.1; done",
            marker.display(),
            stop.display()
        ))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_until(|| marker.exists());
    std::fs::write(&value, "0\n").unwrap();
    let log = root.path().join("events.jsonl");
    wait_until(|| std::fs::read_to_string(&log).unwrap().contains("disk-low"));
    assert!(running.try_wait().unwrap().is_none());
    let denied = bouncer(root.path())
        .args(["run", "--guest-disk-check"])
        .arg(&path)
        .args(["--", "true"])
        .output()
        .unwrap();
    assert_eq!(denied.status.code(), Some(75));
    assert!(bouncer(root.path())
        .args(["run", "--", "true"])
        .output()
        .unwrap()
        .status
        .success());
    std::fs::write(&value, "4294967296\n").unwrap();
    wait_until(|| {
        std::fs::read_to_string(&log)
            .unwrap()
            .contains("disk-recovered")
    });
    assert!(running.try_wait().unwrap().is_none());
    assert!(bouncer(root.path())
        .args(["run", "--guest-disk-check"])
        .arg(&path)
        .args(["--", "true"])
        .output()
        .unwrap()
        .status
        .success());
    std::fs::write(stop, "").unwrap();
    assert!(running.wait().unwrap().success());
}
