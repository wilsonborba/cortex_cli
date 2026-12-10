//! Explicit device-local policy and optional runtime setup. Never invoked by
//! the installer, chat content or a model-proposed command.
use super::commands::SafetyCommand;
use std::{
    fs,
    io::{self, Write},
    path::PathBuf,
    process::Command,
};
fn policy_path() -> Option<PathBuf> {
    super::update::cortex_config_root().map(|p| p.join("command-safety-policy"))
}
pub fn first_party_allowed() -> bool {
    match policy_path().map(fs::read_to_string) {
        Some(Ok(value)) => value.trim() == "first-party",
        Some(Err(error)) if error.kind() == io::ErrorKind::NotFound => true,
        // An unreadable or unknown saved privacy preference must never permit
        // transmission. Missing preferences use the authenticated local-first
        // first-party fallback requested by the owner.
        _ => false,
    }
}
pub fn execute(action: SafetyCommand, out: &mut impl Write) -> io::Result<()> {
    let cache = crate::dal::local::command_safety::cache()
        .ok_or_else(|| io::Error::other("No device cache directory is available."))?;
    match action {
        SafetyCommand::LocalOnly | SafetyCommand::FirstParty => {
            let path = policy_path().ok_or_else(|| {
                io::Error::other("No device configuration directory is available.")
            })?;
            fs::create_dir_all(path.parent().expect("policy parent"))?;
            let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&temporary)?;
            let value = if action == SafetyCommand::FirstParty {
                "first-party"
            } else {
                "local-only"
            };
            file.write_all(value.as_bytes())?;
            file.sync_all()?;
            fs::rename(temporary, path)?;
            writeln!(
                out,
                "Command assessment policy: {value}. Existing host permissions and explicit denials still apply."
            )?;
            if action == SafetyCommand::FirstParty {
                writeln!(
                    out,
                    "If local models cannot assess, the exact command, cwd, your task and bounded public tool observations may be sent to your authenticated first-party Cortex service. A completed local caution/risk verdict never requests a different verdict."
                )?;
            }
        }
        SafetyCommand::Status => {
            writeln!(
                out,
                "Advisory models can miss task constraints. Review the exact operation; existing Ask/Deny permissions remain authoritative."
            )?;
            writeln!(
                out,
                "Paired model bundle: {}",
                crate::dal::local::command_safety::bundle_fingerprint()
            )?;
            writeln!(
                out,
                "Command assessment: local first; policy {}.",
                if first_party_allowed() {
                    "first-party fallback allowed"
                } else {
                    "local-only (no assessment fallback request leaves this device)"
                }
            )?;
            writeln!(
                out,
                "Optional runtime: {}. Model cache persists across CLI updates.",
                if cache.join("runtime").exists() {
                    "installed; models/resources checked before use"
                } else {
                    "not installed"
                }
            )?;
            writeln!(
                out,
                "Setup is optional: cortex safety setup. It downloads pinned models/runtime into this user's cache; ordinary CLI install never installs them."
            )?;
        }
        SafetyCommand::Setup => {
            let bundle = crate::dal::local::command_safety::bundle(&cache)?;
            writeln!(
                out,
                "Installing the optional isolated command-assessment runtime and pinned local models. No command/task data is sent during setup."
            )?;
            out.flush()?;
            let status = Command::new("python3")
                .arg("-I")
                .arg(bundle.join("setup.py"))
                .arg("--cache-dir")
                .arg(&cache)
                .args(["--install-runtime", "--download-models"])
                .current_dir(bundle)
                .status()?;
            if !status.success() {
                return Err(io::Error::other(
                    "Optional setup did not complete. Existing permissions/manual review remain available; run cortex safety status.",
                ));
            }
            writeln!(
                out,
                "Optional setup complete. Restart an existing chat to load the installed runtime."
            )?;
        }
    }
    Ok(())
}
