# Cortex CLI

Cortex in the terminal for Linux, macOS and Termux on Android 8 or newer. Sign in through the normal Asodya
browser flow, then use an inline conversation or print one answer.

In interactive chat, type `/attach "/path/to/my screenshot.png"` and press Enter. Then type your question and press Enter. Repeat `/attach` for additional files. For a single prompt, run `cortex --attach "./my screenshot.png" -p "What does this show?"`. In Android Remote, use the paperclip.

## Agent activity and execution

Interactive supervised mode shows the actual command and working directory before approval. Completed tools show observed status, duration and a short output preview. Ctrl+O opens full tool output and file diffs; `/logs` adds backend pipeline and connection diagnostics. Model availability updates the live status. The compact footer shows selected model, effort, directory, Remote state and the server's context estimate when available. Raw private provider thinking is not displayed as an activity summary.

API 2.13.2 or newer is required for local supervised approvals while phone Remote control is off. Older APIs could reserve then cancel an unapproved action because they tried to publish it into a phone-only stream; the CLI conservatively waited and the backend returned tool idle error 1062. Upgrading the API fixes this reservation path without replaying uncertain commands or bypassing approvals. Error 1061 is the tool turn deadline; 1062 is missing tool progress. Inspect the work history before retrying a turn with uncertain effects.

Tool output masking affects presentation only. Original argv, approval authority and submitted tool results remain intact. The terminal masks recognizable authorization/API-key/password fields; avoid printing credentials in commands or files.

`cortex inspect-directory --json PATH` also runs directly without signing in. It measures fresh directory metadata, follows a symlink only for the requested root, and never follows descendant symlinks or reads file contents. It caps traversal at100,000entries,128levels and5seconds. The JSON reports inaccessible entries and incomplete coverage. Its regular-file byte sum counts hard links per entry and is distinct from allocated disk usage. In an agent turn, the provider selects the actual executable/path from runtime facts and the existing supervised command approval is required.

## Build and install

Install Rust 1.91.1 or newer with Cargo, rustfmt and Clippy. From this repository:

```sh
cargo build --locked --release
cargo install --locked --path .
cortex --help
cortex --version
```

Install the latest published stable Linux or macOS release with the public
installer command:

```sh
curl -fsSL https://cortex.asodya.com/install.sh | bash
```

The default installer selects a standard command directory already on your
`PATH`, so you can run `cortex` immediately. Termux uses `$PREFIX/bin`.
Linux/macOS prefer a writable user bin directory already on `PATH`; otherwise,
installation in `/usr/local/bin` can request your normal `sudo` password.
The installer does not edit shell profiles. If no standard directory is on
`PATH`, it stops with instructions instead of reporting an unusable installation.
Use `--install-dir /absolute/path` for an explicit destination; then run the
printed absolute command if that directory is outside `PATH`.

Packages cover x86_64 and arm64 Linux, Intel and Apple silicon macOS, and native
x86_64/arm64 Termux. Desktop packages build on their matching native platform;
Termux packages use the pinned Android NDK and Bionic ABI. iOS is not a CLI
package target. The installer verifies SHA-256 checksums, archive contents and
executable startup before atomic replacement. It does not verify a release signature.

Cargo installs `cortex` into its bin directory. Add that directory to your `PATH`.
No account or provider credential is needed for `--help` or `--version`.
A versioned release installer is available in `scripts/install.sh`.
Preview the selected asset and destination without network access or writes:

```sh
scripts/install.sh --version 0.1.0 --dry-run
```

For each native release build, stage its executable and checksum entry without
publishing anything:

```sh
scripts/package-release.sh --version 0.1.0 --target x86_64-unknown-linux-gnu \
  --binary target/release/cortex --output-dir /path/to/release-staging --dry-run
```

Run once per target in the same staging directory after reviewing the output.
The package script writes a one-file archive and appends its SHA-256 entry to
`SHA256SUMS`; release upload and tagging remain owner-controlled. A stable
version tag matching `Cargo.toml` runs the native build matrix. A manual
workflow run builds the selected ref using its `Cargo.toml` version, so candidate
assets can be checked before making a release tag. After all four desktop and two Android builds
pass, the workflow uploads a `cortex-release-v<version>` artifact containing the
six versioned archives and one complete `SHA256SUMS` file. Per-target build
artifacts are also retained for 14 days. The workflow does not publish a GitHub
Release.

The installer is usable only after an owner-authorized release publishes the
matching archive and `SHA256SUMS` file. It does not edit shell configuration or
sign in to Asodya. Linux release binaries require glibc 2.39 or newer and use the system D-Bus
and ALSA runtime libraries. A Secret Service session with an unlocked keyring is needed to keep
credentials between runs; microphone capture uses the system ALSA audio device.

Linux builds also need the D-Bus and ALSA development packages plus `pkg-config`.
Debian and Ubuntu provide these as `libdbus-1-dev`, `libasound2-dev` and
`pkg-config`. macOS uses the system Keychain for credentials and CoreAudio for
microphone capture. Voice transcription downloads a local model on first use.
The HTTP and app-context adapters use Rust cryptography.

## CLI updates

Interactive startup checks the public stable CLI release before sign-in. Press
`i` and Enter to install it and reopen Cortex with the same arguments, or `s`
and Enter to skip that release across launches. Enter by itself continues for
this launch. Each skipped release is remembered under
`$XDG_CONFIG_HOME/cortex/skipped-updates` (default `~/.config/cortex/skipped-updates`).
Run `cortex update` to install the latest stable release even if you skipped it.
The updater verifies the package and replaces the running executable in its
original installation directory. Scripted prompts, version and help skip the check.

## Sign in

```sh
cortex login
cortex logout
```

Open the printed link. Check that the browser shows the same four-character code.
Sign in, return to the terminal and press Enter. Each Enter sends one Finish
request. The CLI does not poll. If login is not finished, complete it in the
browser and press Enter again. Type `cancel` or send end-of-input to cancel the
pending login through the gateway.

The success message shows the approximate login location when available. A country
code is used when no localized country name is available. Unknown location shows
`Logged in`.

On Termux, Cortex saves your login in the app-private directory using an
AES-GCM key in Android Keystore. Both the key and the encrypted session survive
CLI binary updates. After upgrading from 0.3.2 or earlier, sign in once to
create that saved session. Clearing Termux app data also clears this login.
Provider key storage, telemetry consent and microphone dictation are unavailable
on Termux. The CLI does not use mock storage or save tokens in plain files.
Desktop microphone and keyring support remain available as described below.

The OS keyring stores only this device session. Linux needs an unlocked Secret
Service keyring; macOS uses Keychain. An update or a new install keeps the
saved session. The macOS releases are signed with one stable identity, so the
"Always Allow" answer to the Keychain prompt stays valid after an update. The
first signed release asks one more time, because the saved items still trust
the earlier unsigned binary. On Linux, the system asks for the keyring password
only when the keyring is locked, for example in a session that did not unlock
it at login. The CLI never saves credentials in a plain
file. If secure storage is unavailable, the session stays in process memory and
the next process must sign in again. `logout` revokes only the current session.
If the gateway does not confirm logout, credentials remain for an explicit retry.

Asodya sign-in does not grant access to external provider subscriptions. There is
no Asodya API-key login option. Native login must be enabled in the deployed
gateway and auth application. Local contract tests do not verify that deployment.

## External providers

Use your own API key for a supported provider. This key is separate from the
Asodya session. The CLI asks for the key without terminal echo and stores it in
the OS keyring. It does not read keys from shell arguments, environment
variables, or files.

```sh
cortex provider set openrouter
cortex provider set openai
cortex provider set anthropic
cortex provider set gemini
cortex provider list
cortex provider remove openai
cortex --print 'Explain this idea' --provider openai --model <model-id>
```

The provider name and model ID select a documented API-key request. The CLI
does not sign in to another provider account, use another product's token, or
register a provider account. Provider charges follow the user's provider terms.
OpenRouter uses the authenticated Cortex conversation route (API 2.14.0 or later),
including history, supported image attachments and supervised tools. Select a
model with `cortex --provider openrouter --model openai/gpt-4.1-mini` or enter
`/model openrouter` to inspect the current catalog, then
`/model openrouter:<provider/model>` to select it. The catalog shows usable
context/output limits and advertised capabilities. `/stats session` reports the
provider-measured cost for calls in the displayed output records; missing or
partial cost is explicit. Output-limit errors retain partial answers and measured
usage, and incomplete tool arguments never execute.

Other direct-provider compatibility modes send one text prompt and print one
complete answer without Cortex history or tools.

Use these provider API guides to create keys and select model IDs:

- [OpenRouter API authentication](https://openrouter.ai/docs/api/reference/authentication)
- [OpenAI API keys](https://platform.openai.com/api-keys)
- [Anthropic API keys](https://console.anthropic.com/settings/keys)
- [Gemini API keys](https://ai.google.dev/gemini-api/docs/api-key)

The requests use the [OpenRouter chat API](https://openrouter.ai/docs/api/api-reference/chat/create-a-chat-completion),
[OpenAI chat API](https://developers.openai.com/api/reference/resources/chat/subresources/completions/methods/create),
[Anthropic Messages API](https://platform.claude.com/docs/en/api/messages/create),
and [Gemini generateContent API](https://ai.google.dev/api/generate-content).

## Chat

```sh
cortex
cortex --print 'Explain this idea'
cortex --continue
cortex resume
cortex resume <chat-id>
cortex --conversation <chat-id>
cortex --remote-control
cortex --permissions read-only
cortex --permissions project
cortex --dangerously-skip-permissions
cortex --web
```

`-p`, `-c` and `-r` are the short forms. `--resume` also selects a chat by ID.
Continue selects the most recently updated top-level CLI conversation. `cortex
resume` opens an inline list; `cortex resume <chat-id>` resumes a saved CLI
conversation directly. An explicit conversation shows its full saved history
before the next prompt.

Press Enter to send the prompt. Pasted line breaks stay in the prompt and do not
send it. Compact mode shows the current step while working. When it finishes, the prompt and answer stay in the transcript. Ctrl+O opens or closes the session work history. Use PageUp and PageDown to browse, or type `/logs` to include connection diagnostics. The footer shows the conversation, launch directory and remote connection status. Input source labels appear above the prompt. Saved messages without source metadata use the label Input.
Files appear under the input that attached them. A remote session shows filenames, media types, and byte counts when Cortex returns them. Older servers and files with unavailable metadata show the file ID. Ctrl+O includes the authenticated Cortex download address. Sign in with an account that has access to the file.
Type `/` to browse implemented commands; use Up/Down to choose, Tab to
complete, and Esc to close suggestions. `/help` lists commands. `/settings`
shows the current chat settings and account defaults for new chats, and `/stats` opens a short overview with bordered tables and colored bars. Use `/stats session`, `/stats usage`, `/stats runs`, or `/stats timing` for details. Page through the view with PgUp/PgDn and close it with Esc. `/resume` lists saved CLI conversations and
`/resume <number|ID|title>` selects one without starting a model turn. `/model`
lists the current Cortex model catalog and `/model <id>` selects an available
profile for the next prompt. `/web on|off|fast|medium|deep`, `/memory on|off`,
and `/thinking on|off` set canonical next-input options; `/effort low|medium|high` sets reasoning effort, `/memory local|global|off` controls recall scope, `/update` installs the latest CLI release immediately, `/auto-update on|off` toggles automatic updates on startup, and `/topic <text>` sets
the memory topic and `/topic clear` clears it. Bare `/web`, `/memory`, and
`/thinking` show their settings. `/rc on` enables phone control for the current
signed-in session, and `/quit` ends the CLI. Ctrl+T only shows or hides thinking
text actually provided by the server; it does not change generation mode.
Phone prompts use the same remote-safe commands. The phone can resume an owned
top-level CLI conversation by sending `/resume <UUID>` while the CLI is idle;
the CLI verifies its saved history and shares that conversation before
confirming the switch. Unknown commands are reported instead of being sent to
the model.
Elapsed time uses the clock. A recent average appears only when the server
supplies one. Ctrl+D exits an empty prompt. Normal terminal selection and copy
work without mouse capture or an alternate screen.

`--remote-control` keeps the interactive CLI connected to the Cortex phone
session while it runs. Prompts sent from the phone enter the same chat, and
existing file IDs attached by the phone are passed through as references; the
phone attachment references do not trigger arbitrary local file uploads. Progress and answer text are sent back to the
phone. The CLI must remain open and signed in for remote control to work. A
phone cancellation requests the same server cancellation as Ctrl+C. Phone
approval responses are acknowledged in the terminal.

Print mode writes answer text to stdout. Login prompts use stderr when needed.
It does not add terminal colours to the answer. Set `NO_COLOR` to disable colour
in the interactive client.

Ctrl+C requests cancellation once the server accepts an output. If the
connection fails after acceptance, the client reconnects to that exact output
and continues after the last received event. It never resends a prompt on a
connection failure. Before acceptance, Ctrl+C disconnects; the remote request
may continue. Resume a running conversation without a new prompt to replay and
follow its output. Interactive sessions can read/search project files, propose
changes, run approved commands and delegate bounded child work. The CLI records
operations and results in the session work history.

The default permission mode is `ask`: project reads run directly; changes,
commands and child work ask for a decision. `--permissions read-only` denies
local changes, commands and delegation. `--permissions project` permits verified
project file changes while arbitrary commands still ask, since a working
directory alone does not contain a process. `--dangerously-skip-permissions`
removes these repeated approval prompts for the local session. The selected mode
is visible and operation notices remain visible; commands use your existing OS
account permissions. Child operations retain the same local policy.

When a choice changes the result, Cortex can stop and ask you to decide. The
card shows the question, the recommended option with its reason, and one
alternative. Choose option 1 or 2 with the arrow keys and Enter or with `1` and
`2`, or choose option 3 and type a different instruction. Nothing runs for a
decision; Cortex receives your answer and continues. Typed prompts can ask for a
decision in every mode except `--dangerously-skip-permissions`. Phone prompts
do not ask for one. Ctrl+C still stops the turn.

Local execution does not require `--remote-control`. Its action binding remains
separate from phone discovery and control. These agent features require a Cortex
backend that explicitly supports the current agent protocol. Print mode does not perform local execution. Direct-provider compatibility
other than OpenRouter remains text-only and does not accept web flags.

Interactive agent requests reuse caller-scoped Cortex memory retrieval.
`--web` also enables the existing Cortex web-research flow for the session.
Project instructions come from `AGENTS.md` between the Git project root and the
invocation directory. Only those instruction files are attached as bounded,
caller-owned temporary context; this instruction loader does not upload a whole
repository or include `.env` files. Oversized or unreadable instructions stop submission explicitly
and keep the draft for correction. Instructions cannot change the selected
execution mode.

Hold Space to dictate into the prompt, then edit the transcript before pressing
Enter. Esc cancels recording. Audio is captured in memory and transcribed on the
device; it is not written to disk or sent to a service. The multilingual
`small-q5_1` model downloads on first voice use from the public whisper.cpp model
repository and is SHA-256 checked before it is kept in the user cache. Remove it
with `cortex voice --remove-model`.

The CLI probes for Kitty keyboard press/release support. Kitty, Alacritty, foot,
Ghostty, Rio and WezTerm with `enable_kitty_keyboard` enabled can use
press/release detection, so recording starts after a short hold and stops on
release. Other terminals use key-repeat detection: a short press inserts a
space, holding starts recording when repeat events begin, and recording stops
after repeat events pause. This fallback timing depends on the terminal and
operating system keyboard repeat settings.

## Checks

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
cargo build --locked --release
```

Run the same commands on macOS with its native Rust toolchain. Apple
silicon uses `aarch64-apple-darwin`; Intel Macs use `x86_64-apple-darwin`.
On macOS with Rust 1.91.1 installed:

```sh
rustup run 1.91.1 cargo fmt --all -- --check
rustup run 1.91.1 cargo clippy --locked --all-targets -- -D warnings
rustup run 1.91.1 cargo test --locked --all-targets
rustup run 1.91.1 cargo build --locked --release
./target/release/cortex --help
./target/release/cortex --version
```

Use a native Apple silicon or Intel Mac for its architecture. A Linux build does
not verify macOS linking or runtime behavior.

## Structure

`src/core` holds settings and diagnostics. `src/dal` holds local and remote data
adapters. `src/domain` holds business models and services. `src/presentation/cli`
separates commands, handlers, formatters and machine outputs. `src/app.rs` composes
the application, and `src/main.rs` starts it.

The CLI writes ordinary terminal output. It does not enter an alternate screen.

### Restored work

In a saved permanent chat, Ctrl+O shows public work by original output, including
recorded command output and file diffs. PgUp/PgDn scroll; Ctrl+L loads earlier
input turns while preserving the current scroll position. Validated child work
is shown with its own output/status. Viewing history never reruns an operation.
Approval and executor claim do not imply successful execution; unavailable legacy
results and unreported operation durations are labeled explicitly.

Portable release speech workers use a fixed CPU baseline rather than the
build runner's native instruction set. Release CI checks the generated Whisper
CMake/compiler settings and runs the exact executable on synthetic speech with
the pinned local model before packaging. This QA-only model download does not
change the normal installer or existing user model caches. See
`scripts/portable-voice-build.py` and `scripts/smoke-voice-worker.py`; the latter
requires an explicit `--download-model` if its verified cache is absent.
