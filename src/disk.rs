//! Local, read-only admission checks. No cleanup, guest discovery or daemon.
use crate::state::SlotInfo;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Issue {
    pub path: PathBuf,
    pub available_gb: Option<f64>,
    pub required_gb: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Issue {
    pub fn reason(&self) -> &'static str {
        if self.error.is_some() {
            "disk-check"
        } else {
            "disk"
        }
    }
}

fn space(path: &Path) -> std::io::Result<(u64, u64)> {
    let device = std::fs::metadata(path)?.dev();
    let name = CString::new(path.as_os_str().as_bytes())?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(name.as_ptr(), &mut stat) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // bavail excludes blocks reserved for root. Never count purgeable space.
    Ok((
        device,
        (stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64),
    ))
}

pub fn device(path: &Path) -> Option<u64> {
    std::fs::metadata(path).ok().map(|m| m.dev())
}

/// TRUSTED executable contract: freshly read available bytes in an already-live
/// guest, print one unsigned integer, never start a VM or mutate guest state.
/// No command guessing or shell evaluation. Deadline and output are bounded.
pub fn guest_check(
    probe: Option<&Path>,
    floor_gb: f64,
) -> Result<Option<std::time::Instant>, &'static str> {
    use std::io::Read;
    use std::os::unix::io::AsRawFd;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    let Some(probe) = probe else {
        return Ok(None);
    };
    if !probe.is_absolute() {
        return Err("guest-disk-check");
    }
    let started = Instant::now();
    let mut command = Command::new(probe);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().map_err(|_| "guest-disk-check")?;
    let mut stdout = child.stdout.take().unwrap();
    let fd = stdout.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        unsafe {
            libc::kill(-(child.id() as i32), libc::SIGKILL);
        }
        let _ = child.wait();
        return Err("guest-disk-check");
    }
    let mut bytes = Vec::new();
    let mut success = false;
    loop {
        let mut buffer = [0u8; 65];
        match stdout.read(&mut buffer) {
            Ok(n) => bytes.extend_from_slice(&buffer[..n]),
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(_) => break,
        }
        if bytes.len() > 64 || started.elapsed() >= Duration::from_secs(2) {
            break;
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                // Drain at most the remaining tiny bound after process exit.
                let _ = stdout.take(65).read_to_end(&mut bytes);
                success = status.success() && bytes.len() <= 64;
                break;
            }
            Ok(None) => {}
            Err(_) => break,
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    // Clean up descendants too: a probe is a short-lived read, never a service.
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    let _ = child.wait();
    if !success {
        return Err("guest-disk-check");
    }
    let available = std::str::from_utf8(&bytes)
        .ok()
        .and_then(|s| {
            let text = s.trim();
            (!text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()))
                .then(|| text.parse::<u64>().ok())
                .flatten()
        })
        .ok_or("guest-disk-check")?;
    if (available as f64) < floor_gb * GIB {
        return Err("guest-disk");
    }
    Ok(Some(started))
}

fn required_bytes(
    floor_gb: f64,
    device: u64,
    cwd_device: Option<u64>,
    incoming_mb: u64,
    running: &[SlotInfo],
) -> f64 {
    let reserved = running
        .iter()
        .filter(|j| j.disk_device == Some(device))
        .fold(0u64, |n, j| n.saturating_add(j.disk_mb));
    let incoming = if cwd_device == Some(device) {
        incoming_mb
    } else {
        0
    };
    floor_gb * GIB + reserved.saturating_add(incoming) as f64 * 1024.0 * 1024.0
}

/// Check every relevant device once. Keep full explicit reservations until exit:
/// concurrent jobs cannot spend the same space, even before their writers start.
pub fn check(
    paths: &[PathBuf],
    floor_gb: f64,
    cwd_device: Option<u64>,
    incoming_mb: u64,
    running: &[SlotInfo],
) -> Result<(), Issue> {
    let mut devices = BTreeMap::new();
    for path in paths
        .iter()
        .chain(running.iter().flat_map(|j| j.disk_paths.iter()))
    {
        // metadata is cheaper than statvfs, especially for repeated paths.
        let result = std::fs::metadata(path).and_then(|m| {
            if devices.contains_key(&m.dev()) {
                return Ok(None);
            }
            space(path).map(Some)
        });
        match result {
            Ok(Some((device, available))) => {
                devices.insert(device, (path, available));
            }
            Ok(None) => {}
            Err(err) => {
                return Err(Issue {
                    path: path.clone(),
                    available_gb: None,
                    required_gb: floor_gb,
                    error: Some(err.to_string()),
                })
            }
        }
    }
    for (device, (path, available)) in devices {
        let required = required_bytes(floor_gb, device, cwd_device, incoming_mb, running);
        if (available as f64) < required {
            return Err(Issue {
                path: path.clone(),
                available_gb: Some(available as f64 / GIB),
                required_gb: required / GIB,
                error: None,
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn actual_filesystem_is_checked_and_errors_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let paths = vec![dir.path().to_path_buf(), dir.path().join(".")];
        let dev = device(dir.path());
        assert!(check(&paths, 0.0, dev, 0, &[]).is_ok());
        assert_eq!(
            check(&paths, f64::MAX, dev, 0, &[]).unwrap_err().reason(),
            "disk"
        );
        assert_eq!(
            check(&paths, 0.0, dev, u64::MAX, &[]).unwrap_err().reason(),
            "disk"
        );
        assert_eq!(
            check(&[dir.path().join("missing")], 0.0, dev, 0, &[])
                .unwrap_err()
                .reason(),
            "disk-check"
        );
    }

    #[test]
    fn reservations_belong_to_one_device_and_saturate() {
        let mut job: SlotInfo = serde_json::from_value(serde_json::json!({
            "job":"j","pid":1,"label":null,"cmd":"x","cwd":"/","started_ms":0,"weight":1,
            "disk_device":7,"disk_mb":1024
        }))
        .unwrap();
        assert_eq!(
            required_bytes(10.0, 7, Some(7), 2048, &[job.clone()]),
            13.0 * GIB
        );
        assert_eq!(
            required_bytes(10.0, 8, Some(7), 2048, &[job.clone()]),
            10.0 * GIB
        );
        job.disk_mb = u64::MAX;
        assert!(required_bytes(10.0, 7, Some(7), u64::MAX, &[job.clone(), job]) > GIB);
    }
}
