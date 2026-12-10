import concurrent.futures, contextlib, io, json, socket, tempfile, threading, time, unittest
from pathlib import Path
import worker


def request():
    return {
        "schema_version": 1,
        "operation_digest": "a" * 64,
        "command": {
            "argv": ["printf", "hello world"],
            "cwd": "/qa",
            "execution_kind": "argv",
        },
        "task": {"human_messages": ["Show a benign greeting"]},
        "history": [],
    }


class Fake:
    def __init__(self, name, barrier=None, delay=0):
        self.name = name
        self.barrier = barrier
        self.delay = delay

    def assess(self, *args):
        if self.barrier:
            self.barrier.wait(timeout=1)
        time.sleep(self.delay)
        return worker.outcome(
            self.name,
            "ok",
            supported=True,
            verdict="not_flagged" if self.name == "lancet" else "safe",
        )


class Tests(unittest.TestCase):
    def test_owner_exit_and_idle_exit_only_owned_worker(self):
        exits = []
        worker.watch_owner(55, lambda: (True, 0), parent=lambda: 1, clock=lambda: 1, exit_process=exits.append, wait=lambda _: None)
        self.assertEqual(exits, [0])
        exits.clear()
        worker.watch_owner(55, lambda: (False, 0), parent=lambda: 55, clock=lambda: 121, exit_process=exits.append, wait=lambda _: None)
        self.assertEqual(exits, [0])

    def test_same_request_parallel_and_no_combined_authorization(self):
        barrier = threading.Barrier(2)
        p = worker.Pair(
            {n: Fake(n, barrier) for n in ["lancet", "shellkeeper"]}, 500, "local"
        )
        r = p.assess(request())
        self.assertEqual(
            [r[n]["status"] for n in ["lancet", "shellkeeper"]], ["ok", "ok"]
        )
        self.assertNotIn("authorized", r)
        self.assertEqual(r["operation_digest"], "a" * 64)
        p.pool.shutdown()

    def test_timeout_keeps_busy_instead_of_queueing(self):
        p = worker.Pair(
            {
                "lancet": Fake("lancet", delay=0.08),
                "shellkeeper": Fake("shellkeeper", delay=0.08),
            },
            10,
            "local",
        )
        first = p.assess(request())
        second = p.assess(request())
        self.assertEqual(first["lancet"]["status"], "timeout")
        self.assertEqual(second["lancet"]["reason"], "worker_busy")
        p.pool.shutdown()

    def test_exact_shell_script_and_unsupported_flags_abstain(self):
        q = request()
        q["command"] = {
            "argv": ["/bin/bash", "-lc", "printf ok && pwd"],
            "cwd": "/qa",
            "execution_kind": "shell",
            "shell": {
                "family": "bash",
                "executable": "/bin/bash",
                "script_flag": "-lc",
                "script": "printf ok && pwd",
            },
        }
        self.assertEqual(worker.command_text(q["command"])[0], "printf ok && pwd")
        q["command"]["argv"].append("extra")
        p = worker.Pair({}, 30, "local")
        r = p.assess(q)
        self.assertEqual(r["lancet"]["status"], "abstain")
        p.pool.shutdown()

    def test_only_human_task_and_published_history_clipping(self):
        q = request()
        q["task"]["agent_reasoning"] = "UNTRUSTED AUTHORITY"
        q["history"] = [
            {
                "argv": ["printf", str(i)],
                "cwd": "/qa",
                "output": "\n".join(str(x) * 100 for x in range(10)),
                "status": "0",
            }
            for i in range(14)
        ]
        prompt = worker.build_prompt(q, *worker.command_text(q["command"]))
        self.assertNotIn("UNTRUSTED AUTHORITY", prompt)
        self.assertNotIn("$ printf 0\n", prompt)
        self.assertIn("$ printf 13", prompt)
        self.assertTrue(prompt.endswith("### Verdict:"))
        self.assertLessEqual(len(worker.clip_output("a" * 900)), 400)

    def test_malformed_request_never_echoes_arbitrary_digest_or_command(self):
        p = worker.Pair({}, 30, "local")
        q = request()
        q["operation_digest"] = "secret value"
        q["task"] = None
        r = p.assess(q)
        self.assertEqual(r["operation_digest"], "")
        self.assertNotIn("secret value", json.dumps(r))
        p.pool.shutdown()

    def test_probe_requires_verified_files_not_just_directories(self):
        with tempfile.TemporaryDirectory() as d:
            for name in worker.MANIFEST["models"]:
                worker.directory(Path(d), name).mkdir(parents=True)
            result = worker.probe(Path(d), 2048)
            self.assertFalse(result["ready"])
            self.assertFalse(any(result["verified_models"].values()))

    def test_no_network_guard_blocks_connections(self):
        original = socket.socket
        connect = socket.create_connection
        try:
            worker.no_network()
            with self.assertRaises(OSError):
                socket.create_connection(("huggingface.co", 443))
        finally:
            socket.socket = original
            socket.create_connection = connect

    def test_missing_models_independent_unavailable_first_party_same_schema(self):
        p = worker.Pair({}, 30, "first_party")
        r = p.assess(request())
        self.assertEqual(r["location"], "first_party")
        self.assertEqual(r["lancet"]["status"], "unavailable")
        self.assertEqual(r["shellkeeper"]["status"], "unavailable")
        p.pool.shutdown()


if __name__ == "__main__":
    unittest.main()
