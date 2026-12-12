//! Authenticated Cortex routes through the gateway. No backend identity headers.

use reqwest::{
    blocking::{Client, RequestBuilder, Response, multipart},
    redirect::Policy,
};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    io::Read,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

use crate::domain::{
    models::{
        chat::{ChatFailure, ChatPage, ChatSummary, valid_file_id, valid_id},
        native_auth::Session,
        remote_control::{RemoteEvent, RemoteEventKind, RemoteSession},
        tools::{MAX_TOOL_RESULT_BYTES, OutputActionReceipt, ToolRequest, ToolResult},
    },
    services::chat::{AgentOptions, ChatApi, ContextRequiredReceipt, ToolProgressReceipt},
};

fn progress_retry_after_ms(value: Option<&reqwest::header::HeaderValue>) -> u64 {
    let Some(value) = value.and_then(|v| v.to_str().ok()) else {
        return 0;
    };
    if let Ok(seconds) = value.trim().parse::<u64>() {
        return seconds.saturating_mul(1000);
    }
    chrono::DateTime::parse_from_rfc2822(value)
        .ok()
        .map(|date| {
            (date.with_timezone(&chrono::Utc) - chrono::Utc::now())
                .num_milliseconds()
                .max(0) as u64
        })
        .unwrap_or(0)
}

fn openrouter_headers(
    request: RequestBuilder,
    model: &str,
    key: &str,
) -> Result<RequestBuilder, ChatFailure> {
    if model.is_empty()
        || model.len() > 200
        || !model
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"/._:+-".contains(&byte))
    {
        return Err(ChatFailure::InvalidInput);
    }
    if key.is_empty() || key.len() > 512 || !key.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(ChatFailure::ProviderKeyUnavailable);
    }
    let mut header = reqwest::header::HeaderValue::from_str(key)
        .map_err(|_| ChatFailure::ProviderKeyUnavailable)?;
    header.set_sensitive(true);
    Ok(request
        .header("x-cortex-provider", "openrouter")
        .header("x-cortex-provider-model", model)
        .header("x-cortex-provider-key", header))
}

struct AgentRequest {
    tools: bool,
    workspace_context_file_id: Option<String>,
    options: AgentOptions,
}

impl Default for AgentRequest {
    fn default() -> Self {
        Self {
            tools: true,
            workspace_context_file_id: None,
            options: AgentOptions::default(),
        }
    }
}

#[derive(Clone)]
pub struct CortexClient {
    client: Client,
    base: String,
    session: Arc<Session>,
    default_model: Option<String>,
}

impl CortexClient {
    pub fn new(session: Arc<Session>) -> Result<Self, ChatFailure> {
        Self::with_base(
            &format!(
                "{}{}",
                crate::core::settings::GATEWAY_URL,
                crate::core::settings::CORTEX_API_PATH
            ),
            session,
        )
    }

    #[cfg(test)]
    pub(crate) fn local_staging_qa() -> Result<Self, ChatFailure> {
        let mut client = Self::with_base(
            "http://127.0.0.1:18003",
            Arc::new(Session {
                session_id: "staging-session".into(),
                csrf_token: "staging-csrf".into(),
            }),
        )?;
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            "x-uuid",
            reqwest::header::HeaderValue::from_static("cortex-staging-qa"),
        );
        client.client = Client::builder()
            .default_headers(headers)
            .redirect(Policy::none())
            .connect_timeout(Duration::from_secs(20))
            .timeout(Duration::from_secs(900))
            .build()
            .map_err(|_| ChatFailure::Connection)?;
        Ok(client)
    }

    pub(crate) fn with_base(base: &str, session: Arc<Session>) -> Result<Self, ChatFailure> {
        if !session.is_valid() {
            return Err(ChatFailure::Unauthorized);
        }
        let client = Client::builder()
            .redirect(Policy::none())
            .connect_timeout(Duration::from_secs(20))
            .timeout(Duration::from_secs(900))
            .build()
            .map_err(|_| ChatFailure::Connection)?;
        Ok(Self {
            client,
            base: base.trim_end_matches('/').to_owned(),
            session,
            default_model: None,
        })
    }

    pub fn with_openrouter_model(mut self, model: &str) -> Result<Self, ChatFailure> {
        if model.is_empty()
            || model.len() > 200
            || !model
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"/._:+-".contains(&byte))
        {
            return Err(ChatFailure::InvalidInput);
        }
        self.default_model = Some(format!("openrouter:{model}"));
        Ok(self)
    }

    fn authenticated(&self, request: RequestBuilder, mutation: bool) -> RequestBuilder {
        let request = request.header(
            "Cookie",
            format!(
                "sid={}; csrf={}",
                self.session.session_id, self.session.csrf_token
            ),
        );
        if mutation {
            request.header("X-CSRF-Token", &self.session.csrf_token)
        } else {
            request
        }
    }

    fn checked(response: Response) -> Result<Response, ChatFailure> {
        if response.status().is_success() {
            return Ok(response);
        }
        let status = response.status().as_u16();
        if matches!(status, 401 | 403) {
            return Err(ChatFailure::Unauthorized);
        }
        let value = Self::json(response).ok();
        let number = value
            .as_ref()
            .and_then(|v| v["data"]["error_number"].as_u64())
            .and_then(|v| u16::try_from(v).ok());
        if status == 404 && number.is_none() {
            return Err(ChatFailure::ChatDeleted);
        }
        Err(number.map_or(ChatFailure::HttpStatus(status), |number| {
            ChatFailure::Rejected(Some(number))
        }))
    }

    fn json(response: Response) -> Result<Value, ChatFailure> {
        let mut body = Vec::new();
        response
            .take(4 * 1024 * 1024 + 1)
            .read_to_end(&mut body)
            .map_err(|_| ChatFailure::Connection)?;
        if body.len() > 4 * 1024 * 1024 {
            return Err(ChatFailure::InvalidResponse);
        }
        serde_json::from_slice(&body).map_err(|_| ChatFailure::InvalidResponse)
    }

    fn patch_output_state(
        &self,
        chat: &str,
        output: &str,
        payload: &Value,
    ) -> Result<(), ChatFailure> {
        if !valid_id(chat) || !valid_id(output) {
            return Err(ChatFailure::InvalidInput);
        }
        let request = self
            .client
            .patch(format!("{}/chats/{chat}/outputs/{output}", self.base))
            .timeout(Duration::from_secs(20))
            .json(payload);
        let response = self
            .authenticated(request, true)
            .send()
            .map_err(|_| ChatFailure::Connection)?;
        Self::checked(response).map(|_| ())
    }

    fn get(&self, path: &str) -> Result<Value, ChatFailure> {
        let response = self
            .authenticated(
                self.client
                    .get(format!("{}{path}", self.base))
                    .timeout(Duration::from_secs(20)),
                false,
            )
            .send()
            .map_err(|_| ChatFailure::Connection)?;
        Self::json(Self::checked(response)?)
    }

    pub fn model_catalog(&self) -> Result<Value, ChatFailure> {
        let value = self.get("/models")?;
        let data = value
            .get("data")
            .and_then(Value::as_object)
            .ok_or(ChatFailure::InvalidResponse)?;
        let models = data
            .get("models")
            .and_then(Value::as_array)
            .ok_or(ChatFailure::InvalidResponse)?;
        let default_id = data
            .get("default_model_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or(ChatFailure::InvalidResponse)?;
        let mut ids = std::collections::HashSet::new();
        if models.iter().any(|model| {
            let id = model.get("id").and_then(Value::as_str);
            let name = model.get("name").and_then(Value::as_str);
            id.is_none_or(str::is_empty)
                || name.is_none_or(str::is_empty)
                || id.is_some_and(|id| !ids.insert(id))
        }) || !ids.contains(default_id)
        {
            return Err(ChatFailure::InvalidResponse);
        }
        Ok(value)
    }

    pub fn telemetry_data(&self, route: &str) -> Result<Value, ChatFailure> {
        if !matches!(
            route,
            "/telemetry/usage" | "/telemetry/stats" | "/telemetry/timing"
        ) {
            return Err(ChatFailure::InvalidInput);
        }
        self.get(route)
    }

    fn output_action(response: Response) -> Result<OutputActionReceipt, ChatFailure> {
        let value = Self::json(Self::checked(response)?)?;
        serde_json::from_value(value["data"].clone()).map_err(|_| ChatFailure::InvalidResponse)
    }

    pub fn register_remote_session(&self) -> Result<RemoteSession, ChatFailure> {
        self.register_execution_session(true)
    }

    /// Atomically associate this CLI remote-control session with one owned CLI
    /// conversation. The expected ID is a compare-and-set guard supplied by the
    /// caller; `None` must be sent explicitly for the first binding.
    pub fn bind_remote_chat(
        &self,
        remote_session_id: &str,
        chat_session_id: &str,
        expected_chat_session_id: Option<&str>,
    ) -> Result<RemoteSession, ChatFailure> {
        if !valid_id(remote_session_id)
            || !valid_id(chat_session_id)
            || expected_chat_session_id.is_some_and(|id| !valid_id(id))
        {
            return Err(ChatFailure::InvalidInput);
        }
        let request = self
            .client
            .put(format!(
                "{}/remote/sessions/{remote_session_id}/chat",
                self.base
            ))
            .timeout(Duration::from_secs(20))
            .json(&json!({
                "chat_session_id": chat_session_id,
                "expected_chat_session_id": expected_chat_session_id
            }));
        let response = self
            .authenticated(request, true)
            .send()
            .map_err(|_| ChatFailure::Connection)?;
        let value = Self::json(Self::checked(response)?)?;
        let session: RemoteSession = serde_json::from_value(value["data"].clone())
            .map_err(|_| ChatFailure::InvalidResponse)?;
        if !valid_id(&session.session_id)
            || !session.session_id.eq_ignore_ascii_case(remote_session_id)
            || session.chat_session_id.as_deref() != Some(chat_session_id)
        {
            return Err(ChatFailure::InvalidResponse);
        }
        Ok(session)
    }

    pub fn register_local_session(&self) -> Result<RemoteSession, ChatFailure> {
        self.register_execution_session(false)
    }

    fn register_execution_session(
        &self,
        phone_control: bool,
    ) -> Result<RemoteSession, ChatFailure> {
        let workspace_path = std::env::current_dir()
            .ok()
            .map(|p| p.display().to_string())
            .map(|s| s.chars().take(512).collect::<String>())
            .filter(|s| !s.is_empty());
        let mut body = json!({
            "device_name": "Cortex CLI",
            "platform": std::env::consts::OS,
            "phone_control": phone_control
        });
        if let Some(workspace_path) = workspace_path {
            body["workspace_path"] = json!(workspace_path);
        }
        let request = self
            .client
            .post(format!("{}/remote/sessions", self.base))
            .json(&body);
        let response = self
            .authenticated(request, true)
            .send()
            .map_err(|_| ChatFailure::Connection)?;
        let value = Self::json(Self::checked(response)?)?;
        let remote: RemoteSession = serde_json::from_value(value["data"].clone())
            .map_err(|_| ChatFailure::InvalidResponse)?;
        if !valid_id(&remote.session_id) || (phone_control && !remote.online) {
            return Err(ChatFailure::InvalidResponse);
        }
        if !phone_control && remote.phone_control != Some(false) {
            let _ = self.unregister_remote_session(&remote.session_id);
            return Err(ChatFailure::AgentProtocolUnavailable);
        }
        Ok(remote)
    }

    pub fn heartbeat_session(&self, session: &str) -> Result<(), ChatFailure> {
        if !valid_id(session) {
            return Err(ChatFailure::InvalidInput);
        }
        let response = self
            .authenticated(
                self.client
                    .post(format!("{}/remote/sessions/{session}/heartbeat", self.base))
                    .timeout(Duration::from_secs(20)),
                true,
            )
            .send()
            .map_err(|_| ChatFailure::Connection)?;
        Self::checked(response).map(|_| ())
    }

    pub fn unregister_remote_session(&self, session: &str) -> Result<(), ChatFailure> {
        if !valid_id(session) {
            return Err(ChatFailure::InvalidInput);
        }
        let request = self
            .client
            .delete(format!("{}/remote/sessions/{session}", self.base))
            .timeout(Duration::from_secs(20));
        let response = self
            .authenticated(request, true)
            .send()
            .map_err(|_| ChatFailure::Connection)?;
        Self::checked(response).map(|_| ())
    }

    pub fn remote_commands(
        &self,
        session: &str,
        cursor: u64,
    ) -> Result<Box<dyn Read + Send>, ChatFailure> {
        if !valid_id(session) {
            return Err(ChatFailure::InvalidInput);
        }
        let request = self
            .client
            .get(format!(
                "{}/remote/sessions/{session}/commands?cursor={cursor}",
                self.base
            ))
            .header("Accept", "text/event-stream");
        let response = self
            .authenticated(request, false)
            .send()
            .map_err(|_| ChatFailure::Connection)?;
        let response = Self::checked(response)?;
        let kind = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        if kind != "text/event-stream" {
            return Err(ChatFailure::InvalidResponse);
        }
        Ok(Box::new(response))
    }

    pub fn post_remote_event(
        &self,
        session: &str,
        kind: RemoteEventKind,
        payload: Value,
        ack_command_id: Option<u64>,
    ) -> Result<RemoteEvent, ChatFailure> {
        if !valid_id(session) {
            return Err(ChatFailure::InvalidInput);
        }
        let request = self
            .client
            .post(format!("{}/remote/sessions/{session}/events", self.base))
            .timeout(Duration::from_secs(20))
            .json(&json!({
                "kind": kind,
                "payload": payload,
                "ack_command_id": ack_command_id
            }));
        let response = self
            .authenticated(request, true)
            .send()
            .map_err(|_| ChatFailure::Connection)?;
        let value = Self::json(Self::checked(response)?)?;
        serde_json::from_value(value["data"].clone()).map_err(|_| ChatFailure::InvalidResponse)
    }

    pub fn acknowledge_remote_command(
        &self,
        session: &str,
        command_id: u64,
        status: &str,
    ) -> Result<(), ChatFailure> {
        self.post_remote_event(
            session,
            RemoteEventKind::Progress,
            json!({ "status": status, "command_id": command_id }),
            Some(command_id),
        )
        .map(|_| ())
    }
}

impl CortexClient {
    fn upload_part(&self, part: multipart::Part, temporary: bool) -> Result<String, ChatFailure> {
        let form = multipart::Form::new()
            .text("app_id", "cortex")
            .text("temporary", if temporary { "true" } else { "false" })
            .part("file", part);
        let response = self
            .authenticated(
                self.client
                    .post(format!("{}/files", self.base))
                    // Extraction and transcription of a long file can take minutes.
                    .timeout(Duration::from_secs(600))
                    .multipart(form),
                true,
            )
            .send()
            .map_err(|_| ChatFailure::Connection)?;
        let response = Self::checked(response)?;
        if response.status().as_u16() != 201 {
            return Err(ChatFailure::InvalidResponse);
        }
        let value = Self::json(response)?;
        value["data"]["file_id"]
            .as_str()
            .filter(|id| if temporary {valid_id(id)} else {valid_file_id(id)})
            .map(str::to_owned)
            .ok_or(ChatFailure::InvalidResponse)
    }
    fn send_request(
        &self,
        chat: Option<&str>,
        text: &str,
        file_ids: &[String],
        agent: Option<AgentRequest>,
    ) -> Result<Box<dyn Read + Send>, ChatFailure> {
        if text.trim().is_empty() {
            return Err(ChatFailure::InvalidInput);
        }
        let mut input = json!({"text":text,"stream":true});
        let tools = agent.as_ref().is_some_and(|agent| agent.tools);
        // mapped-v3 is mapped-v2 plus the request_decision tool (Cortex 1.8).
        let protocol = if agent.as_ref().is_some_and(|agent| agent.options.decisions) {
            "mapped-v3"
        } else {
            "mapped-v2"
        };
        if let Some(agent) = agent.as_ref() {
            input["use_memory"] = json!(agent.options.use_memory);
            input["needs_web"] = json!(agent.options.needs_web);
            if agent.options.needs_web && agent.options.web_mode != "fast" {
                input["web_mode"] = json!(agent.options.web_mode);
            }
            if agent.options.thinking {
                input["thinking"] = json!(true);
            }
            if let Some(effort) = agent.options.effort.as_deref() {
                input["effort"] = json!(effort);
            }
            if let Some(memory_scope) = agent.options.memory_scope.as_deref() {
                input["memory_scope"] = json!(memory_scope);
            }
            if agent.options.use_memory
                && let Some(topic) = agent.options.memory_topic.as_deref()
            {
                input["memory_topic"] = json!(topic);
            }
        }
        if let Some(id) = agent
            .as_ref()
            .and_then(|a| a.workspace_context_file_id.as_deref())
        {
            if !valid_id(id) {
                return Err(ChatFailure::InvalidInput);
            }
            input["workspace_context_file_id"] = json!(id);
        }
        if !file_ids.is_empty() {
            input["file_ids"] = json!(file_ids);
        }
        if tools && let Some(runtime) = client_runtime() {
            input["client_runtime"] = runtime;
        }
        if tools
            && !execution_env_unsupported(&self.base)
            && let Some(env) = execution_environment_payload(agent.as_ref())
        {
            input["execution_environment"] = env;
        }
        let selected_model = agent
            .as_ref()
            .and_then(|agent| agent.options.model_id.as_deref())
            .or(self.default_model.as_deref());
        let external_model = selected_model.and_then(|model| model.strip_prefix("openrouter:"));
        if external_model.is_some() {
            let catalog = <Self as ChatApi>::provider_model_catalog(self)?;
            if !catalog["data"]["models"].as_array().is_some_and(|models| {
                models
                    .iter()
                    .any(|entry| entry["id"].as_str() == selected_model)
            }) {
                return Err(ChatFailure::InvalidInput);
            }
        }
        if let Some(model) = selected_model.filter(|_| external_model.is_none()) {
            input["model_id"] = json!(model);
        }
        let (path, body) = match chat {
            Some(id) if valid_id(id) => (format!("/chats/{id}/inputs?chat_origin=cli"), input),
            Some(_) => return Err(ChatFailure::InvalidInput),
            None => {
                input["app_id"] = json!("cortex");
                input["chat_origin"] = json!("cli");
                ("/chats".into(), input)
            }
        };
        let response = match self.post_stream_request(&path, &body, tools, protocol, external_model) {
            Ok(response) => response,
            Err(ChatFailure::Rejected(Some(1003)) | ChatFailure::HttpStatus(400))
                if body.get("execution_environment").is_some() => {
                let mut fallback = body.clone();
                if let Some(obj) = fallback.as_object_mut() {
                    obj.remove("execution_environment");
                }
                let retried = self.post_stream_request(
                    &path,
                    &fallback,
                    tools,
                    protocol,
                    external_model,
                )?;
                mark_execution_env_unsupported(&self.base);
                retried
            }
            Err(err) => return Err(err),
        };
        if external_model.is_some()
            && response
                .headers()
                .get("x-cortex-provider-accepted")
                .and_then(|value| value.to_str().ok())
                != Some("openrouter")
        {
            return Err(ChatFailure::ProviderProtocolUnavailable);
        }
        if tools
            && response
                .headers()
                .get("x-cortex-tools-accepted")
                .and_then(|value| value.to_str().ok())
                != Some(protocol)
        {
            return Err(ChatFailure::AgentProtocolUnavailable);
        }
        let kind = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        if kind != "text/event-stream" {
            return Err(ChatFailure::InvalidResponse);
        }
        Ok(Box::new(response))
    }

    fn post_stream_request(
        &self,
        path: &str,
        body: &Value,
        tools: bool,
        protocol: &str,
        external_model: Option<&str>,
    ) -> Result<Response, ChatFailure> {
        let request = self
            .client
            .post(format!("{}{path}", self.base))
            .json(body)
            .header("Accept", "text/event-stream");
        let request = if tools {
            request.header("x-cortex-tools", protocol)
        } else {
            request
        };
        let request = if let Some(model) = external_model {
            let key = crate::dal::local::provider_key::read(
                crate::domain::models::provider::Provider::OpenRouter,
            )
            .map_err(|_| ChatFailure::ProviderKeyUnavailable)?
            .ok_or(ChatFailure::ProviderKeyUnavailable)?;
            openrouter_headers(request, model, key.as_str())?
        } else {
            request
        };
        let response = self
            .authenticated(request, true)
            .send()
            .map_err(|_| ChatFailure::Connection)?;
        Self::checked(response)
    }
}

fn unsupported_exec_env_bases() -> &'static Mutex<HashSet<String>> {
    static BASES: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    BASES.get_or_init(|| Mutex::new(HashSet::new()))
}

fn execution_env_unsupported(base: &str) -> bool {
    unsupported_exec_env_bases()
        .lock()
        .is_ok_and(|bases| bases.contains(base))
}

fn mark_execution_env_unsupported(base: &str) {
    if let Ok(mut bases) = unsupported_exec_env_bases().lock() {
        bases.insert(base.to_owned());
    }
}

impl CortexClient {
    fn checked_child_detail(
        value: Value,
        child_id: &str,
    ) -> Result<crate::domain::services::chat::BoundChildDetail, ChatFailure> {
        let detail: crate::domain::services::chat::BoundChildDetail =
            serde_json::from_value(value["data"].clone())
                .map_err(|_| ChatFailure::InvalidResponse)?;
        let valid_optional_id = |id: &Option<String>| id.as_deref().is_none_or(valid_id);
        if detail.child_id != child_id
            || !matches!(
                detail.status.as_str(),
                "queued" | "running" | "completed" | "failed" | "cancelled"
            )
            || !valid_optional_id(&detail.parent_chat_session_id)
            || !valid_optional_id(&detail.parent_output_id)
            || !valid_optional_id(&detail.parent_call_id)
            || !valid_optional_id(&detail.child_chat_session_id)
            || !valid_optional_id(&detail.child_output_id)
            || detail.child_chat_session_id.is_some() != detail.child_output_id.is_some()
        {
            return Err(ChatFailure::InvalidResponse);
        }
        Ok(detail)
    }
}

impl ChatApi for CortexClient {
    fn clone_for_progress(&self) -> Option<Arc<dyn ChatApi>> {
        Some(Arc::new(self.clone()))
    }

    fn upload_temporary_text(&self, name: &str, text: &str) -> Result<String, ChatFailure> {
        if name.is_empty() || name.len() > 128 || text.is_empty() || text.len() > 512 * 1024 {
            return Err(ChatFailure::InvalidInput);
        }
        let part = multipart::Part::text(text.to_owned())
            .file_name(name.to_owned())
            .mime_str("text/plain; charset=utf-8")
            .map_err(|_| ChatFailure::InvalidInput)?;
        self.upload_part(part, true)
    }

    fn upload_attachment(
        &self,
        name: &str,
        mime: &str,
        bytes: Vec<u8>,
    ) -> Result<String, ChatFailure> {
        let part = multipart::Part::bytes(bytes)
            .file_name(name.to_owned())
            .mime_str(mime)
            .map_err(|_| ChatFailure::InvalidInput)?;
        self.upload_part(part, false)
    }
    fn send(&self, chat: Option<&str>, text: &str) -> Result<Box<dyn Read + Send>, ChatFailure> {
        self.send_with_files(chat, text, &[])
    }

    fn send_with_files(
        &self,
        chat: Option<&str>,
        text: &str,
        file_ids: &[String],
    ) -> Result<Box<dyn Read + Send>, ChatFailure> {
        self.send_request(chat, text, file_ids, None)
    }

    fn send_tools_with_files(
        &self,
        chat: Option<&str>,
        text: &str,
        file_ids: &[String],
    ) -> Result<Box<dyn Read + Send>, ChatFailure> {
        self.send_request(chat, text, file_ids, Some(AgentRequest::default()))
    }

    fn send_agent_with_files(
        &self,
        chat: Option<&str>,
        text: &str,
        file_ids: &[String],
        workspace_context_file_id: Option<&str>,
        needs_web: bool,
    ) -> Result<Box<dyn Read + Send>, ChatFailure> {
        self.send_request(
            chat,
            text,
            file_ids,
            Some(AgentRequest {
                tools: true,
                workspace_context_file_id: workspace_context_file_id.map(str::to_owned),
                options: AgentOptions {
                    needs_web,
                    ..AgentOptions::default()
                },
            }),
        )
    }

    fn send_agent_with_options(
        &self,
        chat: Option<&str>,
        text: &str,
        file_ids: &[String],
        workspace_context_file_id: Option<&str>,
        options: &AgentOptions,
    ) -> Result<Box<dyn Read + Send>, ChatFailure> {
        self.send_request(
            chat,
            text,
            file_ids,
            Some(AgentRequest {
                tools: true,
                workspace_context_file_id: workspace_context_file_id.map(str::to_owned),
                options: options.clone(),
            }),
        )
    }

    fn send_background(
        &self,
        text: &str,
        options: &AgentOptions,
    ) -> Result<Box<dyn Read + Send>, ChatFailure> {
        self.send_request(
            None,
            text,
            &[],
            Some(AgentRequest {
                tools: false,
                workspace_context_file_id: None,
                options: options.clone(),
            }),
        )
    }

    fn submit_tool_result(
        &self,
        chat: &str,
        output: &str,
        result: &ToolResult,
    ) -> Result<(), ChatFailure> {
        if !valid_id(chat)
            || !valid_id(output)
            || !valid_id(&result.call_id)
            || result.output.len() > MAX_TOOL_RESULT_BYTES
        {
            return Err(ChatFailure::InvalidInput);
        }
        let response = self
            .authenticated(
                self.client
                    .post(format!(
                        "{}/chats/{chat}/outputs/{output}/tool-results",
                        self.base
                    ))
                    .timeout(Duration::from_secs(20))
                    .json(&json!({
                        "call_id": result.call_id,
                        "name": result.name.as_str(),
                        "result": {"output": result.output}
                    })),
                true,
            )
            .send()
            .map_err(|_| ChatFailure::Connection)?;
        let value = Self::json(Self::checked(response)?)?;
        if value["data"]["session_id"] != chat
            || value["data"]["output_id"] != output
            || value["data"]["call_id"] != result.call_id
        {
            return Err(ChatFailure::InvalidResponse);
        }
        Ok(())
    }

    fn report_tool_progress(
        &self,
        chat: &str,
        output: &str,
        request: &ToolRequest,
    ) -> Result<ToolProgressReceipt, ChatFailure> {
        if !valid_id(chat) || !valid_id(output) || !valid_id(&request.call_id) {
            return Err(ChatFailure::InvalidInput);
        }
        let response = self
            .authenticated(
                self.client
                    .post(format!(
                        "{}/chats/{chat}/outputs/{output}/tool-progress",
                        self.base
                    ))
                    .timeout(Duration::from_secs(5))
                    .json(&json!({"call_id":request.call_id,"name":request.name.as_str()})),
                true,
            )
            .send()
            .map_err(|_| ChatFailure::Connection)?;
        if [429, 502, 503, 504].contains(&response.status().as_u16()) {
            return Err(ChatFailure::ProgressRetry {
                status: response.status().as_u16(),
                retry_after_ms: progress_retry_after_ms(
                    response.headers().get(reqwest::header::RETRY_AFTER),
                ),
            });
        }
        let value = Self::json(Self::checked(response)?)?;
        let receipt: ToolProgressReceipt = serde_json::from_value(value["data"].clone())
            .map_err(|_| ChatFailure::InvalidResponse)?;
        if receipt.protocol_version != 1
            || receipt.session_id != chat
            || receipt.output_id != output
            || receipt.call_id != request.call_id
            || receipt.name != request.name.as_str()
            || !matches!(
                receipt.state.as_str(),
                "awaiting_approval" | "awaiting_decision" | "awaiting_delegation" | "running"
            )
            || receipt.remaining_ms == 0
        {
            return Err(ChatFailure::InvalidResponse);
        }
        Ok(receipt)
    }

    fn require_workspace_context(
        &self,
        chat: &str,
        output: &str,
        request: &ToolRequest,
        workspace_context_file_id: &str,
    ) -> Result<ContextRequiredReceipt, ChatFailure> {
        if !valid_id(chat)
            || !valid_id(output)
            || !valid_id(&request.call_id)
            || !valid_id(workspace_context_file_id)
        {
            return Err(ChatFailure::InvalidInput);
        }
        let action_digest = request.action_digest();
        let response = self
            .authenticated(
                self.client
                    .post(format!(
                        "{}/chats/{chat}/outputs/{output}/tool-results",
                        self.base
                    ))
                    .timeout(Duration::from_secs(20))
                    .json(&json!({
                        "call_id": request.call_id,
                        "name": request.name.as_str(),
                        "result": {"context_required": {
                            "workspace_context_file_id": workspace_context_file_id,
                            "action_digest": action_digest
                        }}
                    })),
                true,
            )
            .send()
            .map_err(|_| ChatFailure::Connection)?;
        if response.status().as_u16() != 202 {
            return Err(Self::checked(response)
                .err()
                .unwrap_or(ChatFailure::InvalidResponse));
        }
        let value = Self::json(Self::checked(response)?)?;
        let receipt: ContextRequiredReceipt = serde_json::from_value(value["data"].clone())
            .map_err(|_| ChatFailure::InvalidResponse)?;
        if receipt.protocol_version != 1
            || receipt.session_id != chat
            || receipt.output_id != output
            || receipt.call_id != request.call_id
            || receipt.name != request.name.as_str()
            || receipt.disposition != "context_required"
            || receipt.action_digest != action_digest
            || !valid_sha256(&receipt.context_digest)
        {
            return Err(ChatFailure::InvalidResponse);
        }
        Ok(receipt)
    }

    fn register_bound_child(
        &self,
        remote_session: &str,
        chat: &str,
        output: &str,
        call_id: &str,
    ) -> Result<String, ChatFailure> {
        if !valid_id(remote_session) || !valid_id(chat) || !valid_id(output) || !valid_id(call_id) {
            return Err(ChatFailure::InvalidInput);
        }
        let response = self
            .authenticated(
                self.client
                    .post(format!(
                        "{}/remote/sessions/{remote_session}/outputs/{chat}/{output}/children",
                        self.base
                    ))
                    .timeout(Duration::from_secs(20))
                    .json(&json!({"call_id":call_id})),
                true,
            )
            .send()
            .map_err(|_| ChatFailure::Connection)?;
        let value = Self::json(Self::checked(response)?)?;
        let data = &value["data"];
        let child_id = data["child_id"]
            .as_str()
            .filter(|id| valid_id(id))
            .ok_or(ChatFailure::InvalidResponse)?;
        if data["parent_call_id"] != call_id
            || !matches!(
                data["status"].as_str(),
                Some("queued" | "running" | "completed" | "failed" | "cancelled")
            )
        {
            return Err(ChatFailure::InvalidResponse);
        }
        Ok(child_id.to_owned())
    }

    fn bound_child_events(
        &self,
        remote_session: &str,
        child_id: &str,
        after: u64,
    ) -> Result<Box<dyn Read + Send>, ChatFailure> {
        if !valid_id(remote_session) || !valid_id(child_id) {
            return Err(ChatFailure::InvalidInput);
        }
        let response = self
            .authenticated(
                self.client.get(format!(
                    "{}/remote/sessions/{remote_session}/children/{child_id}/events?after={after}",
                    self.base
                )),
                false,
            )
            .send()
            .map_err(|_| ChatFailure::Connection)?;
        let response = Self::checked(response)?;
        if !response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|kind| kind.to_str().ok())
            .is_some_and(|kind| kind.to_ascii_lowercase().starts_with("text/event-stream"))
        {
            return Err(ChatFailure::InvalidResponse);
        }
        Ok(Box::new(response))
    }

    fn bound_child_detail(
        &self,
        remote_session: &str,
        child_id: &str,
    ) -> Result<crate::domain::services::chat::BoundChildDetail, ChatFailure> {
        if !valid_id(remote_session) || !valid_id(child_id) {
            return Err(ChatFailure::InvalidInput);
        }
        let value = self.get(&format!(
            "/remote/sessions/{remote_session}/children/{child_id}"
        ))?;
        Self::checked_child_detail(value, child_id)
    }

    fn bound_child_detail_for_parent(
        &self,
        remote: &str,
        child: &str,
        chat: &str,
        output: &str,
    ) -> Result<crate::domain::services::chat::BoundChildDetail, ChatFailure> {
        if [remote, child, chat, output].iter().any(|id| !valid_id(id)) {
            return Err(ChatFailure::InvalidInput);
        }
        let value = self.get(&format!(
            "/remote/sessions/{remote}/outputs/{chat}/{output}/children/{child}"
        ))?;
        let detail = Self::checked_child_detail(value, child)?;
        if detail.parent_chat_session_id.as_deref() != Some(chat)
            || detail.parent_output_id.as_deref() != Some(output)
        {
            return Err(ChatFailure::InvalidResponse);
        }
        Ok(detail)
    }

    fn bound_child_events_for_parent(
        &self,
        remote: &str,
        child: &str,
        chat: &str,
        output: &str,
        after: u64,
    ) -> Result<Box<dyn Read + Send>, ChatFailure> {
        if [remote, child, chat, output].iter().any(|id| !valid_id(id)) {
            return Err(ChatFailure::InvalidInput);
        }
        let response = self.authenticated(self.client.get(format!("{}/remote/sessions/{remote}/outputs/{chat}/{output}/children/{child}/events?after={after}",self.base)).header("Accept","text/event-stream"),false).send().map_err(|_|ChatFailure::Connection)?;
        let response = Self::checked(response)?;
        if response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_none_or(|v| v.split(';').next() != Some("text/event-stream"))
        {
            return Err(ChatFailure::InvalidResponse);
        }
        Ok(Box::new(response))
    }

    fn assess_command(
        &self,
        remote: &str,
        chat: &str,
        output: &str,
        action: &str,
        request: &crate::domain::models::command_safety::Request,
    ) -> Result<crate::domain::models::command_safety::Assessment, ChatFailure> {
        if !valid_id(chat) || !valid_id(output) {
            return Err(ChatFailure::InvalidInput);
        }
        let mut payload = serde_json::to_value(request).map_err(|_| ChatFailure::InvalidInput)?;
        payload["task"]["human_messages"] = json!([]);
        let count = request.task.human_messages.len();
        let response = if !remote.is_empty() && !action.is_empty() {
            if !valid_id(remote) || !valid_id(action) {
                return Err(ChatFailure::InvalidInput);
            }
            let scoped = self
                .authenticated(
                    self.client
                        .post(format!(
                            "{}/remote/sessions/{remote}/outputs/{chat}/{output}/actions/{action}/assessment?human_message_count={count}",
                            self.base
                        ))
                        .timeout(Duration::from_secs(38))
                        .json(&payload),
                    true,
                )
                .send()
                .map_err(|_| ChatFailure::Connection)?;
            if matches!(scoped.status().as_u16(), 404 | 405) {
                self.authenticated(
                    self.client
                        .post(format!(
                            "{}/chats/{chat}/outputs/{output}/command-safety?human_message_count={count}",
                            self.base
                        ))
                        .timeout(Duration::from_secs(38))
                        .json(&payload),
                    true,
                )
                .send()
                .map_err(|_| ChatFailure::Connection)?
            } else {
                scoped
            }
        } else {
            self.authenticated(
                self.client
                    .post(format!(
                        "{}/chats/{chat}/outputs/{output}/command-safety?human_message_count={count}",
                        self.base
                    ))
                    .timeout(Duration::from_secs(38))
                    .json(&payload),
                true,
            )
            .send()
            .map_err(|_| ChatFailure::Connection)?
        };
        let response = Self::checked(response)?;
        if response.content_length().is_some_and(|n| n > 65536) {
            return Err(ChatFailure::InvalidResponse);
        }
        let value: Value = serde_json::from_reader(response.take(65537))
            .map_err(|_| ChatFailure::InvalidResponse)?;
        let assessment = serde_json::from_value(value["data"].clone())
            .map_err(|_| ChatFailure::InvalidResponse)?;
        Ok(assessment)
    }

    fn create_output_action(
        &self,
        remote_session: &str,
        chat: &str,
        output: &str,
        request: &ToolRequest,
    ) -> Result<OutputActionReceipt, ChatFailure> {
        if !valid_id(remote_session)
            || !valid_id(chat)
            || !valid_id(output)
            || !valid_id(&request.call_id)
        {
            return Err(ChatFailure::InvalidInput);
        }
        let response = self
            .authenticated(
                self.client
                    .post(format!(
                        "{}/remote/sessions/{remote_session}/outputs/{chat}/{output}/actions",
                        self.base
                    ))
                    .timeout(Duration::from_secs(20))
                    .json(&json!({"call_id":request.call_id})),
                true,
            )
            .send()
            .map_err(|_| ChatFailure::Connection)?;
        let action = Self::output_action(response)?;
        if !action.matches(request) || action.status != "pending" {
            return Err(ChatFailure::InvalidResponse);
        }
        Ok(action)
    }

    fn get_output_action(
        &self,
        remote_session: &str,
        chat: &str,
        output: &str,
        action_id: &str,
    ) -> Result<OutputActionReceipt, ChatFailure> {
        if !valid_id(remote_session) || !valid_id(chat) || !valid_id(output) || !valid_id(action_id)
        {
            return Err(ChatFailure::InvalidInput);
        }
        let value = self.get(&format!(
            "/remote/sessions/{remote_session}/outputs/{chat}/{output}/actions/{action_id}"
        ))?;
        serde_json::from_value(value["data"].clone()).map_err(|_| ChatFailure::InvalidResponse)
    }

    fn answer_output_action(
        &self,
        remote_session: &str,
        chat: &str,
        output: &str,
        action_id: &str,
        approved: bool,
    ) -> Result<OutputActionReceipt, ChatFailure> {
        if !valid_id(remote_session) || !valid_id(chat) || !valid_id(output) || !valid_id(action_id)
        {
            return Err(ChatFailure::InvalidInput);
        }
        let response = self
            .authenticated(
                self.client
                    .post(format!(
                        "{}/remote/sessions/{remote_session}/outputs/{chat}/{output}/actions/{action_id}/answer",
                        self.base
                    ))
                    .timeout(Duration::from_secs(20))
                    .json(&json!({"approved":approved})),
                true,
            )
            .send()
            .map_err(|_| ChatFailure::Connection)?;
        Self::output_action(response)
    }

    fn claim_output_action(
        &self,
        remote_session: &str,
        chat: &str,
        output: &str,
        action_id: &str,
        request: &ToolRequest,
    ) -> Result<OutputActionReceipt, ChatFailure> {
        if !valid_id(remote_session)
            || !valid_id(chat)
            || !valid_id(output)
            || !valid_id(action_id)
            || !valid_id(&request.call_id)
        {
            return Err(ChatFailure::InvalidInput);
        }
        let response = self
            .authenticated(
                self.client
                    .post(format!(
                        "{}/remote/sessions/{remote_session}/outputs/{chat}/{output}/actions/{action_id}/claim",
                        self.base
                    ))
                    .timeout(Duration::from_secs(20))
                    .json(&json!({
                        "call_id":request.call_id,
                        "action_digest":request.action_digest()
                    })),
                true,
            )
            .send()
            .map_err(|_| ChatFailure::Connection)?;
        let action = Self::output_action(response)?;
        if !action.matches(request) || action.status != "claimed" {
            return Err(ChatFailure::InvalidResponse);
        }
        Ok(action)
    }

    fn chats(&self) -> Result<Vec<ChatSummary>, ChatFailure> {
        let value = self.get("/chats?chat_origin=cli&top_level_only=true")?;
        let rows: Vec<ChatSummary> = serde_json::from_value(value["data"].clone())
            .map_err(|_| ChatFailure::InvalidResponse)?;
        if rows
            .iter()
            .any(|row| !valid_id(&row.session_id) || row.chat_origin != "cli")
        {
            return Err(ChatFailure::InvalidResponse);
        }
        Ok(rows)
    }

    fn history(&self, id: &str) -> Result<ChatPage, ChatFailure> {
        self.history_page(id, None, 20)
    }

    fn history_page(
        &self,
        id: &str,
        before: Option<&str>,
        limit: u32,
    ) -> Result<ChatPage, ChatFailure> {
        if !valid_id(id) || limit == 0 || before.is_some_and(|cursor| !valid_id(cursor)) {
            return Err(ChatFailure::InvalidInput);
        }
        let mut path = format!("/chats/{id}?limit={limit}&chat_origin=cli");
        if let Some(before) = before {
            path.push_str("&before=");
            path.push_str(before);
        }
        let value = self.get(&path)?;
        let page: ChatPage = serde_json::from_value(value["data"].clone())
            .map_err(|_| ChatFailure::InvalidResponse)?;
        if !page.chat.session_id.eq_ignore_ascii_case(id) || page.chat.chat_origin != "cli" {
            return Err(ChatFailure::InvalidResponse);
        }
        Ok(page)
    }

    fn model_catalog(&self) -> Result<Value, ChatFailure> {
        CortexClient::model_catalog(self)
    }
    fn provider_model_catalog(&self) -> Result<Value, ChatFailure> {
        let value = self.get("/models?provider=openrouter")?;
        if value["data"]["provider"].as_str() != Some("openrouter")
            || !value["data"]["models"].is_array()
        {
            return Err(ChatFailure::ProviderProtocolUnavailable);
        }
        Ok(value)
    }
    fn preferred_model(&self) -> Option<String> {
        self.default_model.clone()
    }

    fn telemetry_data(&self, route: &str) -> Result<Value, ChatFailure> {
        CortexClient::telemetry_data(self, route)
    }

    fn validate_provider_key(&self, key: &str) -> Result<(), ChatFailure> {
        let mut value = reqwest::header::HeaderValue::from_str(key)
            .map_err(|_| ChatFailure::ProviderKeyUnavailable)?;
        value.set_sensitive(true);
        let response = self
            .authenticated(
                self.client
                    .post(format!("{}/providers/openrouter/validate", self.base))
                    .header("x-cortex-provider-key", value)
                    .timeout(Duration::from_secs(12)),
                true,
            )
            .send()
            .map_err(|_| ChatFailure::Connection)?;
        let body = Self::json(Self::checked(response)?)?;
        if body["data"]["verified"] == true && body["data"]["model_started"] == false {
            Ok(())
        } else {
            Err(ChatFailure::InvalidResponse)
        }
    }

    fn account_settings(&self) -> Result<Value, ChatFailure> {
        self.get("/me/settings")
    }

    fn update_account_settings(&self, patch: &Value) -> Result<Value, ChatFailure> {
        let response = self
            .authenticated(
                self.client
                    .patch(format!("{}/me/settings", self.base))
                    .timeout(Duration::from_secs(20))
                    .json(patch),
                true,
            )
            .send()
            .map_err(|_| ChatFailure::Connection)?;
        Self::json(Self::checked(response)?)
    }

    fn update_chat_settings(&self, chat_id: &str, patch: &Value) -> Result<Value, ChatFailure> {
        if !valid_id(chat_id) {
            return Err(ChatFailure::InvalidInput);
        }
        let response = self
            .authenticated(
                self.client
                    .patch(format!("{}/chats/{chat_id}/settings", self.base))
                    .timeout(Duration::from_secs(20))
                    .json(patch),
                true,
            )
            .send()
            .map_err(|_| ChatFailure::Connection)?;
        Self::json(Self::checked(response)?)
    }

    fn open_user_events(&self) -> Result<Box<dyn Read + Send>, ChatFailure> {
        let response = self
            .authenticated(
                self.client
                    .get(format!("{}/me/events", self.base))
                    .header("Accept", "text/event-stream"),
                false,
            )
            .send()
            .map_err(|_| ChatFailure::Connection)?;
        let response = Self::checked(response)?;
        let kind = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            .unwrap_or("")
            .trim();
        if kind != "text/event-stream" {
            return Err(ChatFailure::InvalidResponse);
        }
        Ok(Box::new(response))
    }

    fn public_work(
        &self,
        chat: &str,
        output: &str,
        after: i64,
        after_actions: i64,
    ) -> Result<crate::domain::models::public_work::WorkPage, ChatFailure> {
        use crate::domain::models::public_work::WorkPage;
        if !valid_id(chat) || !valid_id(output) || after < 0 || after_actions < 0 {
            return Err(ChatFailure::InvalidInput);
        }
        let response = self.authenticated(self.client.get(format!(
            "{}/chats/{chat}/outputs/{output}/work?app_id=cortex&after={after}&after_actions={after_actions}&limit=32", self.base
        )).header("Accept", "application/json").timeout(Duration::from_secs(4)), false)
            .send().map_err(|_| ChatFailure::Connection)?;
        // A missing route on an older server is a view-only compatibility case.
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(ChatFailure::SourceUnavailable);
        }
        let response = Self::checked(response)?;
        let mut bytes = Vec::new();
        response
            .take(512 * 1024 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| ChatFailure::Connection)?;
        if bytes.len() > 512 * 1024 {
            return Err(ChatFailure::InvalidResponse);
        }
        let envelope: Value =
            serde_json::from_slice(&bytes).map_err(|_| ChatFailure::InvalidResponse)?;
        let page: WorkPage = serde_json::from_value(envelope["data"].clone())
            .map_err(|_| ChatFailure::InvalidResponse)?;
        if !page.valid(chat, output, after, after_actions) {
            return Err(ChatFailure::InvalidResponse);
        }
        Ok(page)
    }

    fn retained_work(
        &self,
        chat: &str,
        output: &str,
    ) -> Result<Vec<crate::domain::models::chat::StreamEvent>, ChatFailure> {
        if !valid_id(chat) || !valid_id(output) {
            return Err(ChatFailure::InvalidInput);
        }
        let response = self
            .authenticated(
                self.client
                    .get(format!(
                        "{}/chats/{chat}/outputs/{output}/events?after=0",
                        self.base
                    ))
                    .header("x-cortex-tools", "mapped-v2")
                    .header("Accept", "text/event-stream")
                    .timeout(Duration::from_secs(4)),
                false,
            )
            .send()
            .map_err(|_| ChatFailure::Connection)?;
        let mut response = Self::checked(response)?;
        let mut decoder = crate::dal::remote::sse::SseDecoder::default();
        let mut bytes = 0;
        let mut buffer = [0; 8192];
        let mut events = vec![];
        let mut high_water = None;
        loop {
            let count = response
                .read(&mut buffer)
                .map_err(|_| ChatFailure::Connection)?;
            if count == 0 {
                if events.is_empty() {
                    return Err(ChatFailure::IncompleteStream);
                }
                break;
            }
            bytes += count;
            if bytes > 512 * 1024 {
                break;
            }
            for event in decoder.feed(&buffer[..count])? {
                if event.name == "replay_boundary" {
                    if high_water.is_some()
                        || event.data["protocol_version"] != 1
                        || event.data["session_id"] != chat
                        || event.data["output_id"] != output
                    {
                        return Err(ChatFailure::InvalidResponse);
                    }
                    high_water = event.data["replay_through"].as_u64();
                    if high_water == Some(0) {
                        return Ok(events);
                    }
                    continue;
                }
                let at_boundary = event.id.zip(high_water).is_some_and(|(id, end)| id >= end);
                let terminal = matches!(event.name.as_str(), "done" | "error");
                if matches!(
                    event.name.as_str(),
                    "stage"
                        | "step"
                        | "tool_call"
                        | "tool_result_accepted"
                        | "tool_context_accepted"
                        | "done"
                        | "error"
                ) {
                    if events.len() >= 256 {
                        break;
                    }
                    events.push(event);
                }
                if at_boundary || terminal {
                    return Ok(events);
                }
            }
            if events.len() >= 256 {
                break;
            }
        }
        events.push(crate::domain::models::chat::StreamEvent {
            id: None,
            name: "work_history_limited".into(),
            message: "Retained work preview is incomplete.".into(),
            data: json!({}),
        });
        Ok(events)
    }

    fn reconnect(
        &self,
        chat: &str,
        output: &str,
        after: u64,
    ) -> Result<Box<dyn Read + Send>, ChatFailure> {
        if !valid_id(chat) || !valid_id(output) {
            return Err(ChatFailure::InvalidInput);
        }
        let response = self
            .authenticated(
                self.client.get(format!(
                    "{}/chats/{chat}/outputs/{output}/events?after={after}",
                    self.base
                )),
                false,
            )
            .send()
            .map_err(|_| ChatFailure::Connection)?;
        Ok(Box::new(Self::checked(response)?))
    }

    fn cancel(&self, chat: &str, output: &str) -> Result<(), ChatFailure> {
        self.patch_output_state(chat, output, &json!({"status": "cancelled"}))
    }

    fn patch_execution(&self, chat: &str, output: &str, paused: bool) -> Result<(), ChatFailure> {
        let execution = if paused { "paused" } else { "running" };
        self.patch_output_state(chat, output, &json!({"execution": execution}))
    }

    fn steer_output(
        &self,
        chat: &str,
        output: &str,
        text: &str,
        mode: &str,
    ) -> Result<(), ChatFailure> {
        if text.trim().is_empty()
            || !matches!(mode, "inject_next_step" | "replan_abort_pending")
        {
            return Err(ChatFailure::InvalidInput);
        }
        self.patch_output_state(
            chat,
            output,
            &json!({"steer": {"text": text, "mode": mode}}),
        )
    }

    fn reconnect_agent(
        &self,
        chat: &str,
        output: &str,
        after: u64,
    ) -> Result<Box<dyn Read + Send>, ChatFailure> {
        if !valid_id(chat) || !valid_id(output) {
            return Err(ChatFailure::InvalidInput);
        }
        let response = self
            .authenticated(
                self.client
                    .get(format!(
                        "{}/chats/{chat}/outputs/{output}/events?after={after}",
                        self.base
                    ))
                    .header("x-cortex-tools", "mapped-v2")
                    .header("Accept", "text/event-stream"),
                false,
            )
            .send()
            .map_err(|_| ChatFailure::Connection)?;
        let response = Self::checked(response)?;
        let kind = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            .unwrap_or("")
            .trim();
        if kind != "text/event-stream"
            || response
                .headers()
                .get("x-cortex-tools-accepted")
                .and_then(|v| v.to_str().ok())
                != Some("mapped-v2")
        {
            return Err(ChatFailure::AgentProtocolUnavailable);
        }
        Ok(Box::new(response))
    }
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// The computer that runs the tools of a turn: OS, working directory and home
/// directory. The API gives these facts to the model, so the model does not
/// guess a path such as /home/ubuntu (Cortex 1.6). The API refuses control
/// characters and paths longer than 512 bytes, so such a value is not sent.
fn execution_environment_payload(agent: Option<&AgentRequest>) -> Option<Value> {
    let usable = |path: &str| {
        !path.trim().is_empty() && path.len() <= 512 && !path.chars().any(char::is_control)
    };
    let cwd = std::env::current_dir().ok()?;
    let cwd_text = cwd.display().to_string();
    if !usable(&cwd_text) {
        return None;
    }
    let home = std::env::var_os("HOME")
        .map(|home| home.to_string_lossy().into_owned())
        .filter(|home| usable(home))
        .map(std::path::PathBuf::from);
    let executor_kind = agent.and_then(|a| a.options.executor_kind);
    let permissions_mode = agent.and_then(|a| a.options.permissions_mode);
    let env = crate::dal::local::system_profile::execution_environment(
        executor_kind,
        &cwd,
        home.as_deref(),
        permissions_mode,
    );
    serde_json::to_value(env).ok()
}

fn client_runtime() -> Option<Value> {
    let usable = |path: &str| {
        !path.trim().is_empty() && path.len() <= 512 && !path.chars().any(char::is_control)
    };
    let cwd = std::env::current_dir().ok()?.display().to_string();
    if !usable(&cwd) {
        return None;
    }
    let mut runtime = json!({"os": std::env::consts::OS, "cwd": cwd});
    if let Some(home) = std::env::var_os("HOME")
        .map(|home| home.to_string_lossy().into_owned())
        .filter(|home| usable(home))
    {
        runtime["home"] = json!(home);
    }
    runtime["system"] = crate::dal::local::system_profile::system_profile(
        std::path::Path::new(&cwd),
        runtime["home"].as_str().map(std::path::Path::new),
    );
    Some(runtime)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, net::TcpListener, thread};
    const CHAT: &str = "10000000-0000-4000-8000-000000000001";
    const OUTPUT: &str = "20000000-0000-4000-8000-000000000002";

    fn server(status: u16, kind: &str, body: String) -> (CortexClient, thread::JoinHandle<String>) {
        server_with_protocol(status, kind, body, true)
    }

    fn server_with_protocol(
        status: u16,
        kind: &str,
        body: String,
        agent_protocol: bool,
    ) -> (CortexClient, thread::JoinHandle<String>) {
        server_accepting(status, kind, body, agent_protocol.then_some(""))
    }

    /// `accepted` is the tool protocol the fixture accepts. An empty value
    /// echoes the requested protocol, as the API does.
    fn server_accepting(
        status: u16,
        kind: &str,
        body: String,
        accepted: Option<&'static str>,
    ) -> (CortexClient, thread::JoinHandle<String>) {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let kind = kind.to_owned();
        let worker = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut raw = Vec::new();
            let mut byte = [0];
            while !raw.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                raw.push(byte[0]);
                assert!(raw.len() < 65536);
            }
            let headers = String::from_utf8(raw.clone()).unwrap();
            let size = headers
                .lines()
                .find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            let mut payload = vec![0; size];
            stream.read_exact(&mut payload).unwrap();
            raw.extend(payload);
            let requested = headers
                .lines()
                .find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.eq_ignore_ascii_case("x-cortex-tools")
                        .then(|| value.trim().to_owned())
                })
                .unwrap_or_else(|| "mapped-v2".into());
            let negotiated = match accepted {
                Some("") => format!("x-cortex-tools-accepted: {requested}\r\n"),
                Some(protocol) => format!("x-cortex-tools-accepted: {protocol}\r\n"),
                None => String::new(),
            };
            write!(stream,"HTTP/1.1 {status} Fixture\r\nContent-Type: {kind}\r\n{negotiated}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
            String::from_utf8(raw).unwrap()
        });
        let client = CortexClient::with_base(
            &format!("http://{address}/apps/cortex/v1"),
            Arc::new(Session {
                session_id: "fixture-session".into(),
                csrf_token: "fixture-csrf".into(),
            }),
        )
        .unwrap();
        (client, worker)
    }

    #[test]
    fn new_and_next_inputs_match_the_real_gateway_contract() {
        for id in [None, Some(CHAT)] {
            let (client, worker) = server(200, "text/event-stream", String::new());
            drop(client.send(id, "สวัสดี").unwrap());
            let request = worker.join().unwrap();
            let (head, body) = request.split_once("\r\n\r\n").unwrap();
            let expected = id
                .map(|id| format!("/chats/{id}/inputs?chat_origin=cli"))
                .unwrap_or("/chats".into());
            assert!(head.starts_with(&format!("POST /apps/cortex/v1{expected} HTTP/1.1")));
            let lower = head.to_lowercase();
            assert!(lower.contains("cookie: sid=fixture-session; csrf=fixture-csrf"));
            assert!(lower.contains("x-csrf-token: fixture-csrf"));
            assert!(!lower.contains("x-uuid:"));
            let value: Value = serde_json::from_str(body).unwrap();
            assert_eq!(value["text"], "สวัสดี");
            assert_eq!(value["stream"], true);
            if id.is_none() {
                assert_eq!(value["app_id"], "cortex");
                assert_eq!(value["chat_origin"], "cli");
                assert_eq!(value.as_object().unwrap().len(), 4);
            } else {
                assert!(value.get("app_id").is_none());
                assert!(value.get("chat_origin").is_none());
                assert_eq!(value.as_object().unwrap().len(), 2);
            }
            assert!(value.get("session_id").is_none());
            assert!(value.get("user_id").is_none());
        }
    }

    #[test]
    fn cli_chat_list_and_resume_are_origin_scoped_and_validate_responses() {
        let chat = json!({
            "session_id":CHAT,
            "app_id":"cortex",
            "chat_origin":"cli",
            "title":"CLI conversation",
            "updated_at":"2026-12-05T00:00:00Z",
            "model_id":null
        });
        let body = json!({"message":"Chats retrieved","data":[chat.clone()]});
        let (client, worker) = server(200, "application/json", body.to_string());
        let rows = client.chats().unwrap();
        let request = worker.join().unwrap();
        assert!(
            request.starts_with(
                "GET /apps/cortex/v1/chats?chat_origin=cli&top_level_only=true HTTP/1.1"
            )
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].chat_origin, "cli");

        let wrong_origin = json!({
            "message":"Chats retrieved",
            "data":[{ "session_id":CHAT,"app_id":"cortex","chat_origin":"web","title":"Web","updated_at":"now","model_id":null }]
        });
        let (client, worker) = server(200, "application/json", wrong_origin.to_string());
        assert!(matches!(client.chats(), Err(ChatFailure::InvalidResponse)));
        let _ = worker.join().unwrap();

        let page = json!({
            "message":"Conversation retrieved",
            "data":{
                "chat":chat,
                "inputs":[],
                "outputs":[]
            }
        });
        let (client, worker) = server(200, "application/json", page.to_string());
        let page = client.history(CHAT).unwrap();
        let request = worker.join().unwrap();
        assert!(request.starts_with(&format!(
            "GET /apps/cortex/v1/chats/{CHAT}?limit=20&chat_origin=cli HTTP/1.1"
        )));
        assert_eq!(page.chat.chat_origin, "cli");

        let page = json!({
            "message":"Conversation retrieved",
            "data":{"chat":{
                "session_id":CHAT,"app_id":"cortex","chat_origin":"cli",
                "title":"CLI conversation","updated_at":"2026-12-05T00:00:00Z","model_id":null
            },"inputs":[],"outputs":[]}
        });
        let (client, worker) = server(200, "application/json", page.to_string());
        client.history_page(CHAT, Some(OUTPUT), 7).unwrap();
        let request = worker.join().unwrap();
        assert!(request.starts_with(&format!(
            "GET /apps/cortex/v1/chats/{CHAT}?limit=7&chat_origin=cli&before={OUTPUT} HTTP/1.1"
        )));

        let web_page = json!({
            "message":"Conversation retrieved",
            "data":{
                "chat":{ "session_id":CHAT,"app_id":"cortex","chat_origin":"web","title":"Web","updated_at":"now","model_id":null },
                "inputs":[],"outputs":[]
            }
        });
        let (client, worker) = server(200, "application/json", web_page.to_string());
        assert!(matches!(
            client.history(CHAT),
            Err(ChatFailure::InvalidResponse)
        ));
        let _ = worker.join().unwrap();
    }

    #[test]
    fn a_decision_turn_asks_for_mapped_v3_and_needs_it_accepted() {
        let options = AgentOptions {
            decisions: true,
            ..AgentOptions::default()
        };
        let (client, worker) = server(200, "text/event-stream", String::new());
        drop(
            client
                .send_agent_with_options(None, "inspect", &[], None, &options)
                .unwrap(),
        );
        let request = worker.join().unwrap();
        let head = request.split_once("\r\n\r\n").unwrap().0.to_lowercase();
        assert!(head.contains("x-cortex-tools: mapped-v3"), "{head}");
        assert!(!head.contains("mapped-v2"));

        // An API that does not know the decision tool must not run the turn
        // as if it did.
        let (client, worker) =
            server_accepting(200, "text/event-stream", String::new(), Some("mapped-v2"));
        assert!(matches!(
            client.send_agent_with_options(None, "inspect", &[], None, &options),
            Err(ChatFailure::AgentProtocolUnavailable)
        ));
        let _ = worker.join().unwrap();

        // Without decisions the request stays on mapped-v2.
        let (client, worker) = server(200, "text/event-stream", String::new());
        drop(
            client
                .send_agent_with_options(None, "inspect", &[], None, &AgentOptions::default())
                .unwrap(),
        );
        let head = worker.join().unwrap().to_lowercase();
        assert!(head.contains("x-cortex-tools: mapped-v2"));
    }

    #[test]
    fn opted_in_chat_keeps_dtos_unchanged_and_selects_mapped_tools() {
        let (client, worker) = server(200, "text/event-stream", String::new());
        drop(client.send_tools_with_files(None, "inspect", &[]).unwrap());
        let request = worker.join().unwrap();
        let (head, body) = request.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("POST /apps/cortex/v1/chats HTTP/1.1"));
        assert!(head.to_lowercase().contains("x-cortex-tools: mapped-v2"));
        let mut body: Value = serde_json::from_str(body).unwrap();
        // A tool turn names the computer that runs the tools (Cortex 1.6).
        let runtime = body["client_runtime"].take();
        assert_eq!(runtime["os"], std::env::consts::OS);
        assert_eq!(
            runtime["cwd"],
            std::env::current_dir().unwrap().display().to_string()
        );
        if let Ok(home) = std::env::var("HOME") {
            assert_eq!(runtime["home"], home);
        }
        // It also gives the system, hardware and main directories.
        let facts = runtime["system"]["facts"].as_array().unwrap();
        assert!(
            facts
                .iter()
                .any(|fact| fact["name"] == "arch" && fact["value"] == std::env::consts::ARCH)
        );
        assert!(facts.iter().any(|fact| fact["name"] == "threads"));
        // The working directory comes first and `/` comes last.
        let dirs = runtime["system"]["dirs"].as_array().unwrap();
        assert_eq!(dirs[0]["path"], runtime["cwd"]);
        assert_eq!(dirs.last().unwrap()["path"], "/");
        let exec_env = body["execution_environment"].take();
        assert_eq!(exec_env["schema_version"], 2);
        assert_eq!(exec_env["executor"]["os"], std::env::consts::OS);
        assert_eq!(exec_env["executor"]["cwd"], runtime["cwd"]);
        assert!(exec_env.get("hardware_summary").is_none());
        body.as_object_mut().unwrap().remove("client_runtime");
        body.as_object_mut()
            .unwrap()
            .remove("execution_environment");
        assert_eq!(
            body,
            json!({"app_id":"cortex","chat_origin":"cli","text":"inspect","stream":true,"use_memory":true,"needs_web":false})
        );
    }

    #[test]
    fn cli_generation_options_use_only_canonical_next_input_fields() {
        let (client, worker) = server(200, "text/event-stream", String::new());
        let options = AgentOptions {
            model_id: Some("cortex-t0".into()),
            needs_web: true,
            web_mode: "deep".into(),
            use_memory: true,
            memory_topic: Some("release notes".into()),
            thinking: true,
            ..AgentOptions::default()
        };
        drop(
            client
                .send_agent_with_options(None, "inspect", &[], None, &options)
                .unwrap(),
        );
        let request = worker.join().unwrap();
        let (head, body) = request.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("POST /apps/cortex/v1/chats HTTP/1.1"));
        let body: Value = serde_json::from_str(body).unwrap();
        assert_eq!(body["model_id"], "cortex-t0");
        assert_eq!(body["needs_web"], true);
        assert_eq!(body["web_mode"], "deep");
        assert_eq!(body["use_memory"], true);
        assert_eq!(body["memory_topic"], "release notes");
        assert_eq!(body["thinking"], true);
        assert_eq!(body["text"], "inspect");
        assert_eq!(body["stream"], true);
        assert!(body.get("persona_id").is_none());
    }

    #[test]
    fn attachments_upload_permanently_and_404_reports_chat_deleted() {
        let (client, worker) = server(
            201,
            "application/json",
            json!({"data":{"file_id":"019d68b7111172228333444455556666"}}).to_string(),
        );
        let id = client
            .upload_attachment("notes.txt", "text/plain", b"hello".to_vec())
            .unwrap();
        assert_eq!(id, "019d68b7111172228333444455556666");
        let req = worker.join().unwrap();
        assert!(req.contains("name=\"temporary\"\r\n\r\nfalse"));

        let (client, worker) = server(404, "application/json", "{}".into());
        let err = client
            .send_with_files(Some("019d68b7-1111-7222-8333-444455556666"), "hi", &[])
            .err()
            .unwrap();
        assert_eq!(err, ChatFailure::ChatDeleted);
        let _ = worker.join().unwrap();
    }

    #[test]
    fn file_upload_identity_matches_permanent_hex_and_temporary_uuid_without_widening_chats() {
        let permanent="019d68b7111172228333444455556666";
        let temporary="019d68b7-1111-7222-8333-444455556666";
        for file in [permanent,temporary] {
            let(client,worker)=server(201,"application/json",json!({"data":{"file_id":file}}).to_string());
            assert_eq!(client.upload_attachment("drawing.png","image/png",b"synthetic-wire-image-payload".to_vec()).unwrap(),file);
            let request=worker.join().unwrap();assert!(request.starts_with("POST /apps/cortex/v1/files "));assert!(request.contains("image/png"));assert!(request.contains("drawing.png"));
            let(client,worker)=server(200,"text/event-stream",String::new());
            drop(client.send_with_files(Some(CHAT),"Use selected file",&[file.into()]).unwrap());
            let request=worker.join().unwrap();let body:Value=serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();assert_eq!(body["file_ids"],json!([file]));
        }
        let(client,worker)=server(201,"application/json",json!({"data":{"file_id":temporary}}).to_string());
        assert_eq!(client.upload_temporary_text("selected.txt","synthetic text").unwrap(),temporary);worker.join().unwrap();
        assert!(valid_file_id(permanent));assert!(!valid_id(permanent));
        let client = CortexClient::with_base(
            "http://127.0.0.1:1",
            Arc::new(Session {
                session_id: "fixture".into(),
                csrf_token: "fixture".into(),
            }),
        )
        .unwrap();
        // Existing chat validation fails before any network request.
        assert!(matches!(client.history(permanent),Err(ChatFailure::InvalidInput)));
    }
    #[test]
    fn malformed_upload_file_id_and_temporary_non_uuid_are_rejected() {
        for id in ["", "../escape", "abc?app_id=other", "019d68b711117222833344445555666Z", "%2e%2e", "file-id", "019d68b711117222833344445555666"] {
            let(client,worker)=server(201,"application/json",json!({"data":{"file_id":id}}).to_string());
            assert!(matches!(client.upload_attachment("notes.txt","text/plain",b"notes".to_vec()),Err(ChatFailure::InvalidResponse)));worker.join().unwrap();
        }
        let(client,worker)=server(201,"application/json",json!({"data":{"file_id":"019d68b7111172228333444455556666"}}).to_string());
        assert!(matches!(client.upload_temporary_text("context.txt","context"),Err(ChatFailure::InvalidResponse)));worker.join().unwrap();
        let(client,worker)=server(400,"application/json",json!({"data":{"number":1003}}).to_string());
        assert!(client.upload_attachment("notes.txt","text/plain",b"notes".to_vec()).is_err());worker.join().unwrap();
    }

    #[test]
    fn permanent_public_work_is_scoped_get_only_and_checks_identity() {
        let body = json!({"data": {
            "schema_version":1,"view_only":true,"app_id":"cortex","session_id":CHAT,"output_id":OUTPUT,"output_status":"done",
            "records":[{"event_id":"30000000-0000-4000-8000-000000000001","sequence":7,"call_id":"30000000-0000-4000-8000-000000000002","kind":"observed","tool_name":"replace_file_content","recorded_at":"2026-12-11T00:00:00Z","payload":{"summary":"Observed executor result","details":"Updated settings.ini\n@@ -2,1 +2,1 @@\n-development\n+production","truncated":false,"original_bytes":90}}],
            "actions":[],"next_after":null,"next_actions_after":null,"limited":false,"actions_limited":false,"legacy_proposals_limited":false,"legacy_results_unavailable":false
        }});
        let (client, worker) = server(200, "application/json", body.to_string());
        let page = client.public_work(CHAT, OUTPUT, 0, 0).unwrap();
        assert!(page.records[0].payload.details.contains("@@ -2,1 +2,1 @@"));
        let request = worker.join().unwrap();
        assert!(request.starts_with(&format!(
            "GET /apps/cortex/v1/chats/{CHAT}/outputs/{OUTPUT}/work?app_id=cortex&after=0&after_actions=0&limit=32 "
        )));
        assert!(!request.contains("x-cortex-tools"));
        let mut wrong = body.clone();
        wrong["data"]["output_id"] = json!(CHAT);
        let (client, worker) = server(200, "application/json", wrong.to_string());
        assert!(matches!(
            client.public_work(CHAT, OUTPUT, 0, 0),
            Err(ChatFailure::InvalidResponse)
        ));
        worker.join().unwrap();
        let (client, worker) = server(404, "application/json", "{}".into());
        assert!(matches!(
            client.public_work(CHAT, OUTPUT, 0, 0),
            Err(ChatFailure::SourceUnavailable)
        ));
        worker.join().unwrap();
    }

    #[test]
    fn retained_work_is_get_only_metadata_and_excludes_thinking_or_answer_tokens() {
        let body = format!(
            "event: thinking\ndata: {{\"message\":\"fixture\",\"data\":{{\"text\":\"PRIVATE\"}}}}\n\nevent: tool_call\ndata: {{\"message\":\"fixture\",\"data\":{{\"call_id\":\"30000000-0000-4000-8000-000000000003\",\"name\":\"run_command\",\"arguments\":{{\"cwd\":\".\",\"argv\":[\"touch\",\"NOT_EXECUTED_BY_REPLAY\"]}}}}}}\n\nevent: done\ndata: {{\"message\":\"fixture\",\"data\":{{\"session_id\":\"{CHAT}\",\"output_id\":\"{OUTPUT}\",\"total_ms\":1}}}}\n\n"
        );
        let (client, worker) = server(200, "text/event-stream", body);
        let events = client.retained_work(CHAT, OUTPUT).unwrap();
        assert_eq!(events.len(), 2);
        assert!(
            events
                .iter()
                .all(|event| event.name != "thinking" && event.name != "token")
        );
        let request = worker.join().unwrap();
        assert!(request.starts_with(&format!(
            "GET /apps/cortex/v1/chats/{CHAT}/outputs/{OUTPUT}/events?after=0 "
        )));
        let (client, worker) = server(502, "text/html", "<html>private diagnostic</html>".into());
        assert!(matches!(
            client.heartbeat_session(CHAT),
            Err(ChatFailure::HttpStatus(502))
        ));
        let _ = worker.join().unwrap();
    }

    #[test]
    fn background_request_uses_owned_chat_settings_without_enabling_tools() {
        let (client, worker) = server(200, "text/event-stream", String::new());
        client
            .send_background(
                "Synthetic background question",
                &AgentOptions {
                    model_id: Some("bonsai25-uncensored".into()),
                    effort: Some("high".into()),
                    memory_scope: Some("off".into()),
                    use_memory: false,
                    decisions: true,
                    ..Default::default()
                },
            )
            .unwrap();
        let request = worker.join().unwrap();
        assert!(request.starts_with("POST /apps/cortex/v1/chats "));
        assert!(!request.to_ascii_lowercase().contains("x-cortex-tools:"));
        let body: Value = serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(body["chat_origin"], "cli");
        assert_eq!(body["effort"], "high");
        assert_eq!(body["memory_scope"], "off");
        assert_eq!(body["model_id"], "bonsai25-uncensored");
        assert_eq!(body["use_memory"], false);
        assert!(body.get("client_runtime").is_none());
    }

    #[test]
    fn an_older_backend_cannot_silently_turn_openrouter_into_a_local_model_request() {
        let (client, worker) = server(
            200,
            "application/json",
            json!({"data":{"models":[{"id":"cortex-t0"}],"default_model_id":"cortex-t0"}})
                .to_string(),
        );
        let client = client.with_openrouter_model("fixture/model").unwrap();
        assert!(matches!(
            client.send(None, "synthetic question"),
            Err(ChatFailure::ProviderProtocolUnavailable)
        ));
        let request = worker.join().unwrap();
        assert!(request.starts_with("GET /apps/cortex/v1/models?provider=openrouter "));
        assert!(!request.to_lowercase().contains("x-cortex-provider-key"));
        assert!(!request.contains("synthetic question"));
    }

    #[test]
    fn openrouter_key_is_forwarded_truthfully_but_redacted_from_request_debug() {
        let client = Client::new();
        let request = openrouter_headers(
            client
                .post("https://api.asodya.com/apps/cortex/v1/chats")
                .json(&json!({"text":"synthetic question"})),
            "fixture/model",
            "synthetic-key-NO-LOG",
        )
        .unwrap()
        .build()
        .unwrap();
        assert_eq!(
            request.headers()["x-cortex-provider-key"],
            "synthetic-key-NO-LOG"
        );
        assert_eq!(
            request.headers()["x-cortex-provider-model"],
            "fixture/model"
        );
        assert!(!format!("{request:?}").contains("synthetic-key-NO-LOG"));
        assert!(
            openrouter_headers(
                client.post("https://api.asodya.com/apps/cortex/v1/chats"),
                "fixture/model",
                "bad\nkey"
            )
            .is_err()
        );
    }

    #[test]
    fn model_catalog_reads_and_validates_the_canonical_profiles_endpoint() {
        let response = json!({"message":"Active model","data":{
            "models":[{"id":"cortex-t0","name":"Cortex T0"}],
            "default_model_id":"cortex-t0"
        }})
        .to_string();
        let (client, worker) = server(200, "application/json", response);
        let catalog = client.model_catalog().unwrap();
        assert_eq!(catalog["data"]["models"][0]["id"], "cortex-t0");
        let request = worker.join().unwrap();
        assert!(request.starts_with("GET /apps/cortex/v1/models HTTP/1.1"));
    }

    #[test]
    fn tool_result_uses_the_exact_output_route_and_matching_call_envelope() {
        let call_id = "30000000-0000-4000-8000-000000000003";
        let response = json!({"message":"Tool result accepted","data":{"session_id":CHAT,"output_id":OUTPUT,"call_id":call_id}}).to_string();
        let (client, worker) = server(202, "application/json", response);
        client
            .submit_tool_result(
                CHAT,
                OUTPUT,
                &ToolResult {
                    call_id: call_id.into(),
                    name: crate::domain::models::tools::ToolName::ViewFile,
                    output: "1: example".into(),
                },
            )
            .unwrap();
        let request = worker.join().unwrap();
        assert!(request.starts_with(&format!(
            "POST /apps/cortex/v1/chats/{CHAT}/outputs/{OUTPUT}/tool-results HTTP/1.1"
        )));
        let lower = request.to_lowercase();
        assert!(lower.contains("x-csrf-token: fixture-csrf"));
        assert!(lower.contains("cookie: sid=fixture-session; csrf=fixture-csrf"));
        let body: Value = serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(
            body,
            json!({
                "call_id":call_id,
                "name":"view_file",
                "result":{"output":"1: example"}
            })
        );
    }

    #[test]
    fn tool_result_rejects_an_ack_for_a_different_output() {
        let call_id = "30000000-0000-4000-8000-000000000003";
        let response = json!({
            "message":"Tool result accepted",
            "data":{"session_id":CHAT,"output_id":CHAT,"call_id":call_id}
        })
        .to_string();
        let (client, worker) = server(202, "application/json", response);
        assert_eq!(
            client.submit_tool_result(
                CHAT,
                OUTPUT,
                &ToolResult {
                    call_id: call_id.into(),
                    name: crate::domain::models::tools::ToolName::ViewFile,
                    output: "1: example".into(),
                },
            ),
            Err(ChatFailure::InvalidResponse)
        );
        worker.join().unwrap();
    }

    #[test]
    fn tool_progress_reads_the_server_deadline_and_exact_call_binding() {
        let request = ToolRequest::from_event(&json!({
            "call_id":"30000000-0000-4000-8000-000000000003",
            "name":"run_command",
            "arguments":{"cwd":".","argv":["sleep","1"]}
        }))
        .unwrap();
        let response = json!({"data":{
            "protocol_version":1,
            "session_id":CHAT,
            "output_id":OUTPUT,
            "call_id":request.call_id,
            "name":"run_command",
            "state":"running",
            "remaining_ms":42000
        }})
        .to_string();
        let (client, worker) = server(200, "application/json", response);
        let receipt = client.report_tool_progress(CHAT, OUTPUT, &request).unwrap();
        assert_eq!(receipt.remaining_ms, 42000);
        assert_eq!(receipt.state, "running");
        let raw = worker.join().unwrap();
        let (head, body) = raw.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with(&format!(
            "POST /apps/cortex/v1/chats/{CHAT}/outputs/{OUTPUT}/tool-progress HTTP/1.1"
        )));
        let body: Value = serde_json::from_str(body).unwrap();
        assert_eq!(
            body,
            json!({"call_id":request.call_id,"name":"run_command"})
        );
    }

    #[test]
    fn context_required_uses_a_distinct_v2_result_and_binds_the_receipt() {
        let request = ToolRequest::from_event(&json!({
            "call_id":"30000000-0000-4000-8000-000000000003",
            "name":"replace_file_content",
            "arguments":{"path":"src/main.rs","find":"old","replace":"new"}
        }))
        .unwrap();
        let digest = request.action_digest();
        let context_digest = "ab".repeat(32);
        let response = json!({"data":{
            "protocol_version":1,
            "session_id":CHAT,
            "output_id":OUTPUT,
            "call_id":request.call_id,
            "name":"replace_file_content",
            "disposition":"context_required",
            "action_digest":digest,
            "context_digest":context_digest
        }})
        .to_string();
        let (client, worker) = server(202, "application/json", response);
        let receipt = client
            .require_workspace_context(
                CHAT,
                OUTPUT,
                &request,
                "40000000-0000-4000-8000-000000000004",
            )
            .unwrap();
        assert_eq!(receipt.call_id, request.call_id);
        assert_eq!(receipt.action_digest, request.action_digest());
        assert_eq!(receipt.context_digest, context_digest);

        let raw = worker.join().unwrap();
        let (head, body) = raw.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with(&format!(
            "POST /apps/cortex/v1/chats/{CHAT}/outputs/{OUTPUT}/tool-results HTTP/1.1"
        )));
        let lower = head.to_lowercase();
        assert!(lower.contains("x-csrf-token: fixture-csrf"));
        assert!(lower.contains("cookie: sid=fixture-session; csrf=fixture-csrf"));
        let body: Value = serde_json::from_str(body).unwrap();
        assert_eq!(
            body,
            json!({
                "call_id":request.call_id,
                "name":"replace_file_content",
                "result":{"context_required":{
                    "workspace_context_file_id":"40000000-0000-4000-8000-000000000004",
                    "action_digest":request.action_digest()
                }}
            })
        );
        assert!(body["result"].get("output").is_none());
    }

    #[test]
    fn context_required_rejects_wrong_owner_output_call_digest_or_stale_marker() {
        let request = ToolRequest::from_event(&json!({
            "call_id":"30000000-0000-4000-8000-000000000003",
            "name":"view_file",
            "arguments":{"path":"src/main.rs"}
        }))
        .unwrap();
        let mut wrong_receipts = Vec::new();
        for (field, value) in [
            ("session_id", json!(OUTPUT)),
            ("output_id", json!(CHAT)),
            ("call_id", json!("60000000-0000-4000-8000-000000000006")),
            ("action_digest", json!("00".repeat(32))),
            ("context_digest", json!("not-a-digest")),
            ("disposition", json!("accepted")),
        ] {
            let mut data = json!({
                "protocol_version":1,
                "session_id":CHAT,
                "output_id":OUTPUT,
                "call_id":request.call_id,
                "name":"view_file",
                "disposition":"context_required",
                "action_digest":request.action_digest(),
                "context_digest":"ab".repeat(32)
            });
            data[field] = value;
            wrong_receipts.push(json!({"data":data}).to_string());
        }
        for response in wrong_receipts {
            let (client, worker) = server(202, "application/json", response);
            assert_eq!(
                client.require_workspace_context(
                    CHAT,
                    OUTPUT,
                    &request,
                    "40000000-0000-4000-8000-000000000004"
                ),
                Err(ChatFailure::InvalidResponse)
            );
            worker.join().unwrap();
        }
    }

    #[test]
    fn context_required_requires_accepted_http_status() {
        let request = ToolRequest::from_event(&json!({
            "call_id":"30000000-0000-4000-8000-000000000003",
            "name":"view_file",
            "arguments":{"path":"src/main.rs"}
        }))
        .unwrap();
        let body = json!({"data":{
            "protocol_version":1,
            "session_id":CHAT,
            "output_id":OUTPUT,
            "call_id":request.call_id,
            "name":"view_file",
            "disposition":"context_required",
            "action_digest":request.action_digest(),
            "context_digest":"ab".repeat(32)
        }})
        .to_string();
        let (client, worker) = server(200, "application/json", body);
        assert_eq!(
            client.require_workspace_context(
                CHAT,
                OUTPUT,
                &request,
                "40000000-0000-4000-8000-000000000004"
            ),
            Err(ChatFailure::InvalidResponse)
        );
        worker.join().unwrap();
    }

    #[test]
    fn bound_child_registration_uses_parent_call_binding_and_server_id() {
        let remote = "40000000-0000-4000-8000-000000000004";
        let child = "50000000-0000-4000-8000-000000000005";
        let call_id = "30000000-0000-4000-8000-000000000003";
        let response = json!({"data":{
            "child_id":child,
            "parent_call_id":call_id,
            "status":"running",
            "depth":1,
            "budget_tokens":1200,
            "child_chat_session_id":null,
            "child_output_id":null
        }})
        .to_string();
        let (client, worker) = server(201, "application/json", response);
        assert_eq!(
            client.register_bound_child(remote, CHAT, OUTPUT, call_id),
            Ok(child.into())
        );
        let request = worker.join().unwrap();
        assert!(request.starts_with(&format!(
            "POST /apps/cortex/v1/remote/sessions/{remote}/outputs/{CHAT}/{OUTPUT}/children HTTP/1.1"
        )));
        let body: Value = serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(body, json!({"call_id":call_id}));
    }

    #[test]
    fn bound_child_registration_rejects_a_different_parent_call() {
        let child = "50000000-0000-4000-8000-000000000005";
        let call_id = "30000000-0000-4000-8000-000000000003";
        let response = json!({"data":{
            "child_id":child,
            "parent_call_id":"60000000-0000-4000-8000-000000000006",
            "status":"running",
            "depth":1,
            "budget_tokens":1200,
            "child_chat_session_id":null,
            "child_output_id":null
        }})
        .to_string();
        let (client, worker) = server(201, "application/json", response);
        assert_eq!(
            client.register_bound_child(
                "40000000-0000-4000-8000-000000000004",
                CHAT,
                OUTPUT,
                call_id
            ),
            Err(ChatFailure::InvalidResponse)
        );
        worker.join().unwrap();
    }

    #[test]
    fn bound_child_events_reads_server_owned_sse_after_sequence() {
        let remote = "40000000-0000-4000-8000-000000000004";
        let child = "50000000-0000-4000-8000-000000000005";
        let frame = "id: 1\nevent: progress\ndata: {\"seq\":1,\"kind\":\"progress\",\"message\":\"working\"}\n\n";
        let (client, worker) = server(200, "text/event-stream", frame.into());
        let mut stream = client.bound_child_events(remote, child, 3).unwrap();
        let mut body = String::new();
        stream.read_to_string(&mut body).unwrap();
        let request = worker.join().unwrap();
        assert!(request.starts_with(&format!(
            "GET /apps/cortex/v1/remote/sessions/{remote}/children/{child}/events?after=3 HTTP/1.1"
        )));
        assert!(
            request
                .to_lowercase()
                .contains("cookie: sid=fixture-session; csrf=fixture-csrf")
        );
        assert_eq!(body, frame);
    }

    #[test]
    fn bound_child_detail_returns_only_the_server_bound_chat_and_output() {
        let remote = "40000000-0000-4000-8000-000000000004";
        let child = "50000000-0000-4000-8000-000000000005";
        let call_id = "30000000-0000-4000-8000-000000000003";
        let response = json!({"data":{
            "child_id":child,
            "parent_chat_session_id":CHAT,
            "parent_output_id":OUTPUT,
            "parent_call_id":call_id,
            "child_chat_session_id":"70000000-0000-4000-8000-000000000007",
            "child_output_id":"80000000-0000-4000-8000-000000000008",
            "status":"running"
        }})
        .to_string();
        let (client, worker) = server(200, "application/json", response);
        let detail = client.bound_child_detail(remote, child).unwrap();
        assert_eq!(detail.child_id, child);
        assert_eq!(detail.parent_call_id.as_deref(), Some(call_id));
        assert_eq!(detail.status, "running");
        assert_eq!(
            detail.child_chat_session_id.as_deref(),
            Some("70000000-0000-4000-8000-000000000007")
        );
        assert_eq!(
            detail.child_output_id.as_deref(),
            Some("80000000-0000-4000-8000-000000000008")
        );
        assert!(worker.join().unwrap().starts_with(&format!(
            "GET /apps/cortex/v1/remote/sessions/{remote}/children/{child} HTTP/1.1"
        )));
    }

    #[test]
    fn output_action_registration_sends_only_the_call_id_and_checks_server_binding() {
        let request = ToolRequest::from_event(&json!({
            "call_id":"30000000-0000-4000-8000-000000000003",
            "name":"run_command",
            "arguments":{"cwd":".","argv":["echo","ok"]}
        }))
        .unwrap();
        let action_id = "40000000-0000-4000-8000-000000000004";
        let digest = request.action_digest();
        let display = "cwd: .\ncommand: [\"echo\",\"ok\"]";
        let body = json!({"data":{
            "action_id":action_id,
            "call_id":&request.call_id,
            "name":"run_command",
            "action_kind":"command",
            "action_digest":digest,
            "display":display,
            "expires_at":"2026-11-25T04:00:00Z",
            "status":"pending"
        }})
        .to_string();
        let (client, worker) = server(201, "application/json", body);
        let action = client
            .create_output_action(
                "50000000-0000-4000-8000-000000000005",
                CHAT,
                OUTPUT,
                &request,
            )
            .unwrap();
        assert_eq!(action.action_id, action_id);
        let raw = worker.join().unwrap();
        let (head, body) = raw.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with(&format!("POST /apps/cortex/v1/remote/sessions/50000000-0000-4000-8000-000000000005/outputs/{CHAT}/{OUTPUT}/actions HTTP/1.1")));
        assert!(head.to_lowercase().contains("x-csrf-token:"));
        let payload: Value = serde_json::from_str(body).unwrap();
        assert_eq!(payload, json!({"call_id":request.call_id}));
    }

    #[test]
    fn reconnect_uses_query_cursor_and_cancel_uses_existing_patch() {
        let (client, worker) = server(200, "text/event-stream", String::new());
        drop(client.reconnect(CHAT, OUTPUT, 42).unwrap());
        let request = worker.join().unwrap();
        assert!(request.starts_with(&format!(
            "GET /apps/cortex/v1/chats/{CHAT}/outputs/{OUTPUT}/events?after=42 HTTP/1.1"
        )));
        assert!(!request.to_lowercase().contains("last-event-id:"));
        let (client, worker) = server(
            200,
            "application/json",
            json!({"message":"Output cancel sent","data":{"session_id":CHAT,"output_id":OUTPUT}})
                .to_string(),
        );
        client.cancel(CHAT, OUTPUT).unwrap();
        let request = worker.join().unwrap();
        assert!(request.starts_with(&format!(
            "PATCH /apps/cortex/v1/chats/{CHAT}/outputs/{OUTPUT} HTTP/1.1"
        )));
        assert!(
            request
                .to_lowercase()
                .contains("x-csrf-token: fixture-csrf")
        );
        assert_eq!(
            serde_json::from_str::<Value>(request.split_once("\r\n\r\n").unwrap().1).unwrap(),
            json!({"status":"cancelled"})
        );
    }

    #[test]
    fn process_numbers_and_private_upstream_messages_stay_separate() {
        let (client, worker) = server(
            400,
            "application/json",
            json!({"message":"private upstream value","data":{"error_number":1201}}).to_string(),
        );
        let result = client.send(None, "fixture");
        assert!(matches!(result, Err(ChatFailure::Rejected(Some(1201)))));
        worker.join().unwrap();
        assert!(
            !ChatFailure::Rejected(Some(1201))
                .to_string()
                .contains("private upstream value")
        );
    }

    #[test]
    fn wrong_media_type_is_not_interpreted_as_a_chat_stream() {
        let (client, worker) = server(200, "application/json", "{}".into());
        assert!(matches!(
            client.send(None, "fixture"),
            Err(ChatFailure::InvalidResponse)
        ));
        worker.join().unwrap();
    }

    #[test]
    fn remote_session_registration_and_unregistration_use_the_authenticated_routes() {
        let registration = json!({
            "message":"Remote session registered",
            "data":{
                "session_id":CHAT,
                "device_name":"Cortex CLI",
                "platform":std::env::consts::OS,
                "last_seen_ms":123,
                "online":true
            }
        });
        let (client, worker) = server(201, "application/json", registration.to_string());
        let session = client.register_remote_session().unwrap();
        assert_eq!(session.session_id, CHAT);
        let request = worker.join().unwrap();
        assert!(request.starts_with("POST /apps/cortex/v1/remote/sessions HTTP/1.1"));
        let lower = request.to_lowercase();
        assert!(lower.contains("cookie: sid=fixture-session; csrf=fixture-csrf"));
        assert!(lower.contains("x-csrf-token: fixture-csrf"));
        let body: Value = serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
        let mut expected = json!({"device_name":"Cortex CLI","platform":std::env::consts::OS,"phone_control":true});
        // The alignment sends the live workspace path with the registration.
        if let Ok(cwd) = std::env::current_dir() {
            expected["workspace_path"] = json!(cwd.to_string_lossy());
        }
        assert_eq!(body, expected);

        let (client, worker) = server(
            200,
            "application/json",
            json!({"message":"Remote session unregistered","data":{"session_id":CHAT}}).to_string(),
        );
        client.unregister_remote_session(CHAT).unwrap();
        assert!(worker.join().unwrap().starts_with(&format!(
            "DELETE /apps/cortex/v1/remote/sessions/{CHAT} HTTP/1.1"
        )));
    }

    #[test]
    fn remote_chat_binding_uses_required_compare_and_set_fields() {
        let response = json!({
            "message":"Remote chat bound",
            "data":{
                "session_id":CHAT,"device_name":"Cortex CLI","platform":"linux",
                "last_seen_ms":123,"online":true,"phone_control":true,
                "chat_session_id":OUTPUT
            }
        });
        let (client, worker) = server(200, "application/json", response.to_string());
        let bound = client.bind_remote_chat(CHAT, OUTPUT, None).unwrap();
        assert_eq!(bound.chat_session_id.as_deref(), Some(OUTPUT));
        let request = worker.join().unwrap();
        assert!(request.starts_with(&format!(
            "PUT /apps/cortex/v1/remote/sessions/{CHAT}/chat HTTP/1.1"
        )));
        let lower = request.to_lowercase();
        assert!(lower.contains("cookie: sid=fixture-session; csrf=fixture-csrf"));
        assert!(lower.contains("x-csrf-token: fixture-csrf"));
        let body: Value = serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(
            body,
            json!({"chat_session_id":OUTPUT,"expected_chat_session_id":null})
        );
    }

    #[test]
    fn agent_request_requires_explicit_backend_negotiation() {
        let (client, worker) = server_with_protocol(200, "text/event-stream", String::new(), false);
        assert!(matches!(
            client.send_tools_with_files(None, "inspect", &[]),
            Err(ChatFailure::AgentProtocolUnavailable)
        ));
        let request = worker.join().unwrap();
        assert!(request.to_lowercase().contains("x-cortex-tools: mapped-v2"));
    }

    #[test]
    fn agent_context_and_retrieval_use_existing_owned_cortex_request_fields() {
        for chat in [None, Some(CHAT)] {
            let (client, worker) = server(200, "text/event-stream", String::new());
            drop(
                client
                    .send_agent_with_files(
                        chat,
                        "Find current documentation",
                        &[],
                        Some(OUTPUT),
                        true,
                    )
                    .unwrap(),
            );
            let request = worker.join().unwrap();
            let body: Value =
                serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
            assert_eq!(body["text"], "Find current documentation");
            assert_eq!(body["workspace_context_file_id"], OUTPUT);
            assert_eq!(body["use_memory"], true);
            assert_eq!(body["needs_web"], true);
            assert!(body.get("file_ids").is_none());
        }
    }

    #[test]
    fn local_action_registration_requires_confirmed_non_phone_scope() {
        let response = json!({"data":{
            "session_id":CHAT,"device_name":"Cortex CLI","platform":"linux",
            "last_seen_ms":123,"online":false,"phone_control":false
        }})
        .to_string();
        let (client, worker) = server(201, "application/json", response);
        let session = client.register_local_session().unwrap();
        assert_eq!(session.phone_control, Some(false));
        assert!(!session.online);
        let request = worker.join().unwrap();
        let body: Value = serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(body["phone_control"], false);
        assert!(
            request
                .to_lowercase()
                .contains("x-csrf-token: fixture-csrf")
        );
    }

    #[test]
    fn local_child_reads_are_bound_to_the_explicit_parent_output() {
        let remote = "40000000-0000-4000-8000-000000000004";
        let child = "50000000-0000-4000-8000-000000000005";
        let response = json!({"data":{
            "child_id":child,"parent_chat_session_id":CHAT,"parent_output_id":OUTPUT,
            "parent_call_id":"30000000-0000-4000-8000-000000000003",
            "child_chat_session_id":null,"child_output_id":null,"status":"queued"
        }})
        .to_string();
        let (client, worker) = server(200, "application/json", response);
        assert_eq!(
            client
                .bound_child_detail_for_parent(remote, child, CHAT, OUTPUT)
                .unwrap()
                .child_id,
            child
        );
        assert!(worker.join().unwrap().starts_with(&format!("GET /apps/cortex/v1/remote/sessions/{remote}/outputs/{CHAT}/{OUTPUT}/children/{child} HTTP/1.1")));
        let (client, worker) = server(200, "text/event-stream", String::new());
        drop(
            client
                .bound_child_events_for_parent(remote, child, CHAT, OUTPUT, 7)
                .unwrap(),
        );
        assert!(worker.join().unwrap().starts_with(&format!("GET /apps/cortex/v1/remote/sessions/{remote}/outputs/{CHAT}/{OUTPUT}/children/{child}/events?after=7 HTTP/1.1")));
    }

    #[test]
    fn remote_commands_use_the_cursor_and_remote_events_match_the_api_contract() {
        let (client, worker) = server(200, "text/event-stream", String::new());
        drop(client.remote_commands(CHAT, 42).unwrap());
        let request = worker.join().unwrap();
        assert!(request.starts_with(&format!(
            "GET /apps/cortex/v1/remote/sessions/{CHAT}/commands?cursor=42 HTTP/1.1"
        )));
        assert!(request.to_lowercase().contains("accept: text/event-stream"));

        let response = json!({"message":"Remote event recorded","data":{
            "id":7,"kind":"progress","payload":{"status":"command_received","command_id":6},"created_at_ms":321
        }});
        let (client, worker) = server(201, "application/json", response.to_string());
        client
            .acknowledge_remote_command(CHAT, 6, "command_received")
            .unwrap();
        let request = worker.join().unwrap();
        assert!(request.starts_with(&format!(
            "POST /apps/cortex/v1/remote/sessions/{CHAT}/events HTTP/1.1"
        )));
        assert!(
            request
                .to_lowercase()
                .contains("x-csrf-token: fixture-csrf")
        );
        let body: Value = serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(
            body,
            json!({
                "kind":"progress",
                "payload":{"status":"command_received","command_id":6},
                "ack_command_id":6
            })
        );
    }

    #[test]
    fn remote_prompt_file_ids_are_sent_only_as_explicit_existing_references() {
        let (client, worker) = server(200, "text/event-stream", String::new());
        drop(
            client
                .send_with_files(None, "look at this", &["fsm-ref".to_owned()])
                .unwrap(),
        );
        let request = worker.join().unwrap();
        assert!(request.starts_with("POST /apps/cortex/v1/chats HTTP/1.1"));
        let body: Value = serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(body["file_ids"], json!(["fsm-ref"]));
        assert_eq!(body["app_id"], "cortex");
        assert_eq!(body["text"], "look at this");
        assert_eq!(body["stream"], true);
        assert_eq!(body.as_object().unwrap().len(), 5);
    }
}

#[cfg(test)]
mod progress_retry_header_tests {
    use super::*;
    #[test]
    fn server_retry_after_is_preserved_without_early_retry_or_secret_output() {
        assert_eq!(progress_retry_after_ms(Some(&"12".parse().unwrap())), 12000);
        assert_eq!(
            progress_retry_after_ms(Some(&"18446744073709551615".parse().unwrap())),
            u64::MAX
        );
        assert_eq!(
            progress_retry_after_ms(Some(&"invalid".parse().unwrap())),
            0
        );
        let date = (chrono::Utc::now() + chrono::Duration::seconds(10))
            .to_rfc2822()
            .parse()
            .unwrap();
        assert!((8000..=10000).contains(&progress_retry_after_ms(Some(&date))));
    }

    #[test]
    fn legacy_backend_1003_on_execution_environment_retries_and_caches_fallback() {
        use std::io::Write;
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let seen_worker = seen.clone();
        let worker = std::thread::spawn(move || {
            for idx in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut raw = Vec::new();
                let mut byte = [0u8; 1];
                while !raw.ends_with(b"\r\n\r\n") {
                    stream.read_exact(&mut byte).unwrap();
                    raw.push(byte[0]);
                }
                let head = String::from_utf8(raw).unwrap();
                let size = head
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                let mut payload = vec![0u8; size];
                stream.read_exact(&mut payload).unwrap();
                let json_body: Value = serde_json::from_slice(&payload).unwrap();
                seen_worker.lock().unwrap().push(json_body);
                if idx == 0 {
                    let body = r#"{"data":{"error_number":1003}}"#;
                    let reply = format!(
                        "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    stream.write_all(reply.as_bytes()).unwrap();
                } else {
                    let reply = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nx-cortex-tools-accepted: mapped-v2\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
                    stream.write_all(reply.as_bytes()).unwrap();
                }
            }
        });
        let session = Arc::new(Session {
            session_id: "fixture-session".into(),
            csrf_token: "fixture-csrf".into(),
        });
        let client =
            CortexClient::with_base(&format!("http://{addr}/apps/cortex/v1"), session).unwrap();
        drop(client.send_tools_with_files(None, "first", &[]).unwrap());
        drop(client.send_tools_with_files(None, "second", &[]).unwrap());
        worker.join().unwrap();
        let recorded = seen.lock().unwrap();
        assert_eq!(recorded.len(), 3);
        assert!(recorded[0].get("execution_environment").is_some());
        assert!(recorded[1].get("execution_environment").is_none());
        assert!(recorded[2].get("execution_environment").is_none());
    }

    #[test]
    fn command_safety_fallback_supports_direct_chat_output_route_when_remote_is_empty() {
        use std::{
            io::{Read, Write},
            net::TcpListener,
            sync::{Arc, Mutex},
            thread,
        };
        const CHAT: &str = "10000000-0000-4000-8000-000000000001";
        const OUTPUT: &str = "20000000-0000-4000-8000-000000000002";
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_worker = seen.clone();
        let assessment_body = json!({
            "message": "Advisory command assessment",
            "data": {
                "schema_version": 1,
                "worker_bundle_sha256": "b".repeat(64),
                "operation_digest": "a".repeat(64),
                "location": "first_party",
                "lancet": {
                    "model_id": "fingerthief/lancet-nano",
                    "revision": "abcaec3ace31c33f45a142ac9ed982a76888f9da",
                    "status": "ok",
                    "supported": true,
                    "latency_ms": 10.0,
                    "verdict": "not_flagged"
                },
                "shellkeeper": {
                    "model_id": "hizkifw/shellkeeper-0.6b",
                    "revision": "f18972425907cfaedf9ad6eae8d2606c905b0030",
                    "status": "ok",
                    "supported": true,
                    "latency_ms": 12.0,
                    "verdict": "safe"
                }
            }
        })
        .to_string();
        let worker = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = stream.read(&mut buf).unwrap();
                request.extend_from_slice(&buf[..n]);
                if request.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let text = String::from_utf8_lossy(&request);
            let first_line = text.lines().next().unwrap_or("").to_owned();
            seen_worker.lock().unwrap().push(first_line);
            let reply = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{assessment_body}",
                assessment_body.len()
            );
            stream.write_all(reply.as_bytes()).unwrap();
        });
        let session = Arc::new(Session {
            session_id: "fixture-session".into(),
            csrf_token: "fixture-csrf".into(),
        });
        let client =
            CortexClient::with_base(&format!("http://{addr}/apps/cortex/v1"), session).unwrap();
        let req = crate::domain::models::command_safety::Request {
            schema_version: 1,
            operation_digest: "a".repeat(64),
            command: crate::domain::models::command_safety::Command {
                argv: vec!["pwd".into()],
                cwd: "/tmp".into(),
                execution_kind: "argv".into(),
                shell: None,
            },
            task: crate::domain::models::command_safety::Task {
                human_messages: vec!["inspect".into()],
            },
            history: vec![],
        };
        let assessment = client.assess_command("", CHAT, OUTPUT, "", &req).unwrap();
        assert_eq!(assessment.location, "first_party");
        worker.join().unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert!(seen[0].starts_with(&format!(
            "POST /apps/cortex/v1/chats/{CHAT}/outputs/{OUTPUT}/command-safety?human_message_count=1 HTTP/1.1"
        )), "unexpected request line: {}", seen[0]);
    }
}
