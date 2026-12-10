#!/usr/bin/env python3
"""Explicit optional installation; no command data or system Python changes."""
import argparse
import contextlib
import hashlib
import json
import os
import platform
import shutil
import subprocess
import sys
import time
import urllib.request
import venv
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

from resources import runtime_compatibility
from worker import MANIFEST, cache_default, directory, sha


@contextlib.contextmanager
def setup_lock(cache, timeout=600):
    """Coalesce setup across CLI processes; the OS releases locks on exit."""
    import fcntl

    cache.mkdir(parents=True, exist_ok=True)
    lock_path = cache / ".setup.lock"
    with lock_path.open("a+b") as handle:
        os.chmod(lock_path, 0o600)
        deadline = time.monotonic() + timeout
        while True:
            try:
                fcntl.flock(handle.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
                break
            except BlockingIOError:
                if time.monotonic() >= deadline:
                    raise TimeoutError("Another optional setup is still running")
                time.sleep(0.1)
        try:
            yield
        finally:
            fcntl.flock(handle.fileno(), fcntl.LOCK_UN)


def valid_file(path, expected):
    return (
        path.is_file()
        and path.stat().st_size == expected["size"]
        and sha(path) == expected["sha256"]
    )


def download_models(cache):
    missing_bytes = sum(
        item["size"]
        for name, model in MANIFEST["models"].items()
        for item in model["files"]
        if not valid_file(directory(cache, name) / item["name"], item)
    )
    if shutil.disk_usage(cache).free < missing_bytes + 512 * 1024**2:
        raise RuntimeError("Insufficient disk headroom")
    for name, model in MANIFEST["models"].items():
        target_dir = directory(cache, name)
        target_dir.mkdir(parents=True, exist_ok=True)
        for item in model["files"]:
            target = target_dir / item["name"]
            if valid_file(target, item):
                continue
            url = (
                f"https://huggingface.co/{model['model_id']}/resolve/"
                f"{model['revision']}/{item['remote_path']}"
            )
            temporary = target.with_suffix(target.suffix + ".part")
            digest = hashlib.sha256()
            size = 0
            try:
                with urllib.request.urlopen(url, timeout=60) as response:
                    with temporary.open("wb") as output:
                        while block := response.read(1024 * 1024):
                            size += len(block)
                            if size > item["size"]:
                                raise RuntimeError("Artifact size mismatch")
                            output.write(block)
                            digest.update(block)
                if size != item["size"] or digest.hexdigest() != item["sha256"]:
                    raise RuntimeError("Artifact checksum mismatch")
                os.replace(temporary, target)
            finally:
                temporary.unlink(missing_ok=True)


def runtime_identity(python_version=None):
    content = {
        "runtime": MANIFEST["runtime"],
        "python": python_version or tuple(sys.version_info[:2]),
        "system": platform.system(),
        "machine": platform.machine(),
    }
    return hashlib.sha256(json.dumps(content, sort_keys=True).encode()).hexdigest()[:24]


def runtime_commands(python):
    base = [
        str(python),
        "-I",
        "-m",
        "pip",
        "--isolated",
        "install",
        "--no-cache-dir",
        "--only-binary=:all:",
    ]
    # macOS ARM64 / Linux ARM64 wheels on PyPI are CPU-capable. The Linux
    # x86_64 PyPI package has CUDA dependencies, so use the CPU wheel index.
    cpu_index = platform.system() == "Linux" and platform.machine().lower() in [
        "x86_64",
        "amd64",
    ]
    torch_index = (
        "https://download.pytorch.org/whl/cpu"
        if cpu_index
        else "https://pypi.org/simple"
    )
    return [
        [
            *base,
            "--index-url",
            torch_index,
            "torch==" + MANIFEST["runtime"]["torch_cpu"],
        ],
        [
            *base,
            "--index-url",
            "https://pypi.org/simple",
            *MANIFEST["runtime"]["requirements"],
        ],
    ]


def inspect_runtime(target):
    python = target / "bin/python"
    if not python.is_file():
        return None
    expected = dict(item.split("==", 1) for item in MANIFEST["runtime"]["requirements"])
    expected["torch"] = MANIFEST["runtime"]["torch_cpu"]
    if platform.system() == "Linux" and platform.machine().lower() in [
        "x86_64",
        "amd64",
    ]:
        expected["torch"] += "+cpu"
    code = "import importlib.metadata as m,json; print(json.dumps({d.metadata['Name'].lower().replace('_','-'):d.version for d in m.distributions()}))"
    try:
        result = subprocess.run(
            [str(python), "-I", "-c", code],
            check=True,
            capture_output=True,
            text=True,
            timeout=30,
        )
        installed = json.loads(result.stdout)
        if all(installed.get(name) == version for name, version in expected.items()):
            return installed
    except (OSError, ValueError, subprocess.SubprocessError):
        pass
    return None


def supported_runtime_python(target):
    """Inspect the owned environment rather than assuming the setup interpreter.

    A supported existing CPython may differ from the shell's current python3.
    It still must have the same platform/ABI and its original identity stamp.
    """
    code = (
        "import json,platform,sys,sysconfig; "
        "print(json.dumps({'implementation':sys.implementation.name,"
        "'python':list(sys.version_info[:2]),'system':platform.system(),"
        "'machine':platform.machine(),'mac_version':platform.mac_ver()[0],"
        "'libc':list(platform.libc_ver()),"
        "'free_threaded':bool(sysconfig.get_config_var('Py_GIL_DISABLED'))}))"
    )
    try:
        result = subprocess.run(
            [str(target / "bin/python"), "-I", "-c", code],
            check=True,
            capture_output=True,
            text=True,
            timeout=10,
        )
        actual = json.loads(result.stdout)
        if (
            actual["implementation"] != "cpython"
            or actual["free_threaded"]
            or actual["system"] != platform.system()
            or actual["machine"].lower() != platform.machine().lower()
        ):
            return None
        version = tuple(actual["python"])
        supported, _ = runtime_compatibility(
            system=actual["system"],
            machine=actual["machine"],
            python=version,
            mac_version=actual["mac_version"],
            libc=tuple(actual["libc"]),
        )
        return version if supported else None
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError):
        return None


def install_runtime(cache):
    """Publish a validated versioned environment; never mutate a live one."""
    identity = runtime_identity()
    pointer = cache / "runtime"
    if pointer.exists() and not pointer.is_symlink():
        raise RuntimeError(
            "Legacy fixed runtime is preserved; stop workers and migrate it explicitly"
        )
    if pointer.is_symlink():
        current = pointer.resolve()
        try:
            stamp = json.loads((current / ".ready.json").read_text())
            if stamp.get("runtime_identity") == identity and inspect_runtime(current):
                return
            actual_python = supported_runtime_python(current)
            if (
                actual_python is not None
                and stamp.get("runtime_identity") == runtime_identity(actual_python)
                and inspect_runtime(current)
            ):
                return
        except (OSError, ValueError):
            pass
    target = cache / "runtimes" / identity
    if target.exists():
        # Preserve even a damaged published version; a running process may use
        # it. An incomplete unpublished install may safely be restarted.
        if (target / ".ready.json").exists() or (
            pointer.is_symlink() and pointer.resolve() == target
        ):
            target = target.with_name(identity + "-repair-" + str(time.time_ns()))
        else:
            shutil.rmtree(target)
    target.parent.mkdir(parents=True, exist_ok=True)
    venv.EnvBuilder(with_pip=True).create(target)
    python = target / "bin/python"
    environment = os.environ.copy()
    environment.update(
        OMP_NUM_THREADS="1",
        OPENBLAS_NUM_THREADS="1",
        MKL_NUM_THREADS="1",
        TOKENIZERS_PARALLELISM="false",
    )
    for command in runtime_commands(python):
        subprocess.run(command, check=True, env=environment)
    installed = inspect_runtime(target)
    if not installed:
        raise RuntimeError("Optional runtime dependency verification failed")
    stamp = target / ".ready.json"
    pending = target / ".ready.pending"
    pending.write_text(
        json.dumps({"runtime_identity": identity, "installed_packages": installed})
    )
    os.replace(pending, stamp)
    temporary = cache / (".runtime-link-" + str(os.getpid()))
    try:
        temporary.unlink(missing_ok=True)
        temporary.symlink_to(target, target_is_directory=True)
        os.replace(temporary, pointer)
    finally:
        temporary.unlink(missing_ok=True)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--cache-dir", type=Path, default=cache_default())
    parser.add_argument("--download-models", action="store_true")
    parser.add_argument("--install-runtime", action="store_true")
    args = parser.parse_args()
    if not args.download_models and not args.install_runtime:
        print(
            json.dumps(
                {
                    "changed": False,
                    "model_bytes": sum(
                        item["size"]
                        for model in MANIFEST["models"].values()
                        for item in model["files"]
                    ),
                    "opt_in_required": True,
                }
            )
        )
        return
    supported, reason = runtime_compatibility()
    if not supported:
        raise RuntimeError(reason)
    cache = args.cache_dir.resolve()
    with setup_lock(cache):
        # Recheck under the lock; a concurrent setup may have completed already.
        if args.install_runtime:
            install_runtime(cache)
        if args.download_models:
            download_models(cache)
    print(
        json.dumps(
            {
                "installed_requested_optional_artifacts": True,
                "command_data_transmitted": False,
                "system_python_modified": False,
            }
        )
    )


if __name__ == "__main__":
    try:
        main()
    except Exception:
        print(
            json.dumps({"status": "unavailable", "reason": "optional_setup_failed"}),
            file=sys.stderr,
        )
        sys.exit(1)
