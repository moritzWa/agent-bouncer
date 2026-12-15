#!/usr/bin/env python3
"""Linux-only real small-filesystem acceptance and matched admission timings.
Usage: disk_e2e.py CURRENT_BINARY BASELINE_BINARY EVIDENCE_DIRECTORY
Needs passwordless sudo for a private 32 MiB tmpfs. Never fills the root disk.
"""
import json
import os
from pathlib import Path
import statistics
import subprocess
import sys
import time

def writer_script(fill, marker, stop):
    writer = ("from pathlib import Path\nimport time\n"
              f"Path({str(fill)!r}).write_bytes(b'x'*(26*1024*1024))\n"
              f"Path({str(marker)!r}).touch()\n"
              f"while not Path({str(stop)!r}).exists():\n    time.sleep(.05)\n")
    compile(writer, '<fixture-writer>', 'exec')
    return writer

current, baseline, output = map(lambda p: Path(p).resolve(), sys.argv[1:])
output.mkdir(parents=True, exist_ok=True)
fixture = output / "filesystem"
fixture.mkdir(exist_ok=True)
env = {**os.environ, "AGENT_BOUNCER_MODEL": "off",
       "AGENT_BOUNCER_MIN_FREE_GB": "0", "AGENT_BOUNCER_MIN_DISK_GB": "0.0078125",
       "AGENT_BOUNCER_MIN_GUEST_DISK_GB": "0.0078125",
       "AGENT_BOUNCER_MAX_SWAPOUT": "0", "AGENT_BOUNCER_MAX_COMPRESS": "0",
       "AGENT_BOUNCER_MAX_LOAD": "0", "AGENT_BOUNCER_MAX_CPU": "100",
       "AGENT_BOUNCER_SETTLE_MS": "0"}
env.pop("AGENT_BOUNCER_JOB", None)
results = {}

def run(binary=current, flags=(), command=("true",), state="state", extra=None):
    return subprocess.run([str(binary), "run", *flags, "--", *command],
                          env={**env, "AGENT_BOUNCER_DIR": str(output / state), **(extra or {})},
                          capture_output=True, text=True, timeout=8)

def checkpoint(check, label):
    deadline = time.monotonic() + 10
    while not check():
        if time.monotonic() > deadline:
            raise AssertionError(label)
        time.sleep(.05)

def read_events(state):
    path = output / state / "events.jsonl"
    return [json.loads(s) for s in path.read_text().splitlines()] if path.exists() else []

probe = output / "probe"
writers = {target: writer_script(fixture / "fill", output / (target + "-writer"), output / (target + "-stop"))
           for target in ("host", "guest")}
probe.write_text("#!/usr/bin/env python3\nimport os\ns=os.statvfs(" + repr(str(fixture)) + ")\nprint(s.f_bavail*s.f_frsize)\n")
probe.chmod(0o700)
subprocess.run(["sudo", "mount", "-t", "tmpfs", "-o", "size=32m,mode=1777", "tmpfs", str(fixture)], check=True)
try:
    for target in ("host", "guest"):
        state = target + "-state"
        marker = output / (target + "-writer")
        stop = output / (target + "-stop")
        fill = fixture / "fill"
        flags = ["--disk-path", str(fixture)] if target == "host" else ["--guest-disk-check", str(probe)]
        writer = writers[target]
        errors = (output / (target + "-writer.stderr")).open("wb")
        active = subprocess.Popen([str(current), "run", *flags, "--", "python3", "-c", writer],
                                  env={**env, "AGENT_BOUNCER_DIR": str(output / state)},
                                  stdout=subprocess.DEVNULL, stderr=errors)
        errors.close()
        try:
            checkpoint(marker.exists, "writer starts")
            checkpoint(lambda: any(e["ev"] == "disk-low" for e in read_events(state)), "low transition")
            assert active.poll() is None
            denied = run(flags=flags, state=state)
            assert denied.returncode == 75, denied
            if target == "guest":
                assert run(state=state).returncode == 0, "guest failure blocked unrelated target"
            else:
                assert run(state=state).returncode == 75, "live host path was not rechecked"
            available_low = os.statvfs(fixture).f_bavail * os.statvfs(fixture).f_frsize
            fill.unlink()
            checkpoint(lambda: any(e["ev"] == "disk-recovered" for e in read_events(state)), "recovered transition")
            assert active.poll() is None, "disk monitoring killed running writer"
            assert run(flags=flags, state=state).returncode == 0
            results[target] = {"available_low_bytes": available_low, "denied_exit": denied.returncode,
                               "survived_low_and_recovered": True, "new_admission_resumed": True}
        finally:
            stop.touch()
            assert active.wait(timeout=5) == 0
            if fill.exists(): fill.unlink()
    # Three paths on one real filesystem, exact available-byte floor, then one
    # byte higher. No writes occur on the fixture during these reads.
    stat = os.statvfs(fixture)
    free = stat.f_bavail * stat.f_frsize
    repeated = ["--disk-path", str(fixture), "--disk-path", str(fixture / "."),
                "--disk-path", str(fixture)]
    exact = run(flags=repeated, state="boundary", extra={"AGENT_BOUNCER_MIN_DISK_GB": str(free / 2**30)})
    above = run(flags=repeated, state="boundary", extra={"AGENT_BOUNCER_MIN_DISK_GB": str((free + 1) / 2**30)})
    assert exact.returncode == 0, exact
    assert above.returncode == 75, above
    results["host_exact_boundary_device_dedup"] = True
    # Same flags/env/process/command, interleaved to control host drift. Current
    # uses its DEFAULT disk floor; baseline has no disk check. RAM/pressure checks
    # are matched and disabled to isolate the added admission syscall cost.
    timings = {"baseline_ms": [], "current_ms": []}
    for i in range(40):
        for name, binary in (("baseline_ms", baseline), ("current_ms", current)) if i % 2 == 0 else (("current_ms", current), ("baseline_ms", baseline)):
            started = time.perf_counter_ns()
            assert run(binary=binary, state=name, extra={"AGENT_BOUNCER_MIN_DISK_GB": "10"}).returncode == 0
            elapsed = (time.perf_counter_ns() - started) / 1e6
            if i >= 5: timings[name].append(elapsed)
    results["default_disk_admission_wall_timing"] = {name: {"n": len(v), "median_ms": statistics.median(v), "mean_ms": statistics.mean(v), "samples_ms": v} for name, v in timings.items()}
    results["timing_median_delta_ms"] = statistics.median(timings["current_ms"]) - statistics.median(timings["baseline_ms"])
finally:
    subprocess.run(["sudo", "umount", str(fixture)], check=True)
    (output / "summary.json").write_text(json.dumps(results, indent=2) + "\n")
print(json.dumps(results, indent=2))
