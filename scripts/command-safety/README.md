# Optional paired command models

This portable private stdio adapter runs on the CLI host first. It never executes a command, logs or stores request data, sends an inference request, or grants execution authority. The same pinned bundle can run on the authenticated first-party fallback when the CLI policy permits it. A completed local assessment, including review/risky or disagreement, must not cause remote submission.

The base CLI needs none of these Python packages. Explicit optional setup uses an isolated environment and one persistent XDG cache, preserved across CLI upgrades:

```
python3 setup.py --install-runtime --download-models
$XDG_CACHE_HOME/asodya/cortex/command-safety/runtime/bin/python worker.py --probe
$XDG_CACHE_HOME/asodya/cortex/command-safety/runtime/bin/python worker.py --serve
```

The default XDG cache root is `~/.cache`. Setup downloads only pinned artifacts, verifies SHA256 and length, and atomically installs them. It never receives command/context. Runtime packages are version pinned, CPU only, and installed outside system Python. Supported runtime setup requires Python3.12+. The shellkeeper config declares Transformers5.18.0; using an older version could misread its rope parameters. No custom HF model code is enabled.

`--probe` does not install or contact the network. It checks dependencies, every pinned artifact checksum, available RAM and CPU metadata. Unknown free-memory accounting is unavailable, rather than assuming total RAM is free. The initial conservative available-RAM floor is3GiB with nativeBF16 CPU support, or5GiB forFP32 CPU fallback; the trusted supervisor may raise it; eligibility and real peak memory must be measured before enabling a host. Two inference workers each use one CPU thread. CPU dtype is reported by probe: nativeBF16 when supported, otherwise the same pinned weights are cast locally toFP32. No GPU/Prism lifecycle is used. One pair is admitted at a time; a timed-out native inference leaves the worker busy, so requests never accumulate.

`--serve` warms models once and emits content-free stderr readiness JSON. The supervisor must bound startup separately (30seconds default); only then apply the warm inference deadline (maximum3seconds). Stdout contains exactly one response JSON per input line. The supervisor must verify `models_ready` includes both names, kill/reap only its owned worker on timeout/exit, and retain model-cache files. `--location local|first_party` is trusted process configuration, not a caller-selected provider. Inputs are bounded at128KiB; ShellKeeper has an explicit token budget (default1024, maximum4096), and overflow abstains without silently truncating human intent. No silent reinterpretation of unsupported shell argv is allowed.

The shared request/response schema is v1, with an opaque64-hex `operation_digest`, exact argv/cwd/execution kind and explicit shell script, verified human messages only, and observed history. The two outputs are independent. LANCET uses its published shell-tagged ONNX encoder, float64 NumPy head and shipped raw-logit bands; its diagnostic ask head does not set the band. It abstains on unsupported shell, >8192UTF8bytes or >1024tokens. ShellKeeper uses the publisher's plain prompt without chat template, last12actual commands, output clipped to6lines/400characters, and softmax over the single ` safe`/` unsafe` next-token logits. Its binary label at0.5 is a model label, not a caller policy threshold. The caller retains mode, claims, approval, sandbox and action-digest binding.

Source pins: [LANCET](https://huggingface.co/fingerthief/lancet-nano/tree/abcaec3ace31c33f45a142ac9ed982a76888f9da), [ShellKeeper](https://huggingface.co/hizkifw/shellkeeper-0.6b/tree/f18972425907cfaedf9ad6eae8d2606c905b0030). The reviewed upstream LANCET runtime is vendored unchanged with license/notice. Models are advisory and have known coverage gaps; missing/timeout/abstain/disagreement cannot authorize execution. Only small benign synthetic strings should be used for local acceptance; commands are never run by this adapter.
