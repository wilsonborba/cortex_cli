## 0.13.3

- Update the Annotations API caller in `src/dal/remote/annotations.rs` from `/me/notes/{note_id}?view=typed` to `/notes/{note_id}?view=typed` (PR #35, closes #34).
- Leave Cortex's own `/me/settings` and `/me/events` routes unchanged.

## 0.13.2

- Move the embedded terminal brand assets into `src/presentation/cli/assets/` and update `src/presentation/cli/brand.rs` asset paths to match.
- Move the Android Keystore Java bridge `SessionCipher.java` into `src/dal/local/` beside `session_android.rs` and update `build.rs` to match.

## 0.13.1

- Add rich inline and block terminal Markdown rendering across streaming, `Ctrl+O` expand/collapse, `/resume`, and terminal resize (headings, bold, italic, strikethrough, inline code, blue underlined OSC 8 links without duplicating `url`, nested/ordered/checkbox lists, blockquotes, horizontal rules, syntax-highlighted fenced code blocks, and Unicode box-drawn tables).
- Clear stale approval, decision, and delegation prompts immediately when the underlying turn or action has expired instead of looping on confirmation errors.
- Keep `human_messages` synchronized across active steers, child tasks, and pre-accept failures, and retry once from server history on `409` during first-party command-safety checks.
- Unwrap structured JSON `commentary` payloads stored in `public_work` so resumed conversations show plain commentary text instead of raw JSON objects.
- Account for wider `Input › ` and `Phone › ` prompt prefixes when wrapping the first line of user messages inside the neutral grey band, and align live permission notices with the standard two-space margin.

## 0.13.0

- Unify live conversation turns, execution items, assistant answers, and saved history into a chronological `TranscriptStore` rendered directly in place.
- Change `Ctrl+O` to expand and collapse details in place inside the active conversation instead of opening a separate alternate-screen work view, keeping `/logs` available on demand for session diagnostics.
- Replace raw backend phase receipts and diagnostic dumps in primary conversation and `/resume` history with concise structured activity items (`Explored`, commands, diffs, subagents, commentary, and measured directory counts).

## 0.12.3

- Remove all fixed 92, 96, 120, 144, and 160-column horizontal width clamps across user message bands, assistant prose, fenced code/diffs, task progress, explored groups, session logs, and `/resume` pickers so the entire conversation fills the dynamic terminal width identically to the input bar and separator rules.

## 0.12.2

- Enforce a unified `LayoutMetrics::from_terminal` right-edge guard across composer rules, footer, task progress, suggestions, approvals, and work inspect views so lines never wrap onto an unintended line.
- Render expanded `Ctrl+O` and `/logs` inspect views in a dedicated alternate-screen pane while keeping the main conversation chronological above the input bar.
- Emit turn completion once per turn in both primary output and `WorkLog`, and reset `task_progress` cleanly per turn without rendering finished checklists inside the active spinner.

## 0.12.1

- Replace the blue-tinted input composer and user message bands with neutral grey backgrounds in dark and light terminal themes, including exact xterm-256 grayscale ramp values when truecolor is not active.
- Give typed user text stronger, readable foreground contrast while keeping the `>` prompt and empty composer placeholders (`Message Cortex`, `Steer active turn...`, `Steer Cortex...`) softer even when `COLORFGBG` is unset.

## 0.9.11

- Discover /connect from the slash menu, or use /connect openrouter. Choose a provider, enter a masked device key, verify it through Cortex without a model generation, and choose a model for this chat or explicitly save an account default for new chats. Existing keys survive failed replacement checks; disconnecting changes only the device keyring. Requires API2.16 for guided verification/account model defaults.
- Make the saved-conversation selector compact and stable: aligned short local dates, explicit title ellipses, selected-row marker, separate New conversation action, viewport bounds and clear navigation verbs. Narrow terminals show the selected date separately.
- Escape cancels the generated /rc on offer without retaining a connect command in the composer. Recording uses a shorter quiet label on narrow terminals and omits the redundant dictate hint while capturing.

## 0.9.10

- Keep the intentionally unavailable Android/Termux voice adapter compatible with the recording display interface. No microphone or synthetic meter is enabled there. Version0.9.9 failed its Android build gate and was not published.

## 0.9.9

- Preserve every approved command argument literally, including tilde, glob, variable and pipe characters; resolve only the declared working directory. The compact resume picker navigates the full fetched list and restores the conversation surface after closing.

- Remove special directory-inspector promotion from runtime profiles. Explicit `inspect-directory` utility compatibility remains, with readable metadata approval/output presentation; it does not establish general harness acceptance.
- Distinguish non-JSON HTTP failures, keep connection interruption/recovery diagnostics in /logs and show one degraded footer indicator and preserve the existing action binding. Bare `/rc` while off offers an explicit `/rc on` connect action.
- Buffer work/composer frames, skip unchanged redraws, anchor older work pages to their events, and update only the live recording row when the remaining layout is unchanged. Render scalar context diagnostics with readable labels and shared seconds/minutes/hours durations.
- Show recording level from recent captured PCM peak/RMS, retain measured levels across capture-lock contention, expose quiet/silent state and truthful transcribe/cancel cues without logging raw audio.
- Restore owner-checked saved phases and bounded retained command proposals/result-delivery receipts without dispatching tools. Detailed retained events can expire; unavailable details are explicitly identified.

## 0.9.8

- Show reduced context by default once per accepted event, distinguishing directly included turns, lossy summaries and omitted/partial coverage. Keep declared scalar details in /logs without copying unexpected text fields.
- Preserve saved failure/cancellation status when restoring history, including explicit output-limit 1076 alongside the retained partial answer.

## 0.9.7

- Restore saved chat effort, memory, thinking and web overrides when reopening or switching conversations. Apply account defaults only to inherited fields, and preserve an explicit startup web flag. If defaults cannot be loaded during a conversation switch, retain the current conversation instead of carrying its settings into another one.
- Show exact included/available history and source counts when context is reduced. Retain declared scalar coverage details in /logs, including history outside the fetched cache, while excluding unexpected text fields. This reports omission; it does not claim history compaction.

## 0.9.6

- Select OpenRouter models in normal Cortex conversations with `/model openrouter` and `/model openrouter:<provider/model>`, or `--provider openrouter --model <provider/model>`. Reuse authenticated sessions, history, supported attachments and supervised tools; read the separate provider key from the OS keyring only for selected external requests.
- Require the backend's provider catalog and explicit acceptance before using the provider route. Show advertised model capabilities/limits and provider-reported session cost, distinguishing unreported or partial cost from zero.
- Explain output-limit and context-limit outcomes explicitly. A truncated provider tool request never executes; partial public answers and measured usage remain available.

## 0.9.5

- Add per-request `inspect-directory --json PATH` for bounded recursive metadata measurements: file/directory counts, regular-file byte sum, largest files and filename extensions. Resolve a symlink root once; open descendants relative to directory FDs without following symlinks. Permission errors and count/depth/time limits remain explicit. Byte sum is not allocated disk usage; file contents are never read.
- Advertise the actual inspector executable in runtime facts so the provider may choose it through the existing exact-argv approval/claim/result path. No path or benchmark answer is hardcoded.
- Label assembled-only context estimates as Base context and explain typed no-progress1069 errors. API2.13.4 is recommended for observation-driven continuation and the inspector selection guidance.

## 0.9.4

- Applied file replacements return a real change summary and diff from the verified preimage, including added/removed full-line counts and explicit final-newline markers. Oversize diffs include an explicit bounded-preview omission notice without changing local completion status. The conversation preview and Ctrl+O display line numbers and +/- colors. Unapproved shell operators and globs remain literal argv.

## 0.9.3

- Show completed command/file actions, observed exit status, duration and an output preview in the conversation; Ctrl+O retains full output and diffs. Pipeline diagnostics stay in /logs. Model availability updates one live status rather than repeating history rows.
- Compact the footer into the actual model, effort, working directory, Remote state and server context estimate when available. Clear the saved-conversation picker after selection or cancellation.
- Explain tool idle/deadline errors and preserve uncertain-execution safeguards. Raw private provider thinking is not shown as public action text.
- Requires API 2.13.2 to correct local supervised action reservations when phone Remote control is off.

## 0.9.2

- Restored transcripts keep verified Phone/Web input labels across all history pages. Local, legacy and unknown input origins use a neutral Input label (#28).

# Changelog

## 0.9.1

- Search saved conversations by title or ID, select multi-digit numbers, and keep Enter aligned with the highlighted row after arrow navigation. The picker fits narrow terminals without leaving wrapped rows (#30).

## 0.9.0

- Attached files appear with their input in live and resumed conversations. Ctrl+O shows attachment details and the authenticated download address. The /settings command shows both the current chat and defaults for new chats.

## 0.8.1

- When the OS keyring does not give Cortex its saved Asodya session, the CLI now says so before it asks you to sign in. On macOS, choose Always Allow when Keychain asks; on Linux, unlock the keyring. Before, the CLI started a new sign-in without a reason, so a Keychain prompt and the Asodya password looked like one request.

## 0.8.0

- Each tool turn tells Cortex about your computer: host, operating system, kernel, CPU, threads, memory, GPU, disks, shell, user, temporary directory and the known commands in your PATH. It also lists the first entries of your working directory, your home directory and `/`. The CLI reads this once when it starts and does not run the commands it finds.
- Small models get the paths and the facts first, so they know the computer before the first tool call.
- Needs Cortex API 2.10.0 or later.

## 0.7.0

- When a choice changes the result, Cortex can stop and ask you to decide. The card shows the question, the recommended option with its reason, and one alternative.
- Choose option 1 (Recommended) or option 2 with the arrow keys and Enter or with `1` and `2`. Option 3 takes a typed instruction. Nothing runs for a decision; Cortex receives your answer and continues. Ctrl+C still stops the turn.
- Typed prompts ask for decisions in every mode except `--dangerously-skip-permissions`. Phone prompts do not.
- Needs Cortex API 2.9.0 or later (tool protocol `mapped-v3`).

## 0.6.0

- The approval card shows the command or file change, the reason Cortex gives, the risk level (High, Medium or Low) and a short explanation of the risk.
- Choose with the arrow keys and Enter, with `1` to `3`, or with `Y` and `N`. Option 3, "No, and tell Cortex what to do instead", takes a typed instruction, and Cortex receives it with the rejection.
- A rejection tells Cortex that nothing ran. Auto run uses the same guarded policy decision as the approval card.
- Needs Cortex API 2.8.5 or later to show the reason.

## 0.5.0

- `/settings` shows the account chat defaults and `/settings <effort|memory|web|thinking> <value>` changes them. `/status` shows the current chat. `/resume` is listed in the CLI catalog and stays hidden on the phone.
- Sign macOS release binaries with one stable identity, so the Keychain keeps "Always Allow" across updates.
- Tool results now say if a command ran or not: file not found, permission denied, read only mode, protected path, working directory not available, program not started, or ran with no output. `~` in command arguments expands to the home directory.
- Send the client OS, working directory and home directory with each tool turn, so the model does not guess another path. Needs Cortex API 2.8.4 or later.
- `/attach` accepts audio and video files, waits up to 10 minutes for an upload and shows the exact upload error.

## 0.4.2

- Do not fail active tool turns with `InvalidInput` when a model passes an external or non-existent directory during target instruction loading (`AGENTS.md`).
- Expand leading `~/` paths safely for `run_command` policy checks and working-directory preimages (while keeping sensitive paths such as `~/.ssh` blocked).
- Allow `run_command` directories outside the current workspace (such as `/tmp` or `~/.cache`) to proceed to owner approval (`ExecutionNotice::OutsideProject`) instead of rejecting before confirmation.

## 0.4.1

- Register `/update` as an interactive slash command and include it in `/help` and autocomplete suggestions.
- Fix `/effort`, `/memory on|off`, and `/memory local|global` per-chat override persistence to use `effort_override` and `memory_scope_override` in `PATCH /chats/{id}/settings`.
- Sync `cli_auto_update` from `/me/settings` and run auto-update cleanly on interactive launch when enabled remotely, while surfacing account-sync errors on `/auto-update`.
- Update `slash::tests::remote_catalog_is_bounded_and_derived_from_remote_safe_registry_entries` and configure CI tag pushes (`v*`) to publish GitHub Releases automatically.

## 0.4.0

### Features
- Add `/effort low|medium|high`, `/memory off|local|global`, `/settings`, and `/auto-update on|off` commands synchronized with account defaults and per-chat overrides.
- Support up to 10 permanent file attachments (`MAX_ATTACHMENTS = 10`, `temporary = false`) across PDF, images, `.docx`, `.doc`, CSV, JSON, and code files.
- Replace text-only `/resume` and startup `cortex resume` menus with an interactive Up/Down arrow picker (plus start-new-chat option) and hide `/resume` from Android remote suggestions.
- Subscribe to `/me/events` SSE and handle `404` deleted conversations cleanly by resetting to a fresh prompt.
- Persist CLI auto-update preference locally and sync with `/me/settings`, plus send `workspace_path` when registering CLI remote sessions.
- Enforce sensitive-path protection, package/network command confirmation, untrusted-source taint tracking, and OS/tool-flag grounding.

## 0.3.4

- Flush streamed Remote AnswerPart chunks promptly without waiting for 1 KiB buffers so CLI and Remote clients receive responses closer together.
- Stop Remote listener reconnect loops cleanly when a session is deleted on the server (error 1051).

## 0.3.3

- Interactive startup offers to install a new stable CLI release immediately or skip that exact version until the next release. Run `cortex update` to install a skipped release.
- Native Termux now keeps the device session across CLI restarts and upgrades using Android Keystore.

## 0.3.2

Compact chat shows one live step and clears it on completion. Ctrl+O toggles session work history. /logs includes connection diagnostics. The footer displays the session and connection, and prompts carry separate source labels. Resume by number, ID or title. View bordered statistics and colored bars in a dismissible panel with named detail groups.

## 0.3.1

- Attach local images and documents to the next terminal prompt with `/attach <path>`.

## 0.3.0

### Features
- Resume saved CLI conversations from startup, the command palette, or a connected phone
- Keep CLI and phone conversation history synchronized with accepted turns and child-task progress
- Render usage, run, timing, and current-chat metrics as compact terminal tables and token bars

### Fixes
- Bind accepted chats before publishing remote transcript updates
- Keep resume selection limited to owned top-level CLI conversations

## 0.2.5

### Features
- Mark submitted prompts separately from assistant answers
- Keep CLI conversations in CLI-scoped history

### Fixes
- Ignore remote cancellations for a different active output
- Retry terminal remote status after transient delivery errors

## 0.2.4

### Features
- Add slash command palette and thinking toggle
- Add Cortex session controls


### Fixes
- Correlate remote slash command results
- Hide command activation without visible choices
- Bound remote command result events


### Maintenance
- Synchronize CortexCLI 0.2.3 release


### Tests
- Lock command result status contract

## 0.2.3

### Features
- Add Android Termux adapters


### Fixes
- Expose cortex on PATH and package native Termux targets
- Preserve spaces and clarify process-only login


### Maintenance
- Synchronize CortexCLI 0.2.2 release
- Prepare CLI 0.2.3

## 0.2.2

### Features
- Route model text through terminal styles


### Fixes
- Separate approval choices from action previews
- Polish command previews and approval focus
- Honor no-color and distinguish skipped operations
- Label pre-claim cancellation as not run
- Integrate reviewed approval and terminal presentation
- Format streamed responses and bound compact terminal panels
- Render chat failures consistently
- Integrate CortexCLI 0.2.2


### Maintenance
- Synchronize CLI 0.2.1 release metadata
- Prepare cortex cli 0.2.2
- Finalize cli 0.2.2 changelog
- Validate CortexCLI 0.2.2
- Stage CortexCLI 0.2.2
- Prepare CortexCLI 0.2.2 stable release
- Release CortexCLI v0.2.2


### Tests
- Add terminal fixtures for response errors and compact layout


### refactor
- Simplify streaming prefix detection

## 0.2.1

### Documentation
- Generate CLI 0.2.1 release notes


### Features
- Enable selected notes in chat
- Activate reviewed selected-note context


### Maintenance
- Integrate CLI 0.2.1
- Prepare CLI 0.2.1 stable release
- Release CLI v0.2.1

## 0.2.0

### Documentation
- Update 0.2.0 release notes


### Features
- Define local execution policy and scoped project context
- Derive welcome branding from the Asodya image
- Use the selected dense ASCII brand renditions
- Improve inline chat and operation transcript
- Enforce execution modes and replay-safe local tool sessions
- Reuse Cortex retrieval and parent-bound child streams
- Compose Codex visual styling with the local harness
- Integrate operation transcript and safe replay handling
- Collect bounded instructions for explicit targets
- Bind workspace context deferrals to tool calls
- Defer scoped actions and track tool deadlines
- Integrate reviewed agentic harness for 0.2.0


### Fixes
- Retire finished approvals and reconcile accepted local outcomes
- Suppress whisper backend diagnostics
- Keep expanded output and multiline turns aligned
- Retain permission mode in compact header
- Show known command termination signals
- Bound command output and reject special files
- Preserve command output edges and safe file handles
- Preserve contiguous UTF-8 command output
- Retire accepted context calls and bind resumes
- Keep pending approvals alive with progress
- Isolate approval deadlines by action


### Maintenance
- Merge CLI v0.1.0 back to development
- Merge CLI v0.1.0 back to feature/main
- Prepare 0.2.0 release
- Integrate CLI 0.2.0 delivery
- Prepare CLI 0.2.0 stable release
- Release CLI v0.2.0


### Tests
- Align terminal fixture with accepted-result protocol
- Add bounded real ASR fixture gate

## 0.1.0

### Documentation
- Document owner Mac verification without hosted CI
- Clarify public macOS build instructions
- Merge bootstrap review corrections
- Update terminal chat changelog
- Record provider safety and explicit telemetry consent
- Record verified CLI release preparation
- Record partial write outcome fix
- Record reviewed local voice input (#10)
- Record reviewed subagent workflow
- Update selected-note omissions changelog
- Record reviewed selected note context (#7)
- Document public installer command
- Clarify installer platform readiness
- Record reviewed package and installer changes


### Features
- Add native Asodya sign-in and OS keyring storage
- Merge native Asodya sign-in
- Add Cortex chat streaming and inline activity view
- Use accepted output identity for cancellation and reconnect
- Merge inline terminal chat
- Add phone control for interactive sessions
- Consume typed tool requests
- Execute output-bound approved tool actions
- Add external provider API key support
- Integrate reviewed external provider adapters
- Add explicit consent-gated CLI usage tracking
- Integrate explicit consent and fixed usage payloads
- Prepare checksum-verified release tooling
- Prepare verified CLI installation artifacts
- Consume bounded child runs in CLI
- Add local hold-to-talk input (#10)
- Integrate reviewed local speech input (#10)
- Integrate reviewed bound child execution and approvals (#5)
- Add explicit Annotations note selection
- Attach selected notes as temporary context


### Fixes
- Discard invalid successful handoffs before session storage
- Keep narrow terminal activity details readable
- Correlate streamed results with the selected conversation
- Keep terminal title readable on light backgrounds
- Bound read and search behavior
- Retry remote approval decisions safely
- Retry owned phone approval acknowledgement
- Canonicalize approval action digest
- Bound and sanitize provider responses
- Reject unsafe release archives
- Clean archive after manifest publish failure
- Report partial file action writes accurately
- Stop voice capture and cancel transcription
- Discard transcript after accepted cancellation
- Stop fallback voice recording after pause
- Preserve bound child lifecycle through parent EOF
- Keep child tracked through parent stream errors
- Retain child until terminal confirmation
- Retain child confirmation through common cleanup (#5)
- Bind turn events to confirmed child turns
- Disclose omitted selected-note blocks
- Emit terminal when turn stream never starts
- Normalize release archive ownership


### Maintenance
- Initialize feature integration branch
- Bootstrap Cortex CLI layers and native build checks
- Merge Cortex CLI bootstrap
- Refresh sign-in formatting and changelog
- Update selected notes changelog
- Record remote turn lifecycle review
- Integrate native CLI release artifacts (#8)
- Integrate reviewed CLI v0.1.0
- Prepare CLI v0.1.0


### Tests
- Reject mismatched native handoff credentials in fixtures
- Cover chat history scope and fractional timestamps
- Verify terminal detail toggle states through real key input
- Cover replayed prompt deduplication
- Verify cursor reconnect behavior
- Verify first remote approval decision wins
- Cover local cancellation and transcript privacy
- Cover parent error with live child tracker


### ci
- Package native release artifacts on version tags
- Assemble verified cross-platform release candidate
- Build candidate artifacts on feature branch pushes
- Gate release packaging on installer fixtures


### merge
- Refresh accepted base for approval tools
- Refresh voice input from accepted feature base
- Refresh selected notes from accepted feature base


### refactor
- Keep chat resume rules in the domain service
- Share gateway settings with the chat transport

