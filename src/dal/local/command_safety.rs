//! Owned optional local stdio worker. No command execution, installation,
//! network access or raw request diagnostics occur during assessment.
use crate::domain::models::command_safety::{Assessment, Request};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

const FILES: &[(&str, &[u8])] = &[
    (
        "worker.py",
        include_bytes!("../../../scripts/command-safety/worker.py"),
    ),
    (
        "setup.py",
        include_bytes!("../../../scripts/command-safety/setup.py"),
    ),
    (
        "resources.py",
        include_bytes!("../../../scripts/command-safety/resources.py"),
    ),
    (
        "manifest.json",
        include_bytes!("../../../scripts/command-safety/manifest.json"),
    ),
    (
        "lancet_runtime.py",
        include_bytes!("../../../scripts/command-safety/lancet_runtime.py"),
    ),
    (
        "LICENSE-LANCET.md",
        include_bytes!("../../../scripts/command-safety/LICENSE-LANCET.md"),
    ),
    (
        "NOTICE-LANCET.txt",
        include_bytes!("../../../scripts/command-safety/NOTICE-LANCET.txt"),
    ),
];
pub fn cache() -> Option<PathBuf> {
    std::env::var_os("CORTEX_COMMAND_SAFETY_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            std::env::var_os("XDG_CACHE_HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".cache")))
                .map(|p| p.join("asodya/cortex/command-safety"))
        })
}
pub fn bundle_fingerprint() -> String {
    let mut hash = Sha256::new();
    for (name, bytes) in FILES {
        hash.update(name.as_bytes());
        hash.update(bytes);
    }
    format!("{:x}", hash.finalize())
}
pub fn bundle(cache: &Path) -> std::io::Result<PathBuf> {
    let directory = cache.join("bundles").join(bundle_fingerprint());
    if [cache.join("bundles"), directory.clone()]
        .iter()
        .any(|p| fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()))
    {
        return Err(std::io::Error::other(
            "Owned model bundle directory is a symlink",
        ));
    }
    fs::create_dir_all(&directory)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
    }
    for (name, bytes) in FILES {
        let path = directory.join(name);
        if path.exists() {
            if fs::symlink_metadata(&path)?.file_type().is_symlink() || fs::read(&path)? != *bytes {
                return Err(std::io::Error::other(
                    "Owned model bundle failed integrity verification",
                ));
            }
        } else {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)?;
            file.write_all(bytes)?;
        }
    }
    directory.canonicalize()
}

struct Worker {
    child: Child,
    input: ChildStdin,
    output: mpsc::Receiver<Option<Vec<u8>>>,
    readers: Vec<thread::JoinHandle<()>>,
    ready: bool,
    location: &'static str,
}
impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        for task in self.readers.drain(..) {
            let _ = task.join();
        }
    }
}
fn read_line_bounded(reader: &mut impl BufRead) -> Option<Vec<u8>> {
    let mut line = vec![];
    loop {
        let available = reader.fill_buf().ok()?;
        if available.is_empty() {
            return None;
        }
        let count = available
            .iter()
            .position(|c| *c == b'\n')
            .map_or(available.len(), |x| x + 1);
        if line.len().saturating_add(count) > 131072 {
            return None;
        }
        let ended = available[count - 1] == b'\n';
        line.extend_from_slice(&available[..count]);
        reader.consume(count);
        if ended {
            return Some(line);
        }
    }
}
impl Worker {
    fn start(cache: &Path, location: &'static str) -> Option<Self> {
        let runtime = cache.join("runtime").canonicalize().ok()?;
        if !runtime.starts_with(cache.canonicalize().ok()?.join("runtimes")) {
            return None;
        }
        let python = runtime.join("bin/python"); // preserve venv; never canonicalize this symlink
        let scripts = bundle(cache).ok()?;
        let mut child = Command::new(python)
            .arg("-I")
            .arg(scripts.join("worker.py"))
            .args(["--serve", "--location", location, "--deadline-ms", "3000"])
            .arg("--parent-pid")
            .arg(std::process::id().to_string())
            .arg("--cache-dir")
            .arg(cache)
            .current_dir(&scripts)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .ok()?;
        let input = child.stdin.take()?;
        let stdout = child.stdout.take()?;
        let stderr = child.stderr.take()?;
        let (tx, output) = mpsc::sync_channel(1);
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let reader = thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            while let Some(line) = read_line_bounded(&mut reader) {
                if tx.try_send(Some(line)).is_err() {
                    return;
                }
            }
            let _ = tx.try_send(None);
        });
        let diagnostics = thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut ready = Some(ready_tx);
            while let Some(line) = read_line_bounded(&mut reader) {
                if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&line) {
                    if value["type"] == "ready" && value["schema_version"] == 1 {
                        if let Some(tx) = ready.take() {
                            let names = value["models_ready"].as_array();
                            let both = names.is_some_and(|names| {
                                names.len() == 2
                                    && names.iter().any(|v| v == "lancet")
                                    && names.iter().any(|v| v == "shellkeeper")
                            });
                            let _ = tx.send(both);
                        }
                    }
                }
            }
        });
        let mut worker = Self {
            child,
            input,
            output,
            readers: vec![reader, diagnostics],
            ready: false,
            location,
        };
        worker.ready = ready_rx.recv_timeout(Duration::from_secs(30)).ok()?;
        Some(worker)
    }
    fn assess(&mut self, request: &Request) -> Option<Assessment> {
        if !self.ready {
            return None;
        }
        let mut bytes = serde_json::to_vec(request).ok()?;
        if bytes.len() >= 131072 {
            return None;
        }
        bytes.push(b'\n');
        self.input.write_all(&bytes).ok()?;
        self.input.flush().ok()?;
        let line = self
            .output
            .recv_timeout(Duration::from_millis(3500))
            .ok()??;
        let mut assessment: Assessment = serde_json::from_slice(&line).ok()?;
        assessment.worker_bundle_sha256 = bundle_fingerprint();
        assessment
            .valid_for(request, self.location, &bundle_fingerprint())
            .then_some(assessment)
    }
}

pub enum LocalResult {
    Assessed(Assessment),
    /// Eligible for first-party only under the user's explicit data policy.
    Unavailable,
    /// Busy/cooldown does not create another cold load or fallback request.
    Busy,
    Failed,
}
struct State {
    worker: Option<Worker>,
    retry_after: Option<Instant>,
}
impl Default for State {
    fn default() -> Self {
        Self {
            worker: None,
            retry_after: None,
        }
    }
}
pub struct Supervisor {
    state: Mutex<State>,
    location: &'static str,
}
impl Default for Supervisor {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            location: "local",
        }
    }
}
impl Supervisor {
    /// Trusted server composition only; request JSON cannot set worker location.
    pub fn first_party() -> Self {
        Self {
            state: Mutex::default(),
            location: "first_party",
        }
    }

    pub fn assess(&self, request: &Request) -> LocalResult {
        let Some(cache) = cache() else {
            return LocalResult::Unavailable;
        };
        self.assess_with_cache(&cache, request)
    }

    fn assess_with_cache(&self, cache: &Path, request: &Request) -> LocalResult {
        let Ok(mut state) = self.state.try_lock() else {
            return LocalResult::Busy;
        };
        if state.retry_after.is_some_and(|at| Instant::now() < at) {
            return LocalResult::Busy;
        }
        if state
            .worker
            .as_mut()
            .is_some_and(|worker| worker.child.try_wait().ok().flatten().is_some())
        {
            state.worker = None;
        }
        if state.worker.is_none() {
            if !cache.join("runtime").exists() {
                // Missing optional local runtime must stay non-blocking so subsequent
                // commands can still evaluate fallback instead of hitting cooldown.
                return LocalResult::Unavailable;
            }
            state.worker = Worker::start(&cache, self.location);
            if state.worker.is_none() {
                state.retry_after = Some(Instant::now() + Duration::from_secs(60));
                return LocalResult::Failed;
            }
        }
        let worker = state.worker.as_mut().expect("initialized");
        if !worker.ready {
            state.worker = None;
            state.retry_after = Some(Instant::now() + Duration::from_secs(60));
            return LocalResult::Unavailable;
        }
        let result = worker.assess(request);
        // Kill/reap our process on protocol/inference failure before admitting any
        // later request. Context/digest matching rejects stale cross-operation data.
        if result.is_none()
            || result
                .as_ref()
                .is_some_and(|a| a.lancet.status == "timeout" || a.shellkeeper.status == "timeout")
        {
            state.worker = None;
            state.retry_after = Some(Instant::now() + Duration::from_secs(60));
        }
        match result {
            Some(value) => LocalResult::Assessed(value),
            None => LocalResult::Failed,
        }
    }
    pub fn reset_after_explicit_setup(&self) -> bool {
        let Ok(mut state) = self.state.try_lock() else {
            return false;
        };
        state.worker = None;
        state.retry_after = None;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn concurrent_admission_is_immediate_busy_without_worker_or_network() {
        let supervisor = Supervisor::default();
        let _guard = supervisor.state.lock().unwrap();
        let request = crate::domain::models::command_safety::Request {
            schema_version: 1,
            operation_digest: "a".repeat(64),
            command: crate::domain::models::command_safety::Command {
                argv: vec!["pwd".into()],
                cwd: "/tmp".into(),
                execution_kind: "argv".into(),
                shell: None,
            },
            task: crate::domain::models::command_safety::Task {
                human_messages: vec![],
            },
            history: vec![],
        };
        let started = Instant::now();
        assert!(matches!(supervisor.assess(&request), LocalResult::Busy));
        assert!(started.elapsed() < Duration::from_millis(100));
    }
    #[test]
    fn bounded_lines_do_not_accept_truncated_or_oversized_responses() {
        assert_eq!(
            read_line_bounded(&mut BufReader::new(&b"{}\n"[..])),
            Some(b"{}\n".to_vec())
        );
        assert!(read_line_bounded(&mut BufReader::new(&b"{}"[..])).is_none());
        assert!(read_line_bounded(&mut BufReader::new(vec![b'a'; 131073].as_slice())).is_none());
    }

    #[test]
    fn missing_runtime_returns_unavailable_without_cooldown_or_dir_creation() {
        let missing = std::env::temp_dir().join(format!(
            "cortex-missing-safety-runtime-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&missing);
        let supervisor = Supervisor::default();
        let request = crate::domain::models::command_safety::Request {
            schema_version: 1,
            operation_digest: "a".repeat(64),
            command: crate::domain::models::command_safety::Command {
                argv: vec!["pwd".into()],
                cwd: "/tmp".into(),
                execution_kind: "argv".into(),
                shell: None,
            },
            task: crate::domain::models::command_safety::Task {
                human_messages: vec![],
            },
            history: vec![],
        };
        assert!(matches!(
            supervisor.assess_with_cache(&missing, &request),
            LocalResult::Unavailable
        ));
        assert!(matches!(
            supervisor.assess_with_cache(&missing, &request),
            LocalResult::Unavailable
        ));
        assert!(!missing.exists());
    }
}
