//! Stable release discovery and user-approved, in-place updates before chat starts.
use std::{
    env, fs,
    io::{self, BufRead, Write},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use reqwest::{blocking::Client, header::LOCATION, redirect::Policy};

const LATEST: &str = "https://github.com/wilsonborba/cortex_cli/releases/latest";
const TAG: &str = "https://github.com/wilsonborba/cortex_cli/releases/tag/v";
const INSTALLER: &str = include_str!("../../../scripts/install.sh");
const CURRENT: &str = env!("CARGO_PKG_VERSION");

fn version(value: &str) -> Option<[u32; 3]> {
    let mut parts = value.split('.');
    let mut result = [0; 3];
    for part in &mut result {
        let text = parts.next()?;
        if !text.bytes().all(|c| c.is_ascii_digit()) || (text.len() > 1 && text.starts_with('0')) {
            return None;
        }
        *part = text.parse().ok()?;
    }
    parts.next().is_none().then_some(result)
}

fn latest(timeout: Duration) -> io::Result<String> {
    let failure = || io::Error::other("Could not check the latest Cortex CLI release.");
    let client = Client::builder()
        .timeout(timeout)
        .redirect(Policy::none())
        .build()
        .map_err(|_| failure())?;
    let response = client.head(LATEST).send().map_err(|_| failure())?;
    if !response.status().is_redirection() {
        return Err(failure());
    }
    response
        .headers()
        .get(LOCATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix(TAG))
        .filter(|v| version(v).is_some())
        .map(str::to_owned)
        .ok_or_else(failure)
}

pub(super) fn cortex_config_root() -> Option<PathBuf> {
    env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            env::var_os("HOME")
                .map(|h| PathBuf::from(h).join(".config"))
                .filter(|p| p.is_absolute())
        })
        .map(|p| p.join("cortex"))
}

fn config_dir() -> Option<PathBuf> {
    cortex_config_root().map(|p| p.join("skipped-updates"))
}

fn auto_update_marker_in(root: Option<&Path>) -> Option<PathBuf> {
    root.map(|p| p.join("auto-update"))
}

pub fn auto_update_enabled() -> bool {
    let Some(path) = auto_update_marker_in(cortex_config_root().as_deref()) else {
        return false;
    };
    fs::read_to_string(path)
        .map(|v| matches!(v.trim(), "on" | "true" | "1"))
        .unwrap_or(false)
}

pub fn set_auto_update_enabled(enabled: bool) -> io::Result<()> {
    let Some(root) = cortex_config_root() else {
        return Err(io::Error::other("Missing configuration directory."));
    };
    fs::create_dir_all(&root)?;
    let path = root.join("auto-update");
    fs::write(path, if enabled { "on\n" } else { "off\n" })
}

fn install(release: &str) -> io::Result<PathBuf> {
    let exe = env::current_exe()?;
    if exe.file_name() != Some("cortex".as_ref()) {
        return Err(io::Error::other(
            "This executable needs to be installed as cortex to update in place.",
        ));
    }
    let status = Command::new("bash")
        .args([
            "-c",
            INSTALLER,
            "cortex-update",
            "--version",
            release,
            "--install-dir",
        ])
        .arg(
            exe.parent()
                .ok_or_else(|| io::Error::other("Missing install directory."))?,
        )
        .status()?;
    if !status.success() {
        return Err(io::Error::other("Cortex CLI update failed."));
    }
    Ok(exe)
}

pub fn manual(out: &mut impl Write) -> io::Result<()> {
    let release = latest(Duration::from_secs(8))?;
    if version(&release) <= version(CURRENT) {
        return writeln!(out, "Cortex CLI {CURRENT} is up to date.");
    }
    install(&release)?;
    writeln!(out, "Updated Cortex CLI {CURRENT} -> {release}.")
}

pub fn check_newer_release() -> io::Result<Option<String>> {
    let release = latest(Duration::from_secs(8))?;
    Ok((version(&release) > version(CURRENT)).then_some(release))
}

pub fn install_and_relaunch(release: &str, out: &mut impl Write) -> io::Result<()> {
    writeln!(out, "Updating Cortex CLI {CURRENT} -> {release}...")?;
    let exe = install(release)?;
    out.flush()?;
    Err(Command::new(exe).args(env::args_os().skip(1)).exec())
}

pub fn startup_if_auto_enabled(out: &mut impl Write) -> io::Result<()> {
    if !auto_update_enabled() {
        return Ok(());
    }
    let Ok(release) = latest(Duration::from_millis(2400)) else {
        return Ok(());
    };
    if version(&release) > version(CURRENT) {
        writeln!(out, "Updating Cortex CLI {CURRENT} -> {release}...")?;
        match install(&release) {
            Ok(exe) => {
                out.flush()?;
                return Err(Command::new(exe).args(env::args_os().skip(1)).exec());
            }
            Err(error) => {
                writeln!(out, "{error} Continuing with Cortex CLI {CURRENT}.")?;
            }
        }
    }
    Ok(())
}

fn offer(
    release: &str,
    current: &str,
    directory: Option<&Path>,
    input: &mut impl BufRead,
    out: &mut impl Write,
) -> io::Result<bool> {
    if version(release).is_none() || version(release) <= version(current) {
        return Ok(false);
    }
    let marker = directory.map(|p| p.join(release));
    if marker.as_ref().is_some_and(|p| p.is_file()) {
        return Ok(false);
    }
    writeln!(out, "Cortex CLI {release} is available.")?;
    loop {
        write!(
            out,
            "[i] Install now   [s] Skip this version   [Enter] Continue  "
        )?;
        out.flush()?;
        let mut line = String::new();
        input.read_line(&mut line)?;
        match line.trim().to_ascii_lowercase().as_str() {
            "i" | "1" => return Ok(true),
            "s" | "2" => {
                if directory.zip(marker.as_ref()).is_some_and(|(dir, path)| {
                    fs::create_dir_all(dir)
                        .and_then(|()| fs::File::create(path))
                        .is_ok()
                }) {
                    writeln!(
                        out,
                        "Skipped {release}. You’ll hear about the next release."
                    )?;
                } else {
                    writeln!(
                        out,
                        "Could not save that choice. Check your config directory permissions."
                    )?;
                }
                return Ok(false);
            }
            "" => return Ok(false),
            _ => continue,
        }
    }
}

pub fn startup(out: &mut impl Write) -> io::Result<()> {
    let Ok(release) = latest(Duration::from_millis(2400)) else {
        return Ok(());
    };
    if auto_update_enabled() && version(&release) > version(CURRENT) {
        writeln!(out, "Updating Cortex CLI {CURRENT} -> {release}...")?;
        match install(&release) {
            Ok(exe) => {
                out.flush()?;
                return Err(Command::new(exe).args(env::args_os().skip(1)).exec());
            }
            Err(error) => {
                writeln!(out, "{error} Continuing with Cortex CLI {CURRENT}.")?;
                return Ok(());
            }
        }
    }
    if offer(
        &release,
        CURRENT,
        config_dir().as_deref(),
        &mut io::stdin().lock(),
        out,
    )? {
        match install(&release) {
            Ok(exe) => {
                out.flush()?;
                // Re-enter before login or chat initialization with the original options.
                return Err(Command::new(exe).args(env::args_os().skip(1)).exec());
            }
            Err(error) => writeln!(out, "{error} Continuing with Cortex CLI {CURRENT}.")?,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn skip_persists_for_exact_release_and_install_is_explicit() {
        let dir = env::temp_dir().join(format!("cortex-update-test-{}", rand::random::<u64>()));
        let mut output = Vec::new();
        let ask = |v, answer: &[u8], output: &mut Vec<u8>| {
            offer(v, "0.3.2", Some(&dir), &mut io::Cursor::new(answer), output).unwrap()
        };
        assert!(!ask("0.3.3", b"s\n", &mut output));
        output.clear();
        assert!(!ask("0.3.3", b"i\n", &mut output));
        assert!(output.is_empty());
        assert!(ask("0.3.10", b"i\n", &mut output));
        for v in ["0.3.2", "0.2.99", "0.3.4-rc.1", "../0.3.4", "0.03.4"] {
            output.clear();
            assert!(!ask(v, b"i\n", &mut output));
            assert!(output.is_empty());
        }
        fs::remove_dir_all(dir).unwrap();
    }
}
