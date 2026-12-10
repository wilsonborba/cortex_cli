//! Plain terminal output. No alternate screen or terminal mode changes.

use crate::core::settings;

pub fn help() -> String {
    let help = "Cortex - command-line client for macOS and Linux\n\nUsage: cortex [COMMAND] [OPTIONS]\n\nStart without options for an inline conversation.\n\nCommands:\n  inspect-directory --json PATH  Measure directory metadata without reading file contents\n  update                 Install the latest stable CLI release\n  login                  Sign in to Asodya through the browser\n  logout                 Sign out of this device\n  resume [ID]            Pick or resume a saved CLI conversation\n  provider set NAME      Save a provider API key in the OS keyring\n  provider list          Show configured providers\n  safety status          Show local command-assessment policy/runtime\n  safety setup           Install optional pinned local assessment models\n  safety policy local-only|first-party\n                         Choose where command/task context may be assessed\n  provider remove NAME  Remove a provider API key\n  voice --remove-model   Remove the downloaded voice model\n\nOptions:\n  -p, --print TEXT        Send one prompt and print its answer\n      --provider NAME    Use openrouter, openai, anthropic or gemini\n      --model ID         Provider model identifier (use with --provider)\n  -c, --continue          Continue the most recent Cortex chat\n  -r, --conversation ID  Resume a Cortex chat (--resume is an alias)\n      --remote-control   Allow the phone to control this CLI session\n      --permissions MODE  read-only, ask (default), or project\n      --dangerously-skip-permissions\n                         Run local tools without approval prompts\n      --web              Include Cortex web research in this session\n  --attach PATH           Attach a local image or document (repeatable)\n  --note-id UUID          Select one Annotations note as chat context\n  -h, --help              Show this help\n  -V, --version           Show the version\n\nOpenRouter uses Cortex for print and interactive chat (--provider openrouter --model ID). Other external providers require --print, --provider and --model. In chat, /model openrouter lists external models through Cortex. In chat, use /attach PATH to attach a file and /resume to choose a saved conversation; hold Space to dictate text; Esc cancels. Ctrl+O toggles session work history (/logs includes connection diagnostics); Ctrl+D exits the prompt.\n";
    if cfg!(target_os = "android") {
        help.replace("macOS and Linux", "Termux (Android 8 or newer)")
            .replace("In chat, hold Space to dictate text; Esc cancels. ", "")
            .replace(
                "  voice --remove-model   Remove the downloaded voice model\n",
                "",
            )
            + "\nTermux saves the login using Android Keystore. Provider keys, telemetry consent and microphone dictation are unavailable.\n"
    } else {
        help.to_owned()
    }
}

pub fn version() -> String {
    format!("{} {}", settings::APP_NAME, settings::VERSION)
}
