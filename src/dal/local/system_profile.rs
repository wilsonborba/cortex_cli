//! Facts about the computer that runs the CLI tools. Collects a structured
//! `execution_environment` v2 payload in pure Rust (< 5 ms, zero blocking
//! subprocesses on startup) and caches it by `(executor_kind, cwd, mode)`.

use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    thread,
};
#[cfg(any(target_os = "macos", target_os = "android", target_os = "linux", test))]
use std::{
    io::Read,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

/// The API rejects a profile that is larger than its limits, so these limits
/// stay below the API limits.
const MAX_VALUE_CHARS: usize = 200;
const MAX_ENTRY_CHARS: usize = 100;
const MAX_DIR_ENTRIES: usize = 32;
const MAX_AVAILABLE_BINS: usize = 32;
#[cfg(any(target_os = "macos", target_os = "android", target_os = "linux", test))]
const COMMAND_TIMEOUT: Duration = Duration::from_secs(1);

/// Commands that tell the model which tools it can use. The CLI only looks
/// for them in PATH; it does not run them.
const KNOWN_COMMANDS: &[&str] = &[
    "git", "python3", "pip3", "cargo", "rustc", "go", "java", "gcc", "clang", "make", "cmake",
    "docker", "podman", "flutter", "dart", "node", "npm", "curl", "wget", "ssh", "rg", "jq",
    "sqlite3", "psql", "adb", "brew", "apt", "dnf", "pacman", "pkg", "stat", "du", "df", "find",
];

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct RuntimeCacheKey {
    executor_kind: String,
    canonical_cwd: PathBuf,
    home: Option<PathBuf>,
    permissions_mode: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ExecutionEnvironment {
    pub schema_version: u8,
    pub profile_digest: String,
    pub executor: ExecutorInfo,
    pub backend_host: BackendHostInfo,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hardware_summary: Option<HardwareSummary>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ExecutorInfo {
    pub kind: String,
    pub os: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub distro: Option<String>,
    pub arch: String,
    pub cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub home: Option<String>,
    pub temp_dir: String,
    pub shell_family: String,
    pub path_separator: String,
    pub userland: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package_manager: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub available_bins: Vec<String>,
    pub permissions_mode: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct BackendHostInfo {
    pub role: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
    pub same_machine_as_executor: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HardwareSummary {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_threads: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ram_total_mib: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_summary: Option<String>,
}

fn runtime_cache() -> &'static Mutex<HashMap<RuntimeCacheKey, ExecutionEnvironment>> {
    static CACHE: OnceLock<Mutex<HashMap<RuntimeCacheKey, ExecutionEnvironment>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

type LegacyProfileCache = HashMap<(PathBuf, Option<PathBuf>), Value>;

fn legacy_profile_cache() -> &'static Mutex<LegacyProfileCache> {
    static CACHE: OnceLock<Mutex<LegacyProfileCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn canonical_or_owned(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

pub fn default_executor_kind() -> &'static str {
    if cfg!(target_os = "android") || std::env::var_os("TERMUX_VERSION").is_some() {
        "android_termux"
    } else {
        "local_cli"
    }
}

/// Structured `execution_environment` v2 profile cached by
/// `(executor_kind, canonical_cwd, permissions_mode)`. Never spawns blocking
/// subprocesses and omits `hardware_summary` lazily.
pub fn execution_environment(
    executor_kind: Option<&str>,
    cwd: &Path,
    home: Option<&Path>,
    permissions_mode: Option<&str>,
) -> ExecutionEnvironment {
    let kind = executor_kind.unwrap_or(default_executor_kind());
    let mode = normalize_permissions_mode(permissions_mode);
    let canonical_cwd = canonical_or_owned(cwd);
    let canonical_home = home.map(canonical_or_owned);
    let key = RuntimeCacheKey {
        executor_kind: kind.to_string(),
        canonical_cwd: canonical_cwd.clone(),
        home: canonical_home.clone(),
        permissions_mode: mode.to_string(),
    };
    if let Ok(guard) = runtime_cache().lock()
        && let Some(cached) = guard.get(&key)
    {
        return cached.clone();
    }
    let collected = collect_execution_environment(kind, cwd, home, mode);
    if let Ok(mut guard) = runtime_cache().lock() {
        if guard.len() >= 32 {
            guard.clear();
        }
        guard.insert(key, collected.clone());
    }
    collected
}

fn normalize_permissions_mode(mode: Option<&str>) -> &'static str {
    match mode {
        Some("read-only") => "read-only",
        Some("project") => "project",
        Some("full") | Some("full access") => "full",
        _ => "ask",
    }
}

fn detect_os() -> &'static str {
    if cfg!(target_os = "android") || std::env::var_os("TERMUX_VERSION").is_some() {
        "android"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "linux"
    }
}

fn detect_userland(os: &str) -> &'static str {
    match os {
        "macos" => "bsd",
        "android" => "toybox_busybox",
        "linux" => {
            if Path::new("/system/bin/toybox").exists() {
                "toybox_busybox"
            } else {
                "gnu"
            }
        }
        _ => "unknown",
    }
}

fn detect_shell_family(os: &str) -> &'static str {
    let shell = std::env::var("SHELL").unwrap_or_default();
    let base = Path::new(&shell)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if os == "android" && (base == "sh" || base == "bash") {
        return "termux_sh";
    }
    match base {
        "bash" => "bash",
        "zsh" => "zsh",
        "fish" => "fish",
        "sh" | "dash" | "ash" => "posix_sh",
        _ => "unknown",
    }
}

fn detect_package_manager(os: &str, available_bins: &[String]) -> Option<String> {
    if os == "android" {
        return Some("pkg".to_string());
    }
    if os == "macos" && available_bins.iter().any(|b| b == "brew") {
        return Some("brew".to_string());
    }
    for candidate in ["apt", "dnf", "pacman", "brew", "pkg"] {
        if available_bins.iter().any(|b| b == candidate) {
            return Some(candidate.to_string());
        }
    }
    None
}

fn collect_execution_environment(
    executor_kind: &str,
    cwd: &Path,
    home: Option<&Path>,
    permissions_mode: &str,
) -> ExecutionEnvironment {
    let os = detect_os().to_string();
    let distro = os_release().and_then(|d| clean(&d, 64));
    let arch = std::env::consts::ARCH.chars().take(24).collect::<String>();
    let cwd_str = clean(&cwd.display().to_string(), 512)
        .unwrap_or_else(|| "/".to_string());
    let home_str = home
        .map(|h| h.display().to_string())
        .and_then(|h| clean(&h, 512));
    let temp_dir = clean(&std::env::temp_dir().display().to_string(), 256)
        .unwrap_or_else(|| "/tmp".to_string());
    let shell_family = detect_shell_family(&os).to_string();
    let path_separator = std::path::MAIN_SEPARATOR.to_string();
    let userland = detect_userland(&os).to_string();
    let available_bins = available_command_list();
    let package_manager = detect_package_manager(&os, &available_bins);

    let executor = ExecutorInfo {
        kind: executor_kind.to_string(),
        os: os.clone(),
        distro,
        arch,
        cwd: cwd_str,
        home: home_str,
        temp_dir,
        shell_family,
        path_separator,
        userland,
        package_manager,
        available_bins,
        permissions_mode: permissions_mode.to_string(),
    };

    let same_machine = executor_kind == "local_cli";
    let note = (!same_machine).then(|| {
        format!(
            "Tools execute on {executor_kind} ({os}/{}), not the inference backend.",
            executor.userland
        )
    });
    let backend_host = BackendHostInfo {
        role: "cortex_api_inference_host",
        os: Some("linux".to_string()),
        same_machine_as_executor: same_machine,
        note: note.and_then(|n| clean(&n, 160)),
    };

    let digest_input = serde_json::to_string(&executor).unwrap_or_default();
    let hash = Sha256::digest(digest_input.as_bytes());
    let mut profile_digest = String::with_capacity(16);
    for byte in &hash[..8] {
        use std::fmt::Write as _;
        let _ = write!(profile_digest, "{byte:02x}");
    }

    ExecutionEnvironment {
        schema_version: 2,
        profile_digest,
        executor,
        backend_host,
        hardware_summary: None,
    }
}

/// Optional lazy hardware collection. Never called on startup or default turns.
#[allow(dead_code)]
pub fn lazy_hardware_summary() -> HardwareSummary {
    let cpu_threads = thread::available_parallelism().ok().map(|t| t.get());
    let ram_total_mib = read("/proc/meminfo").and_then(|text| {
        text.lines().find_map(|line| {
            line.strip_prefix("MemTotal")?
                .strip_prefix(':')?
                .split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()
                .map(|kib| kib / 1024)
        })
    });
    #[cfg(target_os = "linux")]
    let gpu_summary = output("lspci", &[])
        .and_then(|text| parse_lspci(&text))
        .and_then(|g| clean(&g, 120));
    #[cfg(not(target_os = "linux"))]
    let gpu_summary = None;
    HardwareSummary {
        cpu_threads,
        ram_total_mib,
        gpu_summary,
    }
}

/// Lightweight legacy computer profile keyed by `(canonical_cwd, home)`,
/// collected in pure Rust without blocking subprocesses.
pub fn system_profile(cwd: &Path, home: Option<&Path>) -> Value {
    let key = (canonical_or_owned(cwd), home.map(canonical_or_owned));
    if let Ok(guard) = legacy_profile_cache().lock()
        && let Some(cached) = guard.get(&key)
    {
        return cached.clone();
    }
    let profile = collect(cwd, home);
    if let Ok(mut guard) = legacy_profile_cache().lock() {
        if guard.len() >= 16 {
            guard.clear();
        }
        guard.insert(key, profile.clone());
    }
    profile
}

fn collect(cwd: &Path, home: Option<&Path>) -> Value {
    let mut facts = Vec::new();
    let mut fact = |name: &str, value: Option<String>| {
        let value = value.and_then(|value| clean(&value, MAX_VALUE_CHARS));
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
    fact("shell", std::env::var("SHELL").ok());
    fact(
        "user",
        std::env::var("USER")
            .or_else(|_| std::env::var("LOGNAME"))
            .ok(),
    );
    fact("temp", Some(std::env::temp_dir().display().to_string()));
    fact("commands", commands());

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
#[cfg(any(target_os = "macos", target_os = "android", target_os = "linux", test))]
#[allow(dead_code)]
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
        .or_else(|| std::env::var("HOSTNAME").ok())
        .map(|host| host.trim().to_string())
        .filter(|host| !host.is_empty())
}

fn os_release() -> Option<String> {
    if cfg!(target_os = "android") || std::env::var_os("TERMUX_VERSION").is_some() {
        return Some(
            std::env::var("TERMUX_VERSION")
                .map(|v| format!("Android Termux {v}"))
                .unwrap_or_else(|_| "Android".to_string()),
        );
    }
    if cfg!(target_os = "macos") {
        return Some("macOS".to_string());
    }
    read("/etc/os-release").and_then(|text| parse_os_release(&text))
}

fn kernel() -> Option<String> {
    read("/proc/sys/kernel/osrelease").map(|kernel| kernel.trim().to_string())
}

fn cpu() -> Option<String> {
    read("/proc/cpuinfo").and_then(|text| parse_cpuinfo(&text))
}

fn memory() -> Option<String> {
    read("/proc/meminfo").and_then(|text| parse_meminfo(&text))
}

fn available_command_list() -> Vec<String> {
    let Some(path) = std::env::var_os("PATH") else {
        return Vec::new();
    };
    let dirs = std::env::split_paths(&path).collect::<Vec<_>>();
    KNOWN_COMMANDS
        .iter()
        .filter(|name| dirs.iter().any(|dir| dir.join(name).is_file()))
        .take(MAX_AVAILABLE_BINS)
        .map(|name| (*name).to_string())
        .collect()
}

fn commands() -> Option<String> {
    let found = available_command_list();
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

#[allow(dead_code)]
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
#[allow(dead_code)]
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
#[allow(dead_code)]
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
    fn execution_environment_v2_is_fast_cached_and_omits_hardware_by_default() {
        let cwd = std::env::current_dir().unwrap();
        let started = std::time::Instant::now();
        let env = execution_environment(None, &cwd, None, Some("ask"));
        assert!(started.elapsed() < std::time::Duration::from_millis(250));
        assert_eq!(env.schema_version, 2);
        assert_eq!(env.profile_digest.len(), 16);
        assert!(env.profile_digest.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(env.hardware_summary.is_none());
        assert_eq!(env.executor.permissions_mode, "ask");
        assert!(env.backend_host.same_machine_as_executor);

        let cached_started = std::time::Instant::now();
        let same = execution_environment(None, &cwd, None, Some("ask"));
        assert!(cached_started.elapsed() < std::time::Duration::from_millis(5));
        assert_eq!(env, same);

        let changed_mode = execution_environment(None, &cwd, None, Some("project"));
        assert_ne!(env.profile_digest, changed_mode.profile_digest);
        assert_eq!(changed_mode.executor.permissions_mode, "project");
    }

    #[test]
    fn a_command_that_does_not_finish_is_stopped() {
        let started = Instant::now();
        assert_eq!(output("sleep", &["5"]), None);
        assert!(started.elapsed() < Duration::from_secs(4));
        assert_eq!(output("printf", &["ok"]), Some("ok".into()));
    }
}

#[cfg(test)]
mod neutral_profile_tests {
    #[test]
    fn computer_profile_does_not_promote_a_task_specific_utility() {
        let cwd = std::env::current_dir().unwrap();
        let profile = super::system_profile(&cwd, None);
        let text = profile.to_string();
        assert!(!text.contains("dir_inspector"));
        assert!(!text.contains("inspect-directory"));
    }
}
