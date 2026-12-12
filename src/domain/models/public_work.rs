//! View-only public observations. These records are never executable ToolRequests.
use super::chat::valid_id;
use serde::Deserialize;

#[derive(Clone, Deserialize)]
pub struct WorkPayload {
    pub summary: String,
    pub details: String,
    pub truncated: bool,
    pub original_bytes: u64,
}
#[derive(Clone, Deserialize)]
pub struct WorkRecord {
    pub event_id: String,
    pub sequence: i64,
    pub call_id: String,
    pub kind: String,
    pub tool_name: String,
    pub recorded_at: String,
    pub payload: WorkPayload,
}
#[derive(Clone, Deserialize)]
pub struct WorkAction {
    pub sequence: i64,
    pub call_id: String,
    pub executor_session_id: String,
    pub tool_name: String,
    pub action_id: String,
    pub approved: Option<bool>,
    pub answered_at: Option<String>,
    pub claimed_at: Option<String>,
    pub cancelled_at: Option<String>,
    pub proposed_at: String,
}
#[derive(Clone, Deserialize)]
pub struct WorkChild {
    pub parent_call_id: String,
    pub child_session_id: String,
    pub child_output_id: String,
    pub executor_session_id: String,
    pub child_id: String,
    pub orchestration_status: String,
    pub output_status: String,
}
#[derive(Clone, Deserialize)]
pub struct WorkPage {
    pub schema_version: u8,
    pub view_only: bool,
    pub app_id: String,
    pub session_id: String,
    pub output_id: String,
    pub output_status: String,
    pub records: Vec<WorkRecord>,
    pub actions: Vec<WorkAction>,
    #[serde(default)]
    pub children: Vec<WorkChild>,
    #[serde(default)]
    pub children_limited: bool,
    pub next_after: Option<i64>,
    pub next_actions_after: Option<i64>,
    pub limited: bool,
    pub actions_limited: bool,
    pub legacy_proposals_limited: bool,
    pub legacy_results_unavailable: bool,
}
impl WorkPage {
    pub fn valid(&self, chat: &str, output: &str, after: i64, after_actions: i64) -> bool {
        self.schema_version == 1
            && self.view_only
            && self.app_id == "cortex"
            && self.session_id == chat
            && self.output_id == output
            && matches!(
                self.output_status.as_str(),
                "running" | "done" | "failed" | "cancelled"
            )
            && self.children.len() <= 32
            && self.children.iter().all(|child| {
                valid_id(&child.parent_call_id)
                    && valid_id(&child.child_session_id)
                    && valid_id(&child.child_output_id)
                    && valid_id(&child.executor_session_id)
                    && valid_id(&child.child_id)
                    && matches!(
                        child.orchestration_status.as_str(),
                        "queued" | "running" | "completed" | "failed" | "cancelled"
                    )
                    && matches!(
                        child.output_status.as_str(),
                        "running" | "done" | "failed" | "cancelled"
                    )
            })
            && self.records.len() <= 32
            && self.actions.len() <= 256
            && self
                .next_after
                .is_none_or(|next| next > after && self.records.iter().any(|r| r.sequence == next))
            && self.next_actions_after.is_none_or(|next| {
                next > after_actions && self.actions.iter().any(|action| action.sequence == next)
            })
            && self.records.iter().all(|record| {
                valid_id(&record.event_id)
                    && valid_id(&record.call_id)
                    && (record.sequence > after
                        || (after == 0 && record.sequence == 0 && record.kind == "legacy_proposal"))
                    && matches!(
                        record.kind.as_str(),
                        "proposal"
                            | "observed"
                            | "delivery"
                            | "deferred"
                            | "legacy_proposal"
                            | "commentary"
                    )
                    && record.tool_name.len() <= 64
                    && !record.tool_name.is_empty()
                    && record.recorded_at.len() <= 64
                    && !record.payload.summary.is_empty()
                    && record.payload.summary.chars().count() <= 300
                    && record.payload.details.len() <= 32 * 1024
                    && (!record.payload.truncated
                        || (record.payload.original_bytes > 32 * 1024
                            && record.payload.details.contains("Work preview omitted")))
            })
            && self.actions.iter().all(|action| {
                matches!(
                    action.tool_name.as_str(),
                    "run_command" | "replace_file_content"
                ) && action.sequence > after_actions
                    && valid_id(&action.call_id)
                    && valid_id(&action.action_id)
                    && valid_id(&action.executor_session_id)
                    && (action.claimed_at.is_none() || action.approved == Some(true))
            })
    }
}
