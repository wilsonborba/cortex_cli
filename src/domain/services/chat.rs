//! Conversation selection and stream state from actual Cortex event data.

use crate::{
    dal::remote::sse::SseDecoder,
    domain::models::{
        chat::{ChatFailure, ChatPage, ChatSummary, StreamEvent, valid_id},
        tools::{OutputActionReceipt, ToolName, ToolRequest, ToolResult},
    },
};
use serde_json::Value;
use std::io::Read;

#[derive(Clone, Debug, serde::Deserialize)]
pub struct BoundChildDetail {
    pub child_id: String,
    pub parent_chat_session_id: Option<String>,
    pub parent_output_id: Option<String>,
    pub parent_call_id: Option<String>,
    pub child_chat_session_id: Option<String>,
    pub child_output_id: Option<String>,
    pub status: String,
}

#[derive(Clone, Debug, serde::Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ContextRequiredReceipt {
    pub protocol_version: u8,
    pub session_id: String,
    pub output_id: String,
    pub call_id: String,
    pub name: String,
    pub disposition: String,
    pub action_digest: String,
    pub context_digest: String,
}

#[derive(Clone, Debug, serde::Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ToolProgressReceipt {
    pub protocol_version: u8,
    pub session_id: String,
    pub output_id: String,
    pub call_id: String,
    pub name: String,
    pub state: String,
    pub remaining_ms: u64,
}

pub trait ChatApi: Send + Sync {
    fn clone_for_progress(&self) -> Option<std::sync::Arc<dyn ChatApi>> {
        None
    }
    fn upload_attachment(
        &self,
        _name: &str,
        _mime: &str,
        _bytes: Vec<u8>,
    ) -> Result<String, ChatFailure> {
        Err(ChatFailure::InvalidInput)
    }
    fn upload_temporary_text(&self, _name: &str, _text: &str) -> Result<String, ChatFailure> {
        Err(ChatFailure::SourceUnavailable)
    }
    fn send(&self, chat: Option<&str>, text: &str) -> Result<Box<dyn Read + Send>, ChatFailure>;
    fn send_with_files(
        &self,
        chat: Option<&str>,
        text: &str,
        file_ids: &[String],
    ) -> Result<Box<dyn Read + Send>, ChatFailure> {
        if file_ids.is_empty() {
            self.send(chat, text)
        } else {
            Err(ChatFailure::InvalidInput)
        }
    }
    fn send_tools_with_files(
        &self,
        chat: Option<&str>,
        text: &str,
        file_ids: &[String],
    ) -> Result<Box<dyn Read + Send>, ChatFailure> {
        self.send_with_files(chat, text, file_ids)
    }
    fn send_agent_with_files(
        &self,
        chat: Option<&str>,
        text: &str,
        file_ids: &[String],
        workspace_context_file_id: Option<&str>,
        needs_web: bool,
    ) -> Result<Box<dyn Read + Send>, ChatFailure> {
        if workspace_context_file_id.is_some() || needs_web {
            return Err(ChatFailure::AgentProtocolUnavailable);
        }
        self.send_tools_with_files(chat, text, file_ids)
    }
    fn send_agent_with_options(
        &self,
        chat: Option<&str>,
        text: &str,
        file_ids: &[String],
        workspace_context_file_id: Option<&str>,
        options: &AgentOptions,
    ) -> Result<Box<dyn Read + Send>, ChatFailure> {
        if options.model_id.is_some()
            || options.thinking
            || options.memory_topic.is_some()
            || !options.use_memory
            || options.web_mode != "fast"
            || options.effort.is_some()
            || options.memory_scope.is_some()
        {
            return Err(ChatFailure::AgentProtocolUnavailable);
        }
        self.send_agent_with_files(
            chat,
            text,
            file_ids,
            workspace_context_file_id,
            options.needs_web,
        )
    }
    /// Independent owned Cortex conversation with tool dispatch disabled.
    fn send_background(
        &self,
        _text: &str,
        _options: &AgentOptions,
    ) -> Result<Box<dyn Read + Send>, ChatFailure> {
        Err(ChatFailure::AgentProtocolUnavailable)
    }
    fn submit_tool_result(
        &self,
        _chat: &str,
        _output: &str,
        _result: &ToolResult,
    ) -> Result<(), ChatFailure> {
        Err(ChatFailure::InvalidResponse)
    }
    fn require_workspace_context(
        &self,
        _chat: &str,
        _output: &str,
        _request: &ToolRequest,
        _workspace_context_file_id: &str,
    ) -> Result<ContextRequiredReceipt, ChatFailure> {
        Err(ChatFailure::AgentProtocolUnavailable)
    }
    fn report_tool_progress(
        &self,
        _chat: &str,
        _output: &str,
        _request: &ToolRequest,
    ) -> Result<ToolProgressReceipt, ChatFailure> {
        Err(ChatFailure::AgentProtocolUnavailable)
    }
    fn register_bound_child(
        &self,
        _remote_session: &str,
        _chat: &str,
        _output: &str,
        _call_id: &str,
    ) -> Result<String, ChatFailure> {
        Err(ChatFailure::InvalidResponse)
    }
    fn bound_child_events(
        &self,
        _remote_session: &str,
        _child_id: &str,
        _after: u64,
    ) -> Result<Box<dyn Read + Send>, ChatFailure> {
        Err(ChatFailure::InvalidResponse)
    }
    fn bound_child_detail(
        &self,
        _remote_session: &str,
        _child_id: &str,
    ) -> Result<BoundChildDetail, ChatFailure> {
        Err(ChatFailure::InvalidResponse)
    }
    fn bound_child_detail_for_parent(
        &self,
        remote: &str,
        child: &str,
        _chat: &str,
        _output: &str,
    ) -> Result<BoundChildDetail, ChatFailure> {
        self.bound_child_detail(remote, child)
    }
    fn bound_child_events_for_parent(
        &self,
        remote: &str,
        child: &str,
        _chat: &str,
        _output: &str,
        after: u64,
    ) -> Result<Box<dyn Read + Send>, ChatFailure> {
        self.bound_child_events(remote, child, after)
    }
    fn create_output_action(
        &self,
        _remote_session: &str,
        _chat: &str,
        _output: &str,
        _request: &ToolRequest,
    ) -> Result<OutputActionReceipt, ChatFailure> {
        Err(ChatFailure::InvalidResponse)
    }
    fn get_output_action(
        &self,
        _remote_session: &str,
        _chat: &str,
        _output: &str,
        _action_id: &str,
    ) -> Result<OutputActionReceipt, ChatFailure> {
        Err(ChatFailure::InvalidResponse)
    }
    fn answer_output_action(
        &self,
        _remote_session: &str,
        _chat: &str,
        _output: &str,
        _action_id: &str,
        _approved: bool,
    ) -> Result<OutputActionReceipt, ChatFailure> {
        Err(ChatFailure::InvalidResponse)
    }
    fn claim_output_action(
        &self,
        _remote_session: &str,
        _chat: &str,
        _output: &str,
        _action_id: &str,
        _request: &ToolRequest,
    ) -> Result<OutputActionReceipt, ChatFailure> {
        Err(ChatFailure::InvalidResponse)
    }
    fn chats(&self) -> Result<Vec<ChatSummary>, ChatFailure>;
    fn history(&self, id: &str) -> Result<ChatPage, ChatFailure>;
    fn history_page(
        &self,
        id: &str,
        before: Option<&str>,
        limit: u32,
    ) -> Result<ChatPage, ChatFailure> {
        if before.is_none() && limit == 20 {
            self.history(id)
        } else {
            Err(ChatFailure::InvalidResponse)
        }
    }
    fn model_catalog(&self) -> Result<Value, ChatFailure> {
        Err(ChatFailure::SourceUnavailable)
    }
    fn validate_provider_key(&self, _key: &str) -> Result<(), ChatFailure> {
        Err(ChatFailure::ProviderProtocolUnavailable)
    }
    fn provider_model_catalog(&self) -> Result<Value, ChatFailure> {
        Err(ChatFailure::SourceUnavailable)
    }
    fn assess_command(
        &self,
        _remote: &str,
        _chat: &str,
        _output: &str,
        _action: &str,
        _request: &crate::domain::models::command_safety::Request,
    ) -> Result<crate::domain::models::command_safety::Assessment, ChatFailure> {
        Err(ChatFailure::AgentProtocolUnavailable)
    }
    fn preferred_model(&self) -> Option<String> {
        None
    }

    fn telemetry_data(&self, _route: &str) -> Result<Value, ChatFailure> {
        Err(ChatFailure::SourceUnavailable)
    }
    fn account_settings(&self) -> Result<Value, ChatFailure> {
        Err(ChatFailure::SourceUnavailable)
    }
    fn update_account_settings(&self, _patch: &Value) -> Result<Value, ChatFailure> {
        Err(ChatFailure::SourceUnavailable)
    }
    fn update_chat_settings(&self, _chat_id: &str, _patch: &Value) -> Result<Value, ChatFailure> {
        Err(ChatFailure::SourceUnavailable)
    }
    fn open_user_events(&self) -> Result<Box<dyn Read + Send>, ChatFailure> {
        Err(ChatFailure::SourceUnavailable)
    }
    /// Permanent public observations only; reading never attaches an executor.
    fn public_work(
        &self,
        _chat: &str,
        _output: &str,
        _after: i64,
        _after_actions: i64,
    ) -> Result<crate::domain::models::public_work::WorkPage, ChatFailure> {
        Err(ChatFailure::SourceUnavailable)
    }
    /// Bounded view-only retained metadata. Never an action/reconnect dispatcher.
    fn retained_work(&self, _chat: &str, _output: &str) -> Result<Vec<StreamEvent>, ChatFailure> {
        Err(ChatFailure::SourceUnavailable)
    }
    fn reconnect(
        &self,
        chat: &str,
        output: &str,
        after: u64,
    ) -> Result<Box<dyn Read + Send>, ChatFailure>;
    fn reconnect_agent(
        &self,
        chat: &str,
        output: &str,
        after: u64,
    ) -> Result<Box<dyn Read + Send>, ChatFailure> {
        self.reconnect(chat, output, after)
    }
    fn cancel(&self, chat: &str, output: &str) -> Result<(), ChatFailure>;
    fn patch_execution(&self, _chat: &str, _output: &str, _paused: bool) -> Result<(), ChatFailure> {
        Err(ChatFailure::AgentProtocolUnavailable)
    }
    fn steer_output(
        &self,
        _chat: &str,
        _output: &str,
        _text: &str,
        _mode: &str,
    ) -> Result<(), ChatFailure> {
        Err(ChatFailure::AgentProtocolUnavailable)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentOptions {
    pub model_id: Option<String>,
    pub needs_web: bool,
    pub web_mode: String,
    pub use_memory: bool,
    pub memory_scope: Option<String>,
    pub memory_topic: Option<String>,
    pub effort: Option<String>,
    pub thinking: bool,
    /// Ask the API for tool protocol mapped-v3, which adds the
    /// request_decision tool (Cortex 1.8). Only typed prompts in a
    /// supervised mode set it.
    pub decisions: bool,
    pub permissions_mode: Option<&'static str>,
    pub executor_kind: Option<&'static str>,
}

impl Default for AgentOptions {
    fn default() -> Self {
        Self {
            model_id: None,
            needs_web: false,
            web_mode: "fast".into(),
            use_memory: true,
            memory_scope: None,
            memory_topic: None,
            effort: None,
            thinking: false,
            decisions: false,
            permissions_mode: None,
            executor_kind: None,
        }
    }
}

/// A decision the model asked the user to make (Cortex 1.8). Nothing runs:
/// the answer goes back to the model as the tool result.
#[derive(Clone, Debug)]
pub struct PendingDecision {
    pub request: ToolRequest,
    pub decision: crate::domain::models::tools::DecisionRequest,
}

#[derive(Clone, Debug)]
pub struct PendingOutputAction {
    pub request: ToolRequest,
    pub receipt: OutputActionReceipt,
    pub preimage: crate::domain::services::tools::ActionPreimage,
    pub completed_result: Option<String>,
    pub assessment: Option<std::sync::Arc<crate::domain::services::command_safety::Gate>>,
    /// The guarded policy decision for this action. Auto run and the risk on
    /// the approval card both use it, so they cannot disagree (Cortex 1.7).
    pub decision: crate::domain::models::execution::ExecutionDecision,
}

impl PendingOutputAction {
    /// The model's reason for the action, from the `reason:` line that the
    /// API adds to the approval display.
    pub fn reason(&self) -> Option<&str> {
        self.receipt
            .display
            .lines()
            .find_map(|line| line.strip_prefix("reason: "))
            .map(str::trim)
            .filter(|reason| !reason.is_empty())
    }

    pub fn safety_badge(&self) -> Option<String> {
        self.assessment.as_ref().and_then(|gate| gate.safety_badge())
    }
}

pub fn latest_chat(api: &impl ChatApi) -> Result<Option<String>, ChatFailure> {
    // API order is pinned-first, so select by actual update time instead.
    Ok(api
        .chats()?
        .into_iter()
        .filter(|chat| chat.app_id == "cortex")
        .max_by(|a, b| {
            let utc = |value: &str| {
                value
                    .trim_end_matches('Z')
                    .trim_end_matches("+00:00")
                    .to_owned()
            };
            utc(&a.updated_at).cmp(&utc(&b.updated_at))
        })
        .map(|chat| chat.session_id))
}

pub fn owned_history(api: &impl ChatApi, id: &str) -> Result<ChatPage, ChatFailure> {
    let page = api.history(id)?;
    if page.chat.app_id != "cortex"
        || page.chat.chat_origin != "cli"
        || !page.chat.session_id.eq_ignore_ascii_case(id)
    {
        return Err(ChatFailure::InvalidInput);
    }
    running_output(&page)?;
    Ok(page)
}

/// Load every owner-scoped CLI history page, then return one chronological,
/// ID-deduplicated transcript for the inline terminal renderer.
pub fn owned_history_all(api: &impl ChatApi, id: &str) -> Result<ChatPage, ChatFailure> {
    const PAGE_SIZE: u32 = 20;
    let first = owned_history(api, id)?;
    let chat = first.chat;
    let mut inputs = first.inputs;
    let mut outputs = first.outputs;
    let mut input_attachments = first.input_attachments;
    let mut input_origins = first.input_origins;
    let mut seen_inputs = inputs
        .iter()
        .map(|input| input.input_id.clone())
        .collect::<std::collections::HashSet<_>>();
    let mut seen_outputs = outputs
        .iter()
        .map(|output| output.output_id.clone())
        .collect::<std::collections::HashSet<_>>();
    let mut before = inputs.last().map(|input| input.input_id.clone());
    let mut seen_cursors = std::collections::HashSet::new();

    while inputs.len() >= PAGE_SIZE as usize {
        let Some(cursor) = before.take() else { break };
        if !seen_cursors.insert(cursor.clone()) {
            return Err(ChatFailure::InvalidResponse);
        }
        let page = api.history_page(id, Some(&cursor), PAGE_SIZE)?;
        if !page.chat.session_id.eq_ignore_ascii_case(id)
            || page.chat.app_id != "cortex"
            || page.chat.chat_origin != "cli"
        {
            return Err(ChatFailure::InvalidResponse);
        }
        let page_len = page.inputs.len();
        let next_cursor = page.inputs.last().map(|input| input.input_id.clone());
        for (input_id, origin) in page.input_origins {
            input_origins.entry(input_id).or_insert(origin);
        }
        for (input_id, files) in page.input_attachments {
            input_attachments.entry(input_id).or_insert(files);
        }
        for input in page.inputs {
            if seen_inputs.insert(input.input_id.clone()) {
                inputs.push(input);
            }
        }
        for output in page.outputs {
            if seen_outputs.insert(output.output_id.clone()) {
                outputs.push(output);
            }
        }
        if page_len < PAGE_SIZE as usize || next_cursor.is_none() {
            break;
        }
        if next_cursor.as_ref() == Some(&cursor) {
            return Err(ChatFailure::InvalidResponse);
        }
        if next_cursor
            .as_ref()
            .is_some_and(|next| seen_cursors.contains(next))
        {
            return Err(ChatFailure::InvalidResponse);
        }
        before = next_cursor;
    }

    // The API returns newest first. Reverse to preserve normal transcript order.
    inputs.reverse();
    let order = inputs
        .iter()
        .enumerate()
        .map(|(index, input)| (input.input_id.as_str(), index))
        .collect::<std::collections::HashMap<_, _>>();
    outputs.sort_by_key(|output| {
        order
            .get(output.input_id.as_str())
            .copied()
            .unwrap_or(usize::MAX)
    });
    let page = ChatPage {
        input_origins,
        input_attachments,
        chat,
        inputs,
        outputs,
    };
    running_output(&page)?;
    Ok(page)
}

/// Resume only the output explicitly returned in the requested owned chat page.
pub fn running_output(page: &ChatPage) -> Result<Option<String>, ChatFailure> {
    let mut outputs = page
        .outputs
        .iter()
        .filter(|output| output.status == "running");
    let selected = outputs.next();
    if outputs.next().is_some() {
        return Err(ChatFailure::RunningOutput);
    }
    selected
        .map(|output| {
            if valid_id(&output.output_id) {
                Ok(output.output_id.clone())
            } else {
                Err(ChatFailure::InvalidResponse)
            }
        })
        .transpose()
}

#[derive(Default)]
pub struct ChatState {
    pub command_assessor: Option<std::sync::Arc<crate::dal::local::command_safety::Supervisor>>,
    pub command_safety_first_party: bool,
    pub human_messages: Vec<String>,
    pub command_observations: Vec<crate::domain::models::command_safety::Observation>,
    pub chat_id: Option<String>,
    pub output_id: Option<String>,
    pub last_event: u64,
    pub answer: String,
    /// Exact server-provided thinking deltas, kept out of answer text/history.
    pub thinking: String,
    pub commentary: Vec<String>,
    pub task_progress: Option<TaskProgressState>,
    pub activity: Vec<String>,
    pub notices: Vec<String>,
    pub operations: Vec<OperationTranscriptEntry>,
    pub stage: String,
    pub task: Option<&'static str>,
    pub model_id: Option<String>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub expected_ms: Option<u64>,
    /// Server estimates for the actual assembled context, never a local guess.
    pub context_usage: Option<(u64, u64)>,
    pub complete: bool,
    pub total_ms: Option<u64>,
    pub tool_request: Option<ToolRequest>,
    pub active_tool: Option<ToolRequest>,
    pub seen_tool_calls: Vec<(String, String)>,
    pub accepted_tool_calls: Vec<(String, ToolName)>,
    pub pending_delegation: Option<ToolRequest>,
    pub replay_through: Option<u64>,
    pub awaiting_replay_boundary: bool,
    pub cold_replay: bool,
    /// Set locally only for the first attachment to a child just registered
    /// under this process's verified execution-session/parent-call lineage.
    pub replay_effects_owned: bool,
    pub replayed_tool_calls: Vec<String>,
    pub execution_waiting: bool,
    pub pending_action: Option<PendingOutputAction>,
    pub pending_decision: Option<PendingDecision>,
    pub child_id: Option<String>,
    pub child_call_id: Option<String>,
    pub workspace_root: Option<std::path::PathBuf>,
    pub workspace_instructions: crate::domain::models::workspace::ProjectInstructions,
    pub workspace_context_file_id: Option<String>,
    pub workspace_context_required: bool,
    pub workspace_context_known: bool,
    pub accepted_context_calls: Vec<(String, ToolName, String, String)>,
    pub session_tainted: bool,
    pub process_registry: crate::domain::services::tools::ManagedProcessRegistry,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TaskProgressStatus {
    #[default]
    Pending,
    InProgress,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TaskProgressItem {
    pub id: String,
    pub title: String,
    pub status: TaskProgressStatus,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TaskProgressState {
    pub completed: usize,
    pub total: usize,
    pub steps: Vec<TaskProgressItem>,
}

fn parse_task_progress(data: &Value) -> Option<TaskProgressState> {
    let raw_steps = data.get("steps").and_then(Value::as_array)?;
    let mut steps = Vec::with_capacity(raw_steps.len().min(32));
    for item in raw_steps.iter().take(32) {
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("")
            .to_owned();
        let title = item
            .get("title")
            .and_then(Value::as_str)
            .map(crate::core::terminal_text::tool_display)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())?;
        let status = match item
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("pending")
        {
            "completed" | "done" => TaskProgressStatus::Completed,
            "in_progress" | "running" => TaskProgressStatus::InProgress,
            "failed" => TaskProgressStatus::Failed,
            "cancelled" => TaskProgressStatus::Cancelled,
            _ => TaskProgressStatus::Pending,
        };
        steps.push(TaskProgressItem { id, title, status });
    }
    let completed = data
        .get("completed")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or_else(|| {
            steps
                .iter()
                .filter(|step| step.status == TaskProgressStatus::Completed)
                .count()
        });
    let total = data
        .get("total")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(steps.len());
    Some(TaskProgressState {
        completed: completed.min(total.max(steps.len())),
        total: total.max(steps.len()),
        steps,
    })
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OperationTranscriptEntry {
    pub kind: String,
    pub target: String,
    pub status: String,
    pub elapsed_ms: u64,
    pub output: String,
    pub depth: u8,
    pub parent_call_id: Option<String>,
    pub is_last_child: bool,
    pub call_id: Option<String>,
    pub working_dir: Option<String>,
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

impl ChatState {
    pub fn apply(&mut self, event: &StreamEvent) -> Result<bool, ChatFailure> {
        self.apply_event(event, true)
    }

    fn apply_event(&mut self, event: &StreamEvent, actionable: bool) -> Result<bool, ChatFailure> {
        if event.id.is_some_and(|id| id <= self.last_event) {
            return Ok(false);
        }
        if self.awaiting_replay_boundary && event.name != "replay_boundary" {
            return Err(ChatFailure::InvalidResponse);
        }
        match event.name.as_str() {
            "replay_boundary" => {
                if event.id.is_some()
                    || event.data["protocol_version"] != 1
                    || event.data.as_object().map(|o| o.len()) != Some(4)
                {
                    return Err(ChatFailure::InvalidResponse);
                }
                let through = event.data["replay_through"]
                    .as_u64()
                    .ok_or(ChatFailure::InvalidResponse)?;
                self.identify(&event.data)?;
                self.cold_replay = self.awaiting_replay_boundary;
                self.awaiting_replay_boundary = false;
                self.replay_through = (through > self.last_event).then_some(through);
            }
            "token" => {
                self.answer.push_str(
                    event.data["text"]
                        .as_str()
                        .ok_or(ChatFailure::InvalidResponse)?,
                );
                self.task = Some("Generating response");
            }
            "tool_call" => {
                let request = ToolRequest::from_event(&event.data)?;
                if actionable {
                    let digest = request.action_digest();
                    if let Some((_, previous)) = self
                        .seen_tool_calls
                        .iter()
                        .find(|(id, _)| id == &request.call_id)
                    {
                        if previous != &digest {
                            return Err(ChatFailure::InvalidResponse);
                        }
                        return Ok(self.advance_cursor(event.id));
                    }
                    if self.active_tool.is_some()
                        || self.tool_request.is_some()
                        || self.pending_action.is_some()
                        || self.pending_decision.is_some()
                        || self.seen_tool_calls.len() >= 1024
                    {
                        return Err(ChatFailure::InvalidResponse);
                    }
                    if self.cold_replay
                        && !self.replay_effects_owned
                        && self.replay_through.is_some()
                    {
                        self.replayed_tool_calls.push(request.call_id.clone());
                    }
                    self.seen_tool_calls.push((request.call_id.clone(), digest));
                    self.active_tool = Some(request.clone());
                    self.execution_waiting = false;
                    self.tool_request = Some(request);
                }
            }
            "tool_result_accepted" => {
                let call = event.data["call_id"]
                    .as_str()
                    .filter(|id| valid_id(id))
                    .ok_or(ChatFailure::InvalidResponse)?;
                let name: ToolName = serde_json::from_value(event.data["name"].clone())
                    .map_err(|_| ChatFailure::InvalidResponse)?;
                if event.data["protocol_version"] != 1
                    || event.data.as_object().map(|o| o.len()) != Some(5)
                {
                    return Err(ChatFailure::InvalidResponse);
                }
                self.identify(&event.data)?;
                if actionable {
                    if let Some((_, previous)) = self
                        .accepted_tool_calls
                        .iter()
                        .find(|(id, _)| id.eq_ignore_ascii_case(call))
                    {
                        if *previous != name {
                            return Err(ChatFailure::InvalidResponse);
                        }
                        return Ok(self.advance_cursor(event.id));
                    }
                    let active = self
                        .active_tool
                        .as_ref()
                        .ok_or(ChatFailure::InvalidResponse)?;
                    if !active.call_id.eq_ignore_ascii_case(call) || active.name != name {
                        return Err(ChatFailure::InvalidResponse);
                    }
                    self.accepted_tool_calls
                        .push((call.to_ascii_lowercase(), name));
                    self.active_tool = None;
                    self.execution_waiting = false;
                    self.tool_request = None;
                    self.pending_action = None;
                    self.pending_decision = None;
                    self.pending_delegation = None;
                    self.child_id = None;
                    self.child_call_id = None;
                }
            }
            "tool_context_accepted" => {
                let call = event.data["call_id"]
                    .as_str()
                    .filter(|id| valid_id(id))
                    .ok_or(ChatFailure::InvalidResponse)?
                    .to_ascii_lowercase();
                let name: ToolName = serde_json::from_value(event.data["name"].clone())
                    .map_err(|_| ChatFailure::InvalidResponse)?;
                let action_digest = event.data["action_digest"]
                    .as_str()
                    .filter(|digest| valid_sha256(digest))
                    .ok_or(ChatFailure::InvalidResponse)?;
                let context_digest = event.data["context_digest"]
                    .as_str()
                    .filter(|digest| valid_sha256(digest))
                    .ok_or(ChatFailure::InvalidResponse)?;
                if event.data["protocol_version"] != 1
                    || event.data.as_object().map(|o| o.len()) != Some(7)
                {
                    return Err(ChatFailure::InvalidResponse);
                }
                self.identify(&event.data)?;
                if actionable {
                    if let Some((_, previous_name, previous_action, previous_context)) = self
                        .accepted_context_calls
                        .iter()
                        .find(|(id, _, _, _)| id == &call)
                    {
                        if *previous_name != name
                            || previous_action != action_digest
                            || previous_context != context_digest
                        {
                            return Err(ChatFailure::InvalidResponse);
                        }
                        return Ok(self.advance_cursor(event.id));
                    }
                    let active = self
                        .active_tool
                        .as_ref()
                        .ok_or(ChatFailure::InvalidResponse)?;
                    if active.call_id != call
                        || active.name != name
                        || active.action_digest() != action_digest
                        || self.pending_action.is_some()
                        || self.accepted_context_calls.len() >= 1024
                    {
                        return Err(ChatFailure::InvalidResponse);
                    }
                    self.accepted_context_calls.push((
                        call,
                        name,
                        action_digest.to_owned(),
                        context_digest.to_owned(),
                    ));
                    self.active_tool = None;
                    self.execution_waiting = false;
                    self.tool_request = None;
                    self.push_activity("Workspace context refreshed; tool call deferred".into());
                }
            }
            "stage" => {
                if event.data["stage"] == "accept"
                    && event.data["status"] == "started"
                    && (event.data.get("session_id").is_some()
                        || event.data.get("output_id").is_some())
                {
                    self.identify(&event.data)?;
                }
                if let Some(model) = event.data["model_id"].as_str().filter(|m| !m.is_empty()) {
                    self.model_id = Some(model.to_owned());
                }
                self.stage = event.data["stage"]
                    .as_str()
                    .ok_or(ChatFailure::InvalidResponse)?
                    .to_owned();
                self.task = None;
                if let Some(expected) = event.data.get("expected_ms") {
                    self.expected_ms = expected.as_u64();
                }
                self.push_activity(format!(
                    "{}: {}",
                    self.stage,
                    event.data["status"].as_str().unwrap_or("")
                ));
            }
            "commentary" => {
                let text = event.data["text"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| (!event.message.trim().is_empty()).then_some(event.message.as_str()))
                    .map(|s| s.trim().to_owned());
                if let Some(text) = text {
                    if self.commentary.last() != Some(&text) {
                        if self.commentary.len() == 128 {
                            self.commentary.remove(0);
                        }
                        self.commentary.push(text);
                    }
                }
            }
            "task_progress" => {
                if let Some(progress) = parse_task_progress(&event.data) {
                    self.task_progress = Some(progress);
                }
            }
            "step" => {
                let step = event.data["step"]
                    .as_str()
                    .ok_or(ChatFailure::InvalidResponse)?;
                if matches!(step, "context.budget" | "context.reduced") {
                    self.context_usage = event.data["params"]["estimated_input_tokens"]
                        .as_u64()
                        .zip(event.data["params"]["model_context_tokens"].as_u64())
                        .filter(|(_, limit)| *limit > 0);
                }
                self.task = match step {
                    "queue.wait" => Some("Waiting for model"),
                    "model.load" => Some("Loading model"),
                    "model.ready" => Some("Running model"),
                    "web.queries" => Some("Preparing search"),
                    "web.search" => Some("Searching web"),
                    "web.page.read" => Some("Reading web page"),
                    "file.read.page" => Some("Reading attached file"),
                    "file.ocr.page" => Some("Reading page image"),
                    "file.transcribe" => Some("Transcribing audio"),
                    "memory.search" => Some("Searching memory"),
                    "memory.found" | "chunks.selected" => Some("Loading context"),
                    "history.compacting" => Some("Summarizing earlier conversation"),
                    _ => self.task,
                };
                let detail = event
                    .data
                    .get("params")
                    .filter(|v| !v.as_object().is_some_and(|o| o.is_empty()))
                    .map(Value::to_string)
                    .unwrap_or_default();
                let progress = event.data["progress"]
                    .as_array()
                    .filter(|items| items.len() == 2)
                    .and_then(|items| Some((items[0].as_u64()?, items[1].as_u64()?)))
                    .filter(|(current, total)| *total > 0 && current <= total)
                    .map(|(current, total)| format!(" {current}/{total}"))
                    .unwrap_or_default();
                self.push_activity(format!("{} ({step}){progress} {detail}", event.message));
            }
            "thinking" => self.thinking.push_str(
                event.data["text"]
                    .as_str()
                    .ok_or(ChatFailure::InvalidResponse)?,
            ),
            "notice" => {
                let number = event.data["notice_number"]
                    .as_u64()
                    .filter(|number| (1..=u64::from(u16::MAX)).contains(number))
                    .ok_or(ChatFailure::InvalidResponse)?;
                if event.message.trim().is_empty() || event.message.len() > 512 {
                    return Err(ChatFailure::InvalidResponse);
                }
                if self.notices.len() == 32 {
                    self.notices.remove(0);
                }
                self.notices.push(format!("{number} · {}", event.message));
            }
            "error" => {
                self.task_progress = None;
                return Err(ChatFailure::Rejected(
                    event.data["error_number"]
                        .as_u64()
                        .and_then(|n| u16::try_from(n).ok()),
                ));
            }
            "sources" | "memories" => self.push_activity(event.message.clone()),
            "done" => {
                self.identify(&event.data)?;
                if let Some(model) = event.data["model_id"].as_str().filter(|m| !m.is_empty()) {
                    self.model_id = Some(model.to_owned());
                }
                if let Some(input) = event.data["tokens"]["input"].as_u64() {
                    self.input_tokens = Some(input);
                }
                if let Some(output) = event.data["tokens"]["output"].as_u64() {
                    self.output_tokens = Some(output);
                }
                self.total_ms = Some(
                    event.data["total_ms"]
                        .as_u64()
                        .ok_or(ChatFailure::InvalidResponse)?,
                );
                self.task_progress = None;
                self.complete = true;
            }
            _ => {}
        }
        self.advance_cursor(event.id);
        Ok(true)
    }

    fn advance_cursor(&mut self, id: Option<u64>) -> bool {
        if let Some(id) = id {
            self.last_event = id;
        }
        let ended = self
            .replay_through
            .is_some_and(|through| self.last_event >= through);
        if ended {
            self.replay_through = None;
        }
        // A duplicate can be the replay frontier. Wake the UI once to dispatch
        // a still-pending request instead of waiting for an unrelated event.
        ended
    }

    fn identify(&mut self, data: &Value) -> Result<(), ChatFailure> {
        let chat = data["session_id"]
            .as_str()
            .filter(|id| valid_id(id))
            .ok_or(ChatFailure::InvalidResponse)?;
        let output = data["output_id"]
            .as_str()
            .filter(|id| valid_id(id))
            .ok_or(ChatFailure::InvalidResponse)?;
        if self
            .chat_id
            .as_ref()
            .is_some_and(|id| !id.eq_ignore_ascii_case(chat))
            || self
                .output_id
                .as_ref()
                .is_some_and(|id| !id.eq_ignore_ascii_case(output))
        {
            return Err(ChatFailure::InvalidResponse);
        }
        self.chat_id = Some(chat.to_owned());
        self.output_id = Some(output.to_owned());
        Ok(())
    }

    fn push_activity(&mut self, text: String) {
        if self.activity.last() == Some(&text) {
            return;
        }
        if self.activity.len() == 256 {
            self.activity.remove(0);
        }
        self.activity.push(text);
    }
}

pub fn consume(
    mut stream: Box<dyn Read + Send>,
    mut sink: impl FnMut(StreamEvent) -> Result<(), ChatFailure>,
) -> Result<(), ChatFailure> {
    let mut decoder = SseDecoder::default();
    let mut buffer = [0; 8192];
    loop {
        let count = stream
            .read(&mut buffer)
            .map_err(|_| ChatFailure::Connection)?;
        if count == 0 {
            return Err(ChatFailure::IncompleteStream);
        }
        for event in decoder.feed(&buffer[..count])? {
            let terminal = matches!(event.name.as_str(), "done" | "error");
            sink(event)?;
            if terminal {
                return Ok(());
            }
        }
    }
}

/// Recover transport loss with the exact accepted identity and event cursor.
/// A failed POST is never repeated, because it may already have been accepted.
pub fn follow(
    api: &impl ChatApi,
    stream: Box<dyn Read + Send>,
    state: &mut ChatState,
    sink: impl FnMut(StreamEvent) -> Result<(), ChatFailure>,
) -> Result<(), ChatFailure> {
    follow_impl(api, stream, state, sink, true)
}

/// The streaming worker owns only transport identity/cursor and validation.
/// Actionable tool state belongs to the interactive reducer, which receives
/// events through the channel. It must not be duplicated in a worker copy.
pub fn follow_transport(
    api: &impl ChatApi,
    stream: Box<dyn Read + Send>,
    state: &mut ChatState,
    sink: impl FnMut(StreamEvent) -> Result<(), ChatFailure>,
) -> Result<(), ChatFailure> {
    follow_impl(api, stream, state, sink, false)
}

fn follow_impl(
    api: &impl ChatApi,
    mut stream: Box<dyn Read + Send>,
    state: &mut ChatState,
    mut sink: impl FnMut(StreamEvent) -> Result<(), ChatFailure>,
    actionable: bool,
) -> Result<(), ChatFailure> {
    let mut retries = 0;
    loop {
        let result = consume(stream, |event| {
            if state.apply_event(&event, actionable)? {
                sink(event)?;
            }
            Ok(())
        });
        match result {
            Err(error @ (ChatFailure::Connection | ChatFailure::IncompleteStream))
                if retries < 2 =>
            {
                let (Some(chat), Some(output)) =
                    (state.chat_id.as_deref(), state.output_id.as_deref())
                else {
                    return Err(error);
                };
                retries += 1;
                stream = if actionable {
                    api.reconnect(chat, output, state.last_event)?
                } else {
                    api.reconnect_agent(chat, output, state.last_event)?
                };
            }
            result => return result,
        }
    }
}

#[cfg(test)]
mod task_progress_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn task_progress_event_parses_statuses_and_updates_in_place() {
        let mut state = ChatState::default();
        let ev1 = StreamEvent {
            id: Some(1),
            name: "task_progress".into(),
            message: "Task progress".into(),
            data: json!({
                "completed": 1,
                "total": 3,
                "steps": [
                    {"id": "s1", "title": "Inspect port 8080", "status": "completed"},
                    {"id": "s2", "title": "Start local server", "status": "in_progress"},
                    {"id": "s3", "title": "Verify HTTP response", "status": "pending"}
                ]
            }),
        };
        assert!(state.apply(&ev1).unwrap());
        let p1 = state.task_progress.as_ref().unwrap();
        assert_eq!((p1.completed, p1.total, p1.steps.len()), (1, 3, 3));
        assert_eq!(p1.steps[0].status, TaskProgressStatus::Completed);
        assert_eq!(p1.steps[1].status, TaskProgressStatus::InProgress);
        assert_eq!(p1.steps[2].status, TaskProgressStatus::Pending);

        let ev2 = StreamEvent {
            id: Some(2),
            name: "task_progress".into(),
            message: "Task progress".into(),
            data: json!({
                "completed": 2,
                "total": 3,
                "steps": [
                    {"id": "s1", "title": "Inspect port 8080", "status": "completed"},
                    {"id": "s2", "title": "Start local server", "status": "completed"},
                    {"id": "s3", "title": "Verify HTTP response", "status": "in_progress"}
                ]
            }),
        };
        assert!(state.apply(&ev2).unwrap());
        let p2 = state.task_progress.as_ref().unwrap();
        assert_eq!((p2.completed, p2.total), (2, 3));
        assert_eq!(p2.steps[1].status, TaskProgressStatus::Completed);
        assert_eq!(p2.steps[2].status, TaskProgressStatus::InProgress);

        let done = StreamEvent {
            id: Some(3),
            name: "done".into(),
            message: "Done".into(),
            data: json!({
                "session_id": "10000000-0000-4000-8000-000000000001",
                "output_id": "20000000-0000-4000-8000-000000000002",
                "total_ms": 150
            }),
        };
        assert!(state.apply(&done).unwrap());
        assert!(state.task_progress.is_none());

        let mut err_state = ChatState::default();
        assert!(err_state.apply(&ev1).unwrap());
        assert!(err_state.task_progress.is_some());
        let err = StreamEvent {
            id: Some(4),
            name: "error".into(),
            message: "Failed".into(),
            data: json!({"error_number": 1003}),
        };
        assert!(err_state.apply(&err).is_err());
        assert!(err_state.task_progress.is_none());
    }
}
