//! Facts about the computer that runs the CLI tools. The CLI reads them once
//! and sends them with each tool turn, so the model knows the computer, its
//! hardware and its main directories before it plans a tool call.

use serde_json::{Value, json};
use std::{
    fs,
    io::Read,
    path::Path,
    process::{Command, Stdio},
    sync::OnceLock,
    thread,
    time::{Duration, Instant},
};

/// The API rejects a profile that is larger than its limits, so these limits
/// stay below the API limits.
const MAX_VALUE_CHARS: usize = 200;
const MAX_ENTRY_CHARS: usize = 100;
const MAX_DIR_ENTRIES: usize = 32;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(2);
/// Commands that tell the model which tools it can use. The CLI only looks
/// for them in PATH; it does not run them.
const KNOWN_COMMANDS: &[&str] = &[
    "git", "python3", "pip3", "cargo", "rustc", "go", "java", "gcc", "clang", "make", "cmake",
    "docker", "podman", "flutter", "dart", "node", "npm", "curl", "wget", "ssh", "rg", "jq",
    "sqlite3", "psql", "adb", "brew", "apt", "dnf", "pacman", "pkg",
];

/// The profile of this computer, read once per CLI process.
pub fn system_profile(cwd: &Path, home: Option<&Path>) -> Value {
    static PROFILE: OnceLock<Value> = OnceLock::new();
    PROFILE.get_or_init(|| collect(cwd, home)).clone()
}

fn collect(cwd: &Path, home: Option<&Path>) -> Value {
    let mut facts = Vec::new();
    let mut fact = |name: &str, value: Option<String>| {
        let value = value.and_then(|value| {
            if name == "dir_inspector" {
                (value.chars().count() <= MAX_VALUE_CHARS && !value.chars().any(char::is_control))
                    .then_some(value)
            } else {
                clean(&value, MAX_VALUE_CHARS)
            }
        });
        if let Some(value) = value {
            facts.push(json!({"name": name, "value": value}));
        }
    };
    fact("host", host());
    fact("os", os_release());
    fact("kernel", kernel());
    fact("arch", Some(std::env::consts::ARCH.to_string()));
    fact("cpu", cpu());
    fact(
        "threads",
        thread::available_parallelism()
            .ok()
            .map(|threads| threads.to_string()),
    );
    fact("memory", memory());
    fact("gpu", gpu());
    fact("disks", disks());
    fact("shell", std::env::var("SHELL").ok());
    fact(
        "user",
        std::env::var("USER")
            .or_else(|_| std::env::var("LOGNAME"))
            .ok(),
    );
    fact("temp", Some(std::env::temp_dir().display().to_string()));
    fact("commands", commands());
    let inspector = std::env::current_exe().ok();
    #[cfg(test)]
    let inspector = std::env::var_os("CORTEX_QA_CLI_INSPECTOR")
        .map(std::path::PathBuf::from)
        .or(inspector);
    fact("dir_inspector", inspector.map(|path| format!("{} inspect-directory --json PATH: recursive counts, logical bytes, largest files and extensions; bounded, metadata only.", serde_json::to_string(&path.to_string_lossy()).unwrap_or_default())));

    // The API cuts a long note from its end, so the most useful listing
    // comes first: the working directory, then home, then `/`.
    let root = Path::new("/");
    let mut dirs = Vec::new();
    if cwd != root && Some(cwd) != home {
        dirs.push(list_dir(cwd));
    }
    if let Some(home) = home.filter(|home| *home != root) {
        dirs.push(list_dir(home));
    }
    dirs.push(list_dir(root));
    json!({"facts": facts, "dirs": dirs.into_iter().flatten().collect::<Vec<_>>()})
}

/// One line of text without control characters, cut to `max` characters.
fn clean(value: &str, max: usize) -> Option<String> {
    let value = value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| !c.is_control())
        .take(max)
        .collect::<String>();
    (!value.is_empty()).then_some(value)
}

/// The output of a short command, or `None` when it fails or takes too long.
fn output(program: &str, args: &[&str]) -> Option<String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + COMMAND_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let mut text = String::new();
    child.stdout.take()?.read_to_string(&mut text).ok()?;
    Some(text)
}

fn read(path: &str) -> Option<String> {
    fs::read_to_string(path).ok()
}

fn host() -> Option<String> {
    read("/proc/sys/kernel/hostname")
        .or_else(|| output("hostname", &[]))
        .map(|host| host.trim().to_string())
}

fn os_release() -> Option<String> {
    if cfg!(target_os = "android") {
        return output("getprop", &["ro.build.version.release"])
            .map(|version| format!("Android {}", version.trim()));
    }
    if cfg!(target_os = "macos") {
        let name = output("sw_vers", &["-productName"])?;
        let version = output("sw_vers", &["-productVersion"])?;
        return Some(format!("{} {}", name.trim(), version.trim()));
    }
    read("/etc/os-release").and_then(|text| parse_os_release(&text))
}

fn kernel() -> Option<String> {
    read("/proc/sys/kernel/osrelease")
        .or_else(|| output("uname", &["-r"]))
        .map(|kernel| kernel.trim().to_string())
}

fn cpu() -> Option<String> {
    if cfg!(target_os = "macos") {
        return output("sysctl", &["-n", "machdep.cpu.brand_string"]);
    }
    read("/proc/cpuinfo")
        .and_then(|text| parse_cpuinfo(&text))
        .or_else(|| output("getprop", &["ro.soc.model"]))
}

fn memory() -> Option<String> {
    if cfg!(target_os = "macos") {
        let bytes = output("sysctl", &["-n", "hw.memsize"])?
            .trim()
            .parse::<u64>()
            .ok()?;
        return Some(format!("{} total", gib(bytes)));
    }
    read("/proc/meminfo").and_then(|text| parse_meminfo(&text))
}

fn gpu() -> Option<String> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    output("lspci", &[]).and_then(|text| parse_lspci(&text))
}

fn disks() -> Option<String> {
    output("df", &["-kP"]).and_then(|text| parse_df(&text))
}

fn commands() -> Option<String> {
    let path = std::env::var_os("PATH")?;
    let dirs = std::env::split_paths(&path).collect::<Vec<_>>();
    let found = KNOWN_COMMANDS
        .iter()
        .filter(|name| dirs.iter().any(|dir| dir.join(name).is_file()))
        .copied()
        .collect::<Vec<_>>();
    (!found.is_empty()).then(|| found.join(" "))
}

fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
}

fn parse_os_release(text: &str) -> Option<String> {
    let value = |key: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
            .map(|value| value.trim().trim_matches('"').to_string())
            .filter(|value| !value.is_empty())
    };
    value("PRETTY_NAME").or_else(|| value("NAME"))
}

fn parse_cpuinfo(text: &str) -> Option<String> {
    ["model name", "Hardware", "Processor", "cpu model"]
        .iter()
        .find_map(|key| {
            text.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                (name.trim() == *key && !value.trim().is_empty()).then(|| value.trim().to_string())
            })
        })
}

fn parse_meminfo(text: &str) -> Option<String> {
    let kib = |key: &str| {
        text.lines().find_map(|line| {
            line.strip_prefix(key)?
                .strip_prefix(':')?
                .split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()
        })
    };
    let total = kib("MemTotal")?;
    Some(match kib("MemAvailable") {
        Some(available) => format!(
            "{} total, {} available",
            gib(total * 1024),
            gib(available * 1024)
        ),
        None => format!("{} total", gib(total * 1024)),
    })
}

fn parse_lspci(text: &str) -> Option<String> {
    let gpus = text
        .lines()
        .filter_map(|line| {
            let (_, rest) = line.split_once(' ')?;
            let (class, name) = rest.split_once(": ")?;
            [
                "VGA compatible controller",
                "3D controller",
                "Display controller",
            ]
            .contains(&class)
            .then(|| compact_gpu(name))
        })
        .collect::<Vec<_>>();
    (!gpus.is_empty()).then(|| gpus.join("; "))
}

/// A GPU name without the words that do not help the model.
fn compact_gpu(name: &str) -> String {
    let name = name.trim();
    let name = match name.rfind(" (rev ") {
        Some(at) if name.ends_with(')') => &name[..at],
        _ => name,
    };
    name.replace(" Corporation", "")
        .replace(" Technologies Inc.", "")
}

/// Mounted devices with size and free space, from `df -kP`.
fn parse_df(text: &str) -> Option<String> {
    let mut seen = Vec::new();
    let disks = text
        .lines()
        .skip(1)
        .filter_map(|line| {
            let fields = line.split_whitespace().collect::<Vec<_>>();
            if fields.len() < 6 || !fields[0].starts_with("/dev/") || seen.contains(&fields[0]) {
                return None;
            }
            seen.push(fields[0]);
            let total = fields[1].parse::<u64>().ok()?;
            let free = fields[3].parse::<u64>().ok()?;
            Some(format!(
                "{} {} total {} free",
                fields[5..].join(" "),
                gib(total * 1024),
                gib(free * 1024)
            ))
        })
        .take(6)
        .collect::<Vec<_>>();
    (!disks.is_empty()).then(|| disks.join("; "))
}

/// The first entries of one directory: visible entries first, then hidden
/// ones, each in name order. A directory name ends with `/`.
fn list_dir(path: &Path) -> Option<Value> {
    let shown = path.display().to_string();
    if shown.len() > 512 || shown.chars().any(char::is_control) {
        return None;
    }
    let mut entries = fs::read_dir(path)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let is_dir = fs::metadata(entry.path()).is_ok_and(|meta| meta.is_dir());
            (name.starts_with('.'), name, is_dir)
        })
        .collect::<Vec<_>>();
    entries.sort();
    let total = entries.len();
    let kept = entries
        .into_iter()
        .filter(|(_, name, _)| {
            name.chars().count() < MAX_ENTRY_CHARS && !name.chars().any(char::is_control)
        })
        .take(MAX_DIR_ENTRIES)
        .map(|(_, name, is_dir)| if is_dir { format!("{name}/") } else { name })
        .collect::<Vec<_>>();
    Some(json!({"path": shown, "more": total - kept.len(), "entries": kept}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parsers_read_the_linux_system_files() {
        assert_eq!(
            parse_os_release(
                "NAME=\"Debian GNU/Linux\"\nPRETTY_NAME=\"Debian GNU/Linux 13 (trixie)\"\n"
            ),
            Some("Debian GNU/Linux 13 (trixie)".into())
        );
        assert_eq!(
            parse_cpuinfo("processor\t: 0\nmodel name\t: 13th Gen Intel(R) Core(TM) i7-13700HX\n"),
            Some("13th Gen Intel(R) Core(TM) i7-13700HX".into())
        );
        assert_eq!(
            parse_cpuinfo("Processor\t: AArch64 Processor rev 1 (aarch64)\nHardware\t: Qualcomm\n"),
            Some("Qualcomm".into())
        );
        assert_eq!(
            parse_meminfo(
                "MemTotal:       32768000 kB\nMemFree: 1 kB\nMemAvailable:   16384000 kB\n"
            ),
            Some("31.2 GiB total, 15.6 GiB available".into())
        );
        assert_eq!(
            parse_lspci(
                "0000:00:02.0 VGA compatible controller: Intel Corporation UHD Graphics\n\
                 0000:00:1f.3 Audio device: Intel Corporation Audio\n\
                 0000:01:00.0 3D controller: NVIDIA Corporation GA107M [GeForce RTX 3050] (prog-if 00) (rev a1)\n"
            ),
            Some("Intel UHD Graphics; NVIDIA GA107M [GeForce RTX 3050] (prog-if 00)".into())
        );
        assert_eq!(
            parse_df(
                "Filesystem 1024-blocks Used Available Capacity Mounted on\n\
                 /dev/nvme0n1p6 603315856 452665492 144493260 76% /\n\
                 tmpfs 1000 0 1000 0% /run\n\
                 /dev/nvme0n1p6 603315856 452665492 144493260 76% /var/lib/docker\n\
                 /dev/sdb1 1048576 0 524288 0% /mnt/My Disk\n"
            ),
            Some(
                "/ 575.4 GiB total 137.8 GiB free; /mnt/My Disk 1.0 GiB total 0.5 GiB free".into()
            )
        );
    }

    #[test]
    fn a_listing_shows_visible_entries_first_and_counts_the_rest() {
        let dir = std::env::temp_dir().join(format!("cortex-profile-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join(".env"), "").unwrap();
        fs::write(dir.join("Cargo.toml"), "").unwrap();
        fs::write(dir.join(format!("{}.txt", "x".repeat(120))), "").unwrap();
        for index in 0..MAX_DIR_ENTRIES {
            fs::write(dir.join(format!("z{index:02}")), "").unwrap();
        }
        let listing = list_dir(&dir).unwrap();
        let entries = listing["entries"].as_array().unwrap();
        assert_eq!(entries.len(), MAX_DIR_ENTRIES);
        assert_eq!(entries[0], "Cargo.toml");
        assert_eq!(entries[1], "src/");
        assert!(!entries.iter().any(|entry| entry == ".env"));
        // 36 entries: 32 are shown. The long name, two `z` files and the
        // hidden `.env` are counted.
        assert_eq!(listing["more"], 4);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn values_are_one_line_and_cut_to_the_limit() {
        assert_eq!(clean("  a\tb\nc  ", 10), Some("a b c".into()));
        assert_eq!(
            clean(&"x".repeat(300), MAX_VALUE_CHARS).unwrap().len(),
            MAX_VALUE_CHARS
        );
        assert_eq!(clean(" \n ", 10), None);
    }

    #[test]
    fn a_command_that_does_not_finish_is_stopped() {
        let started = Instant::now();
        assert_eq!(output("sleep", &["5"]), None);
        assert!(started.elapsed() < Duration::from_secs(4));
        assert_eq!(output("printf", &["ok"]), Some("ok".into()));
    }
}
