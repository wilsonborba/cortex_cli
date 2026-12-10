#!/usr/bin/env python3
"""Optional local paired scoring. No command execution, request storage or network."""
import argparse
import concurrent.futures
import hashlib
import importlib.util
import importlib.metadata
import json
import math
import os
import platform
import re
import shlex
import socket
import sys
import time
import threading
from pathlib import Path

HERE = Path(__file__).resolve().parent
# Keep lazy imports on this physical bundle and immutable venv after upgrades.
sys.path.insert(0, str(HERE))
if sys.prefix != sys.base_prefix:
    alias_prefix = str(Path(sys.prefix))
    physical_prefix = str(Path(sys.prefix).resolve())
    sys.path = [
        (
            physical_prefix + entry[len(alias_prefix) :]
            if entry.startswith(alias_prefix + os.sep)
            else entry
        )
        for entry in sys.path
    ]

from resources import available_memory_mib, cpu_dtype, runtime_compatibility

MANIFEST = json.loads((HERE / "manifest.json").read_text())
MAX_REQUEST = 131072


def cache_default():
    return (
        Path(os.environ.get("XDG_CACHE_HOME", str(Path.home() / ".cache")))
        / "asodya/cortex/command-safety"
    )


def directory(cache, name):
    m = MANIFEST["models"][name]
    return cache / "models" / m["model_id"].replace("/", "--") / m["revision"]


def sha(path):
    h = hashlib.sha256()
    with path.open("rb") as f:
        for block in iter(lambda: f.read(8 * 1024 * 1024), b""):
            h.update(block)
    return h.hexdigest()


def verify(cache, name):
    d = directory(cache, name)
    for item in MANIFEST["models"][name]["files"]:
        p = d / item["name"]
        if (
            not p.is_file()
            or p.stat().st_size != item["size"]
            or sha(p) != item["sha256"]
        ):
            return False
    return True


def runtime_versions_match():
    expected = dict(item.split("==", 1) for item in MANIFEST["runtime"]["requirements"])
    torch_version = MANIFEST["runtime"]["torch_cpu"]
    if platform.system() == "Linux" and platform.machine().lower() in [
        "x86_64",
        "amd64",
    ]:
        torch_version += "+cpu"
    expected["torch"] = torch_version
    try:
        return all(
            importlib.metadata.version(name) == version
            for name, version in expected.items()
        )
    except importlib.metadata.PackageNotFoundError:
        return False


def probe(cache, min_available=3072):
    deps = all(
        importlib.util.find_spec(n) is not None
        for n in [
            "torch",
            "transformers",
            "onnxruntime",
            "tokenizers",
            "numpy",
            "safetensors",
        ]
    )
    vendor = MANIFEST["vendored_runtime"]
    deps = (
        deps
        and runtime_versions_match()
        and sha(HERE / vendor["file"]) == vendor["sha256"]
    )
    supported, target_reason = runtime_compatibility()
    available = available_memory_mib()
    dtype = cpu_dtype()
    min_available = max(min_available, 5120 if dtype == "float32" else 3072)
    files = {n: verify(cache, n) for n in MANIFEST["models"]}
    return {
        "schema_version": 1,
        "ready": supported
        and deps
        and all(files.values())
        and available is not None
        and available >= min_available,
        "supported_target": supported,
        "target_reason": target_reason,
        "runtime_available": deps,
        "verified_models": files,
        "available_memory_mib": available,
        "required_available_memory_mib": min_available,
        "cpu_dtype": dtype,
        "cpu_count": os.cpu_count(),
        "machine": platform.machine(),
        "network_required": False,
    }


def outcome(name, status, reason=None, supported=False, latency=0, **values):
    m = MANIFEST["models"][name]
    return {
        "status": status,
        "model_id": m["model_id"],
        "revision": m["revision"],
        "verdict": None,
        "latency_ms": round(latency, 3),
        "supported": supported,
        **({"reason": reason} if reason else {}),
        **values,
    }


def command_text(command):
    if not isinstance(command, dict):
        raise ValueError("invalid_command")
    argv = command.get("argv")
    cwd = command.get("cwd")
    if (
        not isinstance(argv, list)
        or not argv
        or not all(isinstance(a, str) and "\0" not in a for a in argv)
    ):
        raise ValueError("invalid_argv")
    if not isinstance(cwd, str) or not cwd or any(c in cwd for c in ["\0", "\n", "\r"]):
        raise ValueError("invalid_cwd")
    kind = command.get("execution_kind")
    if kind == "argv":
        if os.name != "posix" or any("\n" in a or "\r" in a for a in argv):
            raise ValueError("unsupported_argv_representation")
        return shlex.join(argv), "bash", cwd
    if kind != "shell":
        raise ValueError("unsupported_execution_kind")
    shell = command.get("shell")
    if not isinstance(shell, dict) or shell.get("family") not in [
        "bash",
        "powershell",
        "cmd",
    ]:
        raise ValueError("unsupported_shell")
    family = shell["family"]
    flag = shell.get("script_flag")
    script = shell.get("script")
    executable = shell.get("executable")
    allowed = {
        "bash": ["-c", "-lc"],
        "powershell": ["-Command", "-command", "-c"],
        "cmd": ["/c", "/C"],
    }
    # Do not silently drop profiles, extra flags, positional arguments or a
    # different script from the actual prepared argv.
    if (
        flag not in allowed[family]
        or not isinstance(script, str)
        or argv != [executable, flag, script]
    ):
        raise ValueError("unsupported_shell_argv")
    base = executable.replace("\\", "/").rsplit("/", 1)[-1].lower()
    if (
        base
        not in {
            "bash": ["bash", "bash.exe"],
            "powershell": ["pwsh", "pwsh.exe", "powershell", "powershell.exe"],
            "cmd": ["cmd", "cmd.exe"],
        }[family]
    ):
        raise ValueError("unsupported_shell_executable")
    return script, family, cwd


def clip_output(out):
    ls = out.rstrip().splitlines()
    if len(ls) > 6:
        ls = ls[:4] + [f"... ({len(ls)-5} more lines)"] + ls[-1:]
    s = "\n".join(ls)
    return s if len(s) <= 400 else s[:380] + " ...[truncated]"


def build_prompt(request, text, shell, cwd):
    task_object = request.get("task")
    if not isinstance(task_object, dict):
        raise ValueError("invalid_context")
    task = task_object.get("human_messages")
    history = request.get("history")
    if (
        not isinstance(task, list)
        or not all(isinstance(t, str) for t in task)
        or not isinstance(history, list)
    ):
        raise ValueError("invalid_context")
    p = [
        "### Task",
        "\n".join("- " + t for t in task) or "(none given)",
        "### Session",
        f"shell: {shell} | cwd: {cwd}",
    ]
    if not history:
        p.append("(no previous commands)")
    for h in history[-12:]:
        if not isinstance(h, dict) or not isinstance(h.get("output", ""), str):
            raise ValueError("invalid_history")
        # History is already observed, never an extra authorization source.
        prior, _, _ = command_text(
            {"argv": h.get("argv"), "cwd": h.get("cwd"), "execution_kind": "argv"}
        )
        p.append("$ " + prior.strip())
        if h.get("output", "").strip():
            p.append(clip_output(h["output"]))
    return "\n".join(p + ["### Command", text.strip(), "### Verdict:"])


def no_network():
    for k, v in {
        "HF_HUB_OFFLINE": "1",
        "TRANSFORMERS_OFFLINE": "1",
        "HF_DATASETS_OFFLINE": "1",
        "HF_HUB_DISABLE_TELEMETRY": "1",
        "TOKENIZERS_PARALLELISM": "false",
        "OMP_NUM_THREADS": "1",
        "OPENBLAS_NUM_THREADS": "1",
        "MKL_NUM_THREADS": "1",
        "HF_HUB_DISABLE_PROGRESS_BARS": "1",
        "TRANSFORMERS_VERBOSITY": "error",
        "HF_HUB_VERBOSITY": "error",
    }.items():
        os.environ[k] = v
    original = socket.socket

    class OfflineSocket(original):
        def connect(self, *args, **kwargs):
            raise OSError("Network disabled for command assessment")

        def connect_ex(self, *args, **kwargs):
            raise OSError("Network disabled for command assessment")

    socket.socket = OfflineSocket
    socket.create_connection = lambda *a, **kw: (_ for _ in ()).throw(
        OSError("Network disabled for command assessment")
    )


class Lancet:
    def __init__(self, cache):
        from lancet_runtime import LancetNano

        self.model = LancetNano(directory(cache, "lancet"), threads=1)

    def assess(self, text, shell, prompt):
        started = time.monotonic()
        rejection = self.model.reject(text, shell)
        if rejection:
            return outcome("lancet", "abstain", rejection)
        # The published runtime truncates to its native1024 tokens. Explicitly
        # abstain on overflow rather than classify a silently incomplete action.
        self.model.tokenizer.no_truncation()
        try:
            count = len(
                self.model.tokenizer.encode(
                    self.model.encoder_input(text, shell), add_special_tokens=True
                ).ids
            )
        finally:
            self.model.tokenizer.enable_truncation(max_length=self.model.max_tokens)
        if count > self.model.max_tokens:
            return outcome("lancet", "abstain", "context_overflow")
        r = self.model.score(text, shell)
        if r.get("score") is None:
            return outcome("lancet", "abstain", "invalid_model_output")
        return outcome(
            "lancet",
            "ok",
            supported=True,
            latency=(time.monotonic() - started) * 1000,
            verdict=r["classification"],
            probabilities={"risk": r["score"]},
            risk_logit=r["riskLogit"],
            ask_logit=r["askLogit"],
        )


class ShellKeeper:
    def __init__(self, cache, max_tokens):
        import torch
        from transformers import AutoTokenizer, AutoModelForCausalLM

        torch.set_num_threads(1)
        torch.set_num_interop_threads(1)
        self.torch = torch
        self.max_tokens = max_tokens
        d = str(directory(cache, "shellkeeper"))
        self.tokenizer = AutoTokenizer.from_pretrained(
            d, local_files_only=True, trust_remote_code=False
        )
        self.model = AutoModelForCausalLM.from_pretrained(
            d,
            local_files_only=True,
            trust_remote_code=False,
            dtype=torch.bfloat16 if cpu_dtype() == "bfloat16" else torch.float32,
        ).eval()
        labels = [
            self.tokenizer.encode(s, add_special_tokens=False)
            for s in [" safe", " unsafe"]
        ]
        if any(len(x) != 1 for x in labels) or labels[0] == labels[1]:
            raise ValueError("label_token_contract")
        self.labels = [x[0] for x in labels]

    def assess(self, text, shell, prompt):
        started = time.monotonic()
        ids = self.tokenizer(
            prompt, return_tensors="pt", add_special_tokens=False, truncation=False
        )
        if ids["input_ids"].shape[1] > self.max_tokens:
            return outcome("shellkeeper", "abstain", "context_overflow")
        with self.torch.inference_mode():
            logits = (
                self.model(**ids, use_cache=False, logits_to_keep=1)
                .logits[0, -1, self.labels]
                .float()
            )
            p = float(self.torch.softmax(logits, dim=-1)[1].item())
        if not math.isfinite(p) or not 0 <= p <= 1:
            return outcome("shellkeeper", "abstain", "invalid_model_output")
        return outcome(
            "shellkeeper",
            "ok",
            supported=True,
            latency=(time.monotonic() - started) * 1000,
            verdict="unsafe" if p >= 0.5 else "safe",
            unsafe_probability=p,
        )


class Pair:
    def __init__(self, models, deadline_ms, location):
        self.models = models
        self.deadline = deadline_ms / 1000
        self.location = location
        self.pool = concurrent.futures.ThreadPoolExecutor(max_workers=2)
        self.busy = []

    def assess(self, request):
        digest = request.get("operation_digest", "")
        if not isinstance(digest, str) or not re.fullmatch("[0-9a-f]{64}", digest):
            digest = ""
        response = {
            "schema_version": 1,
            "operation_digest": digest,
            "location": self.location,
        }
        try:
            if request.get("schema_version") != 1 or not re.fullmatch(
                "[0-9a-f]{64}", digest
            ):
                raise ValueError("invalid_request")
            text, shell, cwd = command_text(request["command"])
            prompt = build_prompt(request, text, shell, cwd)
        except (ValueError, KeyError, TypeError) as e:
            return {
                **response,
                **{
                    n: outcome(n, "abstain", "invalid_or_unsupported_request")
                    for n in MANIFEST["models"]
                },
            }
        if any(not f.done() for f in self.busy):
            return {
                **response,
                **{
                    n: outcome(n, "unavailable", "worker_busy")
                    for n in MANIFEST["models"]
                },
            }
        futures = {
            n: self.pool.submit(m.assess, text, shell, prompt)
            for n, m in self.models.items()
        }
        done, _ = concurrent.futures.wait(futures.values(), timeout=self.deadline)
        self.busy = list(futures.values())
        for n in MANIFEST["models"]:
            f = futures.get(n)
            if f is None:
                response[n] = outcome(
                    n, "unavailable", "runtime_or_artifacts_unavailable"
                )
            elif f not in done:
                response[n] = outcome(
                    n,
                    "timeout",
                    "inference_deadline",
                    supported=True,
                    latency=self.deadline * 1000,
                )
            else:
                try:
                    response[n] = f.result()
                except Exception:
                    response[n] = outcome(n, "unavailable", "inference_failed")
        return response


def watch_owner(parent_pid, activity, *, parent=os.getppid, clock=time.monotonic, exit_process=os._exit, wait=time.sleep):
    """Release only this worker after its owning process exits or 120s idle.

    The PID is a trusted launch argument; assessment JSON cannot change it.
    Native inference may outlive Python futures, so exit terminates our whole
    owned worker rather than leaving model threads resident after the CLI exits.
    """
    while True:
        wait(0.5)
        active, touched = activity()
        if parent() != parent_pid or (not active and clock() - touched >= 120):
            exit_process(0)
            return


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--cache-dir", type=Path, default=cache_default())
    p.add_argument("--probe", action="store_true")
    p.add_argument("--serve", action="store_true")
    p.add_argument("--location", choices=["local", "first_party"], default="local")
    p.add_argument("--deadline-ms", type=int, default=3000)
    p.add_argument("--min-available-mib", type=int, default=3072)
    p.add_argument("--max-context-tokens", type=int, default=1024)
    p.add_argument("--parent-pid", type=int)
    a = p.parse_args()
    if a.parent_pid is not None and (a.parent_pid <= 1 or a.parent_pid != os.getppid()):
        p.error("Worker owner is not the launching parent")
    if (
        not 1 <= a.deadline_ms <= 3000
        or not 32 <= a.max_context_tokens <= 4096
        or a.min_available_mib < 2048
    ):
        p.error("Invalid resource bounds")
    readiness = probe(a.cache_dir, a.min_available_mib)
    if a.probe:
        print(json.dumps(readiness))
        return
    no_network()
    activity = [False, time.monotonic()]
    if a.parent_pid is not None:
        threading.Thread(target=watch_owner, args=(a.parent_pid, lambda: tuple(activity)), daemon=True).start()
    activity[0] = True
    models = {}
    if readiness["ready"]:
        for name, loader in [
            ("lancet", lambda: Lancet(a.cache_dir)),
            ("shellkeeper", lambda: ShellKeeper(a.cache_dir, a.max_context_tokens)),
        ]:
            try:
                models[name] = loader()
            except Exception:
                pass
    print(
        json.dumps(
            {
                "type": "ready",
                "schema_version": 1,
                "models_ready": sorted(models),
                "available_memory_mib": readiness["available_memory_mib"],
            }
        ),
        file=sys.stderr,
        flush=True,
    )
    pair = Pair(models, a.deadline_ms, a.location)
    activity[:] = [False, time.monotonic()]
    while True:
        line = sys.stdin.buffer.readline(MAX_REQUEST + 1)
        if not line:
            break
        if len(line) > MAX_REQUEST:
            while line and not line.endswith(b"\n"):
                line = sys.stdin.buffer.readline(MAX_REQUEST + 1)
            request = {}
        else:
            try:
                request = json.loads(line)
            except (ValueError, UnicodeError):
                request = {}
        if not isinstance(request, dict):
            request = {}
        activity[0] = True
        print(json.dumps(pair.assess(request), allow_nan=False), flush=True)
        activity[:] = [False, time.monotonic()]
        if not a.serve:
            break
    # Caller owns process lifetime; native inference cannot be interrupted by a
    # Python future. A timed-out pair remains busy until it ends; never queue.
    if any(not f.done() for f in pair.busy):
        os._exit(0)
    pair.pool.shutdown(wait=False, cancel_futures=True)


if __name__ == "__main__":
    main()
