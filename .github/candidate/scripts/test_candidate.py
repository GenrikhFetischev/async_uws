"""Exercise the local graph using Cargo's actual resolver."""
import json
import unittest

import candidate


class CandidateTest(unittest.TestCase):
    def test_release_versions(self):
        with candidate.stage() as path:
            graph = json.loads(candidate.output(path, "cargo", "metadata", "--locked",
                                                "--format-version=1", "--no-deps"))
            for package in graph["packages"]:
                self.assertEqual(package["version"], "0.2.0")
                dep = next(d for d in package["dependencies"]
                           if d["name"] in (candidate.SYS, candidate.SYNC))
                self.assertEqual(dep["req"], "^0.2.0")
                self.assertTrue(dep["source"].startswith("registry+"))

    def test_isolated_lock(self):
        lock = candidate.ROOT / "Cargo.lock"
        original = lock.read_bytes()
        with candidate.stage() as path:
            candidate.verify(path, "tls")
            self.assertEqual(original, (path / "Cargo.lock").read_bytes())
        self.assertEqual(original, lock.read_bytes())

    def test_mixed_release_versions(self):
        with candidate.stage() as path:
            manifest = path / "async_uws/Cargo.toml"
            lines = manifest.read_text().splitlines(keepends=True)
            manifest.write_text("".join('version = "9.0.0"\n' if line.startswith("version =")
                                        else line for line in lines))
            with self.assertRaisesRegex(SystemExit, "versions"):
                candidate.verify(path, "tls")

    def test_missing_sync_override(self):
        with candidate.stage() as path:
            manifest = path / "Cargo.toml"
            lines = manifest.read_text().splitlines(keepends=True)
            manifest.write_text("".join(line for line in lines if not line.startswith("uwebsockets_rs =")))
            with self.assertRaisesRegex(SystemExit, "uwebsockets_rs|lock file"):
                candidate.verify(path, "plain")


if __name__ == "__main__":
    unittest.main()
