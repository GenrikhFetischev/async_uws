"""Scan the workspace test binaries with macOS leaks, with and without TLS."""
import json
from pathlib import Path
import subprocess
import sys

if sys.platform != "darwin":
    raise SystemExit("macOS leaks required")
root = Path(__file__).resolve().parents[1]
logs = root / "target"
logs.mkdir(exist_ok=True)


def scan(mode, features):
    artifacts = subprocess.check_output(
        ["cargo", "test", "--workspace", "--tests", "--offline", "--locked",
         "--no-run", "--message-format=json", *features], cwd=root)
    artifacts += subprocess.check_output(
        ["cargo", "test", "--manifest-path", "libuwebsockets-sys/Cargo.toml",
         "--tests", "--offline", "--no-run", "--message-format=json", *features], cwd=root)
    binaries = [
        event for event in map(json.loads, artifacts.splitlines())
        if event["reason"] == "compiler-artifact" and event.get("executable")
        and event["profile"]["test"]
    ]
    if not binaries:
        raise SystemExit(f"No test binaries found for {mode}")
    failures = []
    for event in binaries:
        name = event["target"]["name"]
        log = logs / f"leaks-{mode}-{name}.log"
        with log.open("w") as out:
            result = subprocess.run(
                ["leaks", "--atExit", "--", event["executable"], "--test-threads=1"],
                cwd=root, stdout=out, stderr=subprocess.STDOUT, timeout=120)
        lines = log.read_text().splitlines()
        reports = [line for line in lines if "leaks for" in line]
        tests = [line for line in lines if line.startswith("test result:")]
        print(mode, name, *tests, *reports, flush=True)
        if (result.returncode or len(tests) != 1 or "test result: ok." not in tests[0]
                or len(reports) != 1 or " 0 leaks for 0 total leaked bytes" not in reports[0]):
            failures.append(log)
    return failures


failed = scan("default", [])
failed.extend(scan("plain", ["--no-default-features", "--features", "vendored"]))
if failed:
    raise SystemExit("Review failed leak checks in " + ", ".join(map(str, failed)))
