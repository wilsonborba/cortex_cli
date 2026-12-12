//! Decoupled transcript presentation blocks shared across live streaming
//! updates and restored conversation replay.

use std::io::{self, Write};

use crossterm::{
    queue,
    style::{Attribute, ResetColor, SetAttribute},
};

use crate::{
    core::terminal_text::{clean, tool_display},
    domain::{
        models::tools::ToolName,
        services::chat::{
            OperationTranscriptEntry, TaskProgressState, TaskProgressStatus,
        },
    },
};

use super::terminal::{
    ThemeColors, clipped, command_preview, display_wrap_words, visible_literal,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnOutcome {
    Completed,
    Cancelled,
    Failed,
    Partial,
}

pub fn format_turn_outcome_line(outcome: TurnOutcome, elapsed_ms: u64) -> String {
    let duration = crate::core::duration::milliseconds(elapsed_ms);
    match outcome {
        TurnOutcome::Completed => format!("  ✓ Completed · {duration}"),
        TurnOutcome::Cancelled => format!("  ⊘ Cancelled · {duration}"),
        TurnOutcome::Failed => format!("  ✗ Failed · {duration}"),
        TurnOutcome::Partial => format!("  ◐ Partial · {duration}"),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolBlockStatus {
    Success,
    NoMatches,
    Failure,
    BackgroundRunning,
    Neutral,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExploredEntry {
    pub verb: String,
    pub target: String,
    pub summary: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub enum TranscriptBlock {
    UserMessage {
        source: String,
        text: String,
        attachments: Vec<String>,
    },
    AgentCommentary {
        text: String,
    },
    TaskProgressBlock {
        progress: TaskProgressState,
    },
    ExploredGroup {
        items: Vec<ExploredEntry>,
    },
    ToolActionBlock {
        title: String,
        outcome: String,
        lines: Vec<String>,
        is_diff: bool,
        status: ToolBlockStatus,
        elapsed_ms: u64,
        depth: u8,
        is_last_child: bool,
    },
    AssistantResponse {
        text: String,
    },
    CompletionSummary {
        outcome: TurnOutcome,
        elapsed_ms: u64,
    },
}

#[derive(Clone, Debug, Default)]
pub struct TranscriptStore {
    blocks: Vec<TranscriptBlock>,
    open_explored: Option<Vec<ExploredEntry>>,
}

impl TranscriptStore {
    pub fn clear(&mut self) {
        self.blocks.clear();
        self.open_explored = None;
    }

    pub fn open_explored(&self) -> Option<&[ExploredEntry]> {
        self.open_explored.as_deref()
    }

    pub fn flush_explored(&mut self) -> Option<TranscriptBlock> {
        let items = self.open_explored.take()?;
        if items.is_empty() {
            return None;
        }
        let block = TranscriptBlock::ExploredGroup { items };
        self.blocks.push(block.clone());
        Some(block)
    }

    pub fn push_user_message(
        &mut self,
        source: impl Into<String>,
        text: impl Into<String>,
        attachments: Vec<String>,
    ) {
        self.flush_explored();
        self.blocks.push(TranscriptBlock::UserMessage {
            source: source.into(),
            text: text.into(),
            attachments,
        });
    }

    pub fn push_commentary(&mut self, text: &str) -> bool {
        let cleaned = clean(text).trim().to_owned();
        if cleaned.is_empty() {
            return false;
        }
        self.flush_explored();
        if matches!(
            self.blocks.last(),
            Some(TranscriptBlock::AgentCommentary { text: prev }) if prev == &cleaned
        ) {
            return false;
        }
        self.blocks
            .push(TranscriptBlock::AgentCommentary { text: cleaned });
        true
    }

    pub fn push_operation(&mut self, entry: &OperationTranscriptEntry) -> Option<TranscriptBlock> {
        if matches!(entry.kind.as_str(), "Read" | "Search") && entry.depth == 0 {
            let item = explored_entry_from_operation(entry);
            self.open_explored.get_or_insert_with(Vec::new).push(item);
            return None;
        }
        self.flush_explored();
        let block = tool_block_from_operation(entry);
        self.blocks.push(block.clone());
        Some(block)
    }

    pub fn push_assistant_response(&mut self, text: &str) {
        let cleaned = clean(text).trim_end().to_owned();
        if cleaned.is_empty() {
            return;
        }
        self.flush_explored();
        self.blocks
            .push(TranscriptBlock::AssistantResponse { text: cleaned });
    }

    pub fn push_completion_with_outcome(&mut self, outcome: TurnOutcome, elapsed_ms: u64) {
        self.flush_explored();
        self.blocks
            .push(TranscriptBlock::CompletionSummary { outcome, elapsed_ms });
    }

    #[cfg(test)]
    pub fn render_plain(&mut self, cols: usize) -> Vec<String> {
        self.flush_explored();
        let mut out = Vec::new();
        for block in &self.blocks {
            if !out.is_empty() {
                out.push(String::new());
            }
            out.extend(format_block_plain(block, cols));
        }
        out
    }
}

pub fn is_no_matches_output(entry: &OperationTranscriptEntry) -> Option<&'static str> {
    if entry.kind != "Command" {
        return None;
    }
    let has_marker = entry.output.contains("outcome_kind: no_matches")
        || entry.output.contains("status: NoMatches");
    if has_marker {
        if entry.output.contains("No matching process found.") {
            return Some("No matching process found.");
        }
        return Some("No matches found.");
    }
    let exit_one = entry
        .output
        .strip_prefix("exit code: ")
        .and_then(|rest| rest.lines().next())
        .is_some_and(|code| code.trim() == "1");
    if !exit_one {
        return None;
    }
    let stdout_empty = entry
        .output
        .split_once("stdout:\n")
        .and_then(|(_, rest)| rest.split_once("\nstderr:\n"))
        .is_some_and(|(stdout, _)| stdout.trim().is_empty());
    let stderr_empty = entry
        .output
        .split_once("\nstderr:\n")
        .is_some_and(|(_, stderr)| {
            stderr
                .lines()
                .take_while(|line| {
                    *line != "The command ran and printed no output."
                        && *line != "No matching process found."
                        && *line != "No matches found."
                })
                .all(|line| line.trim().is_empty())
        });
    if !stdout_empty || !stderr_empty {
        return None;
    }
    let program = entry
        .target
        .split_whitespace()
        .next()
        .and_then(|word| std::path::Path::new(word).file_name())
        .and_then(|name| name.to_str())
        .unwrap_or("");
    if matches!(program, "lsof" | "pgrep") {
        Some("No matching process found.")
    } else if matches!(
        program,
        "grep" | "egrep" | "fgrep" | "rg" | "ag" | "find" | "test" | "diff" | "["
    ) {
        Some("No matches found.")
    } else {
        None
    }
}

pub fn synthesize_approval_purpose(
    request: &crate::domain::models::tools::ToolRequest,
    active_task_step: Option<&str>,
) -> String {
    let base = match request.name {
        ToolName::RunCommand => {
            let argv = request.arguments["argv"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let cwd = visible_literal(request.arguments["cwd"].as_str().unwrap_or("."));
            let cmd = command_preview(&argv)
                .map(|c| clipped(&c, 64))
                .unwrap_or_else(|| "the requested command".to_owned());
            if request.arguments["background"].as_bool() == Some(true) {
                format!("Start `{cmd}` as a managed background process in {cwd}")
            } else {
                format!("Execute `{cmd}` in {cwd}")
            }
        }
        ToolName::ReplaceFileContent => {
            let path = visible_literal(request.arguments["path"].as_str().unwrap_or("target file"));
            let replace_empty = request.arguments["replace"]
                .as_str()
                .is_some_and(str::is_empty);
            if replace_empty {
                format!("Remove the matched fragment from {path}")
            } else {
                format!("Update {path} with the proposed replacement")
            }
        }
        ToolName::ViewFile => {
            let path = visible_literal(request.arguments["path"].as_str().unwrap_or("file"));
            format!("Read {path}")
        }
        ToolName::GrepSearch => {
            let query = visible_literal(request.arguments["query"].as_str().unwrap_or("pattern"));
            format!("Search for `{query}` in the workspace")
        }
        ToolName::InvokeSubagent => {
            let role = visible_literal(request.arguments["role"].as_str().unwrap_or("helper"));
            format!("Delegate bounded work to {role}")
        }
        ToolName::RequestDecision => "Ask for your decision before proceeding".to_owned(),
        ToolName::ProcessStatus => {
            let pid = request
                .arguments
                .get("process_id")
                .and_then(|v| v.as_str())
                .map(visible_literal)
                .or_else(|| request.arguments.get("pid").and_then(|v| v.as_u64()).map(|n| n.to_string()))
                .unwrap_or_else(|| "unknown".into());
            format!("Check status and recent output of managed process {pid}")
        }
        ToolName::ProcessStop => {
            let pid = request
                .arguments
                .get("process_id")
                .and_then(|v| v.as_str())
                .map(visible_literal)
                .or_else(|| request.arguments.get("pid").and_then(|v| v.as_u64()).map(|n| n.to_string()))
                .unwrap_or_else(|| "unknown".into());
            format!("Stop managed background process {pid}")
        }
    };
    if let Some(step) = active_task_step.map(clean).filter(|s| !s.trim().is_empty()) {
        format!("{base} (for step: {})", clipped(step.trim(), 56))
    } else {
        base
    }
}

pub fn task_progress_is_finished(progress: &TaskProgressState) -> bool {
    progress.total > 0
        && progress.completed >= progress.total
        && !progress.steps.iter().any(|item| {
            matches!(
                item.status,
                TaskProgressStatus::InProgress | TaskProgressStatus::Pending
            )
        })
}

pub fn format_task_progress_lines(progress: &TaskProgressState, cols: usize) -> Vec<String> {
    if progress.steps.len() < 2 || task_progress_is_finished(progress) {
        return Vec::new();
    }
    let max_width = cols.max(1);
    let mut lines = vec![clipped(
        &format!("  Task progress · {} of {}", progress.completed, progress.total),
        max_width,
    )];
    for item in &progress.steps {
        let icon = match item.status {
            TaskProgressStatus::Completed => "✓",
            TaskProgressStatus::InProgress => "◐",
            TaskProgressStatus::Pending => "○",
            TaskProgressStatus::Failed => "!",
            TaskProgressStatus::Cancelled => "×",
        };
        lines.push(clipped(
            &format!("    {icon} {}", clean(&item.title)),
            max_width,
        ));
    }
    lines
}

pub fn format_explored_group_lines(items: &[ExploredEntry], cols: usize) -> Vec<String> {
    if items.is_empty() {
        return Vec::new();
    }
    let max_width = cols.max(1);
    let mut lines = vec![clipped("  • Explored", max_width)];
    for (idx, item) in items.iter().enumerate() {
        let connector = if idx + 1 == items.len() { "└─" } else { "├─" };
        let summary = if item.summary.is_empty() {
            String::new()
        } else {
            format!(" ({})", item.summary)
        };
        lines.push(clipped(
            &format!("    {connector} {} {}{summary}", item.verb, item.target),
            max_width,
        ));
    }
    lines
}

pub fn explored_entry_from_operation(entry: &OperationTranscriptEntry) -> ExploredEntry {
    let target = clean(&tool_display(&entry.target));
    let non_empty_lines = entry
        .output
        .lines()
        .filter(|line| !line.trim().is_empty())
        .count();
    let summary = match entry.kind.as_str() {
        "Read" => {
            if entry.output.trim_start().starts_with("No lines in the requested range") {
                "empty range".to_owned()
            } else if non_empty_lines == 1 {
                "1 line".to_owned()
            } else {
                format!("{non_empty_lines} lines")
            }
        }
        "Search" => {
            if entry.output.trim_start().starts_with("No matches found.") {
                "0 matches".to_owned()
            } else if non_empty_lines == 1 {
                "1 match".to_owned()
            } else {
                format!("{non_empty_lines} matches")
            }
        }
        _ => entry.status.clone(),
    };
    let verb = if entry.kind == "Search" {
        "Search"
    } else {
        "Read"
    };
    ExploredEntry {
        verb: verb.to_owned(),
        target,
        summary,
    }
}

pub fn semantic_operation_title(entry: &OperationTranscriptEntry) -> (String, ToolBlockStatus, Option<u32>) {
    let target = clean(&tool_display(&entry.target));
    if let Some(msg) = is_no_matches_output(entry) {
        let _ = msg;
        return (format!("Ran {target}"), ToolBlockStatus::NoMatches, None);
    }
    match entry.kind.as_str() {
        "Command" => {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(entry.output.trim()) {
                if val["status"] == "running"
                    && let Some(pid) = val["pid"].as_u64().and_then(|n| u32::try_from(n).ok())
                {
                    return (
                        format!("Started background process {target} (PID {pid})"),
                        ToolBlockStatus::BackgroundRunning,
                        Some(pid),
                    );
                }
                if val.get("exit_code").is_some()
                    || val.get("outcome_kind").is_some()
                    || val.get("status").is_some()
                {
                    let failed = val["outcome_kind"] == "failed"
                        || val["exit_code"].as_i64().is_some_and(|code| code != 0)
                        || val["signal"].as_i64().is_some_and(|sig| sig > 0);
                    let status = if val["outcome_kind"] == "no_matches" {
                        ToolBlockStatus::NoMatches
                    } else if failed {
                        ToolBlockStatus::Failure
                    } else {
                        ToolBlockStatus::Success
                    };
                    return (format!("Ran {target}"), status, None);
                }
            }
            let status = if entry.status.starts_with("signal ")
                || matches!(
                    entry.status.as_str(),
                    "Failed"
                        | "Denied"
                        | "Not executed"
                        | "Not run"
                        | "Outcome unknown"
                        | "Stopped at time limit"
                )
                || entry
                    .status
                    .strip_prefix("exit code ")
                    .and_then(|code| code.parse::<i32>().ok())
                    .is_some_and(|code| code != 0)
            {
                ToolBlockStatus::Failure
            } else {
                ToolBlockStatus::Success
            };
            (format!("Ran {target}"), status, None)
        }
        "File change" => {
            let created = entry.output.contains("@@ -0,0");
            let verb = if created { "Created" } else { "Edited" };
            let status = if entry.status == "Applied" {
                ToolBlockStatus::Success
            } else {
                ToolBlockStatus::Failure
            };
            (format!("{verb} {target}"), status, None)
        }
        "Process status" => (format!("Checked process {target}"), ToolBlockStatus::Neutral, None),
        "Process stop" => (format!("Stopped process {target}"), ToolBlockStatus::Neutral, None),
        "Child task" => (format!("Delegated {target}"), ToolBlockStatus::Neutral, None),
        "Read" => (format!("Read {target}"), ToolBlockStatus::Success, None),
        "Search" => (format!("Searched {target}"), ToolBlockStatus::Success, None),
        other => (format!("{other} {target}"), ToolBlockStatus::Neutral, None),
    }
}

fn tool_block_from_operation(entry: &OperationTranscriptEntry) -> TranscriptBlock {
    let (title, status, _) = semantic_operation_title(entry);
    let outcome = if let Some(msg) = is_no_matches_output(entry) {
        msg.to_owned()
    } else if entry.kind == "Command"
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(entry.output.trim())
    {
        if status == ToolBlockStatus::BackgroundRunning {
            format!(
                "running in {}",
                visible_literal(val["cwd"].as_str().unwrap_or("."))
            )
        } else if let Some(code) = val["exit_code"].as_i64() {
            let detail = val["stderr"]
                .as_str()
                .and_then(|s| s.lines().find(|l| !l.trim().is_empty()))
                .or_else(|| {
                    (code == 0)
                        .then(|| {
                            val["stdout"]
                                .as_str()
                                .and_then(|s| s.lines().find(|l| !l.trim().is_empty()))
                        })
                        .flatten()
                });
            match detail {
                Some(line) => format!("exit {code} · {}", clipped(&clean(line), 48)),
                None => format!("exit {code}"),
            }
        } else if let Some(sig) = val["signal"].as_i64() {
            format!("signal {sig}")
        } else {
            clean(&entry.status)
        }
    } else {
        clean(&entry.status)
    };
    let lines = entry
        .output
        .lines()
        .filter(|line| {
            entry.kind != "File change"
                || (*line != "File change applied." && !line.starts_with("Updated "))
        })
        .map(clean)
        .collect::<Vec<_>>();
    TranscriptBlock::ToolActionBlock {
        title,
        outcome,
        lines,
        is_diff: entry.kind == "File change",
        status,
        elapsed_ms: entry.elapsed_ms,
        depth: entry.depth,
        is_last_child: entry.is_last_child,
    }
}

#[cfg(test)]
fn format_block_plain(block: &TranscriptBlock, cols: usize) -> Vec<String> {
    let prose_width = cols.saturating_sub(4).max(1);
    let wide_width = cols.saturating_sub(2).max(1);
    match block {
        TranscriptBlock::UserMessage {
            source,
            text,
            attachments,
        } => {
            let prefix = if source == "Phone" {
                "  Phone › "
            } else if source == "Web" {
                "  Web › "
            } else {
                "  › "
            };
            let mut out = Vec::new();
            let wrapped = display_wrap_words(&clean(text), prose_width.saturating_sub(4).max(12));
            if let Some((first, rest)) = wrapped.split_first() {
                out.push(format!("{prefix}{first}"));
                let cont = " ".repeat(prefix.chars().count().saturating_sub(2));
                for line in rest {
                    out.push(format!("  {cont}{line}"));
                }
            } else {
                out.push(prefix.trim_end().to_owned());
            }
            for (idx, file) in attachments.iter().enumerate() {
                let conn = if idx + 1 == attachments.len() { "└" } else { "├" };
                out.push(clipped(&format!("    {conn} {file}"), wide_width));
            }
            out
        }
        TranscriptBlock::AgentCommentary { text } => {
            let wrapped = display_wrap_words(text, prose_width.saturating_sub(4).max(12));
            let mut out = Vec::new();
            if let Some((first, rest)) = wrapped.split_first() {
                out.push(format!("  ● {first}"));
                for line in rest {
                    out.push(format!("    {line}"));
                }
            }
            out
        }
        TranscriptBlock::TaskProgressBlock { progress } => {
            format_task_progress_lines(progress, cols)
        }
        TranscriptBlock::ExploredGroup { items } => format_explored_group_lines(items, cols),
        TranscriptBlock::ToolActionBlock {
            title,
            outcome,
            lines,
            is_diff,
            elapsed_ms,
            depth,
            is_last_child,
            ..
        } => {
            let branch = if *depth == 0 {
                "  • "
            } else if *is_last_child {
                "  └─ "
            } else {
                "  ├─ "
            };
            let cont = if *depth == 0 {
                "    │ "
            } else if *is_last_child {
                "      "
            } else {
                "  │   "
            };
            let dur = if *elapsed_ms > 0 {
                format!(" · {}", crate::core::duration::milliseconds(*elapsed_ms))
            } else {
                String::new()
            };
            let mut out = vec![clipped(&format!("{branch}{title}{dur}"), wide_width)];
            out.push(clipped(&format!("    └ {outcome}"), wide_width));
            let limit = if *is_diff { 7 } else { 3 };
            for line in lines.iter().take(limit) {
                for row in super::terminal::wrapped_indented(&format!("{cont}{line}"), wide_width) {
                    out.push(row);
                }
            }
            if lines.len() > limit {
                let extra = lines.len() - limit;
                out.push(clipped(
                    &format!("    └ +{extra} lines · Ctrl+O to expand"),
                    wide_width,
                ));
            }
            out
        }
        TranscriptBlock::AssistantResponse { text } => {
            let mut out = Vec::new();
            for paragraph in text.lines() {
                if paragraph.trim().is_empty() {
                    out.push(String::new());
                } else {
                    for row in display_wrap_words(paragraph, prose_width) {
                        out.push(format!("  {row}"));
                    }
                }
            }
            out
        }
        TranscriptBlock::CompletionSummary {
            outcome,
            elapsed_ms,
        } => vec![format_turn_outcome_line(*outcome, *elapsed_ms)],
    }
}

pub fn render_commentary_bold(
    out: &mut impl Write,
    text: &str,
    cols: usize,
    colour: bool,
    _theme: Option<ThemeColors>,
) -> io::Result<()> {
    let cleaned = clean(text).trim().to_owned();
    if cleaned.is_empty() {
        return Ok(());
    }
    let width = cols.saturating_sub(4).max(16);
    let lines = display_wrap_words(&cleaned, width);
    if let Some((first, rest)) = lines.split_first() {
        if colour {
            queue!(out, SetAttribute(Attribute::Bold))?;
        }
        write!(out, "\r\n  ● {first}")?;
        for line in rest {
            write!(out, "\r\n    {line}")?;
        }
        if colour {
            queue!(out, ResetColor, SetAttribute(Attribute::Reset))?;
        }
        write!(out, "\r\n")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::services::chat::TaskProgressItem;
    use serde_json::json;

    #[test]
    fn consecutive_reads_and_searches_group_into_single_explored_block() {
        let mut store = TranscriptStore::default();
        store.push_operation(&OperationTranscriptEntry {
            kind: "Read".into(),
            target: "Cargo.toml".into(),
            status: "Returned".into(),
            elapsed_ms: 4,
            output: "1: [package]\n2: name = \"cortex\"".into(),
            ..Default::default()
        });
        store.push_operation(&OperationTranscriptEntry {
            kind: "Search".into(),
            target: "src for ManagedProcessRegistry".into(),
            status: "Returned".into(),
            elapsed_ms: 8,
            output: "src/domain/services/tools.rs:92: pub struct ManagedProcessRegistry".into(),
            ..Default::default()
        });
        assert_eq!(store.open_explored().map(|items| items.len()), Some(2));
        let rendered = store.render_plain(100).join("\n");
        assert_eq!(rendered.matches("• Explored").count(), 1);
        assert!(rendered.contains("├─ Read Cargo.toml (2 lines)"));
        assert!(rendered.contains("└─ Search src for ManagedProcessRegistry (1 match)"));
    }

    #[test]
    fn synthesize_approval_purpose_never_returns_empty_placeholder() {
        let req = crate::domain::models::tools::ToolRequest {
            call_id: "30000000-0000-4000-8000-000000000040".into(),
            name: ToolName::RunCommand,
            arguments: json!({
                "cwd": "/tmp/demo",
                "argv": ["python3", "-m", "http.server", "8080"],
                "background": true
            }),
        };
        let purpose = synthesize_approval_purpose(&req, Some("Start local preview server"));
        assert!(!purpose.contains("no reason"));
        assert!(purpose.contains("Start `python3 -m http.server 8080`"));
        assert!(purpose.contains("managed background process"));
        assert!(purpose.contains("/tmp/demo"));
        assert!(purpose.contains("Start local preview server"));
    }

    #[test]
    fn lsof_exit_one_with_empty_stderr_maps_to_non_failure_no_matching_process() {
        let entry = OperationTranscriptEntry {
            kind: "Command".into(),
            target: "lsof -i :8080".into(),
            status: "exit code 1".into(),
            elapsed_ms: 12,
            output: "exit code: 1\noutcome_kind: no_matches\nstdout:\n\nstderr:\n\nNo matching process found.".into(),
            ..Default::default()
        };
        let mut store = TranscriptStore::default();
        let block = store.push_operation(&entry).unwrap();
        match block {
            TranscriptBlock::ToolActionBlock {
                title,
                outcome,
                status,
                ..
            } => {
                assert_eq!(title, "Ran lsof -i :8080");
                assert_eq!(outcome, "No matching process found.");
                assert_eq!(status, ToolBlockStatus::NoMatches);
            }
            other => panic!("unexpected block: {other:?}"),
        }
    }

    #[test]
    fn task_progress_renders_only_for_multi_step_tasks() {
        let single = TaskProgressState {
            completed: 0,
            total: 1,
            steps: vec![TaskProgressItem {
                id: "s1".into(),
                title: "Reply".into(),
                status: TaskProgressStatus::InProgress,
            }],
        };
        assert!(format_task_progress_lines(&single, 80).is_empty());

        let multi = TaskProgressState {
            completed: 1,
            total: 3,
            steps: vec![
                TaskProgressItem {
                    id: "s1".into(),
                    title: "Check port".into(),
                    status: TaskProgressStatus::Completed,
                },
                TaskProgressItem {
                    id: "s2".into(),
                    title: "Start server".into(),
                    status: TaskProgressStatus::InProgress,
                },
                TaskProgressItem {
                    id: "s3".into(),
                    title: "Stop server".into(),
                    status: TaskProgressStatus::Pending,
                },
            ],
        };
        let lines = format_task_progress_lines(&multi, 80).join("\n");
        assert!(lines.contains("Task progress · 1 of 3"));
        assert!(lines.contains("✓ Check port"));
        assert!(lines.contains("◐ Start server"));
        assert!(lines.contains("○ Stop server"));

        let finished = TaskProgressState {
            completed: 3,
            total: 3,
            steps: vec![
                TaskProgressItem {
                    id: "s1".into(),
                    title: "Inspect port 8080".into(),
                    status: TaskProgressStatus::Completed,
                },
                TaskProgressItem {
                    id: "s2".into(),
                    title: "Start local server".into(),
                    status: TaskProgressStatus::Completed,
                },
                TaskProgressItem {
                    id: "s3".into(),
                    title: "Verify HTTP response".into(),
                    status: TaskProgressStatus::Completed,
                },
            ],
        };
        assert!(task_progress_is_finished(&finished));
        assert!(format_task_progress_lines(&finished, 80).is_empty());
    }

    #[test]
    fn wide_terminals_do_not_clamp_transcript_components_at_96_or_120_or_160() {
        let long_title = format!("Step title {}", "a".repeat(140));
        let progress = TaskProgressState {
            completed: 1,
            total: 2,
            steps: vec![
                TaskProgressItem {
                    id: "1".into(),
                    title: long_title.clone(),
                    status: TaskProgressStatus::Completed,
                },
                TaskProgressItem {
                    id: "2".into(),
                    title: "Next step".into(),
                    status: TaskProgressStatus::InProgress,
                },
            ],
        };
        let task_lines = format_task_progress_lines(&progress, 200);
        assert!(task_lines.iter().any(|l| l.contains(&long_title)));

        let long_target = format!("src/{}/file.rs", "segment/".repeat(18));
        let explored = format_explored_group_lines(
            &[ExploredEntry {
                verb: "Read".into(),
                target: long_target.clone(),
                summary: "12 lines".into(),
            }],
            200,
        );
        assert!(explored.iter().any(|l| l.contains(&long_target)));

        let long_commentary = format!("Checking wide output without wrapping at 96 columns {}", "word ".repeat(28));
        let mut out = Vec::new();
        render_commentary_bold(&mut out, &long_commentary, 200, false, None).unwrap();
        let commentary_text = String::from_utf8(out).unwrap();
        assert_eq!(
            commentary_text
                .lines()
                .filter(|line| !line.trim().is_empty())
                .count(),
            1
        );

        let long_prose = format!("Assistant answer spanning 180 columns {}", "x".repeat(140));
        let block = TranscriptBlock::AssistantResponse {
            text: long_prose.clone(),
        };
        let plain = format_block_plain(&block, 200);
        assert_eq!(plain.len(), 1);
        assert!(plain[0].contains(&long_prose));
    }
}
