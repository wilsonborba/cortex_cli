use std::{
    collections::{HashMap, VecDeque},
    fs,
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Component, Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use crate::domain::models::tools::{
    MAX_TOOL_RESULT_BYTES, MAX_VIEW_FILE_LINES, ToolName, ToolRequest,
};
use serde::Deserialize;

const MAX_GREP_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_GREP_SCAN_BYTES: u64 = 64 * 1024 * 1024;
const MAX_GREP_VISITED_PATHS: usize = 5000;
const COMMAND_CAPTURE_BYTES: usize = MAX_TOOL_RESULT_BYTES / 2;
const COMMAND_RESULT_FRAMING_RESERVE: usize = 512;
const COMMAND_STREAM_RESULT_BYTES: usize =
    (MAX_TOOL_RESULT_BYTES - COMMAND_RESULT_FRAMING_RESERVE) / 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolError {
    InvalidWorkspace,
    InvalidPath,
    ReadFailed,
    ResultTooLarge,
    ActionCancelled,
    ActionTimedOut,
    ActionOutcomeUnknown,
    /// The `cwd` of a command does not exist, cannot be opened or is not a
    /// folder. The command did not run.
    WorkingDirectoryUnavailable,
    /// The program of a command was not found or cannot be run.
    CommandNotStarted,
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidWorkspace => "The current workspace is unavailable.",
            Self::InvalidPath => "The requested path is outside the current workspace.",
            Self::ReadFailed => "The requested workspace content could not be read.",
            Self::ResultTooLarge => "The tool result exceeded the supported size.",
            Self::ActionCancelled => "The approved action was cancelled before completion.",
            Self::ActionTimedOut => "The command was stopped at its time limit.",
            Self::ActionOutcomeUnknown => {
                "The approved action may have a partial effect; it will not run again automatically."
            }
            Self::WorkingDirectoryUnavailable => {
                "The working directory does not exist, cannot be opened or is not a folder on this computer. The command did not run, so this result gives no information about the paths in its arguments."
            }
            Self::CommandNotStarted => {
                "The program was not found or cannot be run on this computer. The command did not run, so this result gives no information about the paths in its arguments."
            }
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActionPreimage {
    File { path: PathBuf, digest: String },
    Command { cwd: PathBuf },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplaceActionArgs {
    path: String,
    find: String,
    replace: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CommandActionArgs {
    cwd: String,
    argv: Vec<String>,
    #[serde(default)]
    background: Option<bool>,
    #[serde(default)]
    wait_ms: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProcessTargetArgs {
    #[serde(default)]
    process_id: Option<String>,
    #[serde(default)]
    pid: Option<u32>,
}

impl ProcessTargetArgs {
    fn resolve_pid(&self) -> Option<u32> {
        if let Some(pid) = self.pid.filter(|p| *p > 0) {
            return Some(pid);
        }
        self.process_id
            .as_deref()
            .and_then(|id| id.trim().strip_prefix("proc-").unwrap_or(id.trim()).parse::<u32>().ok())
            .filter(|p| *p > 0)
    }

    fn display_id(&self) -> String {
        if let Some(id) = self.process_id.as_deref().filter(|s| !s.trim().is_empty()) {
            id.trim().to_owned()
        } else if let Some(pid) = self.pid {
            pid.to_string()
        } else {
            "unknown".to_owned()
        }
    }
}

const MANAGED_TAIL_BYTES: usize = 16 * 1024;

#[derive(Clone, Default)]
pub struct ManagedProcessRegistry {
    inner: Arc<Mutex<HashMap<u32, ManagedProcess>>>,
}

struct ManagedProcess {
    pid: u32,
    command: String,
    cwd: String,
    started_at: Instant,
    child: Child,
    stdout_tail: Arc<Mutex<VecDeque<u8>>>,
    stderr_tail: Arc<Mutex<VecDeque<u8>>>,
    stopped: bool,
    exit_code: Option<i32>,
    exit_signal: Option<i32>,
}

impl Drop for ManagedProcess {
    fn drop(&mut self) {
        if !self.stopped
            && self.exit_code.is_none()
            && self.exit_signal.is_none()
            && let Ok(None) = self.child.try_wait()
        {
            terminate_process_tree(&mut self.child);
        }
    }
}

fn format_shell_command(argv: &[String]) -> String {
    argv.iter()
        .map(|arg| {
            if !arg.is_empty()
                && arg
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "_-./:@%=+,".contains(c))
            {
                arg.clone()
            } else {
                format!("'{}'", arg.replace('\'', "'\\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn spawn_tail_reader(mut pipe: impl Read + Send + 'static) -> Arc<Mutex<VecDeque<u8>>> {
    let tail = Arc::new(Mutex::new(VecDeque::with_capacity(MANAGED_TAIL_BYTES)));
    let sink = tail.clone();
    thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            match pipe.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if let Ok(mut guard) = sink.lock() {
                        for &byte in &buf[..n] {
                            if guard.len() == MANAGED_TAIL_BYTES {
                                guard.pop_front();
                            }
                            guard.push_back(byte);
                        }
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    });
    tail
}

fn tail_to_string(tail: &Arc<Mutex<VecDeque<u8>>>) -> String {
    let Ok(guard) = tail.lock() else {
        return String::new();
    };
    let bytes: Vec<u8> = guard.iter().copied().collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn extract_exit_parts(status: &ExitStatus) -> (Option<i32>, Option<i32>) {
    #[cfg(unix)]
    let signal = {
        use std::os::unix::process::ExitStatusExt;
        status.signal()
    };
    #[cfg(not(unix))]
    let signal = None;
    (status.code(), signal)
}

impl ManagedProcessRegistry {
    fn refresh_entry(entry: &mut ManagedProcess) {
        if !entry.stopped
            && entry.exit_code.is_none()
            && entry.exit_signal.is_none()
            && let Ok(Some(status)) = entry.child.try_wait()
        {
            let (code, signal) = extract_exit_parts(&status);
            entry.exit_code = code;
            entry.exit_signal = signal;
        }
    }

    pub fn status(&self, pid: u32) -> String {
        let Ok(mut guard) = self.inner.lock() else {
            return format!("Not executed: could not access process {pid}.");
        };
        let Some(entry) = guard.get_mut(&pid) else {
            return format!("Not executed: process {pid} is not managed by this session.");
        };
        Self::refresh_entry(entry);
        let state = if entry.stopped {
            "stopped"
        } else if entry.exit_code.is_some() || entry.exit_signal.is_some() {
            "exited"
        } else {
            "running"
        };
        serde_json::json!({
            "process_id": entry.pid.to_string(),
            "pid": entry.pid,
            "status": state,
            "outcome_kind": if state == "running" { "process_running" } else { "success" },
            "exit_code": entry.exit_code,
            "signal": entry.exit_signal,
            "command": entry.command,
            "cwd": entry.cwd,
            "uptime_ms": entry.started_at.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
            "stdout": tail_to_string(&entry.stdout_tail),
            "stderr": tail_to_string(&entry.stderr_tail),
        })
        .to_string()
    }

    pub fn stop(&self, pid: u32) -> String {
        let Ok(mut guard) = self.inner.lock() else {
            return format!("Not executed: could not access process {pid}.");
        };
        let Some(entry) = guard.get_mut(&pid) else {
            return format!("Not executed: process {pid} is not managed by this session.");
        };
        Self::refresh_entry(entry);
        if !entry.stopped && entry.exit_code.is_none() && entry.exit_signal.is_none() {
            terminate_process_tree(&mut entry.child);
            if let Ok(Some(status)) = entry.child.try_wait() {
                let (code, signal) = extract_exit_parts(&status);
                entry.exit_code = code;
                entry.exit_signal = signal;
            }
            entry.stopped = true;
        }
        serde_json::json!({
            "process_id": entry.pid.to_string(),
            "pid": entry.pid,
            "status": "stopped",
            "outcome_kind": "success",
            "exit_code": entry.exit_code,
            "signal": entry.exit_signal,
            "command": entry.command,
            "cwd": entry.cwd,
            "stdout": tail_to_string(&entry.stdout_tail),
            "stderr": tail_to_string(&entry.stderr_tail),
        })
        .to_string()
    }

    pub fn active_summaries(&self) -> Vec<(u32, String, String)> {
        let Ok(mut guard) = self.inner.lock() else {
            return Vec::new();
        };
        let mut active = Vec::new();
        for entry in guard.values_mut() {
            Self::refresh_entry(entry);
            if !entry.stopped && entry.exit_code.is_none() && entry.exit_signal.is_none() {
                active.push((entry.pid, entry.command.clone(), entry.cwd.clone()));
            }
        }
        active.sort_by_key(|(pid, _, _)| *pid);
        active
    }

    pub fn shutdown_all(&self) -> Vec<u32> {
        let Ok(mut guard) = self.inner.lock() else {
            return Vec::new();
        };
        let mut stopped = Vec::new();
        for entry in guard.values_mut() {
            Self::refresh_entry(entry);
            if !entry.stopped && entry.exit_code.is_none() && entry.exit_signal.is_none() {
                terminate_process_tree(&mut entry.child);
                entry.stopped = true;
                stopped.push(entry.pid);
            }
        }
        stopped.sort_unstable();
        stopped
    }
}

fn digest_bytes(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub fn prepare_action(request: &ToolRequest) -> Result<ActionPreimage, ToolError> {
    let root = std::env::current_dir()
        .and_then(|path| path.canonicalize())
        .map_err(|_| ToolError::InvalidWorkspace)?;
    prepare_action_at(request, &root)
}

fn prepare_action_at(request: &ToolRequest, root: &Path) -> Result<ActionPreimage, ToolError> {
    match request.name {
        ToolName::ReplaceFileContent => {
            let args: ReplaceActionArgs = serde_json::from_value(request.arguments.clone())
                .map_err(|_| ToolError::ReadFailed)?;
            let path = resolve(root, &args.path)?;
            let content = read_regular_file_to_string(&path, 1024 * 1024)?;
            if args.find.is_empty() || content.matches(&args.find).count() != 1 {
                return Err(ToolError::ReadFailed);
            }
            Ok(ActionPreimage::File {
                path,
                digest: digest_bytes(content.as_bytes()),
            })
        }
        ToolName::RunCommand => {
            let args: CommandActionArgs = serde_json::from_value(request.arguments.clone())
                .map_err(|_| ToolError::ReadFailed)?;
            if args.argv.is_empty() || args.argv[0].trim().is_empty() {
                return Err(ToolError::ReadFailed);
            }
            let cwd = resolve_command_cwd(root, &args.cwd)?;
            Ok(ActionPreimage::Command { cwd })
        }
        _ => Err(ToolError::ReadFailed),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DiffOp<'a> {
    Equal(&'a str),
    Delete(&'a str),
    Insert(&'a str),
}

fn line_diff_ops<'a>(old: &[&'a str], new: &[&'a str]) -> Vec<DiffOp<'a>> {
    let prefix = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let suffix = old[prefix..]
        .iter()
        .rev()
        .zip(new[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let mid_old = &old[prefix..old.len() - suffix];
    let mid_new = &new[prefix..new.len() - suffix];

    let mut ops = Vec::with_capacity(old.len().max(new.len()) + 8);
    for &line in &old[..prefix] {
        ops.push(DiffOp::Equal(line));
    }

    if !mid_old.is_empty() && !mid_new.is_empty() && mid_old.len().saturating_mul(mid_new.len()) <= 262_144 {
        let rows = mid_old.len() + 1;
        let cols = mid_new.len() + 1;
        let mut lcs = vec![0usize; rows * cols];
        for i in (0..mid_old.len()).rev() {
            for j in (0..mid_new.len()).rev() {
                lcs[i * cols + j] = if mid_old[i] == mid_new[j] {
                    lcs[(i + 1) * cols + (j + 1)] + 1
                } else {
                    lcs[(i + 1) * cols + j].max(lcs[i * cols + (j + 1)])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < mid_old.len() && j < mid_new.len() {
            if mid_old[i] == mid_new[j] {
                ops.push(DiffOp::Equal(mid_old[i]));
                i += 1;
                j += 1;
            } else if lcs[(i + 1) * cols + j] >= lcs[i * cols + (j + 1)] {
                ops.push(DiffOp::Delete(mid_old[i]));
                i += 1;
            } else {
                ops.push(DiffOp::Insert(mid_new[j]));
                j += 1;
            }
        }
        while i < mid_old.len() {
            ops.push(DiffOp::Delete(mid_old[i]));
            i += 1;
        }
        while j < mid_new.len() {
            ops.push(DiffOp::Insert(mid_new[j]));
            j += 1;
        }
    } else {
        for &line in mid_old {
            ops.push(DiffOp::Delete(line));
        }
        for &line in mid_new {
            ops.push(DiffOp::Insert(line));
        }
    }

    for &line in &old[old.len() - suffix..] {
        ops.push(DiffOp::Equal(line));
    }
    ops
}

fn push_diff_line(out: &mut String, marker: char, line: &str) {
    out.push(marker);
    out.push(' ');
    out.push_str(line.strip_suffix('\n').unwrap_or(line));
    out.push('\n');
    if !line.ends_with('\n') {
        out.push_str("\\ No newline at end of file\n");
    }
}

fn applied_change_result(path: &str, before: &str, after: &str) -> String {
    const CONTEXT: usize = 3;
    let old = before.split_inclusive('\n').collect::<Vec<_>>();
    let new = after.split_inclusive('\n').collect::<Vec<_>>();
    let ops = line_diff_ops(&old, &new);

    let total_added = ops
        .iter()
        .filter(|op| matches!(op, DiffOp::Insert(_)))
        .count();
    let total_removed = ops
        .iter()
        .filter(|op| matches!(op, DiffOp::Delete(_)))
        .count();
    let path = path.escape_debug().to_string();
    let mut result = format!("File change applied.\nUpdated {path} +{total_added} -{total_removed}\n");

    let mut old_lines_before = Vec::with_capacity(ops.len());
    let mut new_lines_before = Vec::with_capacity(ops.len());
    let (mut old_pos, mut new_pos) = (0usize, 0usize);
    for op in &ops {
        old_lines_before.push(old_pos);
        new_lines_before.push(new_pos);
        match op {
            DiffOp::Equal(_) => {
                old_pos += 1;
                new_pos += 1;
            }
            DiffOp::Delete(_) => old_pos += 1,
            DiffOp::Insert(_) => new_pos += 1,
        }
    }

    let change_indices = ops
        .iter()
        .enumerate()
        .filter_map(|(idx, op)| (!matches!(op, DiffOp::Equal(_))).then_some(idx))
        .collect::<Vec<_>>();

    if !change_indices.is_empty() {
        let mut ranges: Vec<(usize, usize)> = Vec::new();
        for idx in change_indices {
            let start = idx.saturating_sub(CONTEXT);
            let end = (idx + CONTEXT + 1).min(ops.len());
            if let Some((_, prev_end)) = ranges.last_mut()
                && start <= *prev_end
            {
                *prev_end = (*prev_end).max(end);
            } else {
                ranges.push((start, end));
            }
        }

        for (start, end) in ranges {
            let hunk_ops = &ops[start..end];
            let hunk_old_len = hunk_ops
                .iter()
                .filter(|op| matches!(op, DiffOp::Equal(_) | DiffOp::Delete(_)))
                .count();
            let hunk_new_len = hunk_ops
                .iter()
                .filter(|op| matches!(op, DiffOp::Equal(_) | DiffOp::Insert(_)))
                .count();
            let old_base = old_lines_before[start];
            let new_base = new_lines_before[start];
            let old_start = if hunk_old_len == 0 { old_base } else { old_base + 1 };
            let new_start = if hunk_new_len == 0 { new_base } else { new_base + 1 };
            result.push_str(&format!(
                "@@ -{old_start},{hunk_old_len} +{new_start},{hunk_new_len} @@\n"
            ));
            for op in hunk_ops {
                match op {
                    DiffOp::Equal(line) => push_diff_line(&mut result, ' ', line),
                    DiffOp::Delete(line) => push_diff_line(&mut result, '-', line),
                    DiffOp::Insert(line) => push_diff_line(&mut result, '+', line),
                }
                if result.len() > MAX_TOOL_RESULT_BYTES {
                    break;
                }
            }
            if result.len() > MAX_TOOL_RESULT_BYTES {
                break;
            }
        }
    }

    if result.len() > MAX_TOOL_RESULT_BYTES {
        let mut keep = MAX_TOOL_RESULT_BYTES.saturating_sub(160);
        while !result.is_char_boundary(keep) {
            keep -= 1;
        }
        let omitted = result.len() - keep;
        result.truncate(keep);
        result.push_str(&format!(
            "\n… Diff preview omitted {omitted} bytes; the exact replacement was applied.\n"
        ));
    }
    result
}

pub fn execute_approved_action(
    request: &ToolRequest,
    preimage: &ActionPreimage,
    cancelled: &AtomicBool,
) -> Result<String, ToolError> {
    execute_approved_action_with_registry(request, preimage, cancelled, None)
}

pub fn execute_approved_action_with_registry(
    request: &ToolRequest,
    preimage: &ActionPreimage,
    cancelled: &AtomicBool,
    registry: Option<&ManagedProcessRegistry>,
) -> Result<String, ToolError> {
    execute_approved_action_with_deadline_and_registry(
        request,
        preimage,
        cancelled,
        Instant::now() + Duration::from_secs(30),
        registry,
    )
}

pub fn execute_approved_action_with_deadline(
    request: &ToolRequest,
    preimage: &ActionPreimage,
    cancelled: &AtomicBool,
    deadline: Instant,
) -> Result<String, ToolError> {
    execute_approved_action_with_deadline_and_registry(
        request,
        preimage,
        cancelled,
        deadline,
        None,
    )
}

pub fn execute_approved_action_with_deadline_and_registry(
    request: &ToolRequest,
    preimage: &ActionPreimage,
    cancelled: &AtomicBool,
    deadline: Instant,
    registry: Option<&ManagedProcessRegistry>,
) -> Result<String, ToolError> {
    if cancelled.load(Ordering::Acquire) {
        return Err(ToolError::ActionCancelled);
    }
    let root = std::env::current_dir()
        .and_then(|path| path.canonicalize())
        .map_err(|_| ToolError::InvalidWorkspace)?;
    execute_approved_action_at_deadline(request, preimage, cancelled, &root, deadline, registry)
}

#[cfg(test)]
fn execute_approved_action_at(
    request: &ToolRequest,
    preimage: &ActionPreimage,
    cancelled: &AtomicBool,
    root: &Path,
) -> Result<String, ToolError> {
    execute_approved_action_at_deadline(
        request,
        preimage,
        cancelled,
        root,
        Instant::now() + Duration::from_secs(30),
        None,
    )
}

fn execute_approved_action_at_deadline(
    request: &ToolRequest,
    preimage: &ActionPreimage,
    cancelled: &AtomicBool,
    root: &Path,
    deadline: Instant,
    registry: Option<&ManagedProcessRegistry>,
) -> Result<String, ToolError> {
    if Instant::now() >= deadline {
        return Err(ToolError::ActionTimedOut);
    }
    match (request.name, preimage) {
        (ToolName::ReplaceFileContent, ActionPreimage::File { path, digest }) => {
            let args: ReplaceActionArgs = serde_json::from_value(request.arguments.clone())
                .map_err(|_| ToolError::ReadFailed)?;
            if resolve(root, &args.path)? != *path {
                return Err(ToolError::InvalidPath);
            }
            let content = read_regular_file_to_string(path, 1024 * 1024)?;
            if digest_bytes(content.as_bytes()) != *digest
                || content.matches(&args.find).count() != 1
            {
                return Err(ToolError::ReadFailed);
            }
            let changed = content.replacen(&args.find, &args.replace, 1);
            if changed.len() > 1024 * 1024 {
                return Err(ToolError::ResultTooLarge);
            }
            if cancelled.load(Ordering::Acquire) || resolve(root, &args.path)? != *path {
                return Err(ToolError::ActionCancelled);
            }
            let mut file = open_regular_file(path, true)?;
            let metadata = file.metadata().map_err(|_| ToolError::ReadFailed)?;
            if metadata.len() > 1024 * 1024 {
                return Err(ToolError::ResultTooLarge);
            }
            let mut current = String::with_capacity(metadata.len() as usize);
            (&mut file)
                .take(1024 * 1024 + 1)
                .read_to_string(&mut current)
                .map_err(|_| ToolError::ReadFailed)?;
            if current.len() > 1024 * 1024 || digest_bytes(current.as_bytes()) != *digest {
                return Err(ToolError::ReadFailed);
            }
            if cancelled.load(Ordering::Acquire) {
                return Err(ToolError::ActionCancelled);
            }
            if Instant::now() >= deadline {
                return Err(ToolError::ActionTimedOut);
            }
            // Bound the diff before writing so presentation cannot turn an
            // applied change into a result-size failure.
            let result = applied_change_result(&args.path, &content, &changed);
            file.seek(SeekFrom::Start(0))
                .map_err(|_| ToolError::ActionOutcomeUnknown)?;
            file.set_len(0)
                .map_err(|_| ToolError::ActionOutcomeUnknown)?;
            file.write_all(changed.as_bytes())
                .map_err(|_| ToolError::ActionOutcomeUnknown)?;
            Ok(result)
        }
        (ToolName::RunCommand, ActionPreimage::Command { cwd }) => {
            let args: CommandActionArgs = serde_json::from_value(request.arguments.clone())
                .map_err(|_| ToolError::ReadFailed)?;
            let current_cwd = resolve_command_cwd(root, &args.cwd)?;
            if current_cwd != *cwd || !current_cwd.is_dir() {
                return Err(ToolError::WorkingDirectoryUnavailable);
            }
            if cancelled.load(Ordering::Acquire) {
                return Err(ToolError::ActionCancelled);
            }
            if args.background == Some(true) {
                let Some(registry) = registry else {
                    return Err(ToolError::ActionOutcomeUnknown);
                };
                return start_background_command(&args, cwd, cancelled, deadline, registry);
            }
            run_command(&args, cwd, cancelled, deadline)
        }
        _ => Err(ToolError::ReadFailed),
    }
}

fn start_background_command(
    args: &CommandActionArgs,
    cwd: &Path,
    cancelled: &AtomicBool,
    deadline: Instant,
    registry: &ManagedProcessRegistry,
) -> Result<String, ToolError> {
    if Instant::now() >= deadline {
        return Err(ToolError::ActionTimedOut);
    }
    let mut command = Command::new(&args.argv[0]);
    command
        .args(&args.argv[1..])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn().map_err(|_| ToolError::CommandNotStarted)?;
    let pid = child.id();
    let stdout_pipe = child.stdout.take().ok_or(ToolError::ReadFailed)?;
    let stderr_pipe = child.stderr.take().ok_or(ToolError::ReadFailed)?;
    let stdout_tail = spawn_tail_reader(stdout_pipe);
    let stderr_tail = spawn_tail_reader(stderr_pipe);

    let observe = Duration::from_millis(args.wait_ms.unwrap_or(650).clamp(100, 5_000));
    let observe_until = (Instant::now() + observe).min(deadline);
    let mut exited: Option<ExitStatus> = None;
    while Instant::now() < observe_until {
        if cancelled.load(Ordering::Acquire) {
            terminate_process_tree(&mut child);
            return Err(ToolError::ActionCancelled);
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                exited = Some(status);
                break;
            }
            Ok(None) => thread::sleep(Duration::from_millis(25)),
            Err(_) => {
                terminate_process_tree(&mut child);
                return Err(ToolError::ActionOutcomeUnknown);
            }
        }
    }

    if let Some(status) = exited {
        thread::sleep(Duration::from_millis(40));
        let (code, signal) = extract_exit_parts(&status);
        return Ok(serde_json::json!({
            "process_id": pid.to_string(),
            "pid": pid,
            "status": "exited",
            "outcome_kind": if status.success() { "success" } else { "failed" },
            "exit_code": code,
            "signal": signal,
            "cwd": cwd.display().to_string(),
            "stdout": tail_to_string(&stdout_tail),
            "stderr": tail_to_string(&stderr_tail),
        })
        .to_string());
    }

    let command_text = format_shell_command(&args.argv);
    let cwd_text = cwd.display().to_string();
    let mut guard = registry
        .inner
        .lock()
        .map_err(|_| ToolError::ActionOutcomeUnknown)?;
    guard.insert(
        pid,
        ManagedProcess {
            pid,
            command: command_text,
            cwd: cwd_text.clone(),
            started_at: Instant::now(),
            child,
            stdout_tail: stdout_tail.clone(),
            stderr_tail: stderr_tail.clone(),
            stopped: false,
            exit_code: None,
            exit_signal: None,
        },
    );
    Ok(serde_json::json!({
        "process_id": pid.to_string(),
        "pid": pid,
        "status": "running",
        "outcome_kind": "process_running",
        "cwd": cwd_text,
        "stdout": tail_to_string(&stdout_tail),
        "stderr": tail_to_string(&stderr_tail),
    })
    .to_string())
}

pub fn execute_session_process_tool(
    request: &ToolRequest,
    registry: &ManagedProcessRegistry,
) -> Result<Option<String>, ToolError> {
    let result = match request.name {
        ToolName::ProcessStatus => {
            let args: ProcessTargetArgs = serde_json::from_value(request.arguments.clone())
                .map_err(|_| ToolError::ReadFailed)?;
            match args.resolve_pid() {
                Some(pid) => registry.status(pid),
                None => format!(
                    "Not executed: process {} is not managed by this session.",
                    args.display_id()
                ),
            }
        }
        ToolName::ProcessStop => {
            let args: ProcessTargetArgs = serde_json::from_value(request.arguments.clone())
                .map_err(|_| ToolError::ReadFailed)?;
            match args.resolve_pid() {
                Some(pid) => registry.stop(pid),
                None => format!(
                    "Not executed: process {} is not managed by this session.",
                    args.display_id()
                ),
            }
        }
        _ => return Ok(None),
    };
    if result.len() > MAX_TOOL_RESULT_BYTES {
        return Err(ToolError::ResultTooLarge);
    }
    Ok(Some(result))
}

fn run_command(
    args: &CommandActionArgs,
    cwd: &Path,
    cancelled: &AtomicBool,
    deadline: Instant,
) -> Result<String, ToolError> {
    if Instant::now() >= deadline {
        return Err(ToolError::ActionTimedOut);
    }
    // Only cwd is resolved as a path. Every approved argv element reaches the
    // program unchanged; any shell evaluation must be explicitly approved.
    let mut command = Command::new(&args.argv[0]);
    command
        .args(&args.argv[1..])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn().map_err(|_| ToolError::CommandNotStarted)?;
    let mut stdout = child.stdout.take().ok_or(ToolError::ReadFailed)?;
    let mut stderr = child.stderr.take().ok_or(ToolError::ReadFailed)?;
    #[cfg(unix)]
    if set_nonblocking(&stdout).is_err() || set_nonblocking(&stderr).is_err() {
        terminate_process_tree(&mut child);
        return Err(ToolError::ActionOutcomeUnknown);
    }
    let mut stdout_capture = CapturedOutput::new(COMMAND_CAPTURE_BYTES);
    let mut stderr_capture = CapturedOutput::new(COMMAND_CAPTURE_BYTES);
    let mut stdout_eof = false;
    let mut stderr_eof = false;
    let mut exited_at = None;
    let status = loop {
        if cancelled.load(Ordering::Acquire) {
            terminate_process_tree(&mut child);
            return Err(ToolError::ActionCancelled);
        }
        if Instant::now() >= deadline {
            terminate_process_tree(&mut child);
            return Err(ToolError::ActionTimedOut);
        }
        if read_capped(&mut stdout, &mut stdout_capture, &mut stdout_eof).is_err()
            || read_capped(&mut stderr, &mut stderr_capture, &mut stderr_eof).is_err()
        {
            terminate_process_tree(&mut child);
            return Err(ToolError::ActionOutcomeUnknown);
        }
        if exited_at.is_none() {
            match child.try_wait() {
                Ok(Some(status)) => {
                    // A command may leave descendants holding our pipes. They
                    // belong to its process group and must not outlive the action.
                    terminate_process_group(child.id());
                    exited_at = Some((Instant::now(), status));
                }
                Ok(None) => {}
                Err(_) => {
                    terminate_process_tree(&mut child);
                    return Err(ToolError::ActionOutcomeUnknown);
                }
            }
        }
        if let Some((exit_time, status)) = exited_at
            && ((stdout_eof && stderr_eof) || exit_time.elapsed() >= Duration::from_millis(250))
        {
            break status;
        }
        thread::sleep(Duration::from_millis(25));
    };
    Ok(format_command_result(
        &args.argv[0],
        &status,
        &stdout_capture,
        &stderr_capture,
    ))
}

fn terminate_process_tree(child: &mut Child) {
    #[cfg(unix)]
    terminate_process_group(child.id());
    #[cfg(not(unix))]
    {
        let _ = child.kill();
    }
    let _ = child.wait();
}

#[cfg(unix)]
fn terminate_process_group(process_id: u32) {
    use nix::{
        sys::signal::{Signal, killpg},
        unistd::Pid,
    };
    let group = Pid::from_raw(process_id as i32);
    if killpg(group, None).is_err() {
        return;
    }
    let _ = killpg(group, Signal::SIGTERM);
    let deadline = Instant::now() + Duration::from_millis(150);
    while Instant::now() < deadline && killpg(group, None).is_ok() {
        thread::sleep(Duration::from_millis(10));
    }
    let _ = killpg(group, Signal::SIGKILL);
}

#[cfg(not(unix))]
fn terminate_process_group(_process_id: u32) {}

struct CapturedOutput {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    head_limit: usize,
    tail_limit: usize,
    total_bytes: u128,
}

impl CapturedOutput {
    fn new(limit: usize) -> Self {
        Self {
            head: Vec::with_capacity(limit / 2),
            tail: VecDeque::with_capacity(limit - limit / 2 + 3),
            head_limit: limit / 2,
            tail_limit: limit - limit / 2 + 3,
            total_bytes: 0,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        self.total_bytes = self.total_bytes.saturating_add(bytes.len() as u128);
        let head_count = bytes
            .len()
            .min(self.head_limit.saturating_sub(self.head.len()));
        self.head.extend_from_slice(&bytes[..head_count]);
        let remaining = &bytes[head_count..];
        if remaining.len() >= self.tail_limit {
            self.tail.clear();
            self.tail.extend(
                remaining[remaining.len() - self.tail_limit..]
                    .iter()
                    .copied(),
            );
        } else if !remaining.is_empty() {
            let excess = self
                .tail
                .len()
                .saturating_add(remaining.len())
                .saturating_sub(self.tail_limit);
            self.tail.drain(..excess);
            self.tail.extend(remaining.iter().copied());
        }
    }

    fn render(&self, name: &str, budget: usize) -> String {
        let stored = self.head.len().saturating_add(self.tail.len());
        if self.total_bytes == stored as u128 {
            // Head and tail are contiguous until capture discards bytes. Decode
            // them together so an internal buffer split cannot cut a scalar.
            let mut complete = Vec::with_capacity(stored);
            complete.extend_from_slice(&self.head);
            complete.extend(self.tail.iter().copied());
            let complete = String::from_utf8_lossy(&complete);
            if complete.len() <= budget {
                return complete.into_owned();
            }
        }
        const OMISSION_RESERVE: usize = 128;
        let raw_limit = stored
            .min(self.total_bytes.min(usize::MAX as u128) as usize)
            .min(budget.saturating_sub(OMISSION_RESERVE));
        let output = self.render_selection(name, raw_limit);
        if output.len() <= budget {
            return output;
        }

        // Lossy UTF-8 decoding can expand malformed byte sequences to a
        // three-byte replacement character. Reduce the captured raw bytes to
        // one third of the body budget in that case, retaining both ends.
        let safe_limit = budget.saturating_sub(OMISSION_RESERVE) / 3;
        let output = self.render_selection(name, raw_limit.min(safe_limit));
        debug_assert!(output.len() <= budget);
        output
    }

    fn render_selection(&self, name: &str, raw_limit: usize) -> String {
        let (head, context, tail) = self.selected_parts(raw_limit);
        let head_has_following_bytes =
            self.head.len() > head.len() || self.total_bytes > self.head.len() as u128;
        let (head, tail) = trim_partial_utf8_edges(head, &context, &tail, head_has_following_bytes);
        let shown_bytes = head.len().saturating_add(tail.len());
        let omitted = self.total_bytes.saturating_sub(shown_bytes as u128);
        let mut output = String::new();
        if omitted == 0 {
            let mut bytes = Vec::with_capacity(shown_bytes);
            bytes.extend_from_slice(head);
            bytes.extend_from_slice(&tail);
            output.push_str(&String::from_utf8_lossy(&bytes));
        } else {
            output.push_str(&String::from_utf8_lossy(head));
            output.push_str(&format!("\n...[{omitted} bytes omitted from {name}]...\n"));
            output.push_str(&String::from_utf8_lossy(&tail));
        }
        output
    }

    fn selected_parts(&self, raw_limit: usize) -> (&[u8], Vec<u8>, Vec<u8>) {
        let stored = self.head.len().saturating_add(self.tail.len());
        if raw_limit >= stored {
            let all_tail: Vec<_> = self.tail.iter().copied().collect();
            if self.total_bytes > stored as u128 && all_tail.len() > 3 {
                return (&self.head, all_tail[..3].to_vec(), all_tail[3..].to_vec());
            }
            return (&self.head, Vec::new(), all_tail);
        }
        if self.tail.is_empty() {
            let end = self.head.len();
            let tail_count = raw_limit / 2;
            let head_count = raw_limit.saturating_sub(tail_count).min(end);
            let tail_start = end.saturating_sub(tail_count);
            let context_start = tail_start.saturating_sub(3);
            return (
                &self.head[..head_count],
                self.head[context_start..tail_start].to_vec(),
                self.head[tail_start..].to_vec(),
            );
        }
        let tail_count = (raw_limit / 2).min(self.tail.len());
        let head_count = raw_limit.saturating_sub(tail_count).min(self.head.len());
        let tail_start = self.tail.len().saturating_sub(tail_count);
        let context_start = tail_start.saturating_sub(3);
        (
            &self.head[..head_count],
            self.tail
                .iter()
                .skip(context_start)
                .take(tail_start - context_start)
                .copied()
                .collect(),
            self.tail.iter().skip(tail_start).copied().collect(),
        )
    }
}

fn trim_partial_utf8_edges<'a>(
    head: &'a [u8],
    tail_context: &[u8],
    tail: &'a [u8],
    head_has_following_bytes: bool,
) -> (&'a [u8], Vec<u8>) {
    let head_end = if head_has_following_bytes {
        incomplete_utf8_suffix_start(head).unwrap_or(head.len())
    } else {
        head.len()
    };
    let tail_start = partial_scalar_bytes_at_join(tail_context, tail);
    (&head[..head_end], tail[tail_start..].to_vec())
}

fn partial_scalar_bytes_at_join(context: &[u8], tail: &[u8]) -> usize {
    let Some(start) = incomplete_utf8_suffix_start(context) else {
        return 0;
    };
    let prefix = &context[start..];
    let Some(needed) = utf8_scalar_width(prefix[0]).checked_sub(prefix.len()) else {
        return 0;
    };
    if needed == 0
        || needed > tail.len()
        || !tail[..needed]
            .iter()
            .all(|byte| (0x80..=0xbf).contains(byte))
    {
        return 0;
    }
    let mut scalar = prefix.to_vec();
    scalar.extend_from_slice(&tail[..needed]);
    if std::str::from_utf8(&scalar).is_ok() {
        needed
    } else {
        0
    }
}

fn utf8_scalar_width(lead: u8) -> usize {
    match lead {
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => 0,
    }
}

fn incomplete_utf8_suffix_start(bytes: &[u8]) -> Option<usize> {
    for start in bytes.len().saturating_sub(3)..bytes.len() {
        if !matches!(bytes[start], 0xc2..=0xf4) {
            continue;
        }
        if let Err(error) = std::str::from_utf8(&bytes[start..])
            && error.valid_up_to() == 0
            && error.error_len().is_none()
        {
            return Some(start);
        }
    }
    None
}

fn command_exit_description(status: &ExitStatus) -> String {
    if let Some(code) = status.code() {
        return format!("exit code: {code}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return format!("terminated by signal: {signal}");
        }
    }
    "terminated without an exit code".into()
}

pub(crate) fn no_matches_message(program: &str) -> Option<&'static str> {
    let bin = Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(program);
    if matches!(bin, "lsof" | "pgrep") {
        Some("No matching process found.")
    } else if matches!(
        bin,
        "grep" | "egrep" | "fgrep" | "rg" | "ag" | "find" | "test" | "diff" | "["
    ) {
        Some("No matches found.")
    } else {
        None
    }
}

fn format_command_result(
    program: &str,
    status: &ExitStatus,
    stdout: &CapturedOutput,
    stderr: &CapturedOutput,
) -> String {
    let no_matches = (status.code() == Some(1)
        && stdout.total_bytes == 0
        && stderr.total_bytes == 0)
        .then(|| no_matches_message(program))
        .flatten();
    let mut output = if let Some(msg) = no_matches {
        format!(
            "{}\noutcome_kind: no_matches\nstdout:\n{}\nstderr:\n{}\n{msg}",
            command_exit_description(status),
            stdout.render("stdout", COMMAND_STREAM_RESULT_BYTES),
            stderr.render("stderr", COMMAND_STREAM_RESULT_BYTES),
        )
    } else {
        format!(
            "{}\nstdout:\n{}\nstderr:\n{}",
            command_exit_description(status),
            stdout.render("stdout", COMMAND_STREAM_RESULT_BYTES),
            stderr.render("stderr", COMMAND_STREAM_RESULT_BYTES),
        )
    };
    if no_matches.is_none() && stdout.total_bytes == 0 && stderr.total_bytes == 0 {
        // A command that ran and found nothing is a result, unlike one that
        // did not run (Cortex 1.6).
        output.push_str("\nThe command ran and printed no output.");
    }
    // The per-stream render budgets reserve room for all framing and exact
    // omission counts. Keep this guard as a safe failure instead of cutting
    // off the tail of stderr where the actual failure reason often appears.
    debug_assert!(output.len() <= MAX_TOOL_RESULT_BYTES);
    output
}

fn read_capped(
    reader: &mut impl Read,
    output: &mut CapturedOutput,
    eof: &mut bool,
) -> io::Result<()> {
    let mut buffer = [0u8; 4096];
    let mut drained = 0usize;
    loop {
        let count = match reader.read(&mut buffer) {
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if count == 0 {
            *eof = true;
            return Ok(());
        }
        drained += count;
        output.push(&buffer[..count]);
        if drained >= 64 * 1024 {
            return Ok(());
        }
    }
}

#[cfg(unix)]
fn set_nonblocking(pipe: &impl std::os::fd::AsRawFd) -> nix::Result<()> {
    use nix::fcntl::{FcntlArg, OFlag, fcntl};
    let fd = pipe.as_raw_fd();
    let flags = OFlag::from_bits_truncate(fcntl(fd, FcntlArg::F_GETFL)?);
    fcntl(fd, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK)).map(|_| ())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ViewFileArgs {
    path: String,
    start_line: Option<u32>,
    end_line: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GrepArgs {
    query: String,
    paths: Vec<String>,
    max_results: Option<u8>,
}

pub fn execute_readonly(request: &ToolRequest) -> Result<Option<String>, ToolError> {
    let root = std::env::current_dir()
        .and_then(|path| path.canonicalize())
        .map_err(|_| ToolError::InvalidWorkspace)?;
    execute_readonly_at(request, &root)
}

fn execute_readonly_at(request: &ToolRequest, root: &Path) -> Result<Option<String>, ToolError> {
    let canonical_root = root
        .canonicalize()
        .map_err(|_| ToolError::InvalidWorkspace)?;
    let root = canonical_root.as_path();
    let result = match request.name {
        ToolName::ViewFile => {
            let args: ViewFileArgs = serde_json::from_value(request.arguments.clone())
                .map_err(|_| ToolError::ReadFailed)?;
            view_file(root, &args)?
        }
        ToolName::GrepSearch => {
            let args: GrepArgs = serde_json::from_value(request.arguments.clone())
                .map_err(|_| ToolError::ReadFailed)?;
            grep(root, &args)?
        }
        ToolName::InvokeSubagent
        | ToolName::ReplaceFileContent
        | ToolName::RunCommand
        | ToolName::RequestDecision
        | ToolName::ProcessStatus
        | ToolName::ProcessStop => {
            return Ok(None);
        }
    };
    if result.len() > MAX_TOOL_RESULT_BYTES {
        return Err(ToolError::ResultTooLarge);
    }
    Ok(Some(result))
}

pub(crate) fn expand_home(raw: &str) -> PathBuf {
    if raw == "~"
        && let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty())
    {
        return PathBuf::from(home);
    }
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty())
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(raw)
}

fn resolve_command_cwd(root: &Path, raw: &str) -> Result<PathBuf, ToolError> {
    if raw.trim().is_empty() || raw.contains('\0') {
        return Err(ToolError::WorkingDirectoryUnavailable);
    }
    let expanded = expand_home(raw);
    let candidate = if expanded.is_absolute() {
        expanded
    } else {
        root.join(expanded)
    };
    let canonical = candidate
        .canonicalize()
        .map_err(|_| ToolError::WorkingDirectoryUnavailable)?;
    if !fs::metadata(&canonical)
        .map_err(|_| ToolError::WorkingDirectoryUnavailable)?
        .is_dir()
    {
        return Err(ToolError::WorkingDirectoryUnavailable);
    }
    Ok(canonical)
}

fn resolve(root: &Path, path: &str) -> Result<PathBuf, ToolError> {
    let canonical_root = root
        .canonicalize()
        .map_err(|_| ToolError::InvalidWorkspace)?;
    let root = canonical_root.as_path();
    let relative = Path::new(path);
    if relative
        .components()
        .any(|part| matches!(part, Component::ParentDir))
    {
        return Err(ToolError::InvalidPath);
    }
    let candidate = if relative.is_absolute() {
        relative.to_path_buf()
    } else {
        root.join(relative)
    };
    let path = candidate
        .canonicalize()
        .map_err(|_| ToolError::ReadFailed)?;
    if !path.starts_with(root) {
        return Err(ToolError::InvalidPath);
    }
    Ok(path)
}

fn read_regular_file_to_string(path: &Path, max_bytes: u64) -> Result<String, ToolError> {
    let file = open_regular_file(path, false)?;
    let metadata = file.metadata().map_err(|_| ToolError::ReadFailed)?;
    if metadata.len() > max_bytes {
        return Err(ToolError::ResultTooLarge);
    }
    let mut content = String::with_capacity(metadata.len() as usize);
    file.take(max_bytes.saturating_add(1))
        .read_to_string(&mut content)
        .map_err(|_| ToolError::ReadFailed)?;
    if content.len() as u64 > max_bytes {
        return Err(ToolError::ResultTooLarge);
    }
    Ok(content)
}

fn open_regular_file(path: &Path, write: bool) -> Result<fs::File, ToolError> {
    let path_metadata = fs::symlink_metadata(path).map_err(|_| ToolError::ReadFailed)?;
    if !path_metadata.file_type().is_file() {
        return Err(ToolError::ReadFailed);
    }

    let mut options = fs::OpenOptions::new();
    options.read(true).write(write);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nix::libc::O_NONBLOCK | nix::libc::O_NOFOLLOW);
    }
    let file = options.open(path).map_err(|_| ToolError::ReadFailed)?;
    let metadata = file.metadata().map_err(|_| ToolError::ReadFailed)?;
    if !metadata.file_type().is_file() {
        return Err(ToolError::ReadFailed);
    }
    Ok(file)
}

fn view_file(root: &Path, args: &ViewFileArgs) -> Result<String, ToolError> {
    let start_line = args.start_line.unwrap_or(1);
    if start_line == 0 || args.end_line == Some(0) {
        return Err(ToolError::ReadFailed);
    }
    let end_line = args
        .end_line
        .unwrap_or_else(|| start_line.saturating_add(MAX_VIEW_FILE_LINES - 1));
    if end_line < start_line || end_line.saturating_sub(start_line) >= MAX_VIEW_FILE_LINES {
        return Err(ToolError::ReadFailed);
    }
    let path = resolve(root, &args.path)?;
    let content = read_regular_file_to_string(&path, 1024 * 1024)?;
    let start = start_line as usize;
    let take = end_line
        .saturating_sub(start_line)
        .saturating_add(1)
        .min(MAX_VIEW_FILE_LINES) as usize;
    let mut output = String::new();
    for (index, line) in content.lines().enumerate().skip(start - 1).take(take) {
        output.push_str(&format!("{}: {}\n", index + 1, line));
        if output.len() > MAX_TOOL_RESULT_BYTES {
            return Err(ToolError::ResultTooLarge);
        }
    }
    Ok(if output.is_empty() {
        "No lines in the requested range.".into()
    } else {
        output
    })
}

fn grep(root: &Path, args: &GrepArgs) -> Result<String, ToolError> {
    let max = args.max_results.unwrap_or(50).min(100) as usize;
    let mut pending = VecDeque::new();
    for path in &args.paths {
        let path = resolve(root, path)?;
        let metadata = fs::symlink_metadata(&path).map_err(|_| ToolError::ReadFailed)?;
        if !metadata.is_dir() && !metadata.file_type().is_file() {
            return Err(ToolError::ReadFailed);
        }
        pending.push_back(path);
    }
    let mut output = String::new();
    let mut visited = 0usize;
    let mut scanned_bytes = 0u64;
    let mut result_count = 0usize;
    'search: while let Some(path) = pending.pop_back() {
        visited += 1;
        if visited > MAX_GREP_VISITED_PATHS || output.len() >= MAX_TOOL_RESULT_BYTES {
            break;
        }
        let path = path.canonicalize().map_err(|_| ToolError::ReadFailed)?;
        if !path.starts_with(root) {
            continue;
        }
        let metadata = fs::symlink_metadata(&path).map_err(|_| ToolError::ReadFailed)?;
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_dir() {
            for entry in fs::read_dir(&path).map_err(|_| ToolError::ReadFailed)? {
                let entry = entry.map_err(|_| ToolError::ReadFailed)?;
                if entry.file_name().to_string_lossy().starts_with('.') {
                    continue;
                }
                if entry
                    .file_type()
                    .map_err(|_| ToolError::ReadFailed)?
                    .is_symlink()
                {
                    continue;
                }
                if pending.len() + visited < MAX_GREP_VISITED_PATHS {
                    pending.push_back(entry.path());
                }
            }
            continue;
        }
        if !metadata.file_type().is_file() {
            continue;
        }
        if metadata.len() > MAX_GREP_FILE_BYTES {
            continue;
        }
        scanned_bytes = scanned_bytes.saturating_add(metadata.len());
        if scanned_bytes > MAX_GREP_SCAN_BYTES {
            break;
        }
        let Ok(content) = read_regular_file_to_string(&path, MAX_GREP_FILE_BYTES) else {
            continue;
        };
        for (line_number, line) in content.lines().enumerate() {
            if line.contains(&args.query) {
                let shown = path
                    .strip_prefix(root)
                    .map_err(|_| ToolError::InvalidPath)?;
                output.push_str(&format!(
                    "{}:{}: {}\n",
                    shown.display(),
                    line_number + 1,
                    line
                ));
                result_count += 1;
                if result_count >= max {
                    break 'search;
                }
                if output.len() > MAX_TOOL_RESULT_BYTES {
                    return Err(ToolError::ResultTooLarge);
                }
            }
        }
    }
    if output.len() > MAX_TOOL_RESULT_BYTES {
        return Err(ToolError::ResultTooLarge);
    }
    Ok(if output.is_empty() {
        "No matches found.".into()
    } else {
        output
    })
}

#[cfg(test)]
mod tests {
    use super::{
        ActionPreimage, MAX_TOOL_RESULT_BYTES, ManagedProcessRegistry, ToolError,
        applied_change_result, execute_approved_action_at, execute_approved_action_at_deadline,
        execute_readonly_at, execute_session_process_tool, no_matches_message, prepare_action_at,
    };
    use crate::domain::models::tools::ToolRequest;
    use serde_json::json;
    use std::{
        fs,
        os::unix::fs::symlink,
        path::PathBuf,
        process::Command,
        sync::atomic::AtomicBool,
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };

    #[test]
    fn expired_server_deadline_prevents_file_truncation() {
        let root =
            std::env::temp_dir().join(format!("cortex-file-deadline-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("target.txt"), "original contents").unwrap();
        let request = ToolRequest::from_event(&json!({
            "call_id":"30000000-0000-4000-8000-000000000003",
            "name":"replace_file_content",
            "arguments":{"path":"target.txt","find":"original","replace":"changed"}
        }))
        .unwrap();
        let preimage = prepare_action_at(&request, &root).unwrap();
        let deadline = Instant::now() - std::time::Duration::from_millis(1);
        assert_eq!(
            execute_approved_action_at_deadline(
                &request,
                &preimage,
                &AtomicBool::new(false),
                &root,
                deadline,
                None,
            ),
            Err(ToolError::ActionTimedOut)
        );
        assert_eq!(
            fs::read_to_string(root.join("target.txt")).unwrap(),
            "original contents"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn expired_server_deadline_prevents_command_spawn() {
        let root = std::env::temp_dir().join(format!("cortex-deadline-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let request = ToolRequest::from_event(&json!({
            "call_id":"30000000-0000-4000-8000-000000000003",
            "name":"run_command",
            "arguments":{"cwd":".","argv":["sh","-c","touch marker"]}
        }))
        .unwrap();
        let preimage = prepare_action_at(&request, &root).unwrap();
        let deadline = Instant::now() - std::time::Duration::from_millis(1);
        assert_eq!(
            execute_approved_action_at_deadline(
                &request,
                &preimage,
                &AtomicBool::new(false),
                &root,
                deadline,
                None,
            ),
            Err(ToolError::ActionTimedOut)
        );
        assert!(!root.join("marker").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn partial_write_fixture_child() {
        let Ok(path) = std::env::var("CORTEX_CLI_PARTIAL_WRITE_PATH") else {
            return;
        };
        let path = PathBuf::from(path);
        fs::write(&path, "before").unwrap();
        let request = ToolRequest::from_event(&json!({
            "call_id":"30000000-0000-4000-8000-000000000003",
            "name":"replace_file_content",
            "arguments":{"path":"partial.txt","find":"before","replace":"x".repeat(4096)}
        }))
        .unwrap();
        let root = path.parent().unwrap().canonicalize().unwrap();
        let preimage = prepare_action_at(&request, &root).unwrap();
        assert_eq!(
            execute_approved_action_at(&request, &preimage, &AtomicBool::new(false), &root),
            Err(ToolError::ActionOutcomeUnknown)
        );
        let written = fs::metadata(&path).unwrap().len();
        assert!(
            written > 0 && written < 4096,
            "expected a partial write, got {written} bytes"
        );
    }

    #[test]
    fn partial_file_write_is_not_reported_as_zero_effect() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp = std::env::temp_dir().join(format!("cortex-cli-partial-write-{nonce}"));
        fs::create_dir_all(&temp).unwrap();
        let path = temp.join("partial.txt");
        let test_binary = std::env::current_exe().unwrap();
        let output = Command::new("sh")
            .args(["-c", "ulimit -f 1; trap '' XFSZ; exec \"$@\"", "sh"])
            .arg(test_binary)
            .args([
                "--exact",
                "domain::services::tools::tests::partial_write_fixture_child",
                "--nocapture",
            ])
            .env("CORTEX_CLI_PARTIAL_WRITE_PATH", &path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "limited child failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let written = fs::metadata(&path).unwrap().len();
        assert!(
            written > 0 && written < 4096,
            "expected a partial write, got {written} bytes"
        );
        fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn absolute_and_relative_paths_share_the_same_canonical_workspace_boundary() {
        let root =
            std::env::temp_dir().join(format!("cortex-absolute-path-{}", rand::random::<u64>()));
        fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        fs::write(root.join("settings.ini"), "environment=staging\n").unwrap();
        symlink("settings.ini", root.join("first-link")).unwrap();
        symlink("first-link", root.join("second-link")).unwrap();
        for path in [
            "settings.ini".to_owned(),
            root.join("settings.ini").to_string_lossy().into_owned(),
            root.join("second-link").to_string_lossy().into_owned(),
        ] {
            let request=ToolRequest::from_event(&json!({"call_id":"30000000-0000-4000-8000-000000000003","name":"view_file","arguments":{"path":path}})).unwrap();
            assert!(
                execute_readonly_at(&request, &root)
                    .unwrap()
                    .unwrap()
                    .contains("environment=staging")
            );
            let request=ToolRequest::from_event(&json!({"call_id":"30000000-0000-4000-8000-000000000003","name":"replace_file_content","arguments":{"path":path,"find":"staging","replace":"production"}})).unwrap();
            assert!(
                matches!(prepare_action_at(&request,&root),Ok(ActionPreimage::File{path,..}) if path==root.join("settings.ini"))
            );
        }
        assert_eq!(
            super::resolve(&root, &root.parent().unwrap().to_string_lossy()),
            Err(ToolError::InvalidPath)
        );
        assert_eq!(
            super::resolve(&root, "../settings.ini"),
            Err(ToolError::InvalidPath)
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn symlinks_resolving_outside_the_workspace_are_rejected() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp = std::env::temp_dir().join(format!("cortex-cli-tool-symlink-{nonce}"));
        let root = temp.join("workspace");
        let outside = temp.join("outside.txt");
        fs::create_dir_all(&root).unwrap();
        fs::write(&outside, "private fixture").unwrap();
        symlink(&outside, root.join("escape.txt")).unwrap();
        let call_id = "30000000-0000-4000-8000-000000000003";

        for arguments in [
            json!({"path":"escape.txt"}),
            json!({"path":root.join("escape.txt").to_string_lossy()}),
            json!({"path":outside.to_string_lossy()}),
            json!({"query":"private","paths":["escape.txt"]}),
        ] {
            let name = if arguments.get("path").is_some() {
                "view_file"
            } else {
                "grep_search"
            };
            let request = ToolRequest::from_event(
                &json!({"call_id":call_id,"name":name,"arguments":arguments}),
            )
            .unwrap();
            assert_eq!(
                execute_readonly_at(&request, &root),
                Err(ToolError::InvalidPath)
            );
        }
        fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn grep_result_limit_applies_across_files_in_a_directory() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("cortex-cli-grep-bound-{nonce}"));
        fs::create_dir_all(&root).unwrap();
        for name in ["a.txt", "b.txt", "c.txt"] {
            fs::write(root.join(name), "needle\n").unwrap();
        }
        for paths in [
            serde_json::json!(["a.txt", "b.txt", "c.txt"]),
            serde_json::json!(["."]),
        ] {
            let request = ToolRequest::from_event(&serde_json::json!({
                "call_id":"30000000-0000-4000-8000-000000000003",
                "name":"grep_search",
                "arguments":{"query":"needle","paths":paths,"max_results":1}
            }))
            .unwrap();

            let result = execute_readonly_at(&request, &root).unwrap().unwrap();
            assert_eq!(result.lines().count(), 1);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn workspace_root_alias_preserves_real_containment_for_reads_edits_and_grep() {
        use std::os::unix::fs::symlink;
        let base = std::env::temp_dir().join(format!(
            "cortex-root-alias-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let real = base.join("real");
        let alias = base.join("alias");
        fs::create_dir_all(&real).unwrap();
        symlink(&real, &alias).unwrap();
        fs::write(real.join("file.txt"), "before\n").unwrap();
        fs::write(base.join("outside.txt"), "outside\n").unwrap();
        symlink(base.join("outside.txt"), real.join("escape.txt")).unwrap();
        let make = |name: &str, path: serde_json::Value| {
            ToolRequest::from_event(&json!({"call_id":"30000000-0000-4000-8000-000000000003","name":name,"arguments":path})).unwrap()
        };
        for path in [
            "file.txt".to_owned(),
            alias.join("file.txt").to_string_lossy().into_owned(),
        ] {
            let read = make("view_file", json!({"path":path}));
            assert!(
                execute_readonly_at(&read, &alias)
                    .unwrap()
                    .unwrap()
                    .contains("before")
            );
        }
        let grep = make(
            "grep_search",
            json!({"query":"before","paths":["file.txt"]}),
        );
        assert!(
            execute_readonly_at(&grep, &alias)
                .unwrap()
                .unwrap()
                .contains("before")
        );
        let edit = make(
            "replace_file_content",
            json!({"path":"file.txt","find":"before","replace":"after"}),
        );
        let preimage = prepare_action_at(&edit, &alias).unwrap();
        execute_approved_action_at(&edit, &preimage, &AtomicBool::new(false), &alias).unwrap();
        assert_eq!(
            fs::read_to_string(real.join("file.txt")).unwrap(),
            "after\n"
        );
        for path in ["escape.txt", "../outside.txt"] {
            assert_eq!(
                execute_readonly_at(&make("view_file", json!({"path":path})), &alias),
                Err(ToolError::InvalidPath)
            );
        }
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn change_diff_uses_actual_lines_handles_newlines_and_bounds_long_lines() {
        let changed = applied_change_result("sample", "prefix old suffix\n", "prefix new suffix\n");
        assert!(changed.contains("- prefix old suffix\n+ prefix new suffix"));
        assert!(changed.contains("Updated sample +1 -1"));
        let inserted = applied_change_result("sample", "a\nb\n", "a\nx\nb\n");
        assert!(inserted.contains("Updated sample +1 -0"));
        assert!(inserted.contains("+ x\n"));
        let removed = applied_change_result("sample", "a\nx\nb\n", "a\nb\n");
        assert!(removed.contains("Updated sample +0 -1"));
        let newline = applied_change_result("sample", "same", "same\n");
        assert!(newline.contains("- same\n\\ No newline at end of file\n+ same\n"));
        let large =
            applied_change_result("sample", &"a".repeat(1024 * 1024), &"b".repeat(1024 * 1024));
        assert!(large.len() <= MAX_TOOL_RESULT_BYTES);
        assert!(large.starts_with("File change applied."));
        assert!(large.contains("Diff preview omitted"));

        let multi_before = (1..=20)
            .map(|n| format!("line {n}\n"))
            .collect::<String>();
        let multi_after = (1..=20)
            .map(|n| match n {
                2 => "line 2 edited\n".to_string(),
                18 => "line 18 edited\n".to_string(),
                _ => format!("line {n}\n"),
            })
            .collect::<String>();
        let multi = applied_change_result("multi.rs", &multi_before, &multi_after);
        assert!(multi.contains("Updated multi.rs +2 -2"));
        assert_eq!(multi.matches("@@ ").count(), 2);
        assert!(multi.contains("  line 1\n- line 2\n+ line 2 edited\n  line 3\n"));
        assert!(!multi.contains("line 10"));
    }

    #[test]
    fn actual_edit_returns_bounded_diff_and_literal_argv_does_not_expand_shell_syntax() {
        let root = std::env::temp_dir().join(format!(
            "cortex-actual-diff-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("fixture.txt"), "heading\nbefore\nending\n").unwrap();
        let request = ToolRequest::from_event(&json!({"call_id":"30000000-0000-4000-8000-000000000003", "name":"replace_file_content", "arguments":{"path":"fixture.txt","find":"before", "replace":"after\nsecond"}})).unwrap();
        let preimage = prepare_action_at(&request, &root).unwrap();
        let result =
            execute_approved_action_at(&request, &preimage, &AtomicBool::new(false), &root)
                .unwrap();
        assert_eq!(
            fs::read_to_string(root.join("fixture.txt")).unwrap(),
            "heading\nafter\nsecond\nending\n"
        );
        assert!(result.contains("Updated fixture.txt +2 -1"));
        assert!(result.contains("@@ -1,3 +1,4 @@\n  heading\n- before\n+ after\n+ second\n  ending"));
        let literal = ToolRequest::from_event(&json!({"call_id":"30000000-0000-4000-8000-000000000003", "name":"run_command", "arguments":{"cwd":".","argv":["printf","%s", "*.txt ; touch unapproved-marker"]}})).unwrap();
        let preimage = prepare_action_at(&literal, &root).unwrap();
        let result =
            execute_approved_action_at(&literal, &preimage, &AtomicBool::new(false), &root)
                .unwrap();
        assert!(result.contains("*.txt ; touch unapproved-marker"));
        assert!(!root.join("unapproved-marker").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn approved_file_action_rechecks_the_preimage_before_writing() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("cortex-cli-action-preimage-{nonce}"));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("note.txt");
        fs::write(&path, "before").unwrap();
        let request = ToolRequest::from_event(&json!({
            "call_id":"30000000-0000-4000-8000-000000000003",
            "name":"replace_file_content",
            "arguments":{"path":"note.txt","find":"before","replace":"after"}
        }))
        .unwrap();
        let preimage = prepare_action_at(&request, &root).unwrap();
        assert!(matches!(preimage, ActionPreimage::File { .. }));
        fs::write(&path, "changed after approval").unwrap();
        assert_eq!(
            execute_approved_action_at(&request, &preimage, &AtomicBool::new(false), &root),
            Err(ToolError::ReadFailed)
        );
        assert_eq!(fs::read_to_string(path).unwrap(), "changed after approval");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cancelled_command_stops_its_process_group_without_affecting_unrelated_processes() {
        use std::{
            process::Command,
            sync::{Arc, atomic::AtomicBool},
            thread,
            time::{Duration, Instant},
        };
        let root = std::env::current_dir().unwrap().canonicalize().unwrap();
        let request = ToolRequest::from_event(&serde_json::json!({
            "call_id":"30000000-0000-4000-8000-000000000003",
            "name":"run_command",
            "arguments":{"cwd":".","argv":["sh","-c","sleep 30 & wait"]}
        }))
        .unwrap();
        let preimage = prepare_action_at(&request, &root).unwrap();
        let mut unrelated = Command::new("sleep").arg("2").spawn().unwrap();
        let cancellation = Arc::new(AtomicBool::new(false));
        let worker_cancellation = cancellation.clone();
        let action = std::thread::spawn(move || {
            execute_approved_action_at(&request, &preimage, &worker_cancellation, &root)
        });
        thread::sleep(Duration::from_millis(150));
        let started = Instant::now();
        cancellation.store(true, std::sync::atomic::Ordering::Release);
        assert_eq!(action.join().unwrap(), Err(ToolError::ActionCancelled));
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(
            unrelated.try_wait().unwrap().is_none(),
            "unrelated child was terminated"
        );
        let _ = unrelated.kill();
        let _ = unrelated.wait();
    }

    #[test]
    fn large_command_output_stays_within_budget_and_keeps_late_stderr_failure() {
        use crate::domain::models::tools::MAX_TOOL_RESULT_BYTES;

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("cortex-cli-command-output-{nonce}"));
        fs::create_dir_all(&root).unwrap();
        let request = ToolRequest::from_event(&json!({
            "call_id":"30000000-0000-4000-8000-000000000003",
            "name":"run_command",
            "arguments":{
                "cwd":".",
                "argv":["sh","-c",r#"dd if=/dev/zero bs=50000 count=1 2>/dev/null | tr '\000' O; printf 'ERR-HEAD\n' >&2; dd if=/dev/zero bs=50000 count=1 2>/dev/null | tr '\000' E >&2; printf 'LATE-FAILURE-SENTINEL\n' >&2; exit 7"#]
            }
        }))
        .unwrap();
        let preimage = prepare_action_at(&request, &root).unwrap();
        let output =
            execute_approved_action_at(&request, &preimage, &AtomicBool::new(false), &root)
                .unwrap();

        assert!(output.len() <= MAX_TOOL_RESULT_BYTES);
        assert!(output.starts_with("exit code: 7\nstdout:\nO"));
        assert!(output.contains("\nstderr:\nERR-HEAD\n"));
        assert!(output.contains("LATE-FAILURE-SENTINEL\n"));
        let stdout = output
            .split_once("stdout:\n")
            .unwrap()
            .1
            .split_once("\nstderr:\n")
            .unwrap()
            .0;
        let stderr = output.split_once("\nstderr:\n").unwrap().1;
        assert_eq!(
            stdout.matches('O').count() as u128 + omitted_bytes(stdout, "stdout"),
            50_000
        );
        assert_eq!(
            stderr.matches('E').count() as u128
                - "ERR-HEAD\nLATE-FAILURE-SENTINEL\n".matches('E').count() as u128
                + omitted_bytes(stderr, "stderr"),
            50_000
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn contiguous_unicode_output_survives_the_internal_buffer_split() {
        let text = format!("{}🦊TAIL", "x".repeat(8191));
        for split in [8191, 8192, 8193, 8194, 8195, text.len()] {
            let mut capture = super::CapturedOutput::new(super::COMMAND_CAPTURE_BYTES);
            capture.push(&text.as_bytes()[..split]);
            capture.push(&text.as_bytes()[split..]);
            let rendered = capture.render("stdout", super::COMMAND_STREAM_RESULT_BYTES);
            assert_eq!(rendered, text, "read chunk split at {split}");
        }
    }

    #[test]
    fn command_output_budget_remains_utf8_safe_with_unicode_and_invalid_bytes() {
        let unicode = "🦊\n".repeat(12_000);
        let mut capture = super::CapturedOutput::new(super::COMMAND_CAPTURE_BYTES);
        capture.push(unicode.as_bytes());
        let rendered = capture.render("stdout", super::COMMAND_STREAM_RESULT_BYTES);
        assert!(rendered.len() <= super::COMMAND_STREAM_RESULT_BYTES);
        assert!(rendered.is_char_boundary(rendered.len()));
        assert!(rendered.contains("🦊"));

        let mut incomplete_at_eof = super::CapturedOutput::new(super::COMMAND_CAPTURE_BYTES);
        incomplete_at_eof.push(b"prefix \xf0\x9f");
        let rendered = incomplete_at_eof.render("stdout", super::COMMAND_STREAM_RESULT_BYTES);
        assert!(rendered.ends_with('�'));
        assert!(!rendered.contains("bytes omitted from stdout"));

        let shifted_unicode = format!("x{}", "🦊".repeat(12_000));
        let mut mixed = vec![0xff];
        mixed.extend_from_slice(shifted_unicode.as_bytes());
        let mut capture = super::CapturedOutput::new(super::COMMAND_CAPTURE_BYTES);
        capture.push(&mixed);
        let rendered = capture.render("stdout", super::COMMAND_STREAM_RESULT_BYTES);
        assert!(rendered.len() <= super::COMMAND_STREAM_RESULT_BYTES);
        let (head, rest) = rendered.split_once("\n...[").unwrap();
        let (marker, tail) = rest.split_once("]...\n").unwrap();
        assert_eq!(tail.matches('�').count(), 0);
        assert_eq!(rendered.matches('�').count(), head.matches('�').count());
        let omitted: u128 = marker
            .split_once(" bytes omitted from stdout")
            .unwrap()
            .0
            .parse()
            .unwrap();
        assert_eq!(
            head.len() as u128 + tail.len() as u128 + omitted,
            mixed.len() as u128 + 2
        );

        let invalid = vec![0xff; 12_000];
        let mut capture = super::CapturedOutput::new(super::COMMAND_CAPTURE_BYTES);
        capture.push(&invalid);
        let rendered = capture.render("stdout", super::COMMAND_STREAM_RESULT_BYTES);
        assert!(rendered.len() <= super::COMMAND_STREAM_RESULT_BYTES);
        assert!(rendered.is_char_boundary(rendered.len()));
        assert_eq!(
            rendered.matches('�').count() as u128 + omitted_bytes(&rendered, "stdout"),
            invalid.len() as u128
        );

        let mut short_invalid = vec![0xff; 6_000];
        short_invalid.extend_from_slice("🦊".repeat(3_000).as_bytes());
        short_invalid.extend_from_slice(b"\nLATE-DIAGNOSTIC\n");
        let mut capture = super::CapturedOutput::new(super::COMMAND_CAPTURE_BYTES);
        capture.push(&short_invalid);
        let rendered = capture.render("stderr", super::COMMAND_STREAM_RESULT_BYTES);
        assert!(rendered.len() <= super::COMMAND_STREAM_RESULT_BYTES);
        assert!(rendered.contains("LATE-DIAGNOSTIC"));
        let (head, rest) = rendered.split_once("\n...[").unwrap();
        let (marker, tail) = rest.split_once("]...\n").unwrap();
        assert_eq!(tail.matches('�').count(), 0);
        assert_eq!(rendered.matches('�').count(), head.matches('�').count());
        let omitted: u128 = marker
            .split_once(" bytes omitted from stderr")
            .unwrap()
            .0
            .parse()
            .unwrap();
        assert_eq!(
            head.len() as u128 + tail.len() as u128 + omitted,
            short_invalid.len() as u128 + 2 * head.matches('�').count() as u128
        );
    }

    fn omitted_bytes(section: &str, stream: &str) -> u128 {
        let prefix = "...[";
        section
            .lines()
            .find_map(|line| {
                let count = line.strip_prefix(prefix)?;
                let count = count.strip_suffix("]...")?;
                let (count, label) = count.split_once(" bytes omitted from ")?;
                (label == stream).then(|| count.parse().ok()).flatten()
            })
            .expect("an exact omission marker for each truncated stream")
    }

    #[test]
    fn command_result_distinguishes_signal_termination_from_exit_code() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("cortex-cli-command-signal-{nonce}"));
        fs::create_dir_all(&root).unwrap();
        let request = ToolRequest::from_event(&json!({
            "call_id":"30000000-0000-4000-8000-000000000003",
            "name":"run_command",
            "arguments":{"cwd":".","argv":["sh","-c","kill -TERM $$"]}
        }))
        .unwrap();
        let preimage = prepare_action_at(&request, &root).unwrap();
        let output =
            execute_approved_action_at(&request, &preimage, &AtomicBool::new(false), &root)
                .unwrap();
        assert!(output.starts_with("terminated by signal: 15\n"));
        assert!(!output.contains("exit code: -1"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn fifo_paths_are_rejected_without_blocking_file_tools() {
        use nix::{sys::stat::Mode, unistd::mkfifo};

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("cortex-cli-tool-fifo-{nonce}"));
        fs::create_dir_all(&root).unwrap();
        let fifo = root.join("pipe");
        mkfifo(&fifo, Mode::S_IRUSR | Mode::S_IWUSR).unwrap();

        let view = ToolRequest::from_event(&json!({
            "call_id":"30000000-0000-4000-8000-000000000003",
            "name":"view_file",
            "arguments":{"path":"pipe"}
        }))
        .unwrap();
        let grep = ToolRequest::from_event(&json!({
            "call_id":"30000000-0000-4000-8000-000000000003",
            "name":"grep_search",
            "arguments":{"query":"needle","paths":["pipe"]}
        }))
        .unwrap();
        let replace = ToolRequest::from_event(&json!({
            "call_id":"30000000-0000-4000-8000-000000000003",
            "name":"replace_file_content",
            "arguments":{"path":"pipe","find":"old","replace":"new"}
        }))
        .unwrap();
        let started = Instant::now();
        assert_eq!(
            execute_readonly_at(&view, &root),
            Err(ToolError::ReadFailed)
        );
        assert_eq!(
            execute_readonly_at(&grep, &root),
            Err(ToolError::ReadFailed)
        );
        assert_eq!(
            prepare_action_at(&replace, &root),
            Err(ToolError::ReadFailed)
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        fs::remove_file(fifo).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn command_cwd_outside_workspace_can_prepare_and_execute_after_policy_approval() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp = std::env::temp_dir().join(format!("cortex-cli-external-cwd-{nonce}"));
        let root = temp.join("project");
        let outside = temp.join("outside_cache");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("big.bin"), "ok").unwrap();

        let request = ToolRequest::from_event(&json!({
            "call_id": "30000000-0000-4000-8000-000000000003",
            "name": "run_command",
            "arguments": {"cwd": outside.to_string_lossy(), "argv": ["ls", "-1"]}
        }))
        .unwrap();
        let preimage = prepare_action_at(&request, &root).unwrap();
        let output =
            execute_approved_action_at(&request, &preimage, &AtomicBool::new(false), &root)
                .unwrap();
        assert!(output.contains("exit code: 0"));
        assert!(output.contains("big.bin"));
        fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn commands_report_start_and_preserve_approved_literal_arguments() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("cortex-cli-command-truth-{nonce}"));
        fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let request = |arguments: serde_json::Value| {
            ToolRequest::from_event(&json!({
                "call_id": "30000000-0000-4000-8000-000000000016",
                "name": "run_command",
                "arguments": arguments
            }))
            .unwrap()
        };
        let run = |request: &ToolRequest| {
            let preimage = prepare_action_at(request, &root)?;
            execute_approved_action_at(request, &preimage, &AtomicBool::new(false), &root)
        };
        // A guessed working directory that does not exist: nothing runs.
        let guessed = request(
            json!({"cwd": root.join("no-such-home").to_string_lossy(), "argv": ["find", "/tmp"]}),
        );
        assert_eq!(run(&guessed), Err(ToolError::WorkingDirectoryUnavailable));
        assert!(
            ToolError::WorkingDirectoryUnavailable
                .to_string()
                .contains("gives no information about the paths in its arguments")
        );
        // A program that is not installed does not start.
        let absent = request(json!({"cwd": ".", "argv": ["cortex-no-such-program-16"]}));
        assert_eq!(run(&absent), Err(ToolError::CommandNotStarted));
        // A command that runs and finds nothing says that it ran.
        let empty = request(json!({"cwd": ".", "argv": ["find", ".", "-name", "no-such-file-16"]}));
        let output = run(&empty).unwrap();
        assert!(output.starts_with("exit code: 0"), "{output}");
        assert!(output.ends_with("The command ran and printed no output."));
        let literal = request(
            json!({"cwd":".","argv":["printf","%s\n","~","~/literal","$HOME","*.rs","|","a b"]}),
        );
        let output = run(&literal).unwrap();
        assert!(
            output.contains("stdout:\n~\n~/literal\n$HOME\n*.rs\n|\na b\n"),
            "{output}"
        );
        if let Some(home) = std::env::var_os("HOME").filter(|home| !home.is_empty()) {
            let home = PathBuf::from(home).canonicalize().unwrap();
            let output = run(&request(json!({"cwd":"~","argv":["pwd","-P"]}))).unwrap();
            assert!(output.contains(&*home.to_string_lossy()));
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn background_process_registry_tracks_status_and_stops_cleanly() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("cortex-cli-bg-{nonce}"));
        fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let registry = ManagedProcessRegistry::default();
        let request = ToolRequest::from_event(&json!({
            "call_id": "30000000-0000-4000-8000-000000000020",
            "name": "run_command",
            "arguments": {
                "cwd": ".",
                "argv": ["python3", "-m", "http.server", "0"],
                "background": true,
                "wait_ms": 250
            }
        }))
        .unwrap();
        let preimage = prepare_action_at(&request, &root).unwrap();
        let started_json = execute_approved_action_at_deadline(
            &request,
            &preimage,
            &AtomicBool::new(false),
            &root,
            Instant::now() + Duration::from_secs(10),
            Some(&registry),
        )
        .unwrap();
        let started: serde_json::Value = serde_json::from_str(&started_json).unwrap();
        assert_eq!(started["status"], "running");
        let pid = started["pid"].as_u64().unwrap() as u32;
        assert!(pid > 0);
        assert_eq!(registry.active_summaries().len(), 1);

        let status_req = ToolRequest::from_event(&json!({
            "call_id": "30000000-0000-4000-8000-000000000021",
            "name": "process_status",
            "arguments": { "process_id": pid.to_string() }
        }))
        .unwrap();
        let status_json = execute_session_process_tool(&status_req, &registry)
            .unwrap()
            .unwrap();
        let status_val: serde_json::Value = serde_json::from_str(&status_json).unwrap();
        assert_eq!(status_val["status"], "running");
        assert_eq!(status_val["outcome_kind"], "process_running");
        assert_eq!(status_val["process_id"], pid.to_string());

        let stop_req = ToolRequest::from_event(&json!({
            "call_id": "30000000-0000-4000-8000-000000000022",
            "name": "process_stop",
            "arguments": { "pid": pid }
        }))
        .unwrap();
        let stop_json = execute_session_process_tool(&stop_req, &registry)
            .unwrap()
            .unwrap();
        let stop_val: serde_json::Value = serde_json::from_str(&stop_json).unwrap();
        assert_eq!(stop_val["status"], "stopped");
        assert!(registry.active_summaries().is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn no_matches_probe_commands_report_non_failure_status() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("cortex-cli-nomatch-{nonce}"));
        fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        fs::write(root.join("sample.txt"), "hello world\n").unwrap();
        let grep_req = ToolRequest::from_event(&json!({
            "call_id": "30000000-0000-4000-8000-000000000023",
            "name": "run_command",
            "arguments": { "cwd": ".", "argv": ["grep", "NO_SUCH_TOKEN_XYZ", "sample.txt"] }
        }))
        .unwrap();
        let preimage = prepare_action_at(&grep_req, &root).unwrap();
        let output =
            execute_approved_action_at(&grep_req, &preimage, &AtomicBool::new(false), &root)
                .unwrap();
        assert!(output.contains("outcome_kind: no_matches"), "{output}");
        assert!(output.contains("No matches found."), "{output}");
        assert_eq!(no_matches_message("lsof"), Some("No matching process found."));
        fs::remove_dir_all(root).unwrap();
    }
}
