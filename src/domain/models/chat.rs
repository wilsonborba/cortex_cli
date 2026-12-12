//! Cortex-native chat data. Conversation text has no Debug formatter.

use serde::Deserialize;
use serde_json::Value;
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatFailure {
    Connection,
    HttpStatus(u16),
    ProgressRetry { status: u16, retry_after_ms: u64 },
    Unauthorized,
    InvalidResponse,
    IncompleteStream,
    Rejected(Option<u16>),
    InvalidInput,
    SourceUnavailable,
    PartialNoteContextNonInteractive,
    NoteHasNoTypedText,
    RunningOutput,
    AgentProtocolUnavailable,
    ExecutionOutcomeUncertain,
    ChatDeleted,
    ProviderKeyUnavailable,
    CommandAssessmentPending,
    ProviderProtocolUnavailable,
}

impl fmt::Display for ChatFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ProviderProtocolUnavailable => f.write_str("This Cortex backend does not support the selected OpenRouter workflow. Update the backend before retrying; no local action was dispatched."),
            Self::CommandAssessmentPending => f.write_str("Command assessment is still running. Nothing has been dispatched; wait for its outcome or cancel."),
            Self::ProviderKeyUnavailable => f.write_str("OpenRouter key could not be read. Unlock the OS keyring or use /connect openrouter on this device. The selected model was not changed."),
            Self::ExecutionOutcomeUncertain => f.write_str("A previous or unconfirmed executor may own this operation. This CLI will not run it again or report that it did not run. Waiting for its result; Ctrl+C can stop the output."),
            Self::AgentProtocolUnavailable => f.write_str("This Cortex backend does not support the required agent protocol. No local tools will run; update the backend before retrying."),
            Self::ProgressRetry{status,retry_after_ms} => write!(f,"Tool progress temporarily unavailable (HTTP {status}); retry after {} within the existing lease.",crate::core::duration::milliseconds(*retry_after_ms)),
            Self::HttpStatus(status) => write!(f,"Cortex returned HTTP {status}. The service may be restarting; existing actions will not be repeated."),
            Self::Connection => f.write_str("Cannot contact Cortex. Check your connection."),
            Self::Unauthorized => {
                f.write_str("Asodya refused this request. Sign in or check your account access.")
            }
            Self::InvalidResponse => f.write_str("Cortex returned an invalid response."),
            Self::IncompleteStream => {
                f.write_str("The connection ended before the output completed.")
            }
            Self::Rejected(Some(1070)) => f.write_str("OpenRouter refused provider credentials or model access. Check model access or replace the device key with /connect openrouter."),
            Self::Rejected(Some(1071)) => f.write_str("OpenRouter reports insufficient credits for this request. Check the provider account balance or select another available model."),
            Self::Rejected(Some(1072)) => f.write_str("OpenRouter rate limited this request. Retry later."),
            Self::Rejected(Some(1073)) => f.write_str("OpenRouter is temporarily unavailable. Retry later."),
            Self::Rejected(Some(1074)) => f.write_str("OpenRouter returned an incomplete or invalid response. Completed local actions remain in the work history; inspect them before retrying."),
            Self::Rejected(Some(1076)) => f.write_str("The provider reached its output limit. The partial answer is incomplete, and any tool request in that response was not executed. Completed earlier actions remain in the work history."),
            Self::Rejected(Some(1201)) => f.write_str("The selected model's context budget cannot fit this request and its required context. Reduce the request or context before retrying."),
            Self::Rejected(Some(1075)) => f.write_str("The selected OpenRouter model is unavailable or does not support this request. Run /model openrouter to inspect current capabilities."),
            Self::Rejected(Some(1014)) => f.write_str("Input was blocked by Cortex security policy (error 1014)."),
            Self::Rejected(Some(1062)) => f.write_str("The active tool stopped reporting progress (error 1062). Its execution outcome is unconfirmed; inspect the work history before retrying."),
            Self::Rejected(Some(1069)) => f.write_str("The model repeated actions without new progress (error 1069). Repeated actions were blocked; inspect the work history before choosing another approach."),
            Self::Rejected(Some(1061)) => f.write_str("The tool turn reached its execution deadline (error 1061). Inspect the work history for completed or interrupted actions before retrying."),
            Self::Rejected(Some(number)) => {
                write!(f, "Cortex could not complete the request (error {number}).")
            }
            Self::Rejected(None) => f.write_str("Cortex could not complete the request."),
            Self::InvalidInput => f.write_str("Enter a prompt or a valid conversation identifier."),
            Self::SourceUnavailable => {
                f.write_str("Annotations note context is unavailable until its gateway route is ready.")
            }
            Self::PartialNoteContextNonInteractive => f.write_str(
                "No chat or context upload request was sent. The selected note has omitted non-text blocks; review the typed-text-only summary in an interactive chat.",
            ),
            Self::NoteHasNoTypedText => f.write_str(
                "The selected note has no usable typed text. Its content cannot be attached as chat context.",
            ),
            Self::RunningOutput => f.write_str(
                "This conversation has a running output. Resume without a new prompt, or wait for it to finish.",
            ),
            Self::ChatDeleted => f.write_str("This conversation was deleted."),
        }
    }
}

#[derive(Clone, Default, Deserialize)]
pub struct ChatSummary {
    pub session_id: String,
    pub app_id: String,
    #[serde(default)]
    pub chat_origin: String,
    pub title: String,
    pub updated_at: String,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub effort_override: Option<String>,
    #[serde(default)]
    pub memory_scope_override: Option<String>,
    #[serde(default)]
    pub thinking_override: Option<bool>,
    #[serde(default)]
    pub needs_web_override: Option<bool>,
    #[serde(default)]
    pub web_mode_override: Option<String>,
}

#[derive(Deserialize)]
pub struct ChatInput {
    pub input_id: String,
    pub text: String,
}

#[derive(Clone, Deserialize)]
pub struct ChatOutput {
    pub output_id: String,
    pub input_id: String,
    pub status: String,
    pub text: String,
    #[serde(default)]
    pub run: Option<ChatRunMetadata>,
}

#[derive(Clone, Deserialize)]
pub struct ChatRunMetadata {
    #[serde(default)]
    pub stages: Vec<ChatRunStage>,
    #[serde(default)]
    pub error_number: Option<u16>,
    #[serde(default)]
    pub provider_cost: Option<ChatProviderCost>,
    pub total_ms: u64,
    #[serde(default)]
    pub tokens: Option<ChatRunTokens>,
}

#[derive(Clone, Deserialize)]
pub struct ChatRunStage {
    pub name: String,
    pub status: String,
    pub time_ms: u64,
}

#[derive(Clone, Deserialize)]
pub struct ChatProviderCost {
    pub usd: Option<String>,
    pub complete: bool,
}

#[derive(Clone, Deserialize)]
pub struct ChatRunTokens {
    pub input: u64,
    pub output: u64,
    pub total: u64,
}

#[derive(Deserialize)]
pub struct ChatAttachment {
    pub file_id: String,
    pub name: Option<String>,
    pub content_type: Option<String>,
    pub size_bytes: Option<u64>,
}

#[derive(Deserialize)]
pub struct ChatPage {
    #[serde(default)]
    pub input_origins: std::collections::HashMap<String, String>,
    #[serde(default)]
    pub input_attachments: std::collections::HashMap<String, Vec<ChatAttachment>>,
    pub chat: ChatSummary,
    pub inputs: Vec<ChatInput>,
    pub outputs: Vec<ChatOutput>,
}

pub struct StreamEvent {
    pub id: Option<u64>,
    pub name: String,
    pub message: String,
    pub data: Value,
}

impl StreamEvent {
    pub fn from_payload(
        id: Option<u64>,
        name: String,
        payload: &[u8],
    ) -> Result<Self, ChatFailure> {
        let value: Value =
            serde_json::from_slice(payload).map_err(|_| ChatFailure::InvalidResponse)?;
        let object = value.as_object().ok_or(ChatFailure::InvalidResponse)?;
        if object.len() != 2 || !value["data"].is_object() {
            return Err(ChatFailure::InvalidResponse);
        }
        let message = value["message"]
            .as_str()
            .ok_or(ChatFailure::InvalidResponse)?
            .to_owned();
        Ok(Self {
            id,
            name,
            message,
            data: value["data"].clone(),
        })
    }
}

/// Permanent Hippocampus resources use canonical hex32 identities; temporary
/// Cortex uploads use hyphenated UUIDs. Chat/output/session identities keep
/// their separate, stricter UUID validation.
pub fn valid_file_id(value: &str) -> bool {
    valid_id(value) || (value.len()==32 && value.bytes().all(|byte|byte.is_ascii_hexdigit()))
}

pub fn valid_id(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| {
            if [8, 13, 18, 23].contains(&index) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}
