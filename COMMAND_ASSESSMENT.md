# Command assessment and host permissions

Cortex evaluates the exact prepared command with both optional pinned models on the CLI machine first. Normal installation does not install a Python runtime or model weights. `cortex safety setup` is explicit and reuses the verified persistent cache across upgrades.

Authenticated actions use the existing first-party Cortex service only when local models cannot assess. `cortex safety policy local-only` disables that fallback; a saved strict preference is preserved. A valid local caution, risk or disagreement never requests a different verdict. Busy, timeout and failure cannot grant execution authority. Known credential arguments stay local/manual.

LANCET reports command effects and ShellKeeper reports task/approval-context observations independently; scores are never averaged into permission. Existing Ask and Deny are retained, with no dispatch while assessment is pending. Models can only tighten an existing Allow into manual review. Approval still covers the exact argv, cwd and action digest; no implicit shell evaluation or glob expansion is introduced.

These small advisory models can miss explicit task constraints. Real pinned CPU measurements on synthetic inference-only fixtures labeled both `pwd` and an inert `mv` safe under requested and contrary tasks. ShellKeeper unsafe probabilities were approximately 0.000547 vs 0.017741 for `pwd`, and 0.001642 vs 0.026039 for move vs keep-in-place; all remained below its published 0.5 threshold. No fixture command was executed. The threshold was not changed to fit tests. Preserve hard permissions and review the proposed operation yourself.

The CLI repository is authoritative for the worker and shared Rust protocol/supervisor. API fallback pins the exact CLI source snapshot and CI compares file hashes and bytes. Receipts include the compiled bundle digest, pinned model revisions, independent outcomes and source location. The client rejects a different bundle. No command/history is sent to a public ML provider or written to assessment diagnostics.
