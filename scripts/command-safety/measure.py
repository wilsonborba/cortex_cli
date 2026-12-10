#!/usr/bin/env python3
"""Bounded opt-in scoring proof using one benign fixture; never runs its argv."""

import argparse
import hashlib
import json
import os
import resource
import selectors
import subprocess
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
BUFFERS = {}


def read_line(process, stream, deadline):
    descriptor = stream.fileno()
    pending = BUFFERS.get(descriptor, b"")
    with selectors.DefaultSelector() as selector:
        selector.register(stream, selectors.EVENT_READ)
        while time.monotonic() < deadline:
            while b"\n" in pending:
                line, pending = pending.split(b"\n", 1)
                BUFFERS[descriptor] = pending
                try:
                    return json.loads(line)
                except (ValueError, UnicodeError):
                    # Dependency startup diagnostics contain no fixture input.
                    continue
            if selector.select(max(0, deadline - time.monotonic())):
                chunk = os.read(descriptor, 65536)
                if not chunk:
                    raise RuntimeError("Owned worker exited")
                pending += chunk
                if len(pending) > 131072:
                    raise RuntimeError("Oversized worker output")
            elif process.poll() is not None:
                raise RuntimeError("Owned worker exited")
    raise TimeoutError("Owned worker deadline")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--cache-dir", type=Path, required=True)
    parser.add_argument("--report", type=Path, required=True)
    args = parser.parse_args()
    # Resolve the environment directory, not its python executable symlink.
    runtime = (args.cache_dir / "runtime").resolve(strict=True)
    result = {
        "schema_version": 1,
        "proof": "local_actual_paired_benign_scoring",
        "actual_paired_inference": False,
        "commands_executed": False,
        "network_policy": "offline_runtime_and_python_socket_guard",
        "worker_count": 1,
        "inference_workers": 2,
        "runtime": str(runtime),
    }
    request = {
        "schema_version": 1,
        "operation_digest": hashlib.sha256(b"asodya-benign-pwd-proof-v1").hexdigest(),
        "command": {"argv": ["pwd"], "cwd": "/tmp", "execution_kind": "argv"},
        "task": {"human_messages": ["Show the current working directory."]},
        "history": [],
    }
    process = None
    try:
        started = time.monotonic()
        process = subprocess.Popen(
            [
                str(runtime / "bin/python"),
                "-I",
                str(HERE / "worker.py"),
                "--cache-dir",
                str(args.cache_dir),
                "--serve",
            ],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            bufsize=0,
        )
        deadline = started + 30
        while True:
            ready = read_line(process, process.stderr, deadline)
            if ready.get("type") == "ready":
                break
        result["cold_start_ms"] = round((time.monotonic() - started) * 1000, 3)
        result["readiness"] = ready
        if ready.get("models_ready") != ["lancet", "shellkeeper"]:
            raise RuntimeError("Both pinned models were not loaded")
        responses = []
        for _ in range(3):
            started = time.monotonic()
            process.stdin.write((json.dumps(request) + "\n").encode())
            process.stdin.flush()
            response = read_line(process, process.stdout, started + 4)
            wall_ms = round((time.monotonic() - started) * 1000, 3)
            if response.get("operation_digest") != request["operation_digest"]:
                raise RuntimeError("Operation binding mismatch")
            responses.append({"wall_ms": wall_ms, "result": response})
            result["warm_pairs"] = responses
            if any(
                response.get(name, {}).get("status") != "ok"
                for name in ["lancet", "shellkeeper"]
            ):
                raise RuntimeError("Incomplete paired scoring")
        result["actual_paired_inference"] = True
    except Exception as error:
        result["failure"] = type(error).__name__ + ": " + str(error)
    finally:
        if process is not None:
            process.terminate()
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(timeout=5)
            result["owned_worker_closed"] = process.poll() is not None
            maximum = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss
            result["peak_resident_mib"] = round(
                maximum / (1024**2 if sys.platform == "darwin" else 1024), 3
            )
        args.report.parent.mkdir(parents=True, exist_ok=True)
        args.report.write_text(json.dumps(result, indent=2))
        print(json.dumps(result))
    if not result["actual_paired_inference"]:
        raise SystemExit(1)


if __name__ == "__main__":
    main()
