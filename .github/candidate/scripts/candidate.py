"""Test the five local checkouts without changing the working tree."""
import argparse
import json
import os
from contextlib import contextmanager
from pathlib import Path
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
SYS, SYNC, ASYNC = "libuwebsockets-sys", "uwebsockets_rs", "async_uws"
ENGINE = SYS + "/uWebSockets"
CHECKOUTS = (SYS, SYNC, ASYNC, ENGINE, ENGINE + "/uSockets")


def output(path, *args):
    return subprocess.check_output(args, cwd=path, text=True).strip()


@contextmanager
def stage():
    with tempfile.TemporaryDirectory(prefix="uws-candidate-") as tmp:
        path = Path(tmp).resolve()
        for filename in ("Cargo.toml", "Cargo.lock"):
            shutil.copyfile(ROOT / filename, path / filename)
        for name in CHECKOUTS:
            source = ROOT / name
            if not (source / ".git").exists():
                raise SystemExit(f"Initialize {name} before testing the candidate")
            files = output(source, "git", "ls-files", "-z", "--cached", "--others",
                           "--exclude-standard")
            for filename in files.split("\0"):
                if (source / filename).is_file():
                    dest = path / name / filename
                    dest.parent.mkdir(parents=True, exist_ok=True)
                    shutil.copy(source / filename, dest)
        yield path


def feature_flags(mode):
    return [] if mode == "tls" else ["--no-default-features", "--features", "vendored"]


def verify(path, mode):
    host = output(path, "rustc", "-vV").split("host: ")[1].splitlines()[0]
    flags = feature_flags(mode)
    metadata = ["cargo", "metadata", "--format-version=1", "--filter-platform", host, *flags]
    standalone = json.loads(output(path / SYS, *metadata))
    result = subprocess.run([*metadata, "--locked"], cwd=path, text=True, capture_output=True)
    if result.returncode:
        raise SystemExit(f"Check overrides, versions and Cargo.lock. Cargo reported {result.stderr}")
    graph = json.loads(result.stdout)
    nodes = {n["id"]: n for n in graph["resolve"]["nodes"]}
    local = {}
    versions = set()
    for name in (ASYNC, SYNC, SYS):
        matches = [p for p in graph["packages"] if p["name"] == name]
        if (len(matches) != 1 or matches[0]["source"] is not None
                or Path(matches[0]["manifest_path"]) != path / name / "Cargo.toml"):
            raise SystemExit(f"Expected exactly one local {name}, check overrides and versions")
        package = matches[0]
        versions.add(package["version"])
        local[name] = package["id"]
        features = nodes[package["id"]]["features"]
        if "vendored" not in features or ("tls" in features) != (mode == "tls"):
            raise SystemExit(f"Wrong features for {name}: {features}")
        print(name, package["version"], mode)
    if len(versions) != 1:
        raise SystemExit(f"Candidate versions must agree: {sorted(versions)}")
    for wrapper, dep in ((ASYNC, SYNC), (SYNC, SYS)):
        if local[dep] not in nodes[local[wrapper]]["dependencies"]:
            raise SystemExit(f"{wrapper} must resolve local {dep}")
    providers = [p["id"] for p in graph["packages"] if p["links"] == "uwebsockets"]
    if providers != [local[SYS]] or standalone["resolve"]["root"] != local[SYS]:
        raise SystemExit("Expected only the standalone local sys as native provider")
    tree = output(path, "cargo", "tree", "--locked", "-p", SYNC, "--prefix", "none",
                  "--format", "{p}", *flags)
    if any(line.startswith("tokio ") for line in tree.splitlines()):
        raise SystemExit("Standalone sync graph includes Tokio")
    print("Standalone sync graph excludes Tokio", flush=True)
    return flags


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--offline", action="store_true")
    parser.add_argument("--release", action="store_true")
    parser.add_argument("--mode", choices=["tls", "plain", "both"], default="both")
    parser.add_argument("--check-only", action="store_true")
    parser.add_argument("cargo_args", nargs=argparse.REMAINDER, help="after --, extra cargo test flags")
    args = parser.parse_args()
    if args.offline:
        os.environ["CARGO_NET_OFFLINE"] = "true"
    modes = ["tls", "plain"] if args.mode == "both" else [args.mode]
    with stage() as path:
        for name in CHECKOUTS:
            sha = output(ROOT / name, "git", "rev-parse", "HEAD")
            dirty = output(ROOT / name, "git", "status", "--porcelain", "--ignore-submodules=all")
            print(name, sha, "(modified)" if dirty else "", flush=True)
        for mode in modes:
            flags = verify(path, mode)
            if args.check_only:
                continue
            command = ["cargo", "test", "--locked", *flags]
            if args.release:
                command.append("--release")
            extra = args.cargo_args[1:]
            subprocess.run([*command, *extra], cwd=path / SYS, check=True)
            subprocess.run([*command, "--workspace", *extra], cwd=path, check=True)


if __name__ == "__main__":
    main()
