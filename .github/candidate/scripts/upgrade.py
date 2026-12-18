"""Check the local migration candidate, including the native ABI and clean installs."""
import argparse
import difflib
import json
from pathlib import Path
import subprocess
import sys

from candidate import ROOT, SYS, CHECKOUTS, feature_flags, output, verify

EVIDENCE = ROOT / "target/upgrade"


def bindings(crate, mode, flags, baseline):
    messages = subprocess.check_output([
        "cargo", "build", "--lib", "--message-format=json-render-diagnostics", *flags
    ], cwd=crate)
    generated, = [Path(event["out_dir"]) / "bindings.rs"
                  for event in map(json.loads, messages.splitlines())
                  if event["reason"] == "build-script-executed"
                  and (Path(event["out_dir"]) / "bindings.rs").is_file()]
    old = EVIDENCE / f"baseline-{mode}.rs"
    new = EVIDENCE / f"candidate-{mode}.rs"
    (old if baseline else new).write_bytes(generated.read_bytes())
    if not baseline and old.exists():
        diff = difflib.unified_diff(old.read_text().splitlines(True),
                                    new.read_text().splitlines(True), old.name, new.name)
        (EVIDENCE / f"bindings-{mode}.diff").write_text("".join(diff))


def check_mode(args, mode):
    if args.baseline:
        flags = feature_flags(mode)
        bindings(args.baseline, mode, flags, True)
        return
    flags = verify(ROOT, mode)
    if args.check_only:
        return
    flags = ["--locked", *flags]
    if args.release:
        flags.append("--release")
    bindings(ROOT / SYS, mode, flags, False)
    subprocess.run(["cargo", "test", *flags], cwd=ROOT / SYS, check=True)
    subprocess.run(["cargo", "build", "--workspace", "--lib", "--examples", *flags],
                   cwd=ROOT, check=True)
    subprocess.run(["cargo", "test", "--workspace", *flags], cwd=ROOT, check=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", nargs="?", const=ROOT / SYS, type=Path,
                        help="save reference bindings from an optional sys checkout")
    parser.add_argument("--release", action="store_true")
    parser.add_argument("--check-only", action="store_true")
    args = parser.parse_args()
    EVIDENCE.mkdir(parents=True, exist_ok=True)
    print(output(ROOT, "rustc", "-vV"), flush=True)
    if (ROOT / ".git").exists():
        for name in (".", *CHECKOUTS):
            print(name, output(ROOT / name, "git", "rev-parse", "HEAD"), flush=True)
    failures = []
    for mode in ("tls", "plain"):
        try:
            check_mode(args, mode)
        except (subprocess.CalledProcessError, SystemExit) as error:
            print(f"{mode} failed: {error}", file=sys.stderr, flush=True)
            failures.append(mode)
    if failures:
        raise SystemExit(f"Upgrade checks failed for {', '.join(failures)}")
    if not args.baseline and not args.check_only:
        subprocess.run(["sh", "scripts/dropped-pong.sh"], cwd=ROOT, check=True)
        subprocess.run([sys.executable, ROOT / SYS / "scripts/test-install.py"], check=True)


if __name__ == "__main__":
    main()
