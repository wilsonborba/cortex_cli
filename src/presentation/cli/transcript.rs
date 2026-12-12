//! Decoupled transcript presentation blocks shared across live streaming
//! updates and restored conversation replay.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io::{self, Write},
};

use crossterm::{
    queue,
    style::{Attribute, ResetColor, SetAttribute},
};

use crate::{
    core::terminal_text::{clean, tool_display},
    domain::{
        models::{public_work::WorkPage, tools::ToolName},
        services::chat::{
            OperationTranscriptEntry, TaskProgressState, TaskProgressStatus,
        },
    },
};

use super::terminal::{
    ThemeColors, clipped, command_preview, display_wrap_words, visible_literal, wrapped_indented,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DetailMode {
    #[default]
    Collapsed,
    Expanded,
}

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
    pub detail_lines: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionItem {
    pub call_id: Option<String>,
    pub kind: String,
    pub title: String,
    pub target: String,
    pub working_dir: Option<String>,
    pub exit_code: Option<i32>,
    pub duration_ms: Option<u64>,
    pub outcome: String,
    pub detail_lines: Vec<String>,
    pub is_diff: bool,
    pub status: ToolBlockStatus,
    pub depth: u8,
    pub is_last_child: bool,
    pub children: Vec<ActionItem>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnItem {
    Commentary { text: String },
    ExploredGroup { items: Vec<ExploredEntry> },
    Action(ActionItem),
    AssistantResponse { text: String },
    Notice { text: String },
    Error { message: String },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConversationTurn {
    pub input_id: Option<String>,
    pub output_id: Option<String>,
    pub source: String,
    pub user_text: String,
    pub attachments: Vec<String>,
    pub attachment_links: Vec<String>,
    pub items: Vec<TurnItem>,
    pub open_explored: Option<Vec<ExploredEntry>>,
    pub completion: Option<(TurnOutcome, u64)>,
}

impl ConversationTurn {
    pub fn flush_explored(&mut self) -> Option<Vec<ExploredEntry>> {
        let items = self.open_explored.take()?;
        if items.is_empty() {
            return None;
        }
        self.items
            .push(TurnItem::ExploredGroup { items: items.clone() });
        Some(items)
    }

    fn push_commentary(&mut self, text: &str) -> bool {
        let cleaned = clean(text).trim().to_owned();
        if cleaned.is_empty() {
            return false;
        }
        self.flush_explored();
        if matches!(
            self.items.last(),
            Some(TurnItem::Commentary { text: prev }) if prev == &cleaned
        ) {
            return false;
        }
        self.items.push(TurnItem::Commentary { text: cleaned });
        true
    }

    fn push_operation(&mut self, entry: &OperationTranscriptEntry) -> Option<ActionItem> {
        if matches!(entry.kind.as_str(), "Read" | "Search") && entry.depth == 0 {
            let item = explored_entry_from_operation(entry);
            self.open_explored.get_or_insert_with(Vec::new).push(item);
            return None;
        }
        self.flush_explored();
        let mut item = action_item_from_operation(entry);
        if entry.depth > 0
            && let Some(parent_id) = entry.parent_call_id.as_deref()
            && let Some(parent) = find_action_by_call_id_mut(&mut self.items, parent_id)
        {
            item.is_last_child = entry.is_last_child;
            parent.children.push(item.clone());
            return Some(item);
        }
        if entry.depth > 0
            && let Some(TurnItem::Action(parent)) = self.items.last_mut()
            && parent.kind == "Child task"
            && parent.depth < entry.depth
        {
            item.is_last_child = entry.is_last_child;
            parent.children.push(item.clone());
            return Some(item);
        }
        self.items.push(TurnItem::Action(item.clone()));
        Some(item)
    }
}

fn find_action_by_call_id_mut<'a>(
    items: &'a mut [TurnItem],
    call_id: &str,
) -> Option<&'a mut ActionItem> {
    for item in items.iter_mut().rev() {
        if let TurnItem::Action(action) = item {
            if action
                .call_id
                .as_deref()
                .is_some_and(|id| id.eq_ignore_ascii_case(call_id))
            {
                return Some(action);
            }
            if let Some(child) = find_child_action_mut(&mut action.children, call_id) {
                return Some(child);
            }
        }
    }
    None
}

fn find_child_action_mut<'a>(
    children: &'a mut [ActionItem],
    call_id: &str,
) -> Option<&'a mut ActionItem> {
    for child in children.iter_mut().rev() {
        if child
            .call_id
            .as_deref()
            .is_some_and(|id| id.eq_ignore_ascii_case(call_id))
        {
            return Some(child);
        }
        if let Some(nested) = find_child_action_mut(&mut child.children, call_id) {
            return Some(nested);
        }
    }
    None
}

#[derive(Clone, Debug, Default)]
pub struct TranscriptStore {
    pub turns: Vec<ConversationTurn>,
    pub detail_mode: DetailMode,
}

impl TranscriptStore {
    pub fn clear(&mut self) {
        self.turns.clear();
        self.detail_mode = DetailMode::Collapsed;
    }

    pub fn detail_mode(&self) -> DetailMode {
        self.detail_mode
    }

    pub fn set_detail_mode(&mut self, mode: DetailMode) {
        self.detail_mode = mode;
    }

    pub fn open_explored(&self) -> Option<&[ExploredEntry]> {
        self.turns
            .last()
            .and_then(|turn| turn.open_explored.as_deref())
    }

    pub fn flush_explored(&mut self) -> Option<Vec<ExploredEntry>> {
        self.turns.last_mut()?.flush_explored()
    }

    fn current_turn_mut(&mut self) -> &mut ConversationTurn {
        if self.turns.is_empty() {
            self.turns.push(ConversationTurn {
                source: "CLI".into(),
                ..Default::default()
            });
        }
        self.turns.last_mut().expect("turn exists")
    }

    pub fn begin_turn(
        &mut self,
        input_id: Option<String>,
        source: impl Into<String>,
        text: impl Into<String>,
        attachments: Vec<String>,
        attachment_links: Vec<String>,
    ) {
        self.flush_explored();
        self.turns.push(ConversationTurn {
            input_id,
            output_id: None,
            source: source.into(),
            user_text: text.into(),
            attachments,
            attachment_links,
            items: Vec::new(),
            open_explored: None,
            completion: None,
        });
    }

    pub fn push_user_message(
        &mut self,
        source: impl Into<String>,
        text: impl Into<String>,
        attachments: Vec<String>,
    ) {
        self.begin_turn(None, source, text, attachments, Vec::new());
    }

    pub fn push_attachment_label(&mut self, label: impl Into<String>, links: Vec<String>) {
        let turn = self.current_turn_mut();
        let label = clean(&label.into());
        if !label.is_empty() && !turn.attachments.contains(&label) {
            turn.attachments.push(label);
        }
        for line in links {
            let line = clean(&line);
            if !line.is_empty() && !turn.attachment_links.contains(&line) {
                turn.attachment_links.push(line);
            }
        }
    }

    pub fn set_current_output_id(&mut self, output_id: Option<String>) {
        if let Some(turn) = self.turns.last_mut()
            && turn.output_id.is_none()
        {
            turn.output_id = output_id;
        }
    }

    pub fn would_accept_commentary(&self, text: &str) -> bool {
        let cleaned = clean(text).trim().to_owned();
        if cleaned.is_empty() {
            return false;
        }
        !matches!(
            self.turns.last().and_then(|t| t.items.last()),
            Some(TurnItem::Commentary { text: prev }) if prev == &cleaned
        )
    }

    pub fn push_commentary(&mut self, text: &str) -> bool {
        self.current_turn_mut().push_commentary(text)
    }

    pub fn push_operation(&mut self, entry: &OperationTranscriptEntry) -> Option<ActionItem> {
        self.current_turn_mut().push_operation(entry)
    }

    pub fn push_turn_items(&mut self, items: Vec<TurnItem>) {
        let turn = self.current_turn_mut();
        turn.flush_explored();
        for item in items {
            match item {
                TurnItem::Commentary { text } => {
                    turn.push_commentary(&text);
                }
                other => turn.items.push(other),
            }
        }
    }

    pub fn append_assistant_chunk(&mut self, text: &str) {
        let cleaned = clean(text);
        if cleaned.is_empty() {
            return;
        }
        let turn = self.current_turn_mut();
        turn.flush_explored();
        if let Some(TurnItem::AssistantResponse { text: existing }) = turn.items.last_mut() {
            existing.push_str(&cleaned);
        } else {
            turn.items
                .push(TurnItem::AssistantResponse { text: cleaned });
        }
    }

    pub fn push_assistant_response(&mut self, text: &str) {
        let cleaned = clean(text).trim_end().to_owned();
        if cleaned.is_empty() {
            return;
        }
        let turn = self.current_turn_mut();
        turn.flush_explored();
        turn.items
            .push(TurnItem::AssistantResponse { text: cleaned });
    }

    pub fn push_notice(&mut self, text: &str) {
        let cleaned = clean(text).trim().to_owned();
        if cleaned.is_empty() {
            return;
        }
        let turn = self.current_turn_mut();
        turn.flush_explored();
        turn.items.push(TurnItem::Notice { text: cleaned });
    }

    pub fn push_error(&mut self, message: &str) {
        let cleaned = clean(message).trim().to_owned();
        if cleaned.is_empty() {
            return;
        }
        let turn = self.current_turn_mut();
        turn.flush_explored();
        turn.items.push(TurnItem::Error { message: cleaned });
    }

    pub fn push_completion_with_outcome(&mut self, outcome: TurnOutcome, elapsed_ms: u64) {
        let turn = self.current_turn_mut();
        turn.flush_explored();
        turn.completion = Some((outcome, elapsed_ms));
    }

    #[cfg(test)]
    pub fn render_plain(&mut self, cols: usize) -> Vec<String> {
        self.render_plain_mode(cols, self.detail_mode)
    }

    #[cfg(test)]
    pub fn render_plain_mode(&mut self, cols: usize, mode: DetailMode) -> Vec<String> {
        self.flush_explored();
        let mut out = Vec::new();
        for turn in &self.turns {
            if !out.is_empty() {
                out.push(String::new());
            }
            out.extend(format_turn_plain(turn, cols, mode));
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
    format_explored_group_lines_mode(items, cols, DetailMode::Collapsed)
}

pub fn format_explored_group_lines_mode(
    items: &[ExploredEntry],
    cols: usize,
    mode: DetailMode,
) -> Vec<String> {
    if items.is_empty() {
        return Vec::new();
    }
    let max_width = cols.max(1);
    let mut lines = vec![clipped("  • Explored", max_width)];
    match mode {
        DetailMode::Collapsed => {
            const COLLAPSED_LIMIT: usize = 6;
            let visible = items.len().min(COLLAPSED_LIMIT);
            let has_more = items.len() > COLLAPSED_LIMIT;
            for (idx, item) in items.iter().take(visible).enumerate() {
                let connector = if !has_more && idx + 1 == visible {
                    "└─"
                } else {
                    "├─"
                };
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
            if has_more {
                let extra = items.len() - visible;
                lines.push(clipped(
                    &format!("    └─ … +{extra} more · Ctrl+O to expand"),
                    max_width,
                ));
            }
        }
        DetailMode::Expanded => {
            for (idx, item) in items.iter().enumerate() {
                let is_last = idx + 1 == items.len();
                let connector = if is_last { "└" } else { "│" };
                let bar = if is_last { " " } else { "│" };
                let summary = if item.summary.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", item.summary)
                };
                lines.push(clipped(
                    &format!("    {connector} {}: {}{summary}", item.verb, item.target),
                    max_width,
                ));
                for detail in &item.detail_lines {
                    for row in wrapped_indented(&format!("    {bar}   {}", clean(detail)), max_width)
                    {
                        lines.push(row);
                    }
                }
            }
        }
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
            if entry
                .output
                .trim_start()
                .starts_with("No lines in the requested range")
            {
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
    let detail_lines = entry
        .output
        .lines()
        .map(clean)
        .filter(|line| !line.trim().is_empty())
        .collect();
    ExploredEntry {
        verb: verb.to_owned(),
        target,
        summary,
        detail_lines,
    }
}

pub fn directory_measurement(entry: &OperationTranscriptEntry) -> Option<serde_json::Value> {
    if entry.kind != "Command" || !entry.output.starts_with("exit code: 0\n") {
        return None;
    }
    let (_, rest) = entry.output.split_once("stdout:\n")?;
    let raw = rest.split_once("\nstderr:\n").map_or(rest, |x| x.0);
    let data: serde_json::Value = serde_json::from_str(raw.trim()).ok()?;
    (data["requested_path"].is_string()
        && data["regular_files"].is_u64()
        && data["regular_file_bytes"].is_u64()
        && data["complete"].is_boolean()
        && data["byte_semantics"].is_string())
    .then_some(data)
}

pub fn measurement_lines(data: &serde_json::Value) -> Vec<String> {
    let mut rows = vec![
        format!(
            "Directory: {}",
            data["requested_path"].as_str().unwrap_or("")
        ),
        format!(
            "{} regular files · {} bytes of file content",
            data["regular_files"], data["regular_file_bytes"]
        ),
        format!(
            "Coverage: {} · {} unreadable or changed entries",
            if data["complete"] == true {
                "complete"
            } else {
                "incomplete"
            },
            data["unreadable_or_changed_entries"].as_u64().unwrap_or(0)
        ),
        format!(
            "{} subdirectories · {} symlinks (descendants not followed)",
            data["directories_excluding_root"].as_u64().unwrap_or(0),
            data["symlinks"].as_u64().unwrap_or(0)
        ),
        "Bytes are logical file lengths, not allocated disk usage.".into(),
    ];
    if data["root_symlink_resolved"] == true {
        rows.push(format!(
            "Root symlink resolved to {}",
            data["resolved_path"].as_str().unwrap_or("")
        ));
    }
    for item in data["largest_files"]
        .as_array()
        .into_iter()
        .flatten()
        .take(5)
    {
        rows.push(format!(
            "Large file: {} · {} bytes",
            item["path"].as_str().unwrap_or(""),
            item["bytes"].as_u64().unwrap_or(0)
        ));
    }
    for error in data["error_examples"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .take(5)
    {
        rows.push(format!("Coverage limit: {error}"));
    }
    for limit in data["coverage_limits"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .take(5)
    {
        rows.push(format!("Coverage limit: {limit}"));
    }
    rows.into_iter().map(|row| tool_display(&row)).collect()
}

pub fn operation_output_lines(entry: &OperationTranscriptEntry) -> Vec<String> {
    if is_no_matches_output(entry).is_some() {
        return Vec::new();
    }
    if let Some(data) = directory_measurement(entry) {
        return measurement_lines(&data);
    }
    if entry.kind == "Command"
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(entry.output.trim())
    {
        let mut out = Vec::new();
        if let Some(stdout) = val["stdout"].as_str() {
            for line in stdout.lines() {
                if !line.trim().is_empty() {
                    out.push(clean(line));
                }
            }
        }
        if let Some(stderr) = val["stderr"].as_str() {
            for line in stderr.lines() {
                if !line.trim().is_empty() {
                    out.push(clean(line));
                }
            }
        }
        if !out.is_empty() {
            return out;
        }
    }
    let mut removed_line = 0usize;
    let mut added_line = 0usize;
    let mut out = Vec::new();
    for line in entry.output.lines() {
        if line.starts_with("outcome_kind: ")
            || line == "status: NoMatches"
            || (entry.kind == "File change"
                && (line == "File change applied." || line.starts_with("Updated ")))
        {
            continue;
        }
        if entry.kind == "Command"
            && (line.starts_with("exit code: ")
                || line == "stdout:"
                || line == "stderr:"
                || line == "The command ran and printed no output.")
        {
            continue;
        }
        if entry.kind == "File change" {
            if line.starts_with("@@ -") {
                let mut positions = line.trim_start_matches("@@ ").split_whitespace();
                removed_line = positions
                    .next()
                    .and_then(|s| s.strip_prefix('-'))
                    .and_then(|s| s.split(',').next())
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                added_line = positions
                    .next()
                    .and_then(|s| s.strip_prefix('+'))
                    .and_then(|s| s.split(',').next())
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
            } else if line.starts_with("- ") && removed_line > 0 {
                out.push(format!("{removed_line:>4} {line}"));
                removed_line += 1;
                continue;
            } else if line.starts_with("+ ") && added_line > 0 {
                out.push(format!("{added_line:>4} {line}"));
                added_line += 1;
                continue;
            } else if line.starts_with("  ") && added_line > 0 {
                out.push(format!("{added_line:>4} {line}"));
                if removed_line > 0 {
                    removed_line += 1;
                }
                added_line += 1;
                continue;
            }
        }
        if !line.trim().is_empty() || entry.kind == "File change" {
            out.push(clean(line));
        }
    }
    out
}

pub fn extract_diff_stats(output: &str) -> (usize, usize) {
    let mut added = 0usize;
    let mut removed = 0usize;
    for line in output.lines() {
        if line.starts_with("+ ") || (line.starts_with('+') && !line.starts_with("+++")) {
            added += 1;
        } else if line.starts_with("- ") || (line.starts_with('-') && !line.starts_with("---")) {
            removed += 1;
        }
    }
    (added, removed)
}

fn strip_target_cwd(target: &str) -> (String, Option<String>) {
    if let Some((head, cwd)) = target.rsplit_once(" · cwd ") {
        let cwd = cwd.trim();
        (
            head.trim().to_owned(),
            (!cwd.is_empty()).then(|| cwd.to_owned()),
        )
    } else {
        (target.to_owned(), None)
    }
}

pub fn parse_command_exit_code(entry: &OperationTranscriptEntry) -> Option<i32> {
    if entry.kind != "Command" {
        return None;
    }
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(entry.output.trim())
        && let Some(code) = val["exit_code"].as_i64().and_then(|c| i32::try_from(c).ok())
    {
        return Some(code);
    }
    if let Some(code) = entry
        .output
        .strip_prefix("exit code: ")
        .and_then(|rest| rest.lines().next())
        .and_then(|code| code.trim().parse::<i32>().ok())
    {
        return Some(code);
    }
    entry
        .status
        .strip_prefix("exit code ")
        .and_then(|code| code.trim().parse::<i32>().ok())
}

pub fn semantic_operation_title(entry: &OperationTranscriptEntry) -> (String, ToolBlockStatus, Option<u32>) {
    let (clean_target, _) = strip_target_cwd(&clean(&tool_display(&entry.target)));
    if is_no_matches_output(entry).is_some() {
        return (format!("Ran {clean_target}"), ToolBlockStatus::NoMatches, None);
    }
    match entry.kind.as_str() {
        "Command" => {
            if let Some(data) = directory_measurement(entry) {
                return (
                    format!(
                        "Inspected directory {}",
                        visible_literal(data["requested_path"].as_str().unwrap_or(""))
                    ),
                    ToolBlockStatus::Success,
                    None,
                );
            }
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(entry.output.trim()) {
                if val["status"] == "running"
                    && let Some(pid) = val["pid"].as_u64().and_then(|n| u32::try_from(n).ok())
                {
                    return (
                        format!("Started background process {clean_target} (PID {pid})"),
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
                    return (format!("Ran {clean_target}"), status, None);
                }
            }
            let status = if entry.status.starts_with("signal ")
                || matches!(
                    entry.status.as_str(),
                    "Failed"
                        | "Denied"
                        | "Not executed"
                        | "Not run"
                        | "Cancelled"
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
            (format!("Ran {clean_target}"), status, None)
        }
        "File change" => {
            let created = entry.output.contains("@@ -0,0");
            let (added, removed) = extract_diff_stats(&entry.output);
            let status = if entry.status == "Applied" {
                ToolBlockStatus::Success
            } else {
                ToolBlockStatus::Failure
            };
            let title = if created && removed == 0 {
                if added > 0 {
                    format!("Created {clean_target} +{added}")
                } else {
                    format!("Created {clean_target}")
                }
            } else if added > 0 || removed > 0 {
                format!("Updated {clean_target} +{added} -{removed}")
            } else {
                format!("Updated {clean_target}")
            };
            (title, status, None)
        }
        "Process status" => (format!("Checked process {clean_target}"), ToolBlockStatus::Neutral, None),
        "Process stop" => (format!("Stopped process {clean_target}"), ToolBlockStatus::Neutral, None),
        "Child task" => (format!("Delegated {clean_target}"), ToolBlockStatus::Neutral, None),
        "Web search" => (
            if clean_target.is_empty() {
                "Searched web".to_owned()
            } else {
                format!("Searched web {clean_target}")
            },
            ToolBlockStatus::Success,
            None,
        ),
        "Memory search" => (
            if clean_target.is_empty() {
                "Searched memory".to_owned()
            } else {
                format!("Searched memory {clean_target}")
            },
            ToolBlockStatus::Success,
            None,
        ),
        "Account query" => (
            match clean_target.as_str() {
                "conversations" => "Listed account conversations".to_owned(),
                "files" => "Listed account files".to_owned(),
                _ => format!("Queried account {clean_target}"),
            },
            ToolBlockStatus::Success,
            None,
        ),
        "Read" => (format!("Read {clean_target}"), ToolBlockStatus::Success, None),
        "Search" => (format!("Searched {clean_target}"), ToolBlockStatus::Success, None),
        other => (
            if clean_target.is_empty() {
                clean(other)
            } else {
                format!("{} {clean_target}", clean(other))
            },
            ToolBlockStatus::Neutral,
            None,
        ),
    }
}

pub fn action_item_from_operation(entry: &OperationTranscriptEntry) -> ActionItem {
    let (clean_target, target_cwd) = strip_target_cwd(&clean(&tool_display(&entry.target)));
    let (title, status, _) = semantic_operation_title(entry);
    let mut working_dir = entry
        .working_dir
        .clone()
        .filter(|d| !d.trim().is_empty())
        .or(target_cwd);
    if working_dir.is_none()
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(entry.output.trim())
        && let Some(cwd) = val["cwd"].as_str().filter(|d| !d.trim().is_empty())
    {
        working_dir = Some(visible_literal(cwd));
    }
    let exit_code = parse_command_exit_code(entry);
    let detail_lines = operation_output_lines(entry);
    let first_non_empty = detail_lines
        .iter()
        .find(|line| !line.trim().is_empty())
        .map(String::as_str);

    let outcome = if let Some(msg) = is_no_matches_output(entry) {
        msg.to_owned()
    } else if matches!(
        entry.status.as_str(),
        "Denied" | "Cancelled" | "Not executed" | "Not run" | "Outcome unknown" | "Stopped at time limit"
    ) {
        clean(&entry.status)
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
                Some(line) => format!("exit {code} · {}", clipped(&clean(line), 64)),
                None => format!("exit {code}"),
            }
        } else if let Some(sig) = val["signal"].as_i64() {
            format!("signal {sig}")
        } else {
            clean(&entry.status)
        }
    } else if entry.kind == "Command" {
        if let Some(code) = exit_code {
            match first_non_empty {
                Some(line) => format!("exit {code} · {}", clipped(line, 64)),
                None => format!("exit {code}"),
            }
        } else {
            clean(&entry.status)
        }
    } else if entry.kind == "File change" {
        let (added, removed) = extract_diff_stats(&entry.output);
        if added > 0 || removed > 0 {
            format!("{} · +{added} -{removed}", clean(&entry.status))
        } else {
            clean(&entry.status)
        }
    } else if entry.kind == "Child task" {
        match first_non_empty {
            Some(line) => clipped(line, 64),
            None => clean(&entry.status),
        }
    } else if matches!(
        entry.kind.as_str(),
        "Web search" | "Memory search" | "Account query"
    ) {
        match first_non_empty {
            Some(line) => clipped(line, 64),
            None => clean(&entry.status),
        }
    } else if entry.kind == "Read" {
        let count = entry
            .output
            .lines()
            .filter(|line| !line.trim().is_empty())
            .count();
        if entry
            .output
            .trim_start()
            .starts_with("No lines in the requested range")
        {
            "empty range".to_owned()
        } else if count == 1 {
            "1 line".to_owned()
        } else {
            format!("{count} lines")
        }
    } else if entry.kind == "Search" {
        let count = entry
            .output
            .lines()
            .filter(|line| !line.trim().is_empty())
            .count();
        if entry.output.trim_start().starts_with("No matches found.") {
            "0 matches".to_owned()
        } else if count == 1 {
            "1 match".to_owned()
        } else {
            format!("{count} matches")
        }
    } else {
        match first_non_empty {
            Some(line) if entry.status == "Returned" => clipped(line, 64),
            Some(line) if !entry.status.is_empty() => format!("{} · {}", clean(&entry.status), clipped(line, 48)),
            _ => clean(&entry.status),
        }
    };

    ActionItem {
        call_id: entry.call_id.clone(),
        kind: entry.kind.clone(),
        title,
        target: clean_target,
        working_dir,
        exit_code,
        duration_ms: (entry.elapsed_ms > 0).then_some(entry.elapsed_ms),
        outcome,
        detail_lines,
        is_diff: entry.kind == "File change",
        status,
        depth: entry.depth,
        is_last_child: entry.is_last_child,
        children: Vec::new(),
    }
}

pub fn is_redundant_tool_commentary(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.starts_with("Observed ") && trimmed.contains(" result on ") {
        return true;
    }
    [
        "Running view_file on ",
        "Running grep_search on ",
        "Running replace_file_content on ",
        "Running run_command on ",
        "Running invoke_subagent on ",
        "Running process_status on ",
        "Running process_stop on ",
    ]
    .iter()
    .any(|prefix| trimmed.starts_with(prefix))
}

fn quote_if_needed(raw: &str) -> String {
    let cleaned = clean(raw).trim().to_owned();
    if cleaned.is_empty() {
        String::new()
    } else if cleaned.starts_with('"') && cleaned.ends_with('"') {
        cleaned
    } else {
        format!("{cleaned:?}")
    }
}

fn operation_from_public_work(
    tool_name: &str,
    call_id: &str,
    proposal_args: Option<&serde_json::Value>,
    observed_details: Option<&str>,
    fallback_status: &str,
) -> OperationTranscriptEntry {
    let output = observed_details.unwrap_or("").to_owned();
    let args = proposal_args.unwrap_or(&serde_json::Value::Null);
    let working_dir = args
        .get("cwd")
        .and_then(serde_json::Value::as_str)
        .map(visible_literal);

    let (kind, target, status) = match tool_name {
        "view_file" => (
            "Read",
            args.get("path")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("file")
                .to_owned(),
            if observed_details.is_some() {
                "Returned".to_owned()
            } else {
                fallback_status.to_owned()
            },
        ),
        "grep_search" => {
            let paths = args
                .get("paths")
                .and_then(serde_json::Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(serde_json::Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            let query = args
                .get("query")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let target = if paths.is_empty() {
                quote_if_needed(query)
            } else {
                format!("{paths} for {}", quote_if_needed(query))
            };
            (
                "Search",
                target,
                if observed_details.is_some() {
                    "Returned".to_owned()
                } else {
                    fallback_status.to_owned()
                },
            )
        }
        "run_command" => {
            let cmd = args
                .get("argv")
                .and_then(serde_json::Value::as_array)
                .and_then(|argv| command_preview(argv))
                .unwrap_or_else(|| "command".to_owned());
            let mut probe = OperationTranscriptEntry {
                kind: "Command".into(),
                target: cmd.clone(),
                output: output.clone(),
                ..Default::default()
            };
            let status = if let Some(details) = observed_details {
                if is_no_matches_output(&probe).is_some() {
                    "No matches".to_owned()
                } else if let Ok(val) = serde_json::from_str::<serde_json::Value>(details.trim()) {
                    if val["status"] == "running" {
                        "Running".to_owned()
                    } else if let Some(code) = val["exit_code"].as_i64() {
                        format!("exit code {code}")
                    } else {
                        "Returned".to_owned()
                    }
                } else if let Some(code) = parse_command_exit_code(&probe) {
                    format!("exit code {code}")
                } else {
                    "Returned".to_owned()
                }
            } else {
                fallback_status.to_owned()
            };
            probe.status = status.clone();
            ("Command", cmd, status)
        }
        "replace_file_content" => {
            let path = args
                .get("path")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .or_else(|| {
                    observed_details.and_then(|details| {
                        details.lines().find_map(|line| {
                            line.strip_prefix("Updated ")
                                .map(|rest| rest.split(" +").next().unwrap_or(rest).trim().to_owned())
                        })
                    })
                })
                .unwrap_or_else(|| "file".to_owned());
            let status = if observed_details.is_some() {
                "Applied".to_owned()
            } else {
                fallback_status.to_owned()
            };
            ("File change", path, status)
        }
        "process_status" => (
            "Process status",
            args.get("process_id")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .or_else(|| args.get("pid").and_then(serde_json::Value::as_u64).map(|n| n.to_string()))
                .unwrap_or_else(|| "process".into()),
            if observed_details.is_some() {
                "Returned".to_owned()
            } else {
                fallback_status.to_owned()
            },
        ),
        "process_stop" => (
            "Process stop",
            args.get("process_id")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .or_else(|| args.get("pid").and_then(serde_json::Value::as_u64).map(|n| n.to_string()))
                .unwrap_or_else(|| "process".into()),
            if observed_details.is_some() {
                "Returned".to_owned()
            } else {
                fallback_status.to_owned()
            },
        ),
        "invoke_subagent" => (
            "Child task",
            args.get("role")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("subagent")
                .to_owned(),
            if observed_details.is_some() {
                "Returned".to_owned()
            } else {
                fallback_status.to_owned()
            },
        ),
        "web_search" => (
            "Web search",
            args.get("query")
                .and_then(serde_json::Value::as_str)
                .map(quote_if_needed)
                .unwrap_or_default(),
            if observed_details.is_some() {
                "Returned".to_owned()
            } else {
                fallback_status.to_owned()
            },
        ),
        "search_memory" => (
            "Memory search",
            args.get("query")
                .and_then(serde_json::Value::as_str)
                .map(quote_if_needed)
                .unwrap_or_default(),
            if observed_details.is_some() {
                "Returned".to_owned()
            } else {
                fallback_status.to_owned()
            },
        ),
        "list_account_conversations" => (
            "Account query",
            "conversations".to_owned(),
            if observed_details.is_some() {
                "Returned".to_owned()
            } else {
                fallback_status.to_owned()
            },
        ),
        "list_account_files" => (
            "Account query",
            "files".to_owned(),
            if observed_details.is_some() {
                "Returned".to_owned()
            } else {
                fallback_status.to_owned()
            },
        ),
        other => (
            other,
            String::new(),
            if observed_details.is_some() {
                "Returned".to_owned()
            } else {
                fallback_status.to_owned()
            },
        ),
    };

    OperationTranscriptEntry {
        kind: kind.to_owned(),
        target: tool_display(&target),
        status,
        elapsed_ms: 0,
        output: tool_display(&output),
        depth: 0,
        parent_call_id: None,
        is_last_child: false,
        call_id: Some(call_id.to_owned()),
        working_dir,
    }
}

#[allow(dead_code)]
pub fn public_work_to_turn_items(page: &WorkPage) -> Vec<TurnItem> {
    public_work_page_to_turn_items(page, &HashMap::new())
}

fn extract_commentary_text(summary: &str, details: &str) -> String {
    let trimmed_details = details.trim();
    if trimmed_details.starts_with('{')
        && let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed_details)
    {
        for key in ["text", "message", "content", "summary"] {
            if let Some(text) = value.get(key).and_then(serde_json::Value::as_str) {
                let cleaned = clean(text).trim().to_owned();
                if !cleaned.is_empty() {
                    return cleaned;
                }
            }
        }
        return clean(summary).trim().to_owned();
    }
    if !trimmed_details.is_empty() {
        clean(trimmed_details).trim().to_owned()
    } else {
        clean(summary).trim().to_owned()
    }
}

pub fn public_work_page_to_turn_items(
    page: &WorkPage,
    child_items_by_call: &HashMap<String, Vec<ActionItem>>,
) -> Vec<TurnItem> {
    let mut records = page.records.iter().collect::<Vec<_>>();
    records.sort_by_key(|record| record.sequence);

    let mut seen_events = HashSet::new();
    let mut proposals: HashMap<String, serde_json::Value> = HashMap::new();
    let mut proposal_order: Vec<(String, String)> = Vec::new();
    let mut observed_calls = HashSet::new();
    let mut action_statuses: HashMap<String, &'static str> = HashMap::new();
    for action in &page.actions {
        let status = if action.approved == Some(false) {
            "Denied"
        } else if action.cancelled_at.is_some() {
            "Cancelled"
        } else if page.output_status == "running" {
            "Running"
        } else {
            "Not executed"
        };
        action_statuses.insert(action.call_id.clone(), status);
    }

    let mut turn = ConversationTurn::default();
    for record in records {
        if !seen_events.insert(record.event_id.as_str()) {
            continue;
        }
        match record.kind.as_str() {
            "commentary" => {
                let text = extract_commentary_text(&record.payload.summary, &record.payload.details);
                if !text.is_empty() && !is_redundant_tool_commentary(&text) {
                    turn.push_commentary(&text);
                }
            }
            "proposal" | "legacy_proposal" => {
                if !proposals.contains_key(&record.call_id) {
                    proposal_order.push((record.call_id.clone(), record.tool_name.clone()));
                }
                if let Ok(args) = serde_json::from_str::<serde_json::Value>(&record.payload.details) {
                    proposals.insert(record.call_id.clone(), args);
                } else {
                    proposals
                        .entry(record.call_id.clone())
                        .or_insert(serde_json::Value::Null);
                }
            }
            "observed" => {
                observed_calls.insert(record.call_id.clone());
                let entry = operation_from_public_work(
                    &record.tool_name,
                    &record.call_id,
                    proposals.get(&record.call_id),
                    Some(&record.payload.details),
                    "Returned",
                );
                if let Some(mut item) = turn.push_operation(&entry)
                    && let Some(children) = child_items_by_call.get(&record.call_id)
                {
                    item.children = children.clone();
                    if let Some(TurnItem::Action(last)) = turn.items.last_mut() {
                        last.children = item.children;
                    }
                }
            }
            "delivery" | "deferred" => {}
            _ => {}
        }
    }

    for (call_id, tool_name) in proposal_order {
        if observed_calls.contains(&call_id) {
            continue;
        }
        let has_children = child_items_by_call.contains_key(&call_id);
        let fallback_status = if has_children {
            "Returned"
        } else {
            action_statuses
                .get(&call_id)
                .copied()
                .unwrap_or_else(|| {
                    if page.output_status == "running" {
                        "Running"
                    } else {
                        "Not completed"
                    }
                })
        };
        let entry = operation_from_public_work(
            &tool_name,
            &call_id,
            proposals.get(&call_id),
            None,
            fallback_status,
        );
        if let Some(mut item) = turn.push_operation(&entry)
            && let Some(children) = child_items_by_call.get(&call_id)
        {
            item.children = children.clone();
            if let Some(TurnItem::Action(last)) = turn.items.last_mut() {
                last.children = item.children;
            }
        }
    }

    // Attach any remaining child invocations whose parent call was not recorded separately.
    let mut attached_calls = HashSet::new();
    for item in &turn.items {
        if let TurnItem::Action(action) = item
            && let Some(call) = &action.call_id
        {
            attached_calls.insert(call.clone());
        }
    }
    let ordered_children: BTreeMap<&String, &Vec<ActionItem>> = child_items_by_call
        .iter()
        .filter(|(call, _)| !attached_calls.contains(*call))
        .collect();
    for (parent_call, children) in ordered_children {
        turn.flush_explored();
        turn.items.push(TurnItem::Action(ActionItem {
            call_id: Some(parent_call.clone()),
            kind: "Child task".into(),
            title: "Delegated subagent".into(),
            target: "subagent".into(),
            working_dir: None,
            exit_code: None,
            duration_ms: None,
            outcome: if children.is_empty() {
                "Completed".into()
            } else {
                format!("{} child operations", children.len())
            },
            detail_lines: Vec::new(),
            is_diff: false,
            status: ToolBlockStatus::Neutral,
            depth: 0,
            is_last_child: false,
            children: children.clone(),
        }));
    }

    turn.flush_explored();
    turn.items
}

#[cfg(test)]
pub fn format_action_item_lines(
    item: &ActionItem,
    cols: usize,
    mode: DetailMode,
    indent: &str,
) -> Vec<String> {
    let width = cols.max(1);
    let dur = item
        .duration_ms
        .filter(|ms| *ms > 0)
        .map(|ms| format!(" · {}", crate::core::duration::milliseconds(ms)))
        .unwrap_or_default();
    let bullet = if item.depth == 0 {
        format!("{indent}• ")
    } else if item.is_last_child {
        format!("{indent}└─ ")
    } else {
        format!("{indent}├─ ")
    };
    let sub_indent = if item.depth == 0 {
        format!("{indent}  ")
    } else if item.is_last_child {
        format!("{indent}   ")
    } else {
        format!("{indent}│  ")
    };
    let mut out = vec![clipped(&format!("{bullet}{}{dur}", item.title), width)];
    match mode {
        DetailMode::Collapsed => {
            if !item.outcome.is_empty() {
                out.push(clipped(&format!("{sub_indent}└ {}", item.outcome), width));
            }
            let limit = if item.is_diff { 7 } else { 3 };
            for line in item.detail_lines.iter().take(limit) {
                for row in wrapped_indented(&format!("{sub_indent}│ {line}"), width) {
                    out.push(row);
                }
            }
            if item.detail_lines.len() > limit {
                let extra = item.detail_lines.len() - limit;
                out.push(clipped(
                    &format!("{sub_indent}└ … +{extra} lines · Ctrl+O to expand"),
                    width,
                ));
            }
        }
        DetailMode::Expanded => {
            if let Some(dir) = item.working_dir.as_deref() {
                out.push(clipped(
                    &format!("{sub_indent}│ Working directory: {dir}"),
                    width,
                ));
            }
            if let Some(ms) = item.duration_ms.filter(|ms| *ms > 0) {
                out.push(clipped(
                    &format!(
                        "{sub_indent}│ Duration: {}",
                        crate::core::duration::milliseconds(ms)
                    ),
                    width,
                ));
            }
            if let Some(code) = item.exit_code {
                out.push(clipped(&format!("{sub_indent}│ Exit code: {code}"), width));
            }
            if !item.outcome.is_empty() {
                let conn = if item.detail_lines.is_empty() && item.children.is_empty() {
                    "└"
                } else {
                    "│"
                };
                out.push(clipped(
                    &format!("{sub_indent}{conn} {}", item.outcome),
                    width,
                ));
            }
            for (idx, line) in item.detail_lines.iter().enumerate() {
                let conn = if idx + 1 == item.detail_lines.len() && item.children.is_empty() {
                    "└"
                } else {
                    "│"
                };
                for row in wrapped_indented(&format!("{sub_indent}{conn} {line}"), width) {
                    out.push(row);
                }
            }
        }
    }
    for (idx, child) in item.children.iter().enumerate() {
        let mut child_clone = child.clone();
        child_clone.depth = item.depth.saturating_add(1).max(1);
        child_clone.is_last_child = idx + 1 == item.children.len();
        out.extend(format_action_item_lines(&child_clone, width, mode, &sub_indent));
    }
    out
}

#[cfg(test)]
fn format_turn_plain(turn: &ConversationTurn, cols: usize, mode: DetailMode) -> Vec<String> {
    let prose_width = cols.saturating_sub(2).max(1);
    let wide_width = cols.saturating_sub(1).max(1);
    let mut out = Vec::new();
    if !turn.user_text.is_empty() || !turn.attachments.is_empty() {
        let prefix = if turn.source == "Phone" {
            "  Phone › "
        } else if turn.source == "Web" {
            "  Web › "
        } else if turn.source == "Input" {
            "  Input › "
        } else {
            "  › "
        };
        let wrapped = display_wrap_words(&clean(&turn.user_text), prose_width.saturating_sub(4).max(12));
        if let Some((first, rest)) = wrapped.split_first() {
            out.push(format!("{prefix}{first}"));
            let cont = " ".repeat(prefix.chars().count().saturating_sub(2));
            for line in rest {
                out.push(format!("  {cont}{line}"));
            }
        } else {
            out.push(prefix.trim_end().to_owned());
        }
        for file in &turn.attachments {
            out.push(clipped(&format!("  ↳ {file}"), wide_width));
        }
        if mode == DetailMode::Expanded {
            for link in &turn.attachment_links {
                out.push(clipped(&format!("    {link}"), wide_width));
            }
        }
    }
    for item in &turn.items {
        if !out.is_empty() {
            out.push(String::new());
        }
        match item {
            TurnItem::Commentary { text } => {
                let wrapped = display_wrap_words(text, prose_width.saturating_sub(4).max(12));
                if let Some((first, rest)) = wrapped.split_first() {
                    out.push(format!("  ● {first}"));
                    for line in rest {
                        out.push(format!("    {line}"));
                    }
                }
            }
            TurnItem::ExploredGroup { items } => {
                out.extend(format_explored_group_lines_mode(items, cols, mode));
            }
            TurnItem::Action(action) => {
                out.extend(format_action_item_lines(action, cols, mode, "  "));
            }
            TurnItem::AssistantResponse { text } => {
                for paragraph in text.lines() {
                    if paragraph.trim().is_empty() {
                        out.push(String::new());
                    } else {
                        for row in display_wrap_words(paragraph, prose_width) {
                            out.push(format!("  {row}"));
                        }
                    }
                }
            }
            TurnItem::Notice { text } => {
                out.push(clipped(&format!("  {text}"), wide_width));
            }
            TurnItem::Error { message } => {
                out.push(clipped(&format!("  ! Error: {message}"), wide_width));
            }
        }
    }
    if let Some((outcome, elapsed_ms)) = turn.completion {
        if !out.is_empty() {
            out.push(String::new());
        }
        out.push(format_turn_outcome_line(outcome, elapsed_ms));
    }
    out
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

        let expanded = store.render_plain_mode(120, DetailMode::Expanded).join("\n");
        assert!(expanded.contains("│ Read: Cargo.toml (2 lines)"));
        assert!(expanded.contains("name = \"cortex\""));
        assert!(expanded.contains("└ Search: src for ManagedProcessRegistry (1 match)"));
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
        let item = store.push_operation(&entry).unwrap();
        assert_eq!(item.title, "Ran lsof -i :8080");
        assert_eq!(item.outcome, "No matching process found.");
        assert_eq!(item.status, ToolBlockStatus::NoMatches);
        assert!(item.detail_lines.is_empty());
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
                detail_lines: Vec::new(),
            }],
            200,
        );
        assert!(explored.iter().any(|l| l.contains(&long_target)));

        let long_commentary = format!(
            "Checking wide output without wrapping at 96 columns {}",
            "word ".repeat(28)
        );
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
        let turn = ConversationTurn {
            source: "CLI".into(),
            user_text: "Question".into(),
            items: vec![TurnItem::AssistantResponse {
                text: long_prose.clone(),
            }],
            ..Default::default()
        };
        let plain = format_turn_plain(&turn, 200, DetailMode::Collapsed);
        assert!(plain.iter().any(|l| l.contains(&long_prose)));
    }

    #[test]
    fn public_work_mapper_eliminates_backend_dumps_and_formats_server_and_executor_tools() {
        let page: WorkPage = serde_json::from_value(json!({
            "schema_version": 1,
            "view_only": true,
            "app_id": "cortex",
            "session_id": "10000000-0000-4000-8000-000000000001",
            "output_id": "20000000-0000-4000-8000-000000000001",
            "output_status": "done",
            "records": [
                {
                    "event_id": "30000000-0000-4000-8000-000000000001",
                    "sequence": 1,
                    "call_id": "40000000-0000-4000-8000-000000000001",
                    "kind": "commentary",
                    "tool_name": "commentary",
                    "recorded_at": "2026-12-12T00:00:00Z",
                    "payload": {"summary": "Inspecting Cargo manifest and running tests.", "details": "Inspecting Cargo manifest and running tests.", "truncated": false, "original_bytes": 44}
                },
                {
                    "event_id": "30000000-0000-4000-8000-000000000002",
                    "sequence": 2,
                    "call_id": "40000000-0000-4000-8000-000000000002",
                    "kind": "proposal",
                    "tool_name": "view_file",
                    "recorded_at": "2026-12-12T00:00:01Z",
                    "payload": {"summary": "Proposed · view_file", "details": "{\"path\":\"Cargo.toml\"}", "truncated": false, "original_bytes": 20}
                },
                {
                    "event_id": "30000000-0000-4000-8000-000000000003",
                    "sequence": 3,
                    "call_id": "40000000-0000-4000-8000-000000000002",
                    "kind": "observed",
                    "tool_name": "view_file",
                    "recorded_at": "2026-12-12T00:00:02Z",
                    "payload": {"summary": "Observed executor result · view_file", "details": "1: [package]\n2: name = \"cortex\"", "truncated": false, "original_bytes": 30}
                },
                {
                    "event_id": "30000000-0000-4000-8000-000000000004",
                    "sequence": 4,
                    "call_id": "40000000-0000-4000-8000-000000000003",
                    "kind": "proposal",
                    "tool_name": "run_command",
                    "recorded_at": "2026-12-12T00:00:03Z",
                    "payload": {"summary": "Proposed · run_command", "details": "{\"cwd\":\"/tmp/work\",\"argv\":[\"ls\",\"-la\"]}", "truncated": false, "original_bytes": 38}
                },
                {
                    "event_id": "30000000-0000-4000-8000-000000000005",
                    "sequence": 5,
                    "call_id": "40000000-0000-4000-8000-000000000003",
                    "kind": "observed",
                    "tool_name": "run_command",
                    "recorded_at": "2026-12-12T00:00:04Z",
                    "payload": {"summary": "Observed executor result · run_command", "details": "exit code: 0\nstdout:\ntotal 8\nstderr:\n", "truncated": false, "original_bytes": 32}
                },
                {
                    "event_id": "30000000-0000-4000-8000-000000000006",
                    "sequence": 6,
                    "call_id": "40000000-0000-4000-8000-000000000003",
                    "kind": "delivery",
                    "tool_name": "run_command",
                    "recorded_at": "2026-12-12T00:00:05Z",
                    "payload": {"summary": "Result receipt accepted by output", "details": "An executor result receipt was recorded for this output.", "truncated": false, "original_bytes": 56}
                },
                {
                    "event_id": "30000000-0000-4000-8000-000000000007",
                    "sequence": 7,
                    "call_id": "40000000-0000-4000-8000-000000000004",
                    "kind": "proposal",
                    "tool_name": "web_search",
                    "recorded_at": "2026-12-12T00:00:06Z",
                    "payload": {"summary": "Proposed · web_search", "details": "{\"query\":\"cortex rust\"}", "truncated": false, "original_bytes": 23}
                },
                {
                    "event_id": "30000000-0000-4000-8000-000000000008",
                    "sequence": 8,
                    "call_id": "40000000-0000-4000-8000-000000000004",
                    "kind": "observed",
                    "tool_name": "web_search",
                    "recorded_at": "2026-12-12T00:00:07Z",
                    "payload": {"summary": "Observed server result · web_search", "details": "Result 1: https://example.org", "truncated": false, "original_bytes": 29}
                }
            ],
            "actions": [
                {
                    "sequence": 1,
                    "call_id": "40000000-0000-4000-8000-000000000003",
                    "executor_session_id": "50000000-0000-4000-8000-000000000001",
                    "tool_name": "run_command",
                    "action_id": "60000000-0000-4000-8000-000000000001",
                    "approved": true,
                    "answered_at": "t1",
                    "claimed_at": "t2",
                    "cancelled_at": null,
                    "proposed_at": "t0"
                }
            ],
            "next_after": null,
            "next_actions_after": null,
            "limited": false,
            "actions_limited": false,
            "legacy_proposals_limited": false,
            "legacy_results_unavailable": false
        }))
        .unwrap();

        let items = public_work_to_turn_items(&page);
        let mut store = TranscriptStore::default();
        store.push_user_message("CLI", "Check repo", vec![]);
        store.push_turn_items(items);
        store.push_assistant_response("All checks passed.");
        store.push_completion_with_outcome(TurnOutcome::Completed, 2000);

        let collapsed = store.render_plain_mode(120, DetailMode::Collapsed).join("\n");
        let expanded = store.render_plain_mode(120, DetailMode::Expanded).join("\n");

        for rendered in [&collapsed, &expanded] {
            for forbidden in [
                "Observed executor result",
                "Result receipt accepted by output",
                "Executor observation received",
                "Approved · run_command",
                "Claimed by executor",
                "Saved output",
                "Original question:",
                "Saved public work",
                "[\"ls\"",
            ] {
                assert!(!rendered.contains(forbidden), "leaked forbidden text {forbidden}: {rendered}");
            }
            assert!(rendered.contains("● Inspecting Cargo manifest and running tests."));
            assert!(rendered.contains("• Explored"));
            assert!(rendered.contains("• Ran ls -la"));
            assert!(rendered.contains("• Searched web \"cortex rust\""));
        }
        assert!(expanded.contains("│ Working directory: /tmp/work"));
        assert!(expanded.contains("│ Exit code: 0"));
        assert!(expanded.contains("└ Read: Cargo.toml (2 lines)"));
    }

    #[test]
    fn public_work_commentary_unwraps_grounded_json_payload() {
        let page: WorkPage = serde_json::from_value(json!({
            "schema_version": 1,
            "view_only": true,
            "app_id": "cortex",
            "session_id": "10000000-0000-4000-8000-000000000001",
            "output_id": "20000000-0000-4000-8000-000000000001",
            "output_status": "done",
            "records": [
                {
                    "event_id": "30000000-0000-4000-8000-000000000010",
                    "sequence": 1,
                    "call_id": "40000000-0000-4000-8000-000000000010",
                    "kind": "commentary",
                    "tool_name": "commentary",
                    "recorded_at": "2026-12-12T00:00:00Z",
                    "payload": {
                        "summary": "Reading notes.txt.",
                        "details": "{\"source\":\"harness_grounded\",\"related_call_id\":\"40000000-0000-4000-8000-000000000010\",\"text\":\"Reading notes.txt.\"}",
                        "truncated": false,
                        "original_bytes": 112
                    }
                }
            ],
            "actions": [],
            "limited": false,
            "actions_limited": false,
            "legacy_proposals_limited": false,
            "legacy_results_unavailable": false
        }))
        .unwrap();
        let items = public_work_to_turn_items(&page);
        assert_eq!(items.len(), 1);
        match &items[0] {
            TurnItem::Commentary { text } => assert_eq!(text, "Reading notes.txt."),
            other => panic!("expected Commentary, got {other:?}"),
        }
    }
}
