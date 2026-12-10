import io
import json
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import resources
import setup


class ResourceTests(unittest.TestCase):
    def snapshot(self, page_size=16384):
        return f"""Mach Virtual Memory Statistics: (page size of {page_size} bytes)
Pages free:                                  100.
Pages active:                               9000.
Pages inactive:                               200.
Pages speculative:                             10.
Pages purgeable:                              150.
Pages occupied by compressor:                8000.
"""

    def test_darwin_available_uses_page_size_without_double_counting(self):
        expected = (100 + 200 + 10) * 16384 // 1024**2
        self.assertEqual(
            resources.darwin_available_from_snapshot(self.snapshot(), 1, 1024**3),
            expected,
        )
        expected_4k = (100 + 200 + 10) * 4096 // 1024**2
        self.assertEqual(
            resources.darwin_available_from_snapshot(self.snapshot(4096), 1, 1024**3),
            expected_4k,
        )

    def test_darwin_pressure_warning_critical_and_unknown_deny_admission(self):
        for pressure in [0, 2, 4, 6, 99]:
            self.assertEqual(
                resources.darwin_available_from_snapshot(
                    self.snapshot(), pressure, 1024**3
                ),
                0,
            )

    def test_darwin_missing_counters_never_fall_back_to_installed_ram(self):
        with self.assertRaises((ValueError, KeyError)):
            resources.darwin_available_from_snapshot(
                "unknown snapshot", 1, 64 * 1024**3
            )

    def test_macos_runtime_matrix_matches_published_wheels(self):
        self.assertTrue(
            resources.runtime_compatibility("Darwin", "arm64", (3, 12), "14.0")[0]
        )
        self.assertTrue(
            resources.runtime_compatibility("Darwin", "arm64", (3, 13), "26.1")[0]
        )
        self.assertFalse(
            resources.runtime_compatibility("Darwin", "x86_64", (3, 12), "15.0")[0]
        )
        self.assertFalse(
            resources.runtime_compatibility("Darwin", "arm64", (3, 12), "13.7")[0]
        )
        self.assertFalse(
            resources.runtime_compatibility("Darwin", "arm64", (3, 11), "15.0")[0]
        )

    def test_mac_setup_uses_cpu_capable_pypi_wheel_path(self):
        with mock.patch("setup.platform.system", return_value="Darwin"), mock.patch(
            "setup.platform.machine", return_value="arm64"
        ):
            commands = setup.runtime_commands(Path("/qa/python"))
        self.assertIn("https://pypi.org/simple", commands[0])
        self.assertNotIn("https://download.pytorch.org/whl/cpu", commands[0])

    def test_runtime_publication_preserves_prior_version_and_coalesces(self):
        def create_environment(target):
            (target / "bin").mkdir(parents=True)
            (target / "bin/python").write_text("owned-test-interpreter")

        with tempfile.TemporaryDirectory() as temporary:
            cache = Path(temporary)
            with mock.patch("setup.venv.EnvBuilder") as builder, mock.patch(
                "setup.subprocess.run"
            ), mock.patch("setup.inspect_runtime", return_value={"torch": "2.9.1+cpu"}):
                builder.return_value.create.side_effect = create_environment
                with mock.patch("setup.runtime_identity", return_value="first"):
                    setup.install_runtime(cache)
                    setup.install_runtime(cache)
                self.assertEqual(builder.return_value.create.call_count, 1)
                original = (cache / "runtime").resolve()
                before = (original / "bin/python").read_bytes()
                with mock.patch("setup.runtime_identity", return_value="second"):
                    setup.install_runtime(cache)
                self.assertNotEqual((cache / "runtime").resolve(), original)
                self.assertEqual((original / "bin/python").read_bytes(), before)
                self.assertTrue((original / ".ready.json").is_file())

    def test_linux_musl_and_old_glibc_are_explicitly_unsupported(self):
        self.assertFalse(
            resources.runtime_compatibility(
                "Linux", "x86_64", (3, 13), libc=("musl", "1.2.5")
            )[0]
        )
        self.assertFalse(
            resources.runtime_compatibility(
                "Linux", "x86_64", (3, 13), libc=("glibc", "2.27")
            )[0]
        )
        self.assertTrue(
            resources.runtime_compatibility(
                "Linux", "x86_64", (3, 13), libc=("glibc", "2.41")
            )[0]
        )

    def test_supported_existing_minor_is_reused_without_new_environment(self):
        with tempfile.TemporaryDirectory() as temporary:
            cache = Path(temporary)
            existing = cache / "runtimes/verified-312"
            existing.mkdir(parents=True)
            (existing / ".ready.json").write_text(
                json.dumps({"runtime_identity": "verified-312"})
            )
            (cache / "runtime").symlink_to(existing, target_is_directory=True)
            identity = lambda version=None: (
                "verified-312" if version == (3, 12) else "requested-313"
            )
            with mock.patch("setup.runtime_identity", side_effect=identity), mock.patch(
                "setup.supported_runtime_python", return_value=(3, 12)
            ), mock.patch(
                "setup.inspect_runtime", return_value={"torch": "2.9.1+cpu"}
            ), mock.patch(
                "setup.venv.EnvBuilder"
            ) as builder:
                setup.install_runtime(cache)
                builder.assert_not_called()
            self.assertEqual((cache / "runtime").resolve(), existing)
            self.assertEqual(len(list((cache / "runtimes").iterdir())), 1)

    def test_actual_runtime_probe_rejects_foreign_unsupported_or_free_threaded_python(
        self,
    ):
        from subprocess import CompletedProcess

        base = {
            "implementation": "cpython",
            "python": [3, 12],
            "system": "Linux",
            "machine": "x86_64",
            "mac_version": "",
            "libc": ["glibc", "2.41"],
            "free_threaded": False,
        }
        with mock.patch("setup.platform.system", return_value="Linux"), mock.patch(
            "setup.platform.machine", return_value="x86_64"
        ):
            for change, expected in [
                ({}, (3, 12)),
                ({"python": [3, 13]}, (3, 13)),
                ({"python": [3, 11]}, None),
                ({"python": [3, 14]}, None),
                ({"implementation": "pypy"}, None),
                ({"free_threaded": True}, None),
                ({"system": "Darwin"}, None),
                ({"machine": "aarch64"}, None),
            ]:
                result = CompletedProcess([], 0, json.dumps({**base, **change}))
                with mock.patch("setup.subprocess.run", return_value=result):
                    self.assertEqual(
                        setup.supported_runtime_python(Path("/owned")), expected
                    )

    def test_probe_rejects_wrong_runtime_versions(self):
        import worker

        expected = dict(
            item.split("==", 1) for item in worker.MANIFEST["runtime"]["requirements"]
        )
        expected["torch"] = "2.9.1+cpu"
        with mock.patch("worker.platform.system", return_value="Linux"), mock.patch(
            "worker.platform.machine", return_value="x86_64"
        ), mock.patch(
            "worker.importlib.metadata.version", side_effect=lambda name: expected[name]
        ):
            self.assertTrue(worker.runtime_versions_match())
            expected["transformers"] = "4.57.1"
            self.assertFalse(worker.runtime_versions_match())

    def test_setup_lock_serializes_competing_processes(self):
        import subprocess
        import sys

        with tempfile.TemporaryDirectory() as temporary:
            cache = Path(temporary)
            program = r"""from pathlib import Path
import setup,sys,time
cache=Path(sys.argv[1])
with setup.setup_lock(cache,3):
 marker=cache/'done'
 if not marker.exists():
  time.sleep(.1)
  with (cache/'installs').open('a') as f:f.write('one\n')
  marker.write_text('ready')
"""
            children = [
                subprocess.Popen(
                    [sys.executable, "-c", program, str(cache)],
                    cwd=Path(__file__).parent,
                )
                for _ in range(2)
            ]
            self.assertEqual([child.wait(timeout=5) for child in children], [0, 0])
            self.assertEqual((cache / "installs").read_text(), "one\n")

    def test_verified_download_is_reused_and_bad_hash_never_published(self):
        import hashlib

        model = {
            "model_id": "qa/benign",
            "revision": "a" * 40,
            "files": [
                {
                    "name": "weights.bin",
                    "remote_path": "weights.bin",
                    "size": 2,
                    "sha256": hashlib.sha256(b"ok").hexdigest(),
                }
            ],
        }
        manifest = {"models": {"lancet": model}}
        with tempfile.TemporaryDirectory() as temporary:
            cache = Path(temporary)
            with mock.patch.object(setup, "MANIFEST", manifest), mock.patch(
                "setup.directory", return_value=cache / "model"
            ), mock.patch(
                "setup.urllib.request.urlopen", return_value=io.BytesIO(b"ok")
            ) as fetch:
                setup.download_models(cache)
                setup.download_models(cache)
                self.assertEqual(fetch.call_count, 1)
            (cache / "model/weights.bin").write_bytes(b"bad")
            with mock.patch.object(setup, "MANIFEST", manifest), mock.patch(
                "setup.directory", return_value=cache / "model"
            ), mock.patch(
                "setup.urllib.request.urlopen", return_value=io.BytesIO(b"no")
            ):
                with self.assertRaises(RuntimeError):
                    setup.download_models(cache)
            self.assertEqual((cache / "model/weights.bin").read_bytes(), b"bad")
            self.assertFalse((cache / "model/weights.bin.part").exists())


if __name__ == "__main__":
    unittest.main()
