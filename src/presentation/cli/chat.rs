//! Inline chat and print workflows. Keyboard events stay on one thread.

use super::{
    auth::finish_from_input,
    choice::ChoiceOutcome,
    commands::ChatOptions,
    slash::{self, SlashCommand, StatsGroup},
    terminal::{self, Editor, RawTerminal, StatsBarColor, StatsDisplayLine, Surface, clipped},
    transcript::TurnOutcome,
};
use crate::{
    core::{
        settings,
        terminal_text::{TerminalText, clean},
    },
    dal::{
        local::{session::OsSessionStore, telemetry_consent::OsTelemetryConsentStore},
        remote::{
            annotations::AnnotationsClient,
            chat::CortexClient,
            gateway::GatewayClient,
            login_context,
            sse::{SseDecoder, SseFrameDecoder},
        },
    },
    domain::{
        models::{
            annotations::SelectedContext,
            chat::{ChatAttachment, ChatFailure, ChatPage, StreamEvent, valid_id},
            execution::{ExecutionDecision, ExecutionMode},
            native_auth::{AuthFailure, Session},
            remote_control::{RemoteEvent, RemoteEventKind},
            tools::{ToolName, ToolResult},
        },
        services::{
            annotations::{selected_context, upload_context},
            auth::AuthService,
            chat::{
                AgentOptions, ChatApi, ChatState, follow, follow_transport, latest_chat,
                owned_history_all, running_output,
            },
            remote_control::reconnect_delay,
            telemetry::{Telemetry, TrackingApi, establish_consent},
            tools::execute_readonly,
        },
    },
};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use serde_json::{Value, json};
use std::{
    collections::{HashSet, VecDeque},
    io::{self, IsTerminal, Read, Write},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const KITTY_HOLD_THRESHOLD: Duration = Duration::from_millis(260);
const FALLBACK_TAP_TIMEOUT: Duration = Duration::from_millis(700);
const FALLBACK_RELEASE_TIMEOUT: Duration = Duration::from_millis(350);

struct VoiceJob {
    receiver: mpsc::Receiver<Result<String, crate::dal::local::voice::VoiceFailure>>,
    cancel: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl VoiceJob {
    fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    fn join_completed(mut self) {
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for VoiceJob {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn spawn_voice_job<F>(samples: Vec<f32>, transcribe: F) -> VoiceJob
where
    F: FnOnce(&[f32], &Arc<AtomicBool>) -> Result<String, crate::dal::local::voice::VoiceFailure>
        + Send
        + 'static,
{
    let (sender, receiver) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = Arc::clone(&cancel);
    let worker = thread::spawn(move || {
        let samples = zeroize::Zeroizing::new(samples);
        let result = transcribe(&samples, &worker_cancel);
        drop(samples);
        let _ = sender.send(result);
    });
    VoiceJob {
        receiver,
        cancel,
        worker: Some(worker),
    }
}

fn transcribe_in_background(
    recorder: crate::dal::local::voice::Recorder,
) -> Result<VoiceJob, crate::dal::local::voice::VoiceFailure> {
    let samples = recorder.stop()?;
    Ok(spawn_voice_job(
        samples,
        crate::dal::local::voice::transcribe,
    ))
}

fn insert_voice_transcript(editor: &mut Editor, transcript: &str) {
    editor.insert(transcript);
}

fn complete_voice_job(
    job: VoiceJob,
    result: Result<String, crate::dal::local::voice::VoiceFailure>,
    editor: &mut Editor,
) -> Option<String> {
    let cancelled = job.cancel.load(Ordering::Relaxed);
    job.join_completed();
    if cancelled {
        return Some("Transcription cancelled; no text inserted.".into());
    }
    match result {
        Ok(text) => {
            insert_voice_transcript(editor, &text);
            None
        }
        Err(error) => Some(error.to_string()),
    }
}

fn cancel_voice_capture<T>(capture: &mut Option<T>) -> bool {
    capture.take().is_some()
}

fn start_recording<C>(
    recording: &mut Option<(C, Instant, bool)>,
    last_repeat: &mut Option<Instant>,
    capture: C,
    now: Instant,
    reports_key_releases: bool,
) {
    *recording = Some((capture, now, reports_key_releases));
    *last_repeat = (!reports_key_releases).then_some(now);
}

fn handle_space_repeat<C, E>(
    recording: &mut Option<(C, Instant, bool)>,
    pending_space: &mut Option<Instant>,
    last_repeat: &mut Option<Instant>,
    now: Instant,
    reports_key_releases: bool,
    start: impl FnOnce() -> Result<C, E>,
) -> Result<bool, E> {
    if recording.is_some() {
        repeat_recording(recording, last_repeat, now);
        return Ok(false);
    }
    if let Some(pending) = *pending_space {
        if now.duration_since(pending) >= KITTY_HOLD_THRESHOLD {
            let capture = start()?;
            start_recording(recording, last_repeat, capture, now, reports_key_releases);
            *pending_space = None;
            return Ok(true);
        }
    } else {
        *pending_space = Some(now);
    }
    Ok(false)
}

fn repeat_recording<C>(
    recording: &Option<(C, Instant, bool)>,
    last_repeat: &mut Option<Instant>,
    now: Instant,
) {
    if recording
        .as_ref()
        .is_some_and(|(_, _, hold_mode)| !hold_mode)
    {
        *last_repeat = Some(now);
    }
}

fn release_recording<C>(recording: &mut Option<(C, Instant, bool)>) -> Option<C> {
    if recording
        .as_ref()
        .is_some_and(|(_, _, hold_mode)| *hold_mode)
    {
        recording.take().map(|(capture, _, _)| capture)
    } else {
        None
    }
}

fn flush_pending_space(
    pending_space: &mut Option<Instant>,
    editor: &mut Editor,
    now: Instant,
    reports_key_releases: bool,
) -> bool {
    let Some(pending) = pending_space.take() else {
        return false;
    };
    if !reports_key_releases || now.duration_since(pending) < KITTY_HOLD_THRESHOLD {
        editor.insert(" ");
        true
    } else {
        false
    }
}

fn pause_recording<C, R, E>(
    recording: &mut Option<(C, Instant, bool)>,
    last_repeat: &mut Option<Instant>,
    now: Instant,
    transcribe: impl FnOnce(C) -> Result<R, E>,
) -> Option<Result<R, E>> {
    let due = recording.as_ref().is_some_and(|(_, _, hold_mode)| {
        !hold_mode
            && last_repeat.is_some_and(|last| now.duration_since(last) >= FALLBACK_RELEASE_TIMEOUT)
    });
    if !due {
        return None;
    }
    let (capture, _, _) = recording.take().expect("due capture exists");
    *last_repeat = None;
    Some(transcribe(capture))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VoiceKeyAction {
    Cancel,
    Exit,
    Ignore,
}

fn voice_key_action(code: KeyCode, modifiers: KeyModifiers) -> VoiceKeyAction {
    if code == KeyCode::Esc
        || (modifiers.contains(KeyModifiers::CONTROL) && matches!(code, KeyCode::Char('c' | 'C')))
    {
        VoiceKeyAction::Cancel
    } else if modifiers.contains(KeyModifiers::CONTROL) && matches!(code, KeyCode::Char('d' | 'D'))
    {
        VoiceKeyAction::Exit
    } else {
        VoiceKeyAction::Ignore
    }
}

fn handle_voice_job_key(
    job: &VoiceJob,
    code: KeyCode,
    modifiers: KeyModifiers,
    exit_after_voice: &mut bool,
    status: &mut Option<String>,
) {
    match voice_key_action(code, modifiers) {
        VoiceKeyAction::Cancel => {
            job.cancel();
            *status = Some("Cancellation requested; stopping local transcription...".into());
        }
        VoiceKeyAction::Exit => {
            *exit_after_voice = true;
            job.cancel();
            *status = Some("Stopping local transcription before exit...".into());
        }
        VoiceKeyAction::Ignore => {}
    }
}

fn failure(error: impl ToString) -> io::Error {
    io::Error::other(error.to_string())
}

/// Why the CLI asks for a new Asodya sign-in (cortex_cli#21). The OS keyring
/// and the Asodya account are different mechanisms, so a keyring failure is
/// named instead of silently starting a new sign-in.
fn sign_in_reason(restored: &Result<bool, AuthFailure>) -> Option<&'static str> {
    match restored {
        Err(AuthFailure::Keyring) => Some(
            "The OS keyring did not give Cortex its saved Asodya session. On macOS, choose Always Allow when Keychain asks. On Linux, unlock the keyring. Only this sign-in needs your Asodya password.",
        ),
        Err(AuthFailure::Invalid) => {
            Some("The saved Asodya session was not valid and was removed.")
        }
        _ => None,
    }
}

fn session() -> io::Result<Arc<Session>> {
    let gateway = GatewayClient::new(settings::GATEWAY_URL).map_err(failure)?;
    let mut service = AuthService::new(gateway, OsSessionStore);
    let restored = service.restore();
    if !restored.as_ref().copied().unwrap_or(false) {
        let reason = sign_in_reason(&restored);
        if !io::stdin().is_terminal() {
            return Err(failure(match reason {
                Some(reason) => {
                    format!("{reason}\nSign in first with cortex login in an interactive terminal.")
                }
                None => "Sign in first with cortex login in an interactive terminal.".into(),
            }));
        }
        let pending = service.start().map_err(failure)?;
        let link = login_context::browser_url(pending).map_err(failure)?;
        let mut out = io::stderr().lock();
        if let Some(reason) = reason {
            writeln!(out, "{reason}")?;
        }
        writeln!(
            out,
            "Sign in to Cortex. Match code: {}\nContinue only if the browser shows this code.\n{link}",
            pending.match_code
        )?;
        finish_from_input(&mut service, &mut io::stdin().lock(), &mut out)?;
    }
    service
        .session
        .take()
        .map(Arc::new)
        .ok_or_else(|| failure(AuthFailure::Cancelled))
}

enum PublishMessage {
    Event(RemoteEventKind, Value),
    Terminal(Value),
    Flush(mpsc::SyncSender<()>),
    Stop,
}

#[derive(Clone)]
struct RemoteTurnContext {
    state: Arc<Mutex<RemoteTurnState>>,
    binding_ready: Arc<Condvar>,
}

#[derive(Clone)]
struct RemoteTurnPublisher {
    publisher: RemotePublisher,
    context: Option<RemoteTurnContext>,
}

#[derive(Default)]
struct RemoteTurnState {
    turn_id: Option<String>,
    chat_session_id: Option<String>,
    command_id: Option<u64>,
    outcome: Option<RemoteTurnOutcome>,
    terminal_taken: bool,
    parent_error_published: bool,
    binding_pending: bool,
    binding_result: Option<bool>,
}

enum RemoteTurnOutcome {
    Complete {
        session_id: Option<String>,
        output_id: Option<String>,
        total_ms: Option<u64>,
    },
    Error(String),
    Incomplete(String),
}

impl RemoteTurnContext {
    fn new(output_id: Option<&str>, command_id: Option<u64>) -> Self {
        let turn_id = output_id.filter(|id| valid_id(id)).map(str::to_owned);
        Self {
            state: Arc::new(Mutex::new(RemoteTurnState {
                turn_id,
                chat_session_id: None,
                command_id,
                outcome: None,
                terminal_taken: false,
                parent_error_published: false,
                binding_pending: false,
                binding_result: None,
            })),
            binding_ready: Arc::new(Condvar::new()),
        }
    }

    fn observe_event(&self, event: &StreamEvent) -> Option<String> {
        let receipt = event.name == "stage"
            && event.data["stage"] == "accept"
            && event.data["status"] == "started";
        let output = if receipt || event.name == "done" {
            event.data["output_id"]
                .as_str()
                .filter(|id| valid_id(id))
                .map(str::to_owned)
        } else {
            None
        };
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if receipt {
            state.binding_pending = true;
            state.binding_result = None;
            if state.chat_session_id.is_none()
                && let Some(session_id) =
                    event.data["session_id"].as_str().filter(|id| valid_id(id))
            {
                state.chat_session_id = Some(session_id.to_owned());
            }
        }
        if state.turn_id.is_none() {
            state.turn_id = output;
        }
        state.turn_id.clone()
    }

    fn set_turn_id(&self, output_id: Option<&str>) {
        let Some(output_id) = output_id.filter(|id| valid_id(id)) else {
            return;
        };
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.turn_id.is_none() {
            state.turn_id = Some(output_id.to_owned());
        }
    }

    fn turn_id(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .turn_id
            .clone()
    }

    fn command_id(&self) -> Option<u64> {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .command_id
    }

    fn accepted_chat_for(&self, event: &StreamEvent) -> Option<String> {
        if event.name != "stage"
            || event.data["stage"] != "accept"
            || event.data["status"] != "started"
        {
            return None;
        }
        let session_id = event.data["session_id"].as_str()?;
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        (valid_id(session_id) && state.chat_session_id.as_deref() == Some(session_id))
            .then(|| session_id.to_owned())
    }

    fn resolve_binding(&self, bound: bool) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.binding_pending = false;
        state.binding_result = Some(bound);
        self.binding_ready.notify_all();
    }

    fn wait_for_binding(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let (state, _) = self
            .binding_ready
            .wait_timeout_while(state, Duration::from_secs(25), |state| {
                state.binding_pending
            })
            .unwrap_or_else(|error| error.into_inner());
        !state.binding_pending && state.binding_result.unwrap_or(true)
    }

    fn fail_pending_binding(&self) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.binding_pending {
            state.binding_pending = false;
            state.binding_result = Some(false);
            self.binding_ready.notify_all();
        }
    }

    fn mark_parent_error_published(&self) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.parent_error_published {
            false
        } else {
            state.parent_error_published = true;
            true
        }
    }

    fn record(&self, outcome: RemoteTurnOutcome) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if !state.terminal_taken && state.outcome.is_none() {
            state.outcome = Some(outcome);
        }
    }

    fn ensure_terminal_outcome(&self) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if !state.terminal_taken && state.outcome.is_none() {
            state.outcome = Some(RemoteTurnOutcome::Incomplete(
                "The turn ended before a stream outcome was received.".into(),
            ));
        }
    }

    fn record_failure(&self, error: ChatFailure) {
        let message = error.to_string();
        match error {
            ChatFailure::Connection | ChatFailure::IncompleteStream => {
                self.record(RemoteTurnOutcome::Incomplete(message));
            }
            _ => self.record(RemoteTurnOutcome::Error(message)),
        }
    }

    fn take_terminal(&self) -> Option<Value> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.terminal_taken {
            return None;
        }
        let outcome = state.outcome.take()?;
        state.terminal_taken = true;
        let mut payload = match outcome {
            RemoteTurnOutcome::Complete {
                session_id,
                output_id,
                total_ms,
            } => json!({
                "status": "complete",
                "session_id": session_id,
                "output_id": output_id,
                "total_ms": total_ms
            }),
            RemoteTurnOutcome::Error(message) => json!({
                "status": "error",
                "message": message
            }),
            RemoteTurnOutcome::Incomplete(message) => json!({
                "status": "incomplete",
                "message": message
            }),
        };
        if let Some(turn_id) = state.turn_id.as_ref() {
            payload["turn_id"] = json!(turn_id);
        }
        Some(payload)
    }
}

fn publish_turn_event(
    publisher: Option<&RemotePublisher>,
    kind: RemoteEventKind,
    mut payload: Value,
    turn_id: Option<&str>,
) {
    let Some(publisher) = publisher else { return };
    if let Some(turn_id) = turn_id.filter(|id| valid_id(id)) {
        payload["turn_id"] = json!(turn_id);
    }
    publisher.publish(kind, payload);
}

fn publish_turn_terminal(publisher: Option<&RemotePublisher>, context: Option<&RemoteTurnContext>) {
    let (Some(publisher), Some(context)) = (publisher, context) else {
        return;
    };
    if let Some(payload) = context.take_terminal() {
        publisher.publish_terminal(payload);
    }
}

fn is_transient_remote_error(error: &ChatFailure) -> bool {
    matches!(
        error,
        ChatFailure::Connection
            | ChatFailure::IncompleteStream
            | ChatFailure::HttpStatus(500 | 502 | 503 | 504)
            | ChatFailure::Rejected(Some(500 | 502 | 503 | 504))
    )
}

fn is_permanent_remote_session_error(error: &ChatFailure) -> bool {
    matches!(
        error,
        ChatFailure::Unauthorized | ChatFailure::ChatDeleted | ChatFailure::Rejected(Some(404 | 410))
    )
}

fn deliver_remote_event_with_retry(
    mut post: impl FnMut(&Value) -> Result<(), ChatFailure>,
    payload: &Value,
    failed: &AtomicBool,
    mut wait: impl FnMut(Duration),
) -> bool {
    for attempt in 0..2 {
        match post(payload) {
            Ok(()) => {
                failed.store(false, Ordering::Relaxed);
                return true;
            }
            Err(error) if is_permanent_remote_session_error(&error) => {
                failed.store(true, Ordering::Relaxed);
                return false;
            }
            Err(error) if is_transient_remote_error(&error) && attempt == 0 => {
                wait(Duration::from_millis(150));
            }
            Err(_) => {
                // Keep publisher active for later events (accept, answer_part,
                // parent_error, turn_end) instead of latching failed permanently.
                return false;
            }
        }
    }
    false
}

fn deliver_terminal_with_retry(
    payload: &Value,
    mut deliver: impl FnMut(&Value) -> Result<(), ChatFailure>,
    mut wait: impl FnMut(Duration),
) -> bool {
    const RETRY_DELAYS: [Duration; 2] = [Duration::from_millis(250), Duration::from_millis(750)];
    let retry_safe = payload["turn_id"].as_str().is_some_and(valid_id);
    let attempts = if retry_safe {
        RETRY_DELAYS.len() + 1
    } else {
        1
    };
    for attempt in 0..attempts {
        match deliver(payload) {
            Ok(()) => return true,
            Err(ChatFailure::Connection | ChatFailure::IncompleteStream)
            | Err(ChatFailure::Rejected(Some(500 | 502 | 503 | 504))) => {}
            Err(_) => return false,
        }
        if attempt + 1 < attempts
            && let Some(delay) = RETRY_DELAYS.get(attempt)
        {
            wait(*delay);
        }
    }
    false
}

fn cleanup_remote_turn(
    finish_pending: &mut bool,
    finished: bool,
    receiver: &mut Option<mpsc::Receiver<Result<StreamEvent, ChatFailure>>>,
    child_tracker: &mut Option<BoundChildTracker>,
    child_state: &mut Option<ChatState>,
    publisher: Option<&RemotePublisher>,
    context: Option<&RemoteTurnContext>,
) -> bool {
    if cleanup_finished_turn(
        finish_pending,
        finished,
        receiver,
        child_tracker,
        child_state,
    ) {
        if let Some(context) = context {
            context.ensure_terminal_outcome();
        }
        publish_turn_terminal(publisher, context);
        true
    } else {
        false
    }
}

#[derive(Clone)]
struct RemotePublisher {
    sender: mpsc::SyncSender<PublishMessage>,
    failed: Arc<AtomicBool>,
}

impl RemotePublisher {
    fn publish(&self, kind: RemoteEventKind, payload: Value) {
        if self.failed.load(Ordering::Relaxed) {
            return;
        }
        if let Err(mpsc::TrySendError::Disconnected(_)) =
            self.sender.try_send(PublishMessage::Event(kind, payload))
        {
            self.failed.store(true, Ordering::Relaxed);
        }
    }

    fn publish_terminal(&self, payload: Value) {
        if self.sender.send(PublishMessage::Terminal(payload)).is_err() {
            self.failed.store(true, Ordering::Relaxed);
        }
    }

    fn flush(&self) {
        let (sender, receiver) = mpsc::sync_channel(1);
        if self.sender.send(PublishMessage::Flush(sender)).is_ok() {
            let _ = receiver.recv_timeout(Duration::from_secs(5));
        }
    }

    fn stop(&self) {
        let _ = self.sender.try_send(PublishMessage::Stop);
    }
}

struct RemoteSessionGuard {
    api: Arc<CortexClient>,
    commands: Arc<dyn RemoteCommandApi>,
    registered: bool,
    session_id: String,
    bound_chat_session_id: Option<String>,
    receiver: mpsc::Receiver<RemoteEvent>,
    cursor: Arc<AtomicU64>,
    listener_online: Arc<AtomicBool>,
    publisher: RemotePublisher,
    stop: Arc<AtomicBool>,
}

/// A local action binding is not a phone listener/publisher. Registration is
/// deferred until a permitted action needs the existing server-owned binding.
type SessionHeartbeat = (mpsc::Receiver<Result<(), ChatFailure>>, JoinHandle<()>);

struct LocalActionSession {
    api: Option<Arc<CortexClient>>,
    session_id: Option<String>,
    next_heartbeat: Instant,
    heartbeat_job: Option<SessionHeartbeat>,
    heartbeat_failed: bool,
    heartbeat_reported_failed: bool,
    heartbeat_error: Option<ChatFailure>,
}

#[derive(Default)]
struct InteractiveRuntime {
    attachments: Vec<ChatAttachment>,
    mode: ExecutionMode,
    web: bool,
    phone_api: Option<Arc<CortexClient>>,
    remote_at_start: bool,
    action_api: Option<Arc<CortexClient>>,
}

impl LocalActionSession {
    fn new(api: Option<Arc<CortexClient>>) -> Self {
        Self {
            api,
            session_id: None,
            next_heartbeat: Instant::now(),
            heartbeat_job: None,
            heartbeat_failed: false,
            heartbeat_reported_failed: false,
            heartbeat_error: None,
        }
    }
    fn ensure(&mut self) -> Result<&str, ChatFailure> {
        if self.session_id.is_none() {
            let session = self
                .api
                .as_ref()
                .ok_or(ChatFailure::InvalidInput)?
                .register_local_session()?;
            self.session_id = Some(session.session_id);
            self.next_heartbeat = Instant::now() + Duration::from_secs(15);
        }
        self.heartbeat()?;
        if self.heartbeat_failed {
            return Err(self.heartbeat_error.unwrap_or(ChatFailure::Connection));
        }
        self.session_id
            .as_deref()
            .ok_or(ChatFailure::InvalidResponse)
    }
    fn take_connection_change(&mut self) -> Option<bool> {
        if self.heartbeat_failed == self.heartbeat_reported_failed {
            return None;
        }
        self.heartbeat_reported_failed = self.heartbeat_failed;
        Some(!self.heartbeat_failed)
    }
    fn heartbeat(&mut self) -> Result<(), ChatFailure> {
        if let Some((receiver, _)) = self.heartbeat_job.as_ref() {
            let result = match receiver.try_recv() {
                Ok(result) => Some(result),
                Err(mpsc::TryRecvError::Disconnected) => Some(Err(ChatFailure::Connection)),
                Err(mpsc::TryRecvError::Empty) => None,
            };
            if let Some(result) = result {
                if let Some((_, worker)) = self.heartbeat_job.take() {
                    let _ = worker.join();
                }
                self.heartbeat_failed = result.is_err();
                self.heartbeat_error = result.err();
                self.next_heartbeat = Instant::now() + Duration::from_secs(15);
                return result;
            }
            return Ok(());
        }
        if Instant::now() < self.next_heartbeat {
            return Ok(());
        }
        if let (Some(api), Some(id)) = (&self.api, &self.session_id) {
            // Back off even on failure; do not spin or replace an action
            // binding whose previous operation may already have taken effect.
            self.next_heartbeat = Instant::now() + Duration::from_secs(15);
            let (sender, receiver) = mpsc::channel();
            let api = api.clone();
            let id = id.clone();
            let worker = thread::spawn(move || {
                let _ = sender.send(api.heartbeat_session(&id));
            });
            self.heartbeat_job = Some((receiver, worker));
        }
        Ok(())
    }
}

fn refresh_local_execution_indicator(
    session: &mut LocalActionSession,
    surface: &mut Surface,
) -> bool {
    surface.set_executor_degraded(session.heartbeat_failed);
    let Some(connected) = session.take_connection_change() else {
        return false;
    };
    if connected {
        surface.diagnostic("Local execution connection restored.");
    } else if let Some(error) = session.heartbeat_error {
        surface.diagnostic(&format!(
            "Local execution connection interrupted: {error}. Existing actions are not repeated."
        ));
    }
    true
}

impl Drop for LocalActionSession {
    fn drop(&mut self) {
        if let Some((_, worker)) = self.heartbeat_job.take() {
            let _ = worker.join();
        }
        if let (Some(api), Some(id)) = (&self.api, &self.session_id) {
            let _ = api.unregister_remote_session(id);
        }
    }
}

fn action_session_for(
    remote: Option<&RemoteSessionGuard>,
    local: &mut LocalActionSession,
    request: Option<&crate::domain::models::tools::ToolRequest>,
    mode: ExecutionMode,
) -> Result<Option<String>, ChatFailure> {
    if let Some(remote) = remote {
        return Ok(Some(remote.session_id.clone()));
    }
    if mode != ExecutionMode::ReadOnly
        && request.is_some_and(|request| {
            matches!(
                request.name,
                ToolName::ReplaceFileContent | ToolName::RunCommand | ToolName::InvokeSubagent
            )
        })
    {
        return local.ensure().map(|id| Some(id.to_owned()));
    }
    Ok(local.session_id.clone())
}

trait RemoteCommandApi: Send + Sync {
    fn chat_api(&self) -> &dyn ChatApi;
    fn cancel_output(&self, chat: &str, output: &str) -> Result<(), ChatFailure>;
    fn acknowledge_command(&self, session: &str, id: u64, status: &str) -> Result<(), ChatFailure>;
}

impl RemoteCommandApi for CortexClient {
    fn chat_api(&self) -> &dyn ChatApi {
        self
    }
    fn cancel_output(&self, chat: &str, output: &str) -> Result<(), ChatFailure> {
        self.cancel(chat, output)
    }
    fn acknowledge_command(&self, session: &str, id: u64, status: &str) -> Result<(), ChatFailure> {
        self.acknowledge_remote_command(session, id, status)
    }
}

#[derive(Default)]
struct TurnControl {
    active: bool,
    stop_requested: bool,
    cancel_pending: bool,
    paused: bool,
}

struct ActionWorker {
    cancel: Option<Arc<AtomicBool>>,
    result: Option<mpsc::Receiver<Result<String, crate::domain::services::tools::ToolError>>>,
    thread: Option<JoinHandle<()>>,
    progress_thread: Option<JoinHandle<()>>,
    retry_at: Instant,
    cancel_command: Option<u64>,
    owned_action_id: Option<String>,
    owned_call_id: Option<String>,
    owned_approval: Option<bool>,
    action_started: Option<Instant>,
    result_elapsed: Option<Duration>,
    progress_stop: Option<Arc<AtomicBool>>,
    progress_failed: Option<Arc<AtomicBool>>,
    progress_deadline: Option<Arc<std::sync::Mutex<Option<Instant>>>>,
}

#[derive(Clone)]
struct ApprovalProgressTarget {
    chat: String,
    output: String,
    request: crate::domain::models::tools::ToolRequest,
    action_id: String,
}
fn approval_progress_target(
    parent: &ChatState,
    child: Option<&ChatState>,
) -> Option<ApprovalProgressTarget> {
    for state in child.into_iter().chain(std::iter::once(parent)) {
        let Some((chat, output)) = state.chat_id.as_ref().zip(state.output_id.as_ref()) else {
            continue;
        };
        let (request, action_id) = if let Some(action) = state
            .pending_action
            .as_ref()
            .filter(|a| a.completed_result.is_none())
        {
            (action.request.clone(), action.receipt.action_id.clone())
        } else if let Some(decision) = state.pending_decision.as_ref() {
            (decision.request.clone(), decision.request.call_id.clone())
        } else if let Some(delegation) = state.pending_delegation.as_ref() {
            (delegation.clone(), delegation.call_id.clone())
        } else {
            continue;
        };
        return Some(ApprovalProgressTarget {
            chat: chat.clone(),
            output: output.clone(),
            request,
            action_id,
        });
    }
    None
}
fn sync_approval_progress(
    api: &dyn ChatApi,
    parent: &ChatState,
    child: Option<&ChatState>,
    worker: &mut ActionWorker,
) {
    // A claimed or executing OS effect keeps its existing worker and receipt.
    if worker.thread.is_some() || worker.result.is_some() {
        return;
    }
    let target = approval_progress_target(parent, child);
    if target
        .as_ref()
        .is_some_and(|target| worker.owns_progress(&target.action_id, &target.request.call_id))
    {
        return;
    }
    // Presence of a progress thread is insufficient: parent/child and decision
    // transitions must stop/join the previous owner before starting the next.
    if worker.progress_thread.is_some() {
        worker.cancel();
        worker.join();
    }
    if let (Some(target), Some(progress_api)) = (target, api.clone_for_progress()) {
        worker.start_approval_progress(
            progress_api,
            target.chat,
            target.output,
            target.request,
            target.action_id,
        );
    }
}

fn progress_state_is_live(state: &str) -> bool {
    matches!(
        state,
        "awaiting_approval" | "awaiting_decision" | "awaiting_delegation" | "running"
    )
}

fn transient_progress_delay(error: ChatFailure, attempt: u32) -> Option<Duration> {
    let minimum = Duration::from_secs(1u64.checked_shl(attempt.min(4)).unwrap_or(16).min(10));
    match error {
        ChatFailure::ProgressRetry { retry_after_ms, .. } => {
            Some(minimum.max(Duration::from_millis(retry_after_ms)))
        }
        ChatFailure::Connection | ChatFailure::HttpStatus(429 | 502 | 503 | 504) => Some(minimum),
        _ => None,
    }
}
fn wait_progress_retry(stop: &AtomicBool, delay: Duration) -> bool {
    let end = Instant::now()
        .checked_add(delay)
        .unwrap_or_else(Instant::now);
    while Instant::now() < end {
        if stop.load(Ordering::Acquire) {
            return false;
        }
        thread::sleep(
            end.saturating_duration_since(Instant::now())
                .min(Duration::from_millis(50)),
        );
    }
    !stop.load(Ordering::Acquire)
}

fn tighten_progress_deadline(
    prior: Option<Instant>,
    now: Instant,
    remaining_ms: u64,
) -> Option<Instant> {
    let candidate = now.checked_add(Duration::from_millis(remaining_ms))?;
    Some(prior.map_or(candidate, |deadline| deadline.min(candidate)))
}

fn progress_deadline_for_state(
    state: &str,
    prior: Option<Instant>,
    request_started: Instant,
    remaining_ms: u64,
) -> Option<Instant> {
    if state == "running" {
        tighten_progress_deadline(prior, request_started, remaining_ms)
    } else {
        prior
    }
}

fn progress_matches_action(
    active: bool,
    owned_action: Option<&str>,
    owned_call: Option<&str>,
    action_id: &str,
    call_id: &str,
) -> bool {
    active && owned_action == Some(action_id) && owned_call == Some(call_id)
}

fn prior_action_deadline(reuse_progress: bool, prior: Option<Instant>) -> Option<Instant> {
    reuse_progress.then_some(prior).flatten()
}

impl Default for ActionWorker {
    fn default() -> Self {
        Self {
            cancel: None,
            result: None,
            thread: None,
            progress_thread: None,
            retry_at: Instant::now(),
            cancel_command: None,
            owned_action_id: None,
            owned_call_id: None,
            owned_approval: None,
            action_started: None,
            result_elapsed: None,
            progress_stop: None,
            progress_failed: None,
            progress_deadline: None,
        }
    }
}

impl ActionWorker {
    fn start_approval_progress(
        &mut self,
        api: Arc<dyn ChatApi>,
        chat: String,
        output: String,
        request: crate::domain::models::tools::ToolRequest,
        action_id: String,
    ) {
        self.start_approval_progress_with_interval(
            api,
            chat,
            output,
            request,
            action_id,
            Duration::from_secs(10),
        );
    }

    fn start_approval_progress_with_interval(
        &mut self,
        api: Arc<dyn ChatApi>,
        chat: String,
        output: String,
        request: crate::domain::models::tools::ToolRequest,
        action_id: String,
        interval: Duration,
    ) {
        if self.progress_thread.is_some() {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let failed = Arc::new(AtomicBool::new(false));
        let deadline: Arc<std::sync::Mutex<Option<Instant>>> =
            Arc::new(std::sync::Mutex::new(None));
        let worker_cancel = cancel.clone();
        let worker_stop = stop.clone();
        let worker_failed = failed.clone();
        let worker_deadline = deadline.clone();
        let owned_call_id = request.call_id.clone();
        let handle = thread::spawn(move || {
            let mut retry_attempt = 0u32;
            let mut retry_until = Instant::now() + Duration::from_secs(100);
            loop {
                if worker_stop.load(Ordering::Acquire) {
                    return;
                }
                let request_started = Instant::now();
                let receipt = match api.report_tool_progress(&chat, &output, &request) {
                    Ok(receipt)
                        if receipt.protocol_version == 1
                            && receipt.session_id == chat
                            && receipt.output_id == output
                            && receipt.call_id == request.call_id
                            && receipt.name == request.name.as_str()
                            && progress_state_is_live(&receipt.state)
                            && receipt.remaining_ms > 0 =>
                    {
                        receipt
                    }
                    Err(error) if transient_progress_delay(error, retry_attempt).is_some() => {
                        let delay = transient_progress_delay(error, retry_attempt)
                            .expect("matched transient error");
                        if delay >= retry_until.saturating_duration_since(Instant::now()) {
                            worker_failed.store(true, Ordering::Release);
                            worker_cancel.store(true, Ordering::Release);
                            return;
                        }
                        retry_attempt = retry_attempt.saturating_add(1);
                        if !wait_progress_retry(&worker_stop, delay) {
                            return;
                        }
                        continue;
                    }
                    _ => {
                        worker_failed.store(true, Ordering::Release);
                        worker_cancel.store(true, Ordering::Release);
                        return;
                    }
                };
                retry_attempt = 0;
                retry_until = (request_started + Duration::from_millis(receipt.remaining_ms))
                    .min(Instant::now() + Duration::from_secs(100));
                let candidate = worker_deadline.lock().ok().and_then(|prior| {
                    progress_deadline_for_state(
                        &receipt.state,
                        *prior,
                        request_started,
                        receipt.remaining_ms,
                    )
                });
                if receipt.state == "running" && candidate.is_none() {
                    worker_failed.store(true, Ordering::Release);
                    worker_cancel.store(true, Ordering::Release);
                    return;
                }
                if let Ok(mut saved) = worker_deadline.lock() {
                    if let Some(candidate) = candidate {
                        *saved = Some(candidate);
                    }
                } else {
                    worker_failed.store(true, Ordering::Release);
                    worker_cancel.store(true, Ordering::Release);
                    return;
                }
                let wake_at = Instant::now() + interval;
                while Instant::now() < wake_at {
                    if worker_stop.load(Ordering::Acquire) {
                        return;
                    }
                    thread::sleep(
                        wake_at
                            .saturating_duration_since(Instant::now())
                            .min(Duration::from_millis(50)),
                    );
                }
                if worker_deadline
                    .lock()
                    .ok()
                    .and_then(|saved| *saved)
                    .is_some_and(|deadline| Instant::now() >= deadline)
                {
                    worker_failed.store(true, Ordering::Release);
                    worker_cancel.store(true, Ordering::Release);
                    return;
                }
            }
        });
        self.cancel = Some(cancel);
        self.progress_stop = Some(stop);
        self.progress_failed = Some(failed);
        self.progress_deadline = Some(deadline);
        self.progress_thread = Some(handle);
        self.owned_action_id = Some(action_id);
        self.owned_call_id = Some(owned_call_id);
        self.owned_approval = None;
    }

    fn start(
        &mut self,
        request: crate::domain::models::tools::ToolRequest,
        preimage: crate::domain::services::tools::ActionPreimage,
        action_id: String,
        approved: bool,
        deadline: Instant,
        progress: Option<(
            Arc<dyn ChatApi>,
            String,
            String,
            crate::domain::models::tools::ToolRequest,
        )>,
        process_registry: crate::domain::services::tools::ManagedProcessRegistry,
    ) {
        let reuse_progress = progress_matches_action(
            self.progress_thread.is_some(),
            self.owned_action_id.as_deref(),
            self.owned_call_id.as_deref(),
            &action_id,
            &request.call_id,
        );
        let prior_deadline = prior_action_deadline(
            reuse_progress,
            self.progress_deadline
                .as_ref()
                .and_then(|saved| saved.lock().ok().and_then(|value| *value)),
        );
        if !reuse_progress {
            self.cancel();
            self.join();
        }
        let deadline = prior_deadline.map_or(deadline, |prior| prior.min(deadline));
        let owned_call_id = request.call_id.clone();
        let cancel = if reuse_progress {
            self.cancel
                .as_ref()
                .cloned()
                .unwrap_or_else(|| Arc::new(AtomicBool::new(false)))
        } else {
            Arc::new(AtomicBool::new(false))
        };
        let worker_cancel = cancel.clone();
        let (sender, receiver) = mpsc::channel();
        let progress_stop = Arc::new(AtomicBool::new(false));
        let progress_failed = Arc::new(AtomicBool::new(false));
        let heartbeat_stop = progress_stop.clone();
        let heartbeat_failed = progress_failed.clone();
        let heartbeat_cancel = cancel.clone();
        let heartbeat =
            (!reuse_progress)
                .then_some(progress)
                .flatten()
                .map(|(api, chat, output, request)| {
                    thread::spawn(move || {
                        while !heartbeat_stop.load(Ordering::Acquire) {
                            for _ in 0..20 {
                                if heartbeat_stop.load(Ordering::Acquire) {
                                    return;
                                }
                                thread::sleep(Duration::from_millis(500));
                            }
                            if heartbeat_stop.load(Ordering::Acquire) {
                                return;
                            }
                            match api.report_tool_progress(&chat, &output, &request) {
                                Ok(receipt)
                                    if receipt.state == "running" && receipt.remaining_ms > 0 => {}
                                _ => {
                                    heartbeat_failed.store(true, Ordering::Release);
                                    heartbeat_cancel.store(true, Ordering::Release);
                                    return;
                                }
                            }
                        }
                    })
                });
        let handle = thread::spawn(move || {
            let result =
                crate::domain::services::tools::execute_approved_action_with_deadline_and_registry(
                    &request,
                    &preimage,
                    &worker_cancel,
                    deadline,
                    Some(&process_registry),
                );
            let _ = sender.send(result);
        });
        self.cancel = Some(cancel);
        self.result = Some(receiver);
        self.thread = Some(handle);
        if let Some(heartbeat) = heartbeat {
            // Join the progress loop during the same bounded worker cleanup.
            self.progress_thread = Some(heartbeat);
        }
        if !reuse_progress {
            self.progress_stop = Some(progress_stop);
            self.progress_failed = Some(progress_failed);
            self.progress_deadline = None;
        }
        self.retry_at = Instant::now();
        self.owned_action_id = Some(action_id);
        self.owned_call_id = Some(owned_call_id);
        self.owned_approval = Some(approved);
        self.action_started = Some(Instant::now());
        self.result_elapsed = None;
    }

    fn owns_approval(&self, action_id: &str, call_id: &str, approved: bool) -> bool {
        self.owned_action_id.as_deref() == Some(action_id)
            && self.owned_call_id.as_deref() == Some(call_id)
            && self.owned_approval == Some(approved)
    }

    fn owns_progress(&self, action_id: &str, call_id: &str) -> bool {
        progress_matches_action(
            true,
            self.owned_action_id.as_deref(),
            self.owned_call_id.as_deref(),
            action_id,
            call_id,
        )
    }

    fn cancel(&self) {
        if let Some(cancel) = &self.cancel {
            cancel.store(true, Ordering::Release);
        }
        if let Some(stop) = &self.progress_stop {
            stop.store(true, Ordering::Release);
        }
    }

    fn take_result(&mut self) -> Option<Result<String, crate::domain::services::tools::ToolError>> {
        let receiver = self.result.as_ref()?;
        match receiver.try_recv() {
            Ok(result) => {
                self.result = None;
                self.join();
                self.cancel = None;
                self.result_elapsed = self.action_started.take().map(|start| start.elapsed());
                Some(result)
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.result = None;
                self.join();
                self.cancel = None;
                Some(Err(crate::domain::services::tools::ToolError::ReadFailed))
            }
            Err(mpsc::TryRecvError::Empty) => None,
        }
    }

    fn join(&mut self) {
        if let Some(stop) = &self.progress_stop {
            stop.store(true, Ordering::Release);
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.progress_thread.take() {
            let _ = handle.join();
        }
        self.progress_deadline = None;
    }
}

impl Drop for ActionWorker {
    fn drop(&mut self) {
        self.cancel();
        self.join();
    }
}

struct RemoteCommandQueue {
    pending: VecDeque<RemoteEvent>,
    seen: HashSet<u64>,
    prompts: VecDeque<QueuedRemotePrompt>,
    retry_at: Instant,
    retry_attempt: u32,
}

struct QueuedRemotePrompt {
    attachments: Vec<ChatAttachment>,
    source: &'static str,
    command_id: u64,
    text: String,
    file_ids: Vec<String>,
}

fn queued_remote_prompt(event: &RemoteEvent) -> Option<QueuedRemotePrompt> {
    event
        .prompt()
        .ok()
        .map(|(text, file_ids)| QueuedRemotePrompt {
            source: match event.payload.get("source").and_then(|s| s.as_str()) {
                Some("phone") => "Phone",
                Some("web") => "Web",
                _ => "Remote",
            },
            command_id: event.id,
            text: text.to_owned(),
            attachments: event.payload["attachments"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|entry| serde_json::from_value::<ChatAttachment>(entry.clone()).ok())
                .filter(|file| file_ids.contains(&file.file_id))
                .collect(),
            file_ids,
        })
}

impl Default for RemoteCommandQueue {
    fn default() -> Self {
        Self {
            pending: VecDeque::new(),
            seen: HashSet::new(),
            prompts: VecDeque::new(),
            retry_at: Instant::now(),
            retry_attempt: 0,
        }
    }
}

impl RemoteSessionGuard {
    fn start(
        api: Arc<CortexClient>,
        chat_id: Option<&str>,
        out: &mut impl Write,
    ) -> io::Result<Self> {
        let mut guard = Self::register(api)?;
        if let Some(chat_id) = chat_id {
            guard.bind_chat(chat_id)?;
        }
        writeln!(out, "Remote control is active for this session.")?;
        Ok(guard)
    }

    fn register(api: Arc<CortexClient>) -> io::Result<Self> {
        let session = api.register_remote_session().map_err(failure)?;
        let session_id = session.session_id;
        let bound_chat_session_id = session.chat_session_id;
        let (sender, receiver) = mpsc::channel();
        let cursor = Arc::new(AtomicU64::new(0));
        let listener_online = Arc::new(AtomicBool::new(true));
        let stop = Arc::new(AtomicBool::new(false));
        let failed = Arc::new(AtomicBool::new(false));
        let (publish_sender, publish_receiver) = mpsc::sync_channel(128);
        let publisher = RemotePublisher {
            sender: publish_sender,
            failed: failed.clone(),
        };
        let guard = Self {
            api: api.clone(),
            commands: api,
            registered: true,
            session_id,
            bound_chat_session_id,
            receiver,
            cursor,
            listener_online,
            publisher,
            stop,
        };

        let listener_api = guard.api.clone();
        let listener_session = guard.session_id.clone();
        let listener_cursor = guard.cursor.clone();
        let listener_online_flag = guard.listener_online.clone();
        let listener_stop = guard.stop.clone();
        thread::Builder::new()
            .name("cortex-remote-listener".into())
            .spawn(move || {
                remote_listener(
                    listener_api,
                    listener_session,
                    listener_cursor,
                    sender,
                    listener_online_flag,
                    listener_stop,
                );
            })
            .map_err(failure)?;

        let publish_api = guard.api.clone();
        let publish_session = guard.session_id.clone();
        let publish_failed = failed.clone();
        thread::Builder::new()
            .name("cortex-remote-publisher".into())
            .spawn(move || {
                while let Ok(message) = publish_receiver.recv() {
                    match message {
                        PublishMessage::Event(kind, payload) => {
                            if !publish_failed.load(Ordering::Relaxed) {
                                deliver_remote_event_with_retry(
                                    |body| {
                                        publish_api
                                            .post_remote_event(
                                                &publish_session,
                                                kind,
                                                body.clone(),
                                                None,
                                            )
                                            .map(|_| ())
                                    },
                                    &payload,
                                    &publish_failed,
                                    thread::sleep,
                                );
                            }
                        }
                        PublishMessage::Terminal(payload) => {
                            let delivered = deliver_terminal_with_retry(
                                &payload,
                                |payload| {
                                    publish_api
                                        .post_remote_event(
                                            &publish_session,
                                            RemoteEventKind::TurnEnd,
                                            payload.clone(),
                                            None,
                                        )
                                        .map(|_| ())
                                },
                                thread::sleep,
                            );
                            if !delivered {
                                publish_failed.store(true, Ordering::Relaxed);
                            }
                        }
                        PublishMessage::Flush(reply) => {
                            let _ = reply.send(());
                        }
                        PublishMessage::Stop => break,
                    }
                }
            })
            .map_err(failure)?;

        Ok(guard)
    }

    fn bind_chat(&mut self, chat_session_id: &str) -> io::Result<()> {
        if !valid_id(chat_session_id) {
            return Err(failure(ChatFailure::InvalidInput));
        }
        if self
            .bound_chat_session_id
            .as_deref()
            .is_some_and(|current| current.eq_ignore_ascii_case(chat_session_id))
        {
            return Ok(());
        }
        let updated = self
            .api
            .bind_remote_chat(
                &self.session_id,
                chat_session_id,
                self.bound_chat_session_id.as_deref(),
            )
            .map_err(failure)?;
        if updated.chat_session_id.as_deref() != Some(chat_session_id) {
            return Err(failure(ChatFailure::InvalidResponse));
        }
        self.bound_chat_session_id = Some(chat_session_id.to_owned());
        Ok(())
    }
}

fn publish_command_catalog(publisher: &RemotePublisher) {
    publisher.publish(RemoteEventKind::Progress, command_catalog_payload());
}

fn command_catalog_payload() -> Value {
    json!({
        "stage": "cli_commands_v1",
        "message": "CLI commands available",
        "command_catalog": slash::remote_catalog(),
    })
}

fn command_result_payload(prompt: &QueuedRemotePrompt, status: &str, message: &str) -> Value {
    const MAX_TEXT_BYTES: usize = 16 * 1024;
    const TRUNCATION_MARKER: &str = "\n[Command result truncated at 16 KiB.]";
    let sanitized = message
        .chars()
        .map(|character| {
            if character == '\n' || character == '\t' || !character.is_control() {
                character
            } else {
                ' '
            }
        })
        .collect::<String>();
    let mut text = if sanitized.len() <= MAX_TEXT_BYTES {
        sanitized
    } else {
        let prefix_limit = MAX_TEXT_BYTES - TRUNCATION_MARKER.len();
        let mut prefix = String::with_capacity(prefix_limit);
        for character in sanitized.chars() {
            if prefix.len() + character.len_utf8() > prefix_limit {
                break;
            }
            prefix.push(character);
        }
        prefix.push_str(TRUNCATION_MARKER);
        prefix
    };
    if text.trim().is_empty() {
        text = "Command completed with no display text.".into();
    }
    let progress_message = match status {
        "completed" => "Command completed",
        "failed" => "Command failed",
        "unsupported" => "Command unavailable",
        _ => "Command finished",
    };
    json!({
        "stage": "cli_command_result_v1",
        "message": progress_message,
        "command_id": prompt.command_id,
        "status": status,
        "command_result": {"version":1,"text":text},
    })
}

#[allow(clippy::too_many_arguments)]
fn reset_active_conversation(
    chat: &mut Option<String>,
    state: &mut ChatState,
    receiver: &mut Option<mpsc::Receiver<Result<StreamEvent, ChatFailure>>>,
    child_tracker: &mut Option<BoundChildTracker>,
    child_state: &mut Option<ChatState>,
    watched_child: &mut Option<String>,
    parent_done_pending: &mut bool,
    finish_pending: &mut bool,
    controls: &mut TurnControl,
    active_remote_turn: &mut Option<RemoteTurnContext>,
    started: &mut Option<Instant>,
    local_attachments: &mut Vec<ChatAttachment>,
    surface: &mut Surface,
    out: &mut impl Write,
    notice: &str,
) -> io::Result<()> {
    let stopped_pids = state.process_registry.shutdown_all();
    *chat = None;
    *state = ChatState::default();
    *receiver = None;
    *child_tracker = None;
    *child_state = None;
    *watched_child = None;
    *parent_done_pending = false;
    *finish_pending = false;
    *controls = TurnControl::default();
    *active_remote_turn = None;
    *started = None;
    local_attachments.clear();
    surface.reset_conversation_state();
    if !stopped_pids.is_empty() {
        let list = stopped_pids
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        surface.text(out, &format!("\nStopped managed background process(es): {list}.\n"))?;
    }
    surface.text(out, notice)
}

#[derive(Debug, PartialEq, Eq)]
enum SlashAction {
    ShowLogs,
    Continue,
    Quit,
    NewChat,
    Resume(String),
    Update(String),
}

fn sorted_cli_chats(
    api: &dyn ChatApi,
) -> Result<Vec<crate::domain::models::chat::ChatSummary>, ChatFailure> {
    let mut chats = api
        .chats()?
        .into_iter()
        .filter(|chat| chat.app_id == "cortex" && chat.chat_origin == "cli")
        .collect::<Vec<_>>();
    chats.sort_by(|a, b| {
        b.updated_at
            .trim_end_matches('Z')
            .trim_end_matches("+00:00")
            .cmp(
                a.updated_at
                    .trim_end_matches('Z')
                    .trim_end_matches("+00:00"),
            )
            .then_with(|| a.session_id.cmp(&b.session_id))
    });
    Ok(chats)
}

fn resume_target(
    selector: &str,
    choices: &[crate::domain::models::chat::ChatSummary],
) -> Result<String, &'static str> {
    if valid_id(selector) {
        return Ok(selector.to_ascii_lowercase());
    }
    let selector = selector.trim();
    if let Ok(index) = selector.parse::<usize>() {
        return index
            .checked_sub(1)
            .and_then(|index| choices.get(index))
            .map(|c| c.session_id.clone())
            .ok_or("Choose a number from the displayed list.");
    }
    if selector.is_empty() {
        return Err("Enter a number, conversation ID, or title.");
    }
    let term = selector.to_lowercase();
    let exact = choices
        .iter()
        .filter(|c| c.title.trim().to_lowercase() == term)
        .collect::<Vec<_>>();
    let matches = if exact.is_empty() {
        choices
            .iter()
            .filter(|c| c.title.trim().to_lowercase().starts_with(&term))
            .collect()
    } else {
        exact
    };
    match matches.as_slice() {
        [chat] => Ok(chat.session_id.clone()),
        [] => Err("No saved conversation matches that title."),
        _ => Err("Several conversations match. Enter more of the title, a number, or the full ID."),
    }
}

fn remote_resume_target(
    selector: &str,
    chats: &[crate::domain::models::chat::ChatSummary],
) -> Result<String, &'static str> {
    if !valid_id(selector) {
        return Err("Use /resume followed by a saved CLI conversation UUID.");
    }
    chats
        .iter()
        .find(|chat| {
            chat.session_id.eq_ignore_ascii_case(selector)
                && chat.app_id == "cortex"
                && chat.chat_origin == "cli"
        })
        .map(|chat| chat.session_id.to_ascii_lowercase())
        .ok_or("That conversation is not in your saved top-level CLI history.")
}

fn resume_menu(chats: &[crate::domain::models::chat::ChatSummary]) -> String {
    let mut lines = vec![format!(
        "Saved conversations   {} of {}",
        chats.len().min(12),
        chats.len()
    )];
    for (index, chat) in chats.iter().take(12).enumerate() {
        let title = clean(&chat.title)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let title = if title.is_empty() { "Untitled" } else { &title };
        let date = clean(&chat.updated_at).replace('T', " ");
        lines.push(format!(
            "\n  [{}] {title}\n      Updated {}\n  {}",
            index + 1,
            date.trim_end_matches('Z'),
            clean(&chat.session_id)
        ));
    }
    lines.join("\n")
}

#[allow(dead_code)]
fn resume_local_date(raw: &str) -> String {
    use chrono::Datelike;
    match chrono::DateTime::parse_from_rfc3339(raw) {
        Ok(date) => {
            let date = date.with_timezone(&chrono::Local);
            date.format(if date.year() == chrono::Local::now().year() {
                "%d %b %H:%M"
            } else {
                "%d %b %Y"
            })
            .to_string()
        }
        Err(_) => "Date unavailable".into(),
    }
}
#[allow(dead_code)]
fn resume_title(text: &str, cells: usize) -> String {
    use unicode_width::UnicodeWidthStr;
    let text = clean(text).split_whitespace().collect::<Vec<_>>().join(" ");
    let text = if text.is_empty() { "Untitled" } else { &text };
    if text.width() <= cells {
        text.into()
    } else if cells == 0 {
        String::new()
    } else {
        format!("{}…", clipped(text, cells - 1))
    }
}
#[allow(dead_code)]
fn resume_menu_lines(
    list: &[&crate::domain::models::chat::ChatSummary],
    selected: usize,
    query: &str,
    width: u16,
    height: u16,
) -> Vec<String> {
    use unicode_width::UnicodeWidthStr;
    let cells = usize::from(width.saturating_sub(1));
    let wide = width >= 64;
    let rows = usize::from(height.saturating_sub(8)).clamp(1, 10);
    let index = selected.saturating_sub(1);
    let start = index
        .saturating_sub(rows - 1)
        .min(list.len().saturating_sub(rows));
    let mut lines = vec![
        format!("Saved conversations ({})", list.len()),
        format!("Search / number: {}", clean(query)),
        format!(
            "{} [0] New conversation",
            if selected == 0 { ">" } else { " " }
        ),
        "─".repeat(cells),
    ];
    let date_width = 17usize;
    let date_column = cells.saturating_sub(date_width);
    if wide {
        lines.push(format!("{}Updated (local)", " ".repeat(date_column)));
    }
    for (idx, chat) in list.iter().enumerate().skip(start).take(rows) {
        let row = idx + 1;
        let prefix = format!("{} [{row}] ", if selected == row { ">" } else { " " });
        let title_width = if wide {
            date_column.saturating_sub(prefix.width() + 2)
        } else {
            cells.saturating_sub(prefix.width())
        };
        let title = resume_title(&chat.title, title_width);
        let mut line = format!("{prefix}{title}");
        if wide {
            line.push_str(&" ".repeat(date_column.saturating_sub(line.width())));
            line.push_str(&resume_local_date(&chat.updated_at));
        }
        lines.push(line);
    }
    if !wide {
        let detail = list
            .get(selected.saturating_sub(1))
            .filter(|_| selected > 0)
            .map(|chat| format!("Updated {} local", resume_local_date(&chat.updated_at)))
            .unwrap_or_else(|| "Start without changing saved chats".into());
        lines.push(detail);
    }
    lines.push(if width >= 32 {
        "↑↓ move · Enter open · Esc back".into()
    } else {
        "↑↓ move · Enter open".into()
    });
    lines.push(if width < 32 {
        "Esc back · PgUp/PgDn".into()
    } else {
        format!(
            "PgUp/PgDn · {}–{} of {}",
            if list.is_empty() { 0 } else { start + 1 },
            (start + rows).min(list.len()),
            list.len()
        )
    });
    lines
        .into_iter()
        .map(|line| clipped(&line, cells))
        .take(usize::from(height.saturating_sub(1)))
        .collect()
}

#[allow(dead_code)]
#[derive(Default)]
struct ResumePicker {
    query: String,
    selected: usize,
    navigated: bool,
}

#[allow(dead_code)]
#[derive(Debug, PartialEq, Eq)]
enum ResumeSelection {
    Cancelled,
    New,
    Chat(String),
}

#[allow(dead_code)]
impl ResumePicker {
    fn key(
        &mut self,
        chats: &[crate::domain::models::chat::ChatSummary],
        key: crossterm::event::KeyEvent,
    ) -> Option<ResumeSelection> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        let list = resume_matches(chats, &self.query);
        let total = list.len() + 1;
        match key.code {
            KeyCode::Home => {
                self.selected = 0;
                self.navigated = true;
            }
            KeyCode::End => {
                self.selected = total.saturating_sub(1);
                self.navigated = true;
            }
            KeyCode::PageUp => {
                self.selected = self.selected.saturating_sub(10);
                self.navigated = true;
            }
            KeyCode::PageDown => {
                self.selected = self
                    .selected
                    .saturating_add(10)
                    .min(total.saturating_sub(1));
                self.navigated = true;
            }
            KeyCode::Up => {
                self.selected = self.selected.checked_sub(1).unwrap_or(total - 1);
                self.navigated = true;
            }
            KeyCode::Down => {
                self.selected = (self.selected + 1) % total;
                self.navigated = true;
            }
            KeyCode::Enter => {
                // Invalid searches cannot implicitly choose New. Arrow selection is explicit.
                if !self.navigated
                    && self.selected == 0
                    && !self.query.is_empty()
                    && self.query != "0"
                {
                    return None;
                }
                return Some(if self.selected == 0 {
                    ResumeSelection::New
                } else {
                    ResumeSelection::Chat(list.get(self.selected - 1)?.session_id.clone())
                });
            }
            KeyCode::Esc => return Some(ResumeSelection::Cancelled),
            KeyCode::Backspace => {
                self.query.pop();
                self.selected = resume_query_selection(chats, &self.query);
                self.navigated = false;
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && !c.is_control() =>
            {
                if self.query.len() < 256 {
                    self.query.push(c);
                    self.selected = resume_query_selection(chats, &self.query);
                    self.navigated = false;
                }
            }
            _ => {}
        }
        None
    }
}

#[allow(dead_code)]
fn resume_matches<'a>(
    chats: &'a [crate::domain::models::chat::ChatSummary],
    query: &str,
) -> Vec<&'a crate::domain::models::chat::ChatSummary> {
    let query = query.trim().to_lowercase();
    let numeric = query.bytes().all(|byte| byte.is_ascii_digit());
    chats
        .iter()
        .filter(|chat| {
            numeric
                || chat.title.to_lowercase().contains(&query)
                || chat.session_id.to_lowercase().contains(&query)
        })
        .collect()
}

#[allow(dead_code)]
fn resume_number(query: &str, count: usize) -> Option<usize> {
    query
        .parse::<usize>()
        .ok()
        .filter(|number| *number <= count)
}

#[allow(dead_code)]
fn resume_query_selection(
    chats: &[crate::domain::models::chat::ChatSummary],
    query: &str,
) -> usize {
    let list = resume_matches(chats, query);
    if query.is_empty() {
        0
    } else if query.bytes().all(|byte| byte.is_ascii_digit()) {
        resume_number(query, list.len()).unwrap_or(0)
    } else {
        usize::from(!list.is_empty())
    }
}

fn build_resume_picker_state(
    chats: &[crate::domain::models::chat::ChatSummary],
    now: chrono::DateTime<chrono::Local>,
    colour: bool,
) -> super::picker::PickerState<Option<String>> {
    use super::picker::{PickerConfig, PickerItem, PickerState, format_relative_timestamp};
    let narrow = crossterm::terminal::size()
        .map(|(w, _)| w < 64)
        .unwrap_or(false);
    let items = chats
        .iter()
        .take(32)
        .map(|chat| {
            let title = clean(&chat.title)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            let title = if title.is_empty() {
                "Untitled".to_owned()
            } else {
                title
            };
            let rel_date = format_relative_timestamp(&chat.updated_at, now, narrow);
            let mut meta = Vec::new();
            if let Some(model) = chat.model_id.as_deref().filter(|m| !m.is_empty()) {
                meta.push(clean(model));
            }
            if let Some(effort) = chat.effort_override.as_deref().filter(|e| !e.is_empty()) {
                meta.push(clean(effort));
            }
            let short_id = chat.session_id.get(..8).unwrap_or(&chat.session_id);
            meta.push(format!("#{short_id}"));
            meta.push(format!("Updated {rel_date}"));
            PickerItem {
                title,
                right_label: rel_date,
                preview: meta.join(" · "),
                search_text: format!(
                    "{} {} {}",
                    chat.title,
                    chat.session_id,
                    chat.model_id.as_deref().unwrap_or("")
                ),
                section: None,
                active: false,
                value: Some(chat.session_id.clone()),
            }
        })
        .collect::<Vec<_>>();
    let count = items.len();
    PickerState::new(
        PickerConfig {
            title: "Saved conversations".to_owned(),
            count_label: Some(format!("{count} recent")),
            searchable: true,
            pinned_first: Some(PickerItem {
                title: "New conversation".to_owned(),
                right_label: String::new(),
                preview: "Start a fresh conversation without modifying saved chats".to_owned(),
                search_text: "new".to_owned(),
                section: None,
                active: false,
                value: None,
            }),
            empty_message: "No matching saved conversations.".to_owned(),
            hint_wide: "Type to filter · ↑↓ / PgUp PgDn · Enter open · Esc back".to_owned(),
            hint_narrow: "Filter · ↑↓ · Enter · Esc".to_owned(),
            colour,
        },
        items,
    )
}

fn pick_resume_interactive(
    chats: &[crate::domain::models::chat::ChatSummary],
    out: &mut impl Write,
) -> io::Result<Option<Option<String>>> {
    if chats.is_empty() {
        return Ok(None);
    }
    if !io::stdin().is_terminal() {
        writeln!(out, "{}", resume_menu(chats))?;
        write!(out, "\n0 = new chat, number/ID/title, Enter cancels: ")?;
        out.flush()?;
        let mut selection = String::new();
        io::stdin().read_line(&mut selection)?;
        let selection = selection.trim();
        if selection.is_empty() {
            return Ok(None);
        }
        if selection == "0" || selection.eq_ignore_ascii_case("new") {
            return Ok(Some(None));
        }
        return resume_target(selection, chats)
            .map(|id| Some(Some(id)))
            .map_err(io::Error::other);
    }

    let state = build_resume_picker_state(
        chats,
        chrono::Local::now(),
        std::env::var_os("NO_COLOR").is_none(),
    );
    match super::picker::run_inline_picker(out, state)? {
        super::picker::PickerOutcome::Selected(target) => Ok(Some(target)),
        super::picker::PickerOutcome::Secondary(_, _)
        | super::picker::PickerOutcome::Cancelled => Ok(None),
    }
}

fn show_resume_choices(
    api: Option<&dyn ChatApi>,
    choices: &mut Vec<crate::domain::models::chat::ChatSummary>,
    surface: &mut Surface,
    out: &mut impl Write,
) -> io::Result<SlashAction> {
    let Some(api) = api else {
        surface.error(
            out,
            "Conversation history needs an authenticated Cortex session.",
        )?;
        return Ok(SlashAction::Continue);
    };
    match sorted_cli_chats(api) {
        Ok(chats) if chats.is_empty() => {
            choices.clear();
            surface.text(out, "\nNo saved CLI conversations were found.\n")?;
            Ok(SlashAction::Continue)
        }
        Ok(chats) => {
            *choices = chats.clone();
            surface.flush_for_menu(out)?;
            let selected = pick_resume_interactive(&chats, out)?;
            if let Ok((width, height)) = crossterm::terminal::size() {
                surface.sync_size(out, width, height)?;
            }
            match selected {
                Some(Some(id)) => {
                    choices.clear();
                    Ok(SlashAction::Resume(id))
                }
                Some(None) => {
                    choices.clear();
                    Ok(SlashAction::NewChat)
                }
                None => Ok(SlashAction::Continue),
            }
        }
        Err(_) => {
            choices.clear();
            surface.error(out, "Cortex conversation history is unavailable right now.")?;
            Ok(SlashAction::Continue)
        }
    }
}

/// The download route requires an authenticated Asodya session. Remote file IDs
/// are opaque. URL path segments prevent a file ID from changing the endpoint.
fn attachment_presentation(file_id: &str, file: Option<&ChatAttachment>) -> (String, Vec<String>) {
    let name = file
        .and_then(|f| f.name.as_deref())
        .filter(|name| !name.trim().is_empty());
    let label = terminal::visible_literal(name.unwrap_or(file_id));
    let mut metadata = Vec::new();
    if let Some(kind) = file
        .and_then(|f| f.content_type.as_deref())
        .filter(|s| !s.is_empty())
    {
        metadata.push(terminal::visible_literal(kind));
    }
    if let Some(bytes) = file.and_then(|f| f.size_bytes) {
        metadata.push(format!("{bytes} B"));
    }
    let status = if name.is_some() {
        "Attached"
    } else {
        "Attached · metadata unavailable"
    };
    let suffix = if metadata.is_empty() {
        String::new()
    } else {
        format!(" · {}", metadata.join(" · "))
    };
    let display = format!("{label}{suffix}");
    let mut work = vec![format!("  {status} · {display}")];
    if !file_id.is_empty() && !matches!(file_id, "." | "..") {
        let mut url = reqwest::Url::parse(settings::GATEWAY_URL).expect("static gateway URL");
        url.set_path(settings::CORTEX_API_PATH);
        url.path_segments_mut()
            .expect("HTTPS has path segments")
            .extend(["files", file_id, "content"]);
        url.query_pairs_mut().append_pair("app_id", "cortex");
        work.push(format!("    Download (sign-in required) · {url}"));
    }
    (display, work)
}

fn show_attachment(
    surface: &mut Surface,
    out: &mut impl Write,
    file_id: &str,
    file: Option<&ChatAttachment>,
) -> io::Result<()> {
    let (display, work) = attachment_presentation(file_id, file);
    surface.text(out, &format!("  ↳ {display}\n"))?;
    for line in work {
        surface.work(&line);
    }
    Ok(())
}

struct SavedWorkTurn {
    input: String,
    output: String,
    question: String,
    status: String,
    lines: Vec<String>,
}
struct SavedWorkPump {
    chat: String,
    receiver: mpsc::Receiver<SavedWorkBatch>,
}
struct SavedWorkBatch {
    turns: Vec<SavedWorkTurn>,
    before: Option<String>,
    prepend: bool,
    failed: bool,
}
fn saved_public_work<G: ChatApi>(
    api: &G,
    chat: &str,
    output: &str,
) -> Result<Vec<String>, ChatFailure> {
    saved_public_work_tree(
        api,
        chat,
        output,
        &mut std::collections::HashSet::new(),
        0,
        &mut 0,
    )
}

fn saved_public_work_tree<G: ChatApi>(
    api: &G,
    chat: &str,
    output: &str,
    visited: &mut std::collections::HashSet<(String, String)>,
    depth: usize,
    count: &mut usize,
) -> Result<Vec<String>, ChatFailure> {
    if depth > 4 || *count >= 64 || !visited.insert((chat.into(), output.into())) {
        return Ok(vec!["Child work traversal stopped at its depth/count/cycle boundary; no operation was repeated.".into()]);
    }
    *count += 1;
    let mut after = 0;
    let mut after_actions = 0;
    let mut lines = vec!["Saved public work · view only · never re-executes operations".into()];
    let mut seen_records = std::collections::HashSet::new();
    let mut seen_actions = std::collections::HashSet::new();
    let mut observed_calls = std::collections::HashSet::new();
    let mut proposed_calls = std::collections::HashSet::new();
    let mut children = std::collections::BTreeMap::new();
    let mut delegated = false;
    let mut index = 0;
    loop {
        let page = match api.public_work(chat, output, after, after_actions) {
            Ok(page) => page,
            Err(error) if index == 0 => return Err(error),
            Err(_) => {
                lines.push("Work replay interrupted; the loaded observations remain below. Reopen this chat to retry reading; no operation was repeated.".into());
                break;
            }
        };
        if !page.valid(chat, output, after, after_actions) {
            return Err(ChatFailure::InvalidResponse);
        }
        for child in &page.children {
            children
                .entry(child.child_output_id.clone())
                .or_insert_with(|| child.clone());
        }
        if page.children_limited {
            lines.push("Additional child references exceed this bounded traversal page.".into());
        }
        for record in &page.records {
            delegated |= record.tool_name == "invoke_subagent";
            if !seen_records.insert(record.event_id.clone()) {
                continue;
            }
            lines.push(format!(
                "{} · call {} · {}",
                record.payload.summary, record.call_id, record.recorded_at
            ));
            lines.extend(
                record
                    .payload
                    .details
                    .lines()
                    .map(|line| format!("  {line}")),
            );
            if record.kind == "observed" {
                observed_calls.insert(record.call_id.clone());
                lines.push(
                    "  Executor observation received; operation duration was not reported.".into(),
                );
            } else if matches!(record.kind.as_str(), "proposal" | "legacy_proposal") {
                proposed_calls.insert(record.call_id.clone());
            }
        }
        for action in &page.actions {
            if !seen_actions.insert((action.executor_session_id.clone(), action.action_id.clone()))
            {
                continue;
            }
            let approval = match action.approved {
                Some(true) => "Approved",
                Some(false) => "Declined",
                None => "Approval not recorded",
            };
            lines.push(format!(
                "{approval} · {} · call {} · executor {} · proposed {}",
                action.tool_name, action.call_id, action.executor_session_id, action.proposed_at
            ));
            if let Some(at) = &action.answered_at {
                lines.push(format!("  Approval answered: {at}"));
            }
            if let Some(at) = &action.claimed_at {
                lines.push(format!(
                    "  Claimed by executor: {at} · claim alone does not prove execution succeeded"
                ));
            }
            if let Some(at) = &action.cancelled_at {
                lines.push(format!("  Cancellation recorded: {at}"));
            }
            proposed_calls.insert(action.call_id.clone());
        }
        if page.legacy_proposals_limited {
            lines.push(
                "Additional legacy proposals or executor facts exceed this bounded preview.".into(),
            );
        }
        if page.legacy_results_unavailable && page.records.is_empty() && page.actions.is_empty() {
            lines.push("Detailed results/diffs were not recorded for this legacy output; saved answer and phases remain available.".into());
        }
        if let Some(last) = page.records.iter().map(|record| record.sequence).max() {
            after = after.max(last);
        }
        if let Some(last) = page.actions.iter().map(|action| action.sequence).max() {
            after_actions = after_actions.max(last);
        }
        if page.next_after.is_none() && page.next_actions_after.is_none() {
            if page.limited && !page.actions_limited && !page.legacy_proposals_limited {
                lines.push("Work preview is incomplete.".into());
            }
            break;
        }
        index += 1;
    }
    let mut missing = proposed_calls
        .difference(&observed_calls)
        .collect::<Vec<_>>();
    missing.sort();
    for call in missing {
        lines.push(format!("Actual result/diff unavailable for call {call}; approval or claim is not a successful execution receipt."));
    }
    if delegated && children.is_empty() {
        lines.push("Child lineage/work was not recorded for this delegation; no child is inferred from text or timestamps.".into());
    }
    for child in children.values() {
        lines.push(format!(
            "Child output {} · {} · orchestration {} · parent call {}",
            child.child_output_id,
            child.output_status,
            child.orchestration_status,
            child.parent_call_id
        ));
        match saved_public_work_tree(api, &child.child_session_id, &child.child_output_id, visited, depth+1, count) {
            Ok(child_lines) => lines.extend(child_lines.into_iter().map(|line|format!("  {line}"))),
            Err(_) => lines.push("  Child work unavailable; the validated child identity/status remain above. No operation was repeated.".into()),
        }
    }
    Ok(lines
        .into_iter()
        .map(|line| clean(&crate::core::terminal_text::tool_display(&line)))
        .collect())
}

fn begin_saved_work<G: ChatApi + 'static>(api: Arc<G>, chat: String) -> SavedWorkPump {
    begin_saved_work_page(api, chat, None)
}
fn begin_saved_work_page<G: ChatApi + 'static>(
    api: Arc<G>,
    chat: String,
    before: Option<String>,
) -> SavedWorkPump {
    let (sender, receiver) = mpsc::channel();
    let source = chat.clone();
    thread::spawn(move || {
        let result = if let Some(cursor) = before.as_deref() {
            api.history_page(&source, Some(cursor), 20)
        } else {
            api.history(&source)
        };
        if let Ok(page) = result {
            let next_before = page.inputs.last().map(|input| input.input_id.clone());
            let mut turns = vec![];
            // history() follows the API newest-first contract; replay recent turns oldest first.
            let inputs = page.inputs.iter().collect::<Vec<_>>();
            for input in inputs.into_iter().rev() {
                for output in page
                    .outputs
                    .iter()
                    .filter(|output| output.input_id == input.input_id)
                {
                    let mut lines = vec![];
                    if let Some(files) = page.input_attachments.get(&input.input_id) {
                        let mut seen = std::collections::HashSet::new();
                        for file in files {
                            if seen.insert(&file.file_id) {
                                lines.extend(attachment_presentation(&file.file_id, Some(file)).1);
                            }
                        }
                    }
                    match saved_public_work(api.as_ref(), &source, &output.output_id) {
                        Ok(saved) => lines.extend(saved),
                        Err(ChatFailure::SourceUnavailable) => match api.retained_work(&source, &output.output_id) {
                            Ok(events) => for event in events {
                                match event.name.as_str() {
                                    "tool_call" => if let Ok(request) = crate::domain::models::tools::ToolRequest::from_event(&event.data) {
                                        lines.push(format!("Legacy proposal · {} · arguments/result/diff unavailable in durable history", request.name.as_str()));
                                    },
                                    "tool_result_accepted" => lines.push("Legacy result delivery confirmed; actual result/diff unavailable, replay never executes the operation.".into()),
                                    "tool_context_accepted" => lines.push("Saved workspace-context receipt confirmed.".into()),
                                    "work_history_limited" => lines.push("Retained work preview is incomplete.".into()),
                                    _ => {}
                                }
                            },
                            Err(_) => lines.push("Detailed work is unavailable or expired; saved answer and phase history remain available.".into()),
                        },
                        Err(_) => lines.push("Saved work could not be read; reopen this chat to retry reading. No operation was repeated.".into()),
                    }
                    if output.status == "running" {
                        lines.push("This output is still running; its scoped live stream supplies current progress and approval state.".into());
                    }
                    turns.push(SavedWorkTurn {
                        input: input.input_id.clone(),
                        output: output.output_id.clone(),
                        question: input.text.clone(),
                        status: output.status.clone(),
                        lines,
                    });
                }
            }
            let _ = sender.send(SavedWorkBatch {
                turns,
                before: next_before,
                prepend: before.is_some(),
                failed: false,
            });
        } else {
            let _ = sender.send(SavedWorkBatch {
                turns: vec![],
                before: before.clone(),
                prepend: before.is_some(),
                failed: true,
            });
        }
    });
    SavedWorkPump { chat, receiver }
}

fn render_history(page: &ChatPage, surface: &mut Surface, out: &mut impl Write) -> io::Result<()> {
    surface.title(&page.chat.title);
    for input in &page.inputs {
        surface.work_turn(&input.text);
        let source = match page.input_origins.get(&input.input_id).map(String::as_str) {
            Some("phone") => "Phone",
            Some("web") => "Web",
            // Older servers and local/legacy turns have no verified provenance.
            _ => "Input",
        };
        surface.begin_input_turn(out, source)?;
        surface.user_prompt_text(out, &input.text)?;
        let mut attachment_labels = Vec::new();
        if let Some(files) = page.input_attachments.get(&input.input_id) {
            for file in files {
                show_attachment(surface, out, &file.file_id, Some(file))?;
                attachment_labels.push(clean(
                    file.name.as_deref().unwrap_or(&file.file_id),
                ));
            }
        }
        surface
            .transcript
            .push_user_message(source, &input.text, attachment_labels);
        for output in page
            .outputs
            .iter()
            .filter(|output| output.input_id == input.input_id && output.status != "running")
        {
            let error = output.run.as_ref().and_then(|run| run.error_number);
            if output.status == "failed" && error == Some(1014) {
                if let Some(run) = output.run.as_ref() {
                    for stage in &run.stages {
                        surface.diagnostic(&format!(
                            "Saved phase · {} · {} · {}",
                            clean(&stage.name),
                            clean(&stage.status),
                            crate::core::duration::milliseconds(stage.time_ms)
                        ));
                    }
                }
                surface.error(
                    out,
                    &format!("Blocked input (error 1014): {}", ChatFailure::Rejected(error)),
                )?;
                surface.work("Blocked input (error 1014).");
                if let Some(run) = output.run.as_ref()
                    && run.total_ms > 0
                {
                    surface.finish_turn(out, TurnOutcome::Failed, run.total_ms)?;
                }
                continue;
            }
            let has_text = !output.text.trim().is_empty();
            if output.status != "failed" || has_text {
                surface.begin_assistant_turn(out)?;
                surface.assistant_text(out, &format!("{}\n", clean(&output.text)))?;
                surface.transcript.push_assistant_response(&output.text);
            }
            if let Some(run) = output.run.as_ref() {
                for stage in &run.stages {
                    surface.diagnostic(&format!(
                        "Saved phase · {} · {} · {}",
                        clean(&stage.name),
                        clean(&stage.status),
                        crate::core::duration::milliseconds(stage.time_ms)
                    ));
                }
            }
            if output.status == "failed" {
                surface.error(
                    out,
                    &format!("Saved response failed: {}", ChatFailure::Rejected(error)),
                )?;
                if let Some(run) = output.run.as_ref()
                    && run.total_ms > 0
                {
                    surface.finish_turn(out, TurnOutcome::Failed, run.total_ms)?;
                }
            } else if output.status == "cancelled" {
                surface.text(
                    out,
                    "\nSaved response cancelled; displayed text is partial.\n",
                )?;
                surface.work("Saved response cancelled; displayed text is partial.");
                if let Some(run) = output.run.as_ref()
                    && run.total_ms > 0
                {
                    surface.finish_turn(out, TurnOutcome::Cancelled, run.total_ms)?;
                }
            } else if output.status == "done"
                && let Some(run) = output.run.as_ref()
                && run.total_ms > 0
            {
                let outcome = if output.text.contains("INCOMPLETE_TOOL_VERIFICATION")
                    || matches!(error, Some(1074 | 1076))
                {
                    TurnOutcome::Partial
                } else {
                    TurnOutcome::Completed
                };
                surface.finish_turn(out, outcome, run.total_ms)?;
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn switch_to_conversation<G: ChatApi + 'static>(
    target: String,
    api: Arc<G>,
    explicit_web: bool,
    remote: &mut Option<RemoteSessionGuard>,
    remote_publisher: Option<RemotePublisher>,
    chat: &mut Option<String>,
    state: &mut ChatState,
    receiver: &mut Option<mpsc::Receiver<Result<StreamEvent, ChatFailure>>>,
    active_remote_turn: &mut Option<RemoteTurnContext>,
    telemetry: Option<Arc<Telemetry>>,
    started: &mut Option<Instant>,
    parent_pump: &mut ParentEventPump,
    child_tracker: &mut Option<BoundChildTracker>,
    child_state: &mut Option<ChatState>,
    watched_child: &mut Option<String>,
    parent_done_pending: &mut bool,
    finish_pending: &mut bool,
    controls: &mut TurnControl,
    agent_options: &mut AgentOptions,
    cleaner: &mut TerminalText,
    assistant_started: &mut bool,
    surface: &mut Surface,
    out: &mut impl Write,
) -> io::Result<bool> {
    let page = match owned_history_all(api.as_ref(), &target) {
        Ok(page) => page,
        Err(error) => {
            surface.error(out, &error.to_string())?;
            return Ok(false);
        }
    };
    let running = running_output(&page).map_err(failure)?;
    let defaults = match api.account_settings() {
        Ok(value) => value,
        Err(error) => {
            surface.error(
                out,
                &format!("Could not restore conversation settings: {error}"),
            )?;
            return Ok(false);
        }
    };
    let mut restored_options = AgentOptions {
        decisions: agent_options.decisions,
        ..Default::default()
    };
    apply_account_preferences(&defaults["data"], &mut restored_options);
    apply_chat_preferences(&page.chat, &mut restored_options, !explicit_web);
    if explicit_web {
        restored_options.needs_web = true;
    }
    if let Some(remote) = remote.as_mut()
        && remote.bound_chat_session_id.as_deref() != Some(target.as_str())
        && remote.bind_chat(&target).is_err()
    {
        surface.error(
            out,
            "Phone control could not be moved to this conversation; the current chat stays selected.",
        )?;
        return Ok(false);
    }
    let title = clean(&page.chat.title);
    *agent_options = restored_options;

    let stopped_pids = state.process_registry.shutdown_all();
    if !stopped_pids.is_empty() {
        let list = stopped_pids
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        surface.text(
            out,
            &format!("\nStopped managed background process(es): {list}.\n"),
        )?;
    }
    surface.close_inspect_view(out)?;
    surface.text(out, &format!("\n-- Resuming: {title} --\n"))?;
    surface.reset_conversation_state();
    render_history(&page, surface, out)?;

    *chat = Some(target.clone());
    *state = ChatState {
        human_messages: page
            .inputs
            .iter()
            .rev()
            .map(|input| input.text.clone())
            .collect(),
        command_assessor: state.command_assessor.clone(),
        chat_id: Some(target.clone()),
        output_id: running.clone(),
        awaiting_replay_boundary: running.is_some(),
        ..Default::default()
    };
    *receiver = None;
    *child_tracker = None;
    *child_state = None;
    *watched_child = None;
    *parent_done_pending = false;
    *finish_pending = false;
    controls.cancel_pending = false;
    controls.stop_requested = false;
    *parent_pump = ParentEventPump::default();
    *assistant_started = false;
    *cleaner = TerminalText::default();

    if let Some(output_id) = running {
        state.workspace_context_required = true;
        match prepare_workspace_context_for_turn(api.as_ref()) {
            Ok(prepared) => {
                state.workspace_root = Some(prepared.root);
                state.workspace_instructions = prepared.instructions;
                state.workspace_context_file_id = prepared.file_id;
                state.workspace_context_known = false;
            }
            Err(error) => {
                surface.error(
                    out,
                    &format!("Project instructions could not be prepared; tool actions stay paused: {error}"),
                )?;
            }
        }
        let (sender, receiver_channel) = mpsc::channel();
        *receiver = Some(receiver_channel);
        *started = Some(Instant::now());
        *active_remote_turn = remote_publisher
            .as_ref()
            .map(|_| RemoteTurnContext::new(Some(&output_id), None));
        spawn_reconnect_turn(
            api,
            target,
            output_id,
            remote_publisher,
            active_remote_turn.clone(),
            telemetry,
            sender,
        );
    } else {
        *started = None;
        *active_remote_turn = None;
    }
    Ok(true)
}

fn model_summary(api: Option<&dyn ChatApi>, selected: Option<&str>) -> String {
    let Some(api) = api else {
        return "Model catalog is unavailable without an authenticated Cortex session.".into();
    };
    let Ok(value) = api.model_catalog() else {
        return "Model catalog is unavailable; no model selection changed.".into();
    };
    let data = &value["data"];
    let Some(models) = data["models"].as_array() else {
        return "Model catalog is unavailable; no model selection changed.".into();
    };
    let default = data["default_model_id"].as_str().unwrap_or("unreported");
    let mut lines = vec![format!(
        "Available Cortex models (default: {default}; selection applies to the next prompt):"
    )];
    for model in models {
        let (Some(id), Some(name)) = (model["id"].as_str(), model["name"].as_str()) else {
            continue;
        };
        let marker = if selected == Some(id) {
            " [selected for next prompt]"
        } else if selected.is_none() && id == default {
            " [server default]"
        } else {
            ""
        };
        let tier = model["tier"].as_str().unwrap_or("tier unreported");
        lines.push(format!("  {id} — {name} ({tier}){marker}"));
    }
    if models.is_empty() {
        lines.push("  No selectable models were reported.".into());
    }
    lines.push(
        "Use /model <id> to select a profile; /model openrouter to discover external models through Cortex. Selection does not claim a model is loaded."
            .into(),
    );
    lines.join("\n")
}

fn openrouter_model_summary(api: Option<&dyn ChatApi>, filter: &str) -> String {
    let Some(api) = api else {
        return "OpenRouter model discovery needs an authenticated Cortex session.".into();
    };
    let Ok(value) = api.provider_model_catalog() else {
        return "OpenRouter catalog is unavailable; selection was not changed.".into();
    };
    let Some(models) = value["data"]["models"].as_array() else {
        return "Cortex returned an invalid OpenRouter catalog.".into();
    };
    let filter = filter.trim().to_lowercase();
    let matches = models
        .iter()
        .filter(|model| {
            filter.is_empty()
                || model["id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_lowercase()
                    .contains(&filter)
                || model["name"]
                    .as_str()
                    .unwrap_or_default()
                    .to_lowercase()
                    .contains(&filter)
        })
        .collect::<Vec<_>>();
    let mut lines = vec![format!(
        "OpenRouter models through Cortex: {} match(es); showing up to 30.",
        matches.len()
    )];
    for model in matches.iter().take(30) {
        let Some(id) = model["id"].as_str() else {
            continue;
        };
        let context = model["context_tokens"]
            .as_u64()
            .map_or("unreported".into(), |n| n.to_string());
        let upstream = model["provider_context_tokens"]
            .as_u64()
            .map_or("unreported".into(), |n| n.to_string());
        let output = model["max_output_tokens"]
            .as_u64()
            .map_or("unreported".into(), |n| n.to_string());
        let capabilities = model["capabilities"]
            .as_array()
            .map(|values| {
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        lines.push(format!("  {id}\n    Context {context} usable / {upstream} provider; output {output}; {capabilities}"));
    }
    lines.push("Use /model openrouter <filter> to search; /model openrouter:<provider/model> to select. Provider usage is charged to the key saved with cortex provider set openrouter.".into());
    lines.join("\n")
}

fn select_model(api: Option<&dyn ChatApi>, requested: &str) -> Result<Option<String>, String> {
    let api =
        api.ok_or_else(|| "Model selection needs an authenticated Cortex session.".to_owned())?;
    let value = if requested.starts_with("openrouter:") {
        api.provider_model_catalog()
    } else {
        api.model_catalog()
    }
    .map_err(|_| "Model catalog could not be loaded; selection was not changed.".to_owned())?;
    let data = &value["data"];
    if requested == "default" {
        let default = data["default_model_id"]
            .as_str()
            .ok_or_else(|| "Cortex returned an invalid model catalog.".to_owned())?;
        return Ok(Some(default.to_owned()));
    }
    let found = data["models"].as_array().is_some_and(|models| {
        models
            .iter()
            .any(|model| model["id"].as_str() == Some(requested))
    });
    found.then(|| Some(requested.to_owned())).ok_or_else(|| "That model ID is not in the current Cortex catalog. Run /model to see available IDs; selection was not changed.".to_owned())
}

fn provider_cost_display(costs: &[&crate::domain::models::chat::ChatProviderCost]) -> String {
    let parse = |value: &str| -> Option<u64> {
        let (dollars, fraction) = value.split_once('.')?;
        if dollars.is_empty()
            || !dollars.bytes().all(|c| c.is_ascii_digit())
            || fraction.len() != 9
            || !fraction.bytes().all(|c| c.is_ascii_digit())
        {
            return None;
        }
        dollars
            .parse::<u64>()
            .ok()?
            .checked_mul(1_000_000_000)?
            .checked_add(fraction.parse::<u64>().ok()?)
    };
    let reported = costs
        .iter()
        .filter_map(|cost| cost.usd.as_deref().and_then(parse))
        .collect::<Vec<_>>();
    let Some(total) = (!reported.is_empty())
        .then(|| reported.iter().try_fold(0u64, |sum, n| sum.checked_add(*n)))
        .flatten()
    else {
        return "unreported".into();
    };
    let partial = reported.len() != costs.len() || costs.iter().any(|cost| !cost.complete);
    format!(
        "${}.{:09}{}",
        total / 1_000_000_000,
        total % 1_000_000_000,
        if partial { " (partial reporting)" } else { "" }
    )
}

fn stats_display_lines(
    api: Option<&dyn ChatApi>,
    chat_id: Option<&str>,
    group: StatsGroup,
) -> Vec<StatsDisplayLine> {
    let mut lines = Vec::new();
    let Some(api) = api else {
        lines.push(StatsDisplayLine::Text(
            "No authenticated Cortex session; metrics unavailable.".into(),
        ));
        return lines;
    };
    if matches!(group, StatsGroup::Overview | StatsGroup::Session) {
        if let Some(chat_id) = chat_id {
            match api.history(chat_id) {
                Ok(page) => {
                    let runs = page
                        .outputs
                        .iter()
                        .filter_map(|output| output.run.as_ref())
                        .collect::<Vec<_>>();
                    if runs.is_empty() {
                        lines.push(StatsDisplayLine::Text(
                            "Current conversation · run metrics unreported".into(),
                        ));
                    } else {
                        let total_ms = runs.iter().map(|run| run.total_ms).sum::<u64>();
                        let tokens = runs
                            .iter()
                            .filter_map(|run| run.tokens.as_ref())
                            .collect::<Vec<_>>();
                        let input = tokens.iter().map(|v| v.input).sum::<u64>();
                        let output = tokens.iter().map(|v| v.output).sum::<u64>();
                        let total = tokens.iter().map(|v| v.total).sum::<u64>();
                        lines.push(StatsDisplayLine::Text(format!(
                            "Current page · {} {}",
                            page.outputs.len(),
                            if page.outputs.len() == 1 {
                                "output"
                            } else {
                                "outputs"
                            },
                        )));
                        lines.push(StatsDisplayLine::Table {
                            headers: vec!["Metric".into(), "Value".into()],
                            rows: vec![
                                vec![
                                    "Timed outputs".into(),
                                    format!("{}/{}", runs.len(), page.outputs.len()),
                                ],
                                vec![
                                    "Token coverage".into(),
                                    format!("{}/{} outputs", tokens.len(), page.outputs.len()),
                                ],
                                vec!["Total time".into(), crate::core::duration::milliseconds(total_ms)],
                                vec![
                                    "Provider reported cost".into(),
                                    provider_cost_display(
                                        &runs
                                            .iter()
                                            .filter_map(|run| run.provider_cost.as_ref())
                                            .collect::<Vec<_>>(),
                                    ),
                                ],
                                vec![
                                    "Input tokens".into(),
                                    if tokens.is_empty() {
                                        "unreported".into()
                                    } else {
                                        input.to_string()
                                    },
                                ],
                                vec![
                                    "Output tokens".into(),
                                    if tokens.is_empty() {
                                        "unreported".into()
                                    } else {
                                        output.to_string()
                                    },
                                ],
                                vec![
                                    "Total tokens".into(),
                                    if tokens.is_empty() {
                                        "unreported".into()
                                    } else {
                                        total.to_string()
                                    },
                                ],
                            ],
                        });
                        if !runs.iter().any(|run| run.provider_cost.is_some()) {
                            if let Some(StatsDisplayLine::Table { rows, .. }) = lines.last_mut() {
                                rows.retain(|row| row[0] != "Provider reported cost");
                            }
                        }
                    }
                }
                Err(_) => lines.push(StatsDisplayLine::Text(
                    "Current conversation · history metrics unavailable".into(),
                )),
            }
        } else {
            lines.push(StatsDisplayLine::Text(
                "Current conversation · no conversation selected".into(),
            ));
        }
    }
    if group == StatsGroup::Overview {
        for line in &mut lines {
            if let StatsDisplayLine::Table { rows, .. } = line {
                rows.retain(|row| {
                    matches!(
                        row[0].as_str(),
                        "Total tokens" | "Total time" | "Provider reported cost"
                    )
                });
            }
        }
    }
    if group == StatsGroup::Session {
        return lines;
    }
    if matches!(group, StatsGroup::Overview | StatsGroup::Usage) {
        match api.telemetry_data("/telemetry/usage") {
            Ok(value) => {
                let data = &value["data"];
                let window = data["window_hours"]
                    .as_u64()
                    .map(|n| format!("{n} h"))
                    .unwrap_or_else(|| "unreported".into());
                let input = data["tokens"]["input"].as_u64();
                let output = data["tokens"]["output"].as_u64();
                let total = data["tokens"]["total"].as_u64();
                lines.push(StatsDisplayLine::Text(format!("Usage · rolling {window}")));
                if group == StatsGroup::Usage || total.is_none_or(|n| n == 0) {
                    lines.push(StatsDisplayLine::Table {
                        headers: vec!["Metric".into(), "Tokens".into()],
                        rows: vec![
                            vec![
                                "Input".into(),
                                input.map_or("unreported".into(), |n| n.to_string()),
                            ],
                            vec![
                                "Output".into(),
                                output.map_or("unreported".into(), |n| n.to_string()),
                            ],
                            vec![
                                "Total".into(),
                                total.map_or("unreported".into(), |n| n.to_string()),
                            ],
                        ],
                    });
                }
                if let Some(total) = total.filter(|n| *n > 0) {
                    if let Some(input) = input {
                        lines.push(StatsDisplayLine::Bar {
                            label: "Input share".into(),
                            value: format!("{input} / {total}"),
                            current: input,
                            total,
                            color: StatsBarColor::Input,
                        });
                    }
                    if let Some(output) = output {
                        lines.push(StatsDisplayLine::Bar {
                            label: "Output share".into(),
                            value: format!("{output} / {total}"),
                            current: output,
                            total,
                            color: StatsBarColor::Output,
                        });
                    }
                }
            }
            Err(_) => lines.push(StatsDisplayLine::Text(
                "Usage · unreported (endpoint unavailable)".into(),
            )),
        }
        return lines;
    }
    if group == StatsGroup::Runs {
        match api.telemetry_data("/telemetry/stats") {
            Ok(value)
                if value["data"]
                    .as_array()
                    .is_some_and(|rows| !rows.is_empty()) =>
            {
                let all_rows = value["data"].as_array().expect("guard checked array");
                let total_rows = all_rows.len();
                let rows: Vec<Vec<String>> = all_rows
                    .iter()
                    .map(|row| {
                        let kind = &row["kind"];
                        let field = |name: &str| {
                            row[name]
                                .as_f64()
                                .map(|n| format!("{n:.1}"))
                                .unwrap_or_else(|| "unreported".into())
                        };
                        vec![
                            format!(
                                "{} / thinking {}",
                                kind["web_mode"].as_str().unwrap_or("unreported"),
                                kind["thinking"].as_bool().map_or("unreported", |b| if b {
                                    "on"
                                } else {
                                    "off"
                                })
                            ),
                            row["total_runs"]
                                .as_u64()
                                .map_or("unreported".into(), |n| n.to_string()),
                            row["avg_latency_ms"]
                                .as_f64()
                                .and_then(crate::core::duration::measured_milliseconds)
                                .unwrap_or_else(|| "unreported".into()),
                            field("avg_input_tokens"),
                            field("avg_output_tokens"),
                            row["success_rate"]
                                .as_f64()
                                .map_or("unreported".into(), |n| format!("{:.0}%", n * 100.0)),
                        ]
                    })
                    .collect::<Vec<_>>();
                lines.push(StatsDisplayLine::Text(format!(
                    "Runs · showing {} of {total_rows} aggregate groups",
                    rows.len()
                )));
                lines.push(StatsDisplayLine::Table {
                    headers: vec![
                        "Mode".into(),
                        "Runs".into(),
                        "Avg time".into(),
                        "Avg in tok".into(),
                        "Avg out tok".into(),
                        "Success".into(),
                    ],
                    rows,
                });
            }
            Ok(_) => lines.push(StatsDisplayLine::Text(
                "Run aggregates · unreported (no rows)".into(),
            )),
            Err(_) => lines.push(StatsDisplayLine::Text(
                "Run aggregates · unreported (endpoint unavailable)".into(),
            )),
        }
        return lines;
    }
    match api.telemetry_data("/telemetry/timing") {
        Ok(value)
            if value["data"]
                .as_array()
                .is_some_and(|rows| !rows.is_empty()) =>
        {
            let all_rows = value["data"].as_array().expect("guard checked array");
            let total_rows = all_rows.len();
            let rows: Vec<Vec<String>> = all_rows
                .iter()
                .map(|row| {
                    vec![
                        format!(
                            "{} / thinking {}",
                            row["kind"]["web_mode"].as_str().unwrap_or("unreported"),
                            row["kind"]["thinking"]
                                .as_bool()
                                .map_or("unreported", |b| if b { "on" } else { "off" })
                        ),
                        row["expected_ms"]
                            .as_u64()
                            .map(crate::core::duration::milliseconds)
                            .unwrap_or_else(|| "unreported".into()),
                    ]
                })
                .collect();
            lines.push(StatsDisplayLine::Text(format!(
                "Expected timing · showing {} of {total_rows} groups",
                rows.len()
            )));
            lines.push(StatsDisplayLine::Table {
                headers: vec!["Mode".into(), "Expected".into()],
                rows,
            });
        }
        Ok(_) => lines.push(StatsDisplayLine::Text(
            "Expected timing · unreported (no rows)".into(),
        )),
        Err(_) => lines.push(StatsDisplayLine::Text(
            "Expected timing · unreported (endpoint unavailable)".into(),
        )),
    }
    lines
}

fn stats_summary(lines: &[StatsDisplayLine]) -> String {
    let mut text = Vec::new();
    for line in lines {
        match line {
            StatsDisplayLine::Text(s) => text.push(s.clone()),
            StatsDisplayLine::Bar { label, value, .. } => text.push(format!("{label}  {value}")),
            StatsDisplayLine::Table { headers, rows } => {
                text.push(headers.join("  |  "));
                text.extend(rows.iter().map(|row| row.join("  |  ")));
            }
        }
    }
    text.join("\n")
}

fn pick_model_interactive(
    api: &dyn ChatApi,
    selected: Option<&str>,
    out: &mut impl Write,
) -> io::Result<Option<String>> {
    use super::picker::{PickerConfig, PickerItem, PickerOutcome, PickerState, run_inline_picker};
    let value = api
        .model_catalog()
        .map_err(|error| io::Error::other(error.to_string()))?;
    let data = &value["data"];
    let Some(models) = data["models"].as_array() else {
        return Err(io::Error::other("Model catalog is unavailable."));
    };
    let default_id = data["default_model_id"].as_str();
    let items = models
        .iter()
        .filter_map(|model| {
            let id = model["id"].as_str()?.to_owned();
            let name = model["name"].as_str().unwrap_or(&id).to_owned();
            let ctx = model["context_tokens"]
                .as_u64()
                .map(|tokens| format!("{tokens} ctx"))
                .unwrap_or_default();
            let caps = model["capabilities"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|c| c.as_str())
                        .collect::<Vec<_>>()
                        .join(" · ")
                })
                .unwrap_or_default();
            let active = selected == Some(id.as_str())
                || (selected.is_none() && default_id == Some(id.as_str()));
            let preview = [clean(&name), caps]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" · ");
            Some(PickerItem {
                title: id.clone(),
                right_label: ctx,
                preview,
                search_text: format!("{id} {name}"),
                section: None,
                active,
                value: id,
            })
        })
        .collect::<Vec<_>>();
    let state = PickerState::new(
        PickerConfig {
            title: "Select Cortex model".to_owned(),
            count_label: Some(format!("{} models", items.len())),
            searchable: true,
            pinned_first: None,
            empty_message: "No matching models.".to_owned(),
            hint_wide: "Type to filter · ↑↓ choose · Enter select · Esc cancel".to_owned(),
            hint_narrow: "Filter · ↑↓ · Enter · Esc".to_owned(),
            colour: std::env::var_os("NO_COLOR").is_none(),
        },
        items,
    );
    match run_inline_picker(out, state)? {
        PickerOutcome::Selected(id) => Ok(Some(id)),
        PickerOutcome::Secondary(_, _) | PickerOutcome::Cancelled => Ok(None),
    }
}

#[allow(clippy::too_many_arguments)]
fn pick_settings_interactive(
    command_api: Option<&dyn ChatApi>,
    remote_api: Option<&Arc<CortexClient>>,
    remote: &mut Option<RemoteSessionGuard>,
    publisher: &mut Option<RemotePublisher>,
    agent_options: &mut AgentOptions,
    mode: ExecutionMode,
    chat_id: Option<&str>,
    out: &mut impl Write,
) -> io::Result<String> {
    use super::picker::{PickerConfig, PickerItem, PickerOutcome, PickerState, run_inline_picker};
    #[derive(Clone, Copy)]
    enum SettingKey {
        Model,
        Effort,
        Web,
        Memory,
        Thinking,
        AutoUpdate,
        RemoteControl,
        Permissions,
    }
    let mut selected = 0usize;
    loop {
        let model_val = agent_options
            .model_id
            .as_deref()
            .unwrap_or("account default")
            .to_owned();
        let effort_val = agent_options
            .effort
            .as_deref()
            .unwrap_or("account default")
            .to_owned();
        let web_val = if agent_options.needs_web {
            format!("on ({})", agent_options.web_mode)
        } else {
            "off".to_owned()
        };
        let memory_val = if agent_options.use_memory { "on" } else { "off" };
        let thinking_val = if agent_options.thinking { "on" } else { "off" };
        let auto_update_val = if super::update::auto_update_enabled() {
            "on"
        } else {
            "off"
        };
        let remote_val = if remote.is_some() { "on" } else { "off" };
        let items = vec![
            PickerItem {
                title: "Model".to_owned(),
                right_label: model_val.clone(),
                preview: "Open Cortex model picker for the next prompt".to_owned(),
                search_text: "model".to_owned(),
                section: None,
                active: false,
                value: SettingKey::Model,
            },
            PickerItem {
                title: "Effort".to_owned(),
                right_label: effort_val.clone(),
                preview: "Enter cycles low · medium · high".to_owned(),
                search_text: "effort".to_owned(),
                section: None,
                active: false,
                value: SettingKey::Effort,
            },
            PickerItem {
                title: "Web search".to_owned(),
                right_label: web_val.clone(),
                preview: "Enter cycles off · fast · medium · deep".to_owned(),
                search_text: "web".to_owned(),
                section: None,
                active: agent_options.needs_web,
                value: SettingKey::Web,
            },
            PickerItem {
                title: "Memory".to_owned(),
                right_label: memory_val.to_owned(),
                preview: "Enter toggles conversation memory on or off".to_owned(),
                search_text: "memory".to_owned(),
                section: None,
                active: agent_options.use_memory,
                value: SettingKey::Memory,
            },
            PickerItem {
                title: "Thinking".to_owned(),
                right_label: thinking_val.to_owned(),
                preview: "Enter toggles extended reasoning".to_owned(),
                search_text: "thinking".to_owned(),
                section: None,
                active: agent_options.thinking,
                value: SettingKey::Thinking,
            },
            PickerItem {
                title: "Auto-update".to_owned(),
                right_label: auto_update_val.to_owned(),
                preview: "Enter toggles automatic CLI updates".to_owned(),
                search_text: "auto update".to_owned(),
                section: None,
                active: super::update::auto_update_enabled(),
                value: SettingKey::AutoUpdate,
            },
            PickerItem {
                title: "Phone control".to_owned(),
                right_label: remote_val.to_owned(),
                preview: "Enter connects or disconnects phone relay (/rc)".to_owned(),
                search_text: "phone remote rc".to_owned(),
                section: None,
                active: remote.is_some(),
                value: SettingKey::RemoteControl,
            },
            PickerItem {
                title: "Permissions".to_owned(),
                right_label: mode.label().to_owned(),
                preview: "Host permission mode is set at CLI startup".to_owned(),
                search_text: "permissions".to_owned(),
                section: None,
                active: false,
                value: SettingKey::Permissions,
            },
        ];
        let mut state = PickerState::new(
            PickerConfig {
                title: "Session settings".to_owned(),
                count_label: None,
                searchable: false,
                pinned_first: None,
                empty_message: String::new(),
                hint_wide: "↑↓ choose · Enter change/toggle · Esc done".to_owned(),
                hint_narrow: "↑↓ · Enter toggle · Esc".to_owned(),
                colour: std::env::var_os("NO_COLOR").is_none(),
            },
            items,
        );
        state.selected = selected.min(7);
        match run_inline_picker(out, state)? {
            PickerOutcome::Cancelled | PickerOutcome::Secondary(_, _) => {
                return Ok(current_settings_text(
                    agent_options,
                    mode,
                    remote.is_some(),
                    super::update::auto_update_enabled(),
                ));
            }
            PickerOutcome::Selected(key) => match key {
                SettingKey::Model => {
                    selected = 0;
                    if let Some(api) = command_api
                        && let Ok(Some(id)) =
                            pick_model_interactive(api, agent_options.model_id.as_deref(), out)
                    {
                        agent_options.model_id = Some(id);
                    }
                }
                SettingKey::Effort => {
                    selected = 1;
                    let next = match agent_options.effort.as_deref() {
                        Some("low") => "medium",
                        Some("medium") => "high",
                        _ => "low",
                    };
                    agent_options.effort = Some(next.to_owned());
                    if let (Some(api), Some(id)) = (command_api, chat_id) {
                        let _ = api.update_chat_settings(id, &json!({ "effort_override": next }));
                    }
                }
                SettingKey::Web => {
                    selected = 2;
                    if !agent_options.needs_web {
                        agent_options.needs_web = true;
                        agent_options.web_mode = "fast".to_owned();
                    } else {
                        match agent_options.web_mode.as_str() {
                            "fast" => agent_options.web_mode = "medium".to_owned(),
                            "medium" => agent_options.web_mode = "deep".to_owned(),
                            _ => agent_options.needs_web = false,
                        }
                    }
                }
                SettingKey::Memory => {
                    selected = 3;
                    agent_options.use_memory = !agent_options.use_memory;
                    let scope = if agent_options.use_memory { "local" } else { "off" };
                    agent_options.memory_scope = Some(scope.to_owned());
                }
                SettingKey::Thinking => {
                    selected = 4;
                    agent_options.thinking = !agent_options.thinking;
                }
                SettingKey::AutoUpdate => {
                    selected = 5;
                    let next = !super::update::auto_update_enabled();
                    let _ = super::update::set_auto_update_enabled(next);
                }
                SettingKey::RemoteControl => {
                    selected = 6;
                    if remote.is_some() {
                        *publisher = None;
                        remote.take();
                    } else if let Some(api) = remote_api
                        && let Ok(mut session) = RemoteSessionGuard::register(api.clone())
                    {
                        let ok = chat_id.is_none_or(|id| session.bind_chat(id).is_ok());
                        if ok {
                            let next_pub = session.publisher.clone();
                            publish_command_catalog(&next_pub);
                            *publisher = Some(next_pub);
                            *remote = Some(session);
                        }
                    }
                }
                SettingKey::Permissions => {
                    selected = 7;
                }
            },
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_slash(
    command: SlashCommand,
    input: &str,
    remote_request: bool,
    remote_prompt: Option<&QueuedRemotePrompt>,
    remote_api: Option<&Arc<CortexClient>>,
    command_api: Option<&dyn ChatApi>,
    remote: &mut Option<RemoteSessionGuard>,
    publisher: &mut Option<RemotePublisher>,
    thinking_visible: &mut bool,
    agent_options: &mut AgentOptions,
    mode: ExecutionMode,
    chat_id: Option<&str>,
    resume_choices: &mut Vec<crate::domain::models::chat::ChatSummary>,
    surface: &mut Surface,
    out: &mut impl Write,
) -> io::Result<SlashAction> {
    if remote_request && !slash::remote_safe(input) {
        let message = "That command is available only in the local terminal.";
        surface.error(out, message)?;
        if let (Some(publisher), Some(prompt)) = (publisher.as_ref(), remote_prompt) {
            publisher.publish(
                RemoteEventKind::Progress,
                command_result_payload(prompt, "unsupported", message),
            );
        }
        return Ok(SlashAction::Continue);
    }
    let command = match command {
        SlashCommand::Resume(None) => {
            if remote_request {
                let message = "Use /resume <UUID> with a saved CLI chat selected in Android.";
                surface.error(out, message)?;
                if let (Some(publisher), Some(prompt)) = (publisher.as_ref(), remote_prompt) {
                    publisher.publish(
                        RemoteEventKind::Progress,
                        command_result_payload(prompt, "unsupported", message),
                    );
                }
                return Ok(SlashAction::Continue);
            }
            return show_resume_choices(command_api, resume_choices, surface, out);
        }
        SlashCommand::Resume(Some(selector)) => {
            if remote_request {
                let target = match command_api.map(sorted_cli_chats) {
                    Some(Ok(chats)) => remote_resume_target(selector.trim(), &chats),
                    Some(Err(_)) | None => Err(
                        "CLI conversation history is unavailable; no conversation was switched.",
                    ),
                };
                return match target {
                    Ok(id) => Ok(SlashAction::Resume(id)),
                    Err(message) => {
                        surface.error(out, message)?;
                        if let (Some(publisher), Some(prompt)) = (publisher.as_ref(), remote_prompt)
                        {
                            publisher.publish(
                                RemoteEventKind::Progress,
                                command_result_payload(prompt, "failed", message),
                            );
                        }
                        Ok(SlashAction::Continue)
                    }
                };
            }
            if !valid_id(&selector)
                && resume_choices.is_empty()
                && let Some(api) = command_api
            {
                match sorted_cli_chats(api) {
                    Ok(chats) => {
                        *resume_choices = chats;
                    }
                    Err(_) => {
                        surface
                            .error(out, "Cortex conversation history is unavailable right now.")?;
                        return Ok(SlashAction::Continue);
                    }
                }
            }
            match resume_target(&selector, resume_choices) {
                Ok(id) => return Ok(SlashAction::Resume(id)),
                Err(message) => {
                    surface.error(out, message)?;
                    return Ok(SlashAction::Continue);
                }
            }
        }
        command => command,
    };
    if let SlashCommand::Stats(group) = command {
        let lines = stats_display_lines(command_api, chat_id, group);
        if remote_request {
            if let (Some(publisher), Some(prompt)) = (publisher.as_ref(), remote_prompt) {
                publisher.publish(
                    RemoteEventKind::Progress,
                    command_result_payload(prompt, "completed", &stats_summary(&lines)),
                );
            }
        } else {
            surface.stats(out, &lines)?;
        }
        return Ok(SlashAction::Continue);
    }
    let word_wrap = matches!(
        &command,
        SlashCommand::Settings | SlashCommand::SetDefault(_, _) | SlashCommand::Help
    );
    let (message, result_status) =
        match command {
            SlashCommand::Connect(shortcut) => {
                let Some(api)=command_api else { surface.error(out,"Connect needs an authenticated Cortex session.")?;return Ok(SlashAction::Continue) };
                surface.clear(out)?;
                let (message,status)=match super::connect::run(out,api,shortcut) {
                    Ok(super::connect::Outcome::Selected(id))=>{agent_options.model_id=Some(id.clone());(format!("Selected {id} for this chat. Account defaults are unchanged."),"completed")},
                    Ok(super::connect::Outcome::DefaultSaved(id))=>(format!("Default for new chats saved: {id}. This chat is unchanged. Provider keys remain on this device; other devices must connect their own key."),"completed"),
                    Ok(super::connect::Outcome::Disconnected)=>("OpenRouter key removed from this device. Existing model selections and account defaults remain; use /connect to choose a hosted model or reconnect.".into(),"completed"),
                    Ok(super::connect::Outcome::Cancelled)=>("Connection setup closed. Any verified key explicitly saved remains in this device's keyring; model selection is unchanged.".into(),"cancelled"),
                    Err(error)=>(format!("Connection setup could not finish: {error}. The previous key is retained if replacement verification failed. Retry /connect. No model was silently substituted."),"failed"),
                };
                (message,status)
            },
            SlashCommand::Logs => return Ok(SlashAction::ShowLogs),
            SlashCommand::Help if remote_request => (
                "Commands: /help, /settings, /stats, /model, /effort low|medium|high, /web on|off|fast|medium|deep, /memory on|off|local|global, /topic, /thinking on|off, /rc on".to_owned(),
                "completed",
            ),
            SlashCommand::Help => (
                "Commands: /help, /connect, /logs, /settings, /stats, /resume [number|ID|title], /model [id], /effort [low|medium|high], /web on|off|fast|medium|deep, /memory on|off|local|global, /topic [text|clear], /thinking on|off, /update, /auto-update [on|off], /rc on|off, /attach <file path>, /quit".to_owned(),
                "completed",
            ),
            SlashCommand::Attach(_) => ("Use /attach <file path> in the local terminal.".to_owned(), "unsupported"),
            SlashCommand::Settings => {
                if !remote_request && io::stdin().is_terminal() {
                    surface.clear(out)?;
                    let summary = pick_settings_interactive(
                        command_api,
                        remote_api,
                        remote,
                        publisher,
                        agent_options,
                        mode,
                        chat_id,
                        out,
                    )?;
                    (summary, "completed")
                } else {
                    let current = current_settings_text(
                        agent_options,
                        mode,
                        remote.is_some(),
                        super::update::auto_update_enabled(),
                    );
                    let (defaults, status) = match command_api.map(|api| api.account_settings()) {
                        Some(Ok(value)) => (account_defaults_text(&value["data"]), "completed"),
                        Some(Err(error)) => (
                            format!("Could not load defaults for new chats: {error}"),
                            "failed",
                        ),
                        None => (
                            "Defaults for new chats require an authenticated Cortex session."
                                .to_owned(),
                            "failed",
                        ),
                    };
                    (format!("{current}\n\n{defaults}"), status)
                }
            }
            SlashCommand::SetDefault(field, value) => {
                let patch = account_default_patch(field, &value);
                match command_api.map(|api| api.update_account_settings(&patch)) {
                    Some(Ok(value)) => (
                        format!(
                            "Saved. {}\nThis chat keeps its own settings; /{field} changes them.",
                            account_defaults_text(&value["data"])
                        ),
                        "completed",
                    ),
                    Some(Err(e)) => (format!("The default was not saved: {e}"), "failed"),
                    None => ("Account defaults require an authenticated Cortex session.".to_owned(), "failed"),
                }
            }
            SlashCommand::EffortStatus => (
                format!("Next prompt effort level is {}.", agent_options.effort.as_deref().unwrap_or("account default")),
                "completed",
            ),
            SlashCommand::SetEffort(level) => {
                agent_options.effort = Some(level.clone());
                if let (Some(api), Some(chat_id)) = (command_api, chat_id)
                    && let Err(err) = api.update_chat_settings(
                        chat_id,
                        &json!({ "effort_override": level }),
                    )
                {
                    surface.error(
                        out,
                        &format!(
                            "Effort set for next prompt, but failed to persist chat override: {err}"
                        ),
                    )?;
                    return Ok(SlashAction::Continue);
                }
                (format!("Effort for the next prompt set to {level}."), "completed")
            }
            SlashCommand::Stats(_) => unreachable!("handled above"),
            SlashCommand::Models => {
                if !remote_request
                    && io::stdin().is_terminal()
                    && let Some(api) = command_api
                {
                    surface.clear(out)?;
                    match pick_model_interactive(api, agent_options.model_id.as_deref(), out) {
                        Ok(Some(id)) => {
                            agent_options.model_id = Some(id.clone());
                            (
                                format!("Selected model for the next prompt: {id}."),
                                "completed",
                            )
                        }
                        Ok(None) => ("Model selection unchanged.".to_owned(), "completed"),
                        Err(_) => (
                            model_summary(command_api, agent_options.model_id.as_deref()),
                            "completed",
                        ),
                    }
                } else {
                    (
                        model_summary(command_api, agent_options.model_id.as_deref()),
                        "completed",
                    )
                }
            }
            SlashCommand::SelectModel(id) if id == "openrouter" || id.starts_with("openrouter ") => (
                openrouter_model_summary(command_api, id.strip_prefix("openrouter").unwrap_or_default()), "completed"),
            SlashCommand::SelectModel(id) => match select_model(command_api, &id) {
                Ok(selected) => {
                    agent_options.model_id = selected;
                    (format!("Selected model for the next prompt: {}.", agent_options.model_id.as_deref().unwrap_or("server default")), "completed")
                }
                Err(message) => (message, "failed"),
            },
            SlashCommand::WebStatus => (
                format!("Web search for the next prompt is {}.", if agent_options.needs_web { format!("on ({})", agent_options.web_mode) } else { "off".into() }),
                "completed",
            ),
            SlashCommand::SetWeb { enabled, mode } => {
                agent_options.needs_web = enabled;
                if let Some(mode) = mode { agent_options.web_mode = mode; }
                (format!("Web search for the next prompt is {}.", if enabled { format!("on ({})", agent_options.web_mode) } else { "off".into() }), "completed")
            }
            SlashCommand::MemoryStatus => (
                format!("Memory for the next prompt is {} (scope: {}).",
                    if agent_options.use_memory { "on" } else { "off" },
                    agent_options.memory_scope.as_deref().unwrap_or(if agent_options.use_memory { "local" } else { "off" })),
                "completed",
            ),
            SlashCommand::SetMemory(on) => {
                agent_options.use_memory = on;
                let scope = if on { "local" } else { "off" };
                agent_options.memory_scope = Some(scope.to_owned());
                if let (Some(api), Some(chat_id)) = (command_api, chat_id)
                    && let Err(err) = api.update_chat_settings(
                        chat_id,
                        &json!({ "memory_scope_override": scope }),
                    )
                {
                    surface.error(
                        out,
                        &format!(
                            "Memory updated for next prompt, but failed to persist chat override: {err}"
                        ),
                    )?;
                    return Ok(SlashAction::Continue);
                }
                (format!("Memory for the next prompt is {} ({}).", if on { "on" } else { "off" }, scope), "completed")
            }
            SlashCommand::SetMemoryScope(scope) => {
                agent_options.use_memory = scope != "off";
                agent_options.memory_scope = Some(scope.clone());
                if let (Some(api), Some(chat_id)) = (command_api, chat_id)
                    && let Err(err) = api.update_chat_settings(
                        chat_id,
                        &json!({ "memory_scope_override": scope }),
                    )
                {
                    surface.error(
                        out,
                        &format!(
                            "Memory scope set for next prompt, but failed to persist chat override: {err}"
                        ),
                    )?;
                    return Ok(SlashAction::Continue);
                }
                (format!("Memory scope for the next prompt set to {scope}."), "completed")
            }
            SlashCommand::Update => match super::update::check_newer_release() {
                Ok(Some(release)) => {
                    surface.text(out, &format!("\nUpdating Cortex CLI to {release}...\n"))?;
                    return Ok(SlashAction::Update(release));
                }
                Ok(None) => (
                    format!("Cortex CLI {} is up to date.", env!("CARGO_PKG_VERSION")),
                    "completed",
                ),
                Err(e) => (format!("Could not check for Cortex CLI updates: {e}"), "failed"),
            },
            SlashCommand::AutoUpdateStatus => (
                format!("CLI auto-update is {}.", if super::update::auto_update_enabled() { "on" } else { "off" }),
                "completed",
            ),
            SlashCommand::SetAutoUpdate(on) => {
                let local_res = super::update::set_auto_update_enabled(on);
                let remote_err = command_api.and_then(|api| {
                    api.update_account_settings(&json!({ "cli_auto_update": on })).err()
                });
                match (local_res, remote_err) {
                    (Ok(()), None) => (format!("CLI auto-update is now {}.", if on { "on" } else { "off" }), "completed"),
                    (Ok(()), Some(err)) => (
                        format!("CLI auto-update saved locally as {}, but account sync failed: {err}", if on { "on" } else { "off" }),
                        "failed",
                    ),
                    (Err(e), _) => (format!("Could not save CLI auto-update setting locally: {e}"), "failed"),
                }
            }
            SlashCommand::SetTopic(topic) => {
                if let Some(topic) = topic {
                    agent_options.memory_topic = (!topic.is_empty()).then_some(topic);
                }
                (format!("Next prompt memory topic: {}.", agent_options.memory_topic.as_deref().filter(|s| !s.is_empty()).unwrap_or("server default")), "completed")
            }
            SlashCommand::SetThinking(on) => {
                agent_options.thinking = on;
                (format!("Thinking generation mode for the next prompt is {}.", if on { "on" } else { "off" }), "completed")
            }
            SlashCommand::RemoteStatus => match remote.as_ref() {
                Some(_) => (
                    "Phone control is enabled for this session.".to_owned(),
                    "completed",
                ),
                None => (
                    "Phone control is disabled. Use /rc on to enable it.".to_owned(),
                    "completed",
                ),
            },
            SlashCommand::RemoteOff => {
                if remote_request {
                    (
                        "Use /rc off in the local CLI terminal to disable phone control.".to_owned(),
                        "unsupported",
                    )
                } else {
                    *publisher = None;
                    if let Some(session) = remote.take() {
                        drop(session);
                        ("Phone control is disabled for this session.".to_owned(), "completed")
                    } else {
                        ("Phone control is already disabled.".to_owned(), "completed")
                    }
                }
            }
            SlashCommand::RemoteOn => {
                if remote.is_some() {
                    ("Phone control is already enabled.".to_owned(), "completed")
                } else if let Some(api) = remote_api {
                    match RemoteSessionGuard::register(api.clone()) {
                    Ok(mut session) => {
                        if chat_id.is_some_and(|chat_id| session.bind_chat(chat_id).is_err()) {
                            ("Phone control could not be bound to this conversation; it remains disabled.".to_owned(), "failed")
                        } else {
                            let next_publisher = session.publisher.clone();
                            publish_command_catalog(&next_publisher);
                            *publisher = Some(next_publisher);
                            *remote = Some(session);
                            ("Phone control is enabled for this session.".to_owned(), "completed")
                        }
                    }
                    Err(_) => {
                        ("Phone control could not be enabled; check the connection and try again."
                            .to_owned(), "failed")
                    }
                }
                } else {
                    (
                        "Phone control is unavailable because no authenticated session is active."
                            .to_owned(),
                        "failed",
                    )
                }
            }
            SlashCommand::ThinkingStatus => (
                format!("Thinking generation mode for the next prompt is {}; Ctrl+T controls display of server-provided thinking (currently {}).", if agent_options.thinking { "on" } else { "off" }, if *thinking_visible { "visible" } else { "hidden" }),
                "completed",
            ),
            SlashCommand::Quit => {
                surface.text(out, "\nEnding this CLI session.\n")?;
                return Ok(SlashAction::Quit);
            }
            SlashCommand::Tasks(_) => ("Background task controls are available in the local interactive terminal.".into(), "unsupported"),
            SlashCommand::Steer { .. } => ("Steer instructions apply while a turn is active.".into(), "failed"),
            SlashCommand::Resume(_) => unreachable!("resume handled before command dispatch"),
        };
    if !remote_request {
        let indented = message
            .lines()
            .map(|line| {
                if line.is_empty() {
                    String::new()
                } else {
                    format!("  {line}")
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        if word_wrap {
            surface.prose(out, &format!("\n{indented}\n"))?;
        } else {
            surface.text(out, &format!("\n{indented}\n"))?;
        }
    } else if word_wrap {
        surface.prose(out, &format!("\n{message}\n"))?;
    } else {
        surface.text(out, &format!("\n{message}\n"))?;
    }
    if remote_request && let (Some(publisher), Some(prompt)) = (publisher.as_ref(), remote_prompt) {
        publisher.publish(
            RemoteEventKind::Progress,
            command_result_payload(prompt, result_status, &message),
        );
    }
    Ok(SlashAction::Continue)
}

impl Drop for RemoteSessionGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.publisher.stop();
        if self.registered {
            let _ = self.api.unregister_remote_session(&self.session_id);
        }
    }
}

fn remote_listener(
    api: Arc<CortexClient>,
    session_id: String,
    cursor: Arc<AtomicU64>,
    sender: mpsc::Sender<RemoteEvent>,
    online: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
) {
    remote_listener_with(
        |after| api.remote_commands(&session_id, after),
        cursor,
        sender,
        online,
        stop,
    );
}

fn remote_listener_with<F>(
    mut connect: F,
    cursor: Arc<AtomicU64>,
    sender: mpsc::Sender<RemoteEvent>,
    online: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
) where
    F: FnMut(u64) -> Result<Box<dyn Read + Send>, ChatFailure>,
{
    let mut attempt = 0;
    while !stop.load(Ordering::Relaxed) {
        let after = cursor.load(Ordering::Relaxed);
        let connected = connect(after);
        match connected {
            Ok(mut stream) => {
                online.store(true, Ordering::Relaxed);
                let mut decoder = crate::dal::remote::remote_sse::RemoteSseDecoder::default();
                let mut buffer = [0; 8192];
                loop {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    match stream.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(count) => match decoder.feed(&buffer[..count]) {
                            Ok(events) => {
                                for event in events {
                                    if sender.send(event).is_err() {
                                        return;
                                    }
                                }
                            }
                            Err(_) => break,
                        },
                    }
                }
                online.store(false, Ordering::Relaxed);
            }
            Err(ChatFailure::Rejected(Some(1051))) => {
                online.store(false, Ordering::Relaxed);
                break;
            }
            Err(_) => online.store(false, Ordering::Relaxed),
        }
        if stop.load(Ordering::Relaxed) {
            break;
        }
        thread::sleep(reconnect_delay(attempt));
        attempt = attempt.saturating_add(1);
    }
}

fn publish_chat_event(
    publisher: Option<&RemotePublisher>,
    context: Option<&RemoteTurnContext>,
    turn_id: Option<&str>,
    event: &StreamEvent,
) {
    match event.name.as_str() {
        "stage" => {
            let mut progress = json!({
                "event": "stage",
                "message": event.message,
                "stage": event.data["stage"],
                "status": event.data["status"]
            });
            for key in [
                "expected_ms",
                "notice_number",
                "error_number",
                "time_ms",
                "session_id",
                "output_id",
            ] {
                if let Some(value) = event.data.get(key) {
                    progress[key] = value.clone();
                }
            }
            if event.data["stage"] == "accept"
                && event.data["status"] == "started"
                && let Some(command_id) = context.and_then(RemoteTurnContext::command_id)
            {
                progress["command_id"] = json!(command_id);
            }
            publish_turn_event(publisher, RemoteEventKind::Progress, progress, turn_id);
        }
        "step" => {
            let mut progress = json!({
                "event": "step",
                "message": event.message,
                "step": event.data["step"]
            });
            for key in ["progress", "elapsed_ms"] {
                if let Some(value) = event.data.get(key) {
                    progress[key] = value.clone();
                }
            }
            publish_turn_event(publisher, RemoteEventKind::Progress, progress, turn_id);
        }
        "notice" => publish_turn_event(
            publisher,
            RemoteEventKind::Progress,
            json!({"event":"notice", "notice_number":event.data["notice_number"]}),
            turn_id,
        ),
        "error" => {
            if let Some(context) = context {
                context.record(RemoteTurnOutcome::Error(event.message.clone()));
            }
            publish_turn_event(
                publisher,
                RemoteEventKind::Progress,
                json!({"stage":"parent_error","message":event.message}),
                turn_id,
            );
        }
        "done" => {
            if let Some(context) = context {
                context.record(RemoteTurnOutcome::Complete {
                    session_id: event.data["session_id"].as_str().map(str::to_owned),
                    output_id: event.data["output_id"].as_str().map(str::to_owned),
                    total_ms: event.data["total_ms"].as_u64(),
                });
            }
            publish_turn_event(
                publisher,
                RemoteEventKind::Progress,
                json!({"stage":"parent_complete","message":"Parent output completed; confirming the bound child."}),
                turn_id,
            );
        }
        _ => {}
    }
}

fn follow_remote_turn<G: ChatApi>(
    api: &G,
    stream: Box<dyn Read + Send>,
    state: &mut ChatState,
    publisher: Option<&RemotePublisher>,
    context: Option<&RemoteTurnContext>,
    mut on_event: impl FnMut(StreamEvent) -> Result<(), ChatFailure>,
) -> Result<(), ChatFailure> {
    const ANSWER_FLUSH_BYTES: usize = 96;
    const ANSWER_FLUSH_INTERVAL: Duration = Duration::from_millis(200);
    let mut answer = String::new();
    let mut last_answer_flush = Instant::now();
    let result = follow_transport(api, stream, state, |event| {
        let turn_id = context.and_then(|context| context.observe_event(&event));
        let accept_stage = event.name == "stage"
            && event.data["stage"] == "accept"
            && event.data["status"] == "started";
        let binding_allows_publish =
            accept_stage || context.is_none_or(RemoteTurnContext::wait_for_binding);
        if event.name == "token" && publisher.is_some() && binding_allows_publish {
            answer.push_str(event.data["text"].as_str().unwrap_or(""));
            if answer.len() >= ANSWER_FLUSH_BYTES
                || (!answer.is_empty() && last_answer_flush.elapsed() >= ANSWER_FLUSH_INTERVAL)
            {
                publish_turn_event(
                    publisher,
                    RemoteEventKind::AnswerPart,
                    json!({"text":std::mem::take(&mut answer)}),
                    turn_id.as_deref(),
                );
                last_answer_flush = Instant::now();
            }
        } else if publisher.is_none() || binding_allows_publish {
            if !answer.is_empty() {
                publish_turn_event(
                    publisher,
                    RemoteEventKind::AnswerPart,
                    json!({"text":std::mem::take(&mut answer)}),
                    turn_id.as_deref(),
                );
                last_answer_flush = Instant::now();
            }
            // The main loop binds this accepted chat to the current remote
            // session before it publishes the acceptance receipt.
            if !accept_stage {
                publish_chat_event(publisher, context, turn_id.as_deref(), &event);
            }
        }
        let sent = on_event(event);
        if sent.is_err()
            && let Some(context) = context
        {
            context.fail_pending_binding();
        }
        sent
    });
    let binding_allows_publish = context.is_none_or(RemoteTurnContext::wait_for_binding);
    if let Some(context) = context {
        context.set_turn_id(state.output_id.as_deref());
        if let Err(error) = result {
            context.record_failure(error);
            if binding_allows_publish {
                publish_turn_event(
                    publisher,
                    RemoteEventKind::Progress,
                    json!({"stage":"parent_error","message":error.to_string()}),
                    state.output_id.as_deref(),
                );
            }
        }
    }
    if !answer.is_empty() && binding_allows_publish {
        publish_turn_event(
            publisher,
            RemoteEventKind::AnswerPart,
            json!({"text":answer}),
            context.and_then(RemoteTurnContext::turn_id).as_deref(),
        );
    }
    result
}

struct AgentInput {
    options: AgentOptions,
    text: String,
    file_ids: Vec<String>,
    workspace_context_file_id: Option<String>,
}

struct PreparedWorkspaceContext {
    file_id: Option<String>,
    root: std::path::PathBuf,
    instructions: crate::domain::models::workspace::ProjectInstructions,
}

fn prepare_workspace_context_for_turn(
    api: &dyn ChatApi,
) -> Result<PreparedWorkspaceContext, ChatFailure> {
    let cwd = std::env::current_dir().map_err(|_| ChatFailure::InvalidInput)?;
    let root = crate::domain::services::workspace::project_root(&cwd)
        .map_err(|_| ChatFailure::InvalidInput)?;
    let instructions = crate::domain::services::workspace::load_for(&root, &cwd)
        .map_err(|_| ChatFailure::InvalidInput)?;
    let file_id = if instructions.text.is_empty() {
        None
    } else {
        // Instructions are temporary caller-owned context for this accepted turn,
        // not permanent chat attachments. Refresh before the POST; never retry an
        // ambiguous chat POST merely to replace an expired context identity.
        let id = api.upload_temporary_text("project-instructions.json", &instructions.text)?;
        if !valid_id(&id) {
            return Err(ChatFailure::InvalidResponse);
        }
        Some(id)
    };
    Ok(PreparedWorkspaceContext {
        file_id,
        root,
        instructions,
    })
}

fn spawn_turn<G: ChatApi + 'static>(
    api: Arc<G>,
    chat_id: Option<String>,
    input: AgentInput,
    remote_turn: Option<RemoteTurnPublisher>,
    telemetry: Option<Arc<Telemetry>>,
    sender: mpsc::Sender<Result<StreamEvent, ChatFailure>>,
) {
    thread::spawn(move || {
        let publisher = remote_turn.as_ref().map(|turn| &turn.publisher);
        let turn_context = remote_turn.as_ref().and_then(|turn| turn.context.as_ref());
        let mut state = ChatState {
            chat_id: chat_id.clone(),
            ..Default::default()
        };
        let result = api
            .send_agent_with_options(
                chat_id.as_deref(),
                &input.text,
                &input.file_ids,
                input.workspace_context_file_id.as_deref(),
                &input.options,
            )
            .and_then(|stream| {
                follow_remote_turn(
                    api.as_ref(),
                    stream,
                    &mut state,
                    publisher,
                    turn_context,
                    |event| sender.send(Ok(event)).map_err(|_| ChatFailure::Connection),
                )
            });
        if let Some(telemetry) = telemetry {
            telemetry.chat_result(result);
        }
        if let Err(error) = result {
            if let Some(context) = turn_context {
                context.record_failure(error);
                if state.output_id.is_none()
                    && !matches!(
                        error,
                        ChatFailure::Connection | ChatFailure::IncompleteStream
                    )
                    && context.mark_parent_error_published()
                {
                    let turn_id = context.turn_id();
                    publish_turn_event(
                        publisher,
                        RemoteEventKind::Progress,
                        json!({
                            "stage": "parent_error",
                            "message": clean(&error.to_string()),
                        }),
                        turn_id.as_deref(),
                    );
                }
            }
            let _ = sender.send(Err(error));
        }
    });
}

#[cfg(test)]
fn begin_turn_with_context<G: ChatApi + 'static>(
    api: Arc<G>,
    chat_id: Option<String>,
    prompt: String,
    file_ids: Vec<String>,
    publisher: Option<RemotePublisher>,
    turn_context: Option<RemoteTurnContext>,
    telemetry: Option<Arc<Telemetry>>,
) -> mpsc::Receiver<Result<StreamEvent, ChatFailure>> {
    begin_agent_turn(
        api,
        chat_id,
        AgentInput {
            text: prompt,
            file_ids,
            workspace_context_file_id: None,
            options: AgentOptions::default(),
        },
        publisher,
        turn_context,
        telemetry,
    )
}

fn begin_agent_turn<G: ChatApi + 'static>(
    api: Arc<G>,
    chat_id: Option<String>,
    input: AgentInput,
    publisher: Option<RemotePublisher>,
    turn_context: Option<RemoteTurnContext>,
    telemetry: Option<Arc<Telemetry>>,
) -> mpsc::Receiver<Result<StreamEvent, ChatFailure>> {
    let (sender, receiver) = mpsc::channel();
    spawn_turn(
        api,
        chat_id,
        input,
        publisher.map(|publisher| RemoteTurnPublisher {
            publisher,
            context: turn_context,
        }),
        telemetry,
        sender,
    );
    receiver
}

fn spawn_reconnect_turn<G: ChatApi + 'static>(
    api: Arc<G>,
    chat_id: String,
    output_id: String,
    publisher: Option<RemotePublisher>,
    turn_context: Option<RemoteTurnContext>,
    telemetry: Option<Arc<Telemetry>>,
    sender: mpsc::Sender<Result<StreamEvent, ChatFailure>>,
) {
    thread::spawn(move || {
        let mut state = ChatState {
            chat_id: Some(chat_id.clone()),
            output_id: Some(output_id.clone()),
            ..Default::default()
        };
        if let Some(context) = turn_context.as_ref() {
            context.set_turn_id(Some(&output_id));
        }
        let result = api
            .reconnect_agent(&chat_id, &output_id, 0)
            .and_then(|stream| {
                follow_remote_turn(
                    api.as_ref(),
                    stream,
                    &mut state,
                    publisher.as_ref(),
                    turn_context.as_ref(),
                    |event| sender.send(Ok(event)).map_err(|_| ChatFailure::Connection),
                )
            });
        if let Some(telemetry) = telemetry {
            telemetry.chat_result(result);
        }
        if let Err(error) = result {
            if let Some(context) = turn_context {
                context.record_failure(error);
                if state.output_id.is_none()
                    && !matches!(
                        error,
                        ChatFailure::Connection | ChatFailure::IncompleteStream
                    )
                    && context.mark_parent_error_published()
                {
                    let turn_id = context.turn_id();
                    publish_turn_event(
                        publisher.as_ref(),
                        RemoteEventKind::Progress,
                        json!({
                            "stage": "parent_error",
                            "message": clean(&error.to_string()),
                        }),
                        turn_id.as_deref(),
                    );
                }
            }
            let _ = sender.send(Err(error));
        }
    });
}

enum BoundChildMessage {
    Bound(String, String),
    Output(StreamEvent),
    Lifecycle(StreamEvent),
    ConfirmedTerminal(String),
    Error(ChatFailure),
}

struct BoundChildTracker {
    receiver: mpsc::Receiver<BoundChildMessage>,
    stop: Arc<AtomicBool>,
    terminal: bool,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ChildRunEvent {
    seq: u64,
    event_id: String,
    kind: String,
    #[serde(deserialize_with = "deserialize_present_option")]
    message: Option<String>,
    #[serde(deserialize_with = "deserialize_present_option")]
    result: Option<String>,
    #[serde(deserialize_with = "deserialize_present_option")]
    error_code: Option<String>,
    #[serde(deserialize_with = "deserialize_present_option")]
    action_id: Option<String>,
    #[serde(deserialize_with = "deserialize_present_option")]
    action_kind: Option<String>,
    #[serde(deserialize_with = "deserialize_present_option")]
    payload_digest: Option<String>,
    #[serde(deserialize_with = "deserialize_present_option")]
    display: Option<String>,
    #[serde(deserialize_with = "deserialize_present_option")]
    approved: Option<bool>,
    created_at: String,
}

fn deserialize_present_option<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    <Option<T> as serde::Deserialize>::deserialize(deserializer)
}

fn decode_child_lifecycle_frame(
    frame: crate::dal::remote::sse::SseFrame,
    after: u64,
) -> Result<StreamEvent, ChatFailure> {
    if frame.name == "error" {
        return Err(ChatFailure::Connection);
    }
    let event: ChildRunEvent =
        serde_json::from_slice(&frame.data).map_err(|_| ChatFailure::InvalidResponse)?;
    let valid_kind = matches!(
        event.kind.as_str(),
        "queued"
            | "progress"
            | "completed"
            | "failed"
            | "cancel_requested"
            | "cancelled"
            | "action_requested"
            | "action_answered"
    );
    if frame.id != Some(event.seq)
        || event.seq <= after
        || frame.name != event.kind
        || !valid_kind
        || !valid_id(&event.event_id)
        || event.created_at.is_empty()
        || event.created_at.len() > 64
        || event
            .message
            .as_ref()
            .is_some_and(|value| value.len() > 64_000)
        || event
            .result
            .as_ref()
            .is_some_and(|value| value.len() > 64_000)
        || event
            .error_code
            .as_ref()
            .is_some_and(|value| value.len() > 128)
        || event
            .action_id
            .as_ref()
            .is_some_and(|value| !valid_id(value))
        || event
            .action_kind
            .as_ref()
            .is_some_and(|value| value.len() > 128)
        || event
            .payload_digest
            .as_ref()
            .is_some_and(|value| value.len() > 128)
        || event
            .display
            .as_ref()
            .is_some_and(|value| value.len() > 64_000)
    {
        return Err(ChatFailure::InvalidResponse);
    }
    let message = event.message.clone().unwrap_or_default();
    let data = json!({
        "seq": event.seq,
        "event_id": event.event_id,
        "kind": event.kind,
        "message": event.message,
        "result": event.result,
        "error_code": event.error_code,
        "action_id": event.action_id,
        "action_kind": event.action_kind,
        "payload_digest": event.payload_digest,
        "display": event.display,
        "approved": event.approved,
        "created_at": event.created_at,
    });
    Ok(StreamEvent {
        id: frame.id,
        name: frame.name,
        message,
        data,
    })
}

#[derive(Default)]
struct ParentEventPump {
    disconnected: bool,
    failed: bool,
}

enum ParentEventPoll {
    Event(Result<StreamEvent, ChatFailure>),
    Empty,
    WaitingForChild,
    Disconnected,
    Failed,
}

impl ParentEventPump {
    fn poll(
        &mut self,
        receiver: &mpsc::Receiver<Result<StreamEvent, ChatFailure>>,
        child_live: bool,
    ) -> ParentEventPoll {
        if self.failed {
            return if child_live {
                ParentEventPoll::WaitingForChild
            } else {
                ParentEventPoll::Failed
            };
        }
        if self.disconnected {
            return if child_live {
                ParentEventPoll::WaitingForChild
            } else {
                ParentEventPoll::Disconnected
            };
        }
        match receiver.try_recv() {
            Ok(event) => ParentEventPoll::Event(event),
            Err(mpsc::TryRecvError::Empty) => ParentEventPoll::Empty,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.disconnected = true;
                if child_live {
                    ParentEventPoll::WaitingForChild
                } else {
                    ParentEventPoll::Disconnected
                }
            }
        }
    }

    fn fail(&mut self, child_live: bool) -> ParentEventPoll {
        self.failed = true;
        if child_live {
            ParentEventPoll::WaitingForChild
        } else {
            ParentEventPoll::Failed
        }
    }
}

fn verify_child_binding(
    detail: &crate::domain::services::chat::BoundChildDetail,
    child_id: &str,
    parent_chat: &str,
    parent_output: &str,
    parent_call: &str,
) -> Result<(), ChatFailure> {
    if detail.child_id != child_id
        || detail.parent_chat_session_id.as_deref() != Some(parent_chat)
        || detail.parent_output_id.as_deref() != Some(parent_output)
        || detail.parent_call_id.as_deref() != Some(parent_call)
    {
        return Err(ChatFailure::InvalidResponse);
    }
    Ok(())
}

fn confirm_child_terminal(
    api: &dyn ChatApi,
    remote_session: &str,
    child_id: &str,
    parent_chat: &str,
    parent_output: &str,
    parent_call: &str,
    sender: &mpsc::Sender<BoundChildMessage>,
) -> bool {
    let Ok(detail) =
        api.bound_child_detail_for_parent(remote_session, child_id, parent_chat, parent_output)
    else {
        return false;
    };
    if verify_child_binding(&detail, child_id, parent_chat, parent_output, parent_call).is_err()
        || !matches!(detail.status.as_str(), "completed" | "failed" | "cancelled")
    {
        return false;
    }
    sender
        .send(BoundChildMessage::ConfirmedTerminal(detail.status))
        .is_ok()
}

fn observe_child_lifecycle(tracker: &mut BoundChildTracker, event: &StreamEvent) -> bool {
    if matches!(event.name.as_str(), "completed" | "failed" | "cancelled") && !tracker.terminal {
        tracker.terminal = true;
        true
    } else {
        false
    }
}

fn publish_child_progress(
    publisher: Option<&RemotePublisher>,
    parent_output_id: Option<&str>,
    status: &str,
) {
    let (stage, message) = match status {
        "running" => ("child_running", "A linked child task is running."),
        "completed" => ("child_complete", "The linked child task completed."),
        "failed" => ("child_complete", "The linked child task failed."),
        "cancelled" => ("child_complete", "The linked child task was cancelled."),
        _ => return,
    };
    let Some(parent_output_id) = parent_output_id.filter(|id| valid_id(id)) else {
        return;
    };
    publish_turn_event(
        publisher,
        RemoteEventKind::Progress,
        json!({"stage":stage,"status":status,"message":message}),
        Some(parent_output_id),
    );
}

fn parent_can_finish(parent_done_pending: bool, tracker: Option<&BoundChildTracker>) -> bool {
    parent_done_pending && tracker.is_none_or(|tracker| tracker.terminal)
}

fn cleanup_finished_turn(
    finish_pending: &mut bool,
    finished: bool,
    receiver: &mut Option<mpsc::Receiver<Result<StreamEvent, ChatFailure>>>,
    child_tracker: &mut Option<BoundChildTracker>,
    child_state: &mut Option<ChatState>,
) -> bool {
    *finish_pending |= finished;
    if !*finish_pending
        || child_tracker
            .as_ref()
            .is_some_and(|tracker| !tracker.terminal)
    {
        return false;
    }
    *finish_pending = false;
    *receiver = None;
    *child_tracker = None;
    *child_state = None;
    true
}

impl Drop for BoundChildTracker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

fn begin_bound_child_tracker<G: ChatApi + 'static>(
    api: Arc<G>,
    remote_session: String,
    child_id: String,
    parent_chat: String,
    parent_output: String,
    parent_call: String,
) -> BoundChildTracker {
    let (sender, receiver) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let lifecycle_api = api.clone();
    let lifecycle_sender = sender.clone();
    let lifecycle_remote = remote_session.clone();
    let lifecycle_child = child_id.clone();
    let lifecycle_parent_chat = parent_chat.clone();
    let lifecycle_parent_output = parent_output.clone();
    let lifecycle_parent_call = parent_call.clone();
    let lifecycle_stop = stop.clone();
    thread::spawn(move || {
        let mut after = 0;
        let mut reported_error = false;
        while !lifecycle_stop.load(Ordering::Acquire) {
            let mut stream = match lifecycle_api.bound_child_events_for_parent(
                &lifecycle_remote,
                &lifecycle_child,
                &lifecycle_parent_chat,
                &lifecycle_parent_output,
                after,
            ) {
                Ok(stream) => stream,
                Err(error) => {
                    if !reported_error {
                        let _ = lifecycle_sender.send(BoundChildMessage::Error(error));
                        reported_error = true;
                    }
                    if confirm_child_terminal(
                        lifecycle_api.as_ref(),
                        &lifecycle_remote,
                        &lifecycle_child,
                        &lifecycle_parent_chat,
                        &lifecycle_parent_output,
                        &lifecycle_parent_call,
                        &lifecycle_sender,
                    ) {
                        return;
                    }
                    thread::sleep(Duration::from_millis(250));
                    continue;
                }
            };
            let mut decoder = SseFrameDecoder::default();
            let mut buffer = [0u8; 8192];
            'stream: while !lifecycle_stop.load(Ordering::Acquire) {
                let count = match stream.read(&mut buffer) {
                    Ok(count) => count,
                    Err(_) => {
                        if !reported_error {
                            let _ = lifecycle_sender
                                .send(BoundChildMessage::Error(ChatFailure::Connection));
                            reported_error = true;
                        }
                        break;
                    }
                };
                if count == 0 {
                    break;
                }
                let frames = match decoder.feed(&buffer[..count]) {
                    Ok(frames) => frames,
                    Err(error) => {
                        if !reported_error {
                            let _ = lifecycle_sender.send(BoundChildMessage::Error(error));
                            reported_error = true;
                        }
                        break;
                    }
                };
                for frame in frames {
                    let event = match decode_child_lifecycle_frame(frame, after) {
                        Ok(event) => event,
                        Err(error) => {
                            if !reported_error {
                                let _ = lifecycle_sender.send(BoundChildMessage::Error(error));
                                reported_error = true;
                            }
                            break 'stream;
                        }
                    };
                    after = event.id.unwrap_or(after);
                    let terminal =
                        matches!(event.name.as_str(), "completed" | "failed" | "cancelled");
                    if lifecycle_sender
                        .send(BoundChildMessage::Lifecycle(event))
                        .is_err()
                    {
                        return;
                    }
                    if terminal {
                        return;
                    }
                }
            }
            if lifecycle_stop.load(Ordering::Acquire) {
                return;
            }
            if confirm_child_terminal(
                lifecycle_api.as_ref(),
                &lifecycle_remote,
                &lifecycle_child,
                &lifecycle_parent_chat,
                &lifecycle_parent_output,
                &lifecycle_parent_call,
                &lifecycle_sender,
            ) {
                return;
            }
            thread::sleep(Duration::from_millis(250));
        }
    });

    let detail_stop = stop.clone();
    thread::spawn(move || {
        let result = (|| {
            let deadline = Instant::now() + Duration::from_secs(45);
            let (chat_id, output_id) = loop {
                if detail_stop.load(Ordering::Acquire) {
                    return Ok(());
                }
                let detail = match api.bound_child_detail_for_parent(
                    &remote_session,
                    &child_id,
                    &parent_chat,
                    &parent_output,
                ) {
                    Ok(detail) => detail,
                    Err(ChatFailure::Connection) if Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(250));
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                verify_child_binding(
                    &detail,
                    &child_id,
                    &parent_chat,
                    &parent_output,
                    &parent_call,
                )?;
                match (
                    detail.child_chat_session_id,
                    detail.child_output_id,
                    detail.status.as_str(),
                ) {
                    (Some(chat), Some(output), _) => break (chat, output),
                    (None, None, "completed" | "failed" | "cancelled") => return Ok(()),
                    (None, None, _) if Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(250));
                    }
                    _ => return Err(ChatFailure::InvalidResponse),
                }
            };
            if !valid_id(&chat_id) || !valid_id(&output_id) {
                return Err(ChatFailure::InvalidResponse);
            }
            sender
                .send(BoundChildMessage::Bound(chat_id.clone(), output_id.clone()))
                .map_err(|_| ChatFailure::Connection)?;
            let mut state = ChatState {
                chat_id: Some(chat_id.clone()),
                output_id: Some(output_id.clone()),
                ..Default::default()
            };
            let stream = api.reconnect_agent(&chat_id, &output_id, 0)?;
            follow_transport(api.as_ref(), stream, &mut state, |event| {
                sender
                    .send(BoundChildMessage::Output(event))
                    .map_err(|_| ChatFailure::Connection)
            })
        })();
        if let Err(error) = result {
            let _ = sender.send(BoundChildMessage::Error(error));
        }
    });
    BoundChildTracker {
        receiver,
        stop,
        terminal: false,
    }
}

fn defer_for_new_target_instructions(
    api: &dyn ChatApi,
    state: &mut ChatState,
    request: &crate::domain::models::tools::ToolRequest,
    cwd: &std::path::Path,
) -> Result<bool, ChatFailure> {
    if !state.workspace_context_required {
        return Ok(false);
    }
    let canonical_root = state
        .workspace_root
        .as_deref()
        .ok_or(ChatFailure::InvalidInput)?
        .canonicalize()
        .map_err(|_| ChatFailure::InvalidInput)?;
    let root = canonical_root.as_path();
    let execution_root = cwd.canonicalize().map_err(|_| ChatFailure::InvalidInput)?;
    if !execution_root.starts_with(root) {
        return Err(ChatFailure::InvalidInput);
    }
    // Only structured tool targets are considered. Command argv and subagent
    // prose are deliberately not interpreted as file paths.
    let mut targets = vec![execution_root.clone()];
    // Retain prior validated target scopes so each accepted snapshot extends
    // the caller's current instruction set instead of replacing sibling rules.
    for source in &state.workspace_instructions.sources {
        targets.push(root.join(source));
    }
    let add_target = |raw: &str, targets: &mut Vec<std::path::PathBuf>| {
        let path = crate::domain::services::tools::expand_home(raw);
        let path = if path.is_absolute() {
            path
        } else {
            execution_root.join(path)
        };
        if let Ok(path) = path.canonicalize()
            && path.starts_with(root)
        {
            targets.push(path);
        }
    };
    match request.name {
        ToolName::ViewFile | ToolName::ReplaceFileContent => {
            let raw = request.arguments["path"]
                .as_str()
                .ok_or(ChatFailure::InvalidResponse)?;
            add_target(raw, &mut targets);
        }
        ToolName::GrepSearch => {
            let paths = request.arguments["paths"]
                .as_array()
                .ok_or(ChatFailure::InvalidResponse)?;
            for path in paths {
                add_target(
                    path.as_str().ok_or(ChatFailure::InvalidResponse)?,
                    &mut targets,
                );
            }
        }
        ToolName::RunCommand => {
            let raw = request.arguments["cwd"]
                .as_str()
                .ok_or(ChatFailure::InvalidResponse)?;
            add_target(raw, &mut targets);
        }
        ToolName::InvokeSubagent
        | ToolName::RequestDecision
        | ToolName::ProcessStatus
        | ToolName::ProcessStop => {}
    }
    let instructions = crate::domain::services::workspace::load_for_targets(root, &targets)
        .map_err(|_| ChatFailure::InvalidInput)?;
    if instructions.digest == state.workspace_instructions.digest && state.workspace_context_known {
        return Ok(false);
    }
    if instructions.text.is_empty() {
        state.workspace_context_known = true;
        return Ok(false);
    }
    let uploaded = api.upload_temporary_text("project-instructions.json", &instructions.text)?;
    if !valid_id(&uploaded) {
        return Err(ChatFailure::InvalidResponse);
    }
    let (chat, output) = match (state.chat_id.clone(), state.output_id.clone()) {
        (Some(chat), Some(output)) => (chat, output),
        _ => return Err(ChatFailure::InvalidResponse),
    };
    let receipt = api.require_workspace_context(&chat, &output, request, &uploaded)?;
    if receipt.session_id != chat
        || receipt.output_id != output
        || receipt.call_id != request.call_id
        || receipt.disposition != "context_required"
        || receipt.action_digest != request.action_digest()
    {
        return Err(ChatFailure::InvalidResponse);
    }
    state.workspace_context_file_id = Some(uploaded);
    state.workspace_instructions = instructions;
    state.workspace_context_known = true;
    Ok(true)
}

fn submit_tool_call(
    api: &dyn ChatApi,
    state: &mut ChatState,
    remote_session: Option<&str>,
    allow_child_creation: bool,
    mode: ExecutionMode,
    confirmed_delegation: bool,
) -> Result<Option<String>, ChatFailure> {
    let request = state
        .tool_request
        .take()
        .ok_or(ChatFailure::InvalidResponse)?;
    let (chat, output) = match (state.chat_id.clone(), state.output_id.clone()) {
        (Some(chat), Some(output)) => (chat, output),
        _ => return Err(ChatFailure::InvalidResponse),
    };
    if request.name == ToolName::RequestDecision {
        // Nothing runs: the user answers and the answer is the tool result
        // (Cortex 1.8).
        let decision =
            crate::domain::models::tools::DecisionRequest::from_arguments(&request.arguments)
                .ok_or(ChatFailure::InvalidResponse)?;
        state.pending_decision =
            Some(crate::domain::services::chat::PendingDecision { request, decision });
        return Ok(None);
    }
    if matches!(
        request.name,
        ToolName::ReplaceFileContent | ToolName::RunCommand | ToolName::InvokeSubagent
    ) && state
        .replayed_tool_calls
        .iter()
        .any(|id| id == &request.call_id)
    {
        return Err(ChatFailure::ExecutionOutcomeUncertain);
    }
    let cwd = std::env::current_dir().map_err(|_| ChatFailure::InvalidInput)?;
    if defer_for_new_target_instructions(api, state, &request, &cwd)? {
        return Ok(Some(
            "Tool call deferred: updated project instructions were loaded; the action was not executed.".into(),
        ));
    }
    let execution_root = std::env::current_dir().map_err(|_| ChatFailure::InvalidInput)?;
    let decision = crate::domain::services::execution::facts_for_request(&request, &execution_root)
        .map(|facts| {
            crate::domain::services::execution::decide_guarded(
                mode,
                facts,
                &request,
                &execution_root,
                state.session_tainted,
            )
        });
    let refused = match &decision {
        Err(error) => Some(path_check_observation(&request, &execution_root, error)),
        Ok(ExecutionDecision::Deny(reason)) => Some(reason.message().to_owned()),
        Ok(_) => None,
    };
    let decided = match &decision {
        Ok(decided) => *decided,
        Err(_) => ExecutionDecision::Ask { notice: None },
    };
    if let Some(observation) = refused {
        let observation = observation.as_str();
        api.submit_tool_result(
            &chat,
            &output,
            &ToolResult {
                call_id: request.call_id.clone(),
                name: request.name,
                output: observation.into(),
            },
        )?;
        return Ok(Some(record_cli_operation(
            state,
            &request,
            observation,
            Duration::ZERO,
        )));
    }
    if request.name == ToolName::InvokeSubagent
        && allow_child_creation
        && matches!(decision, Ok(ExecutionDecision::Ask { .. }))
        && !confirmed_delegation
    {
        state.pending_delegation = Some(request);
        return Ok(None);
    }
    if allow_child_creation
        && request.name == ToolName::InvokeSubagent
        && let Some(remote_session) = remote_session
    {
        let child_id =
            api.register_bound_child(remote_session, &chat, &output, &request.call_id)?;
        state.child_id = Some(child_id);
        state.child_call_id = Some(request.call_id);
        return Ok(None);
    }
    let operation_started = Instant::now();
    let mut local_failure = false;
    let session_process_result = if matches!(
        request.name,
        ToolName::ProcessStatus | ToolName::ProcessStop
    ) {
        if request.name == ToolName::ProcessStop && mode == ExecutionMode::ReadOnly {
            Ok(Some(
                "Not executed: stopping managed processes is outside read-only mode.".to_owned(),
            ))
        } else {
            crate::domain::services::tools::execute_session_process_tool(
                &request,
                &state.process_registry,
            )
        }
    } else {
        Ok(None)
    };
    let output_text = match session_process_result.and_then(|res| {
        if let Some(output) = res {
            Ok(Some(output))
        } else {
            execute_readonly(&request)
        }
    }) {
        Ok(Some(output)) => output,
        Ok(None) => match request.name {
            ToolName::InvokeSubagent => {
                if allow_child_creation {
                    "Not executed: an active owner-bound session is required for child work.".into()
                } else {
                    "Not executed: nested child delegation is outside this bounded runner.".into()
                }
            }
            ToolName::ReplaceFileContent | ToolName::RunCommand => {
                if let Some(remote_session) = remote_session {
                    let receipt = api
                        .create_output_action(remote_session, &chat, &output, &request)
                        .map_err(|_| ChatFailure::ExecutionOutcomeUncertain)?;
                    if !receipt.matches(&request) || receipt.status != "pending" {
                        return Err(ChatFailure::ExecutionOutcomeUncertain);
                    }
                    let preimage = match crate::domain::services::tools::prepare_action(&request) {
                        Ok(preimage) => preimage,
                        Err(error) => {
                            let result = format!("Not executed: {error}");
                            let denied = api
                                .answer_output_action(
                                    remote_session,
                                    &chat,
                                    &output,
                                    &receipt.action_id,
                                    false,
                                )
                                .map_err(|_| ChatFailure::ExecutionOutcomeUncertain)?;
                            if !denied.matches(&request) || denied.status != "denied" {
                                return Err(ChatFailure::ExecutionOutcomeUncertain);
                            }
                            api.submit_tool_result(
                                &chat,
                                &output,
                                &ToolResult {
                                    call_id: request.call_id.clone(),
                                    name: request.name,
                                    output: result.clone(),
                                },
                            )?;
                            let summary = record_cli_operation(
                                state,
                                &request,
                                &result,
                                operation_started.elapsed(),
                            );
                            return Ok(Some(summary));
                        }
                    };
                    let assessment = state
                        .command_assessor
                        .as_ref()
                        .filter(|_| request.name == ToolName::RunCommand)
                        .map(|assessor| {
                            crate::domain::services::command_safety::Gate::start(
                                crate::domain::services::command_safety::request(
                                    &request,
                                    &preimage,
                                    &state.human_messages,
                                    &state.command_observations,
                                ),
                                assessor.clone(),
                                api.clone_for_progress(),
                                crate::domain::services::command_safety::Binding {
                                    remote: remote_session.into(),
                                    chat: chat.clone(),
                                    output: output.clone(),
                                    action: receipt.action_id.clone(),
                                },
                                state.command_safety_first_party,
                            )
                        });
                    state.pending_action =
                        Some(crate::domain::services::chat::PendingOutputAction {
                            request,
                            receipt,
                            preimage,
                            completed_result: None,
                            assessment,
                            decision: decided,
                        });
                    return Ok(None);
                } else {
                    "Not executed: an active owner-bound session is required for approval.".into()
                }
            }
            ToolName::ViewFile
            | ToolName::GrepSearch
            | ToolName::RequestDecision
            | ToolName::ProcessStatus
            | ToolName::ProcessStop => {
                return Err(ChatFailure::InvalidResponse);
            }
        },
        Err(error) => {
            local_failure = true;
            error.to_string()
        }
    };
    if output_text.len() > crate::domain::models::tools::MAX_TOOL_RESULT_BYTES {
        return Err(ChatFailure::InvalidResponse);
    }
    api.submit_tool_result(
        &chat,
        &output,
        &ToolResult {
            call_id: request.call_id.clone(),
            name: request.name,
            output: output_text.clone(),
        },
    )?;
    let summary = record_cli_operation_status(
        state,
        &request,
        &output_text,
        operation_started.elapsed(),
        local_failure.then_some("Failed"),
    );
    Ok(Some(summary))
}

/// Sends the user's answer to a decision as its tool result (Cortex 1.8).
fn answer_decision(
    api: &dyn ChatApi,
    state: &mut ChatState,
    pending: &crate::domain::services::chat::PendingDecision,
    outcome: &ChoiceOutcome,
) -> Result<String, ChatFailure> {
    let (chat, output) = match (state.chat_id.clone(), state.output_id.clone()) {
        (Some(chat), Some(output)) => (chat, output),
        _ => return Err(ChatFailure::InvalidResponse),
    };
    let (result, status) = match outcome {
        ChoiceOutcome::Chosen(index) => (
            pending.decision.answer(Some(*index), None),
            if *index == 0 { "Option 1" } else { "Option 2" },
        ),
        ChoiceOutcome::Typed(text) => (pending.decision.answer(None, Some(text)), "Instruction"),
    };
    api.submit_tool_result(
        &chat,
        &output,
        &ToolResult {
            call_id: pending.request.call_id.clone(),
            name: pending.request.name,
            output: result.clone(),
        },
    )?;
    Ok(record_cli_operation_status(
        state,
        &pending.request,
        &result,
        Duration::ZERO,
        Some(status),
    ))
}

/// Runs a pending action without a question only when the guarded policy
/// decision allowed it. The same decision gave the card its risk (Cortex 1.7).
fn auto_run_pending_action(
    api: &dyn ChatApi,
    state: &mut ChatState,
    session: Option<&str>,
    worker: &mut ActionWorker,
) -> Result<(), ChatFailure> {
    let Some(pending) = state.pending_action.as_mut() else {
        return Ok(());
    };
    if let Some(gate) = pending.assessment.as_ref() {
        let Some(result) = gate.poll() else {
            return Ok(());
        };
        pending.decision = crate::domain::services::command_safety_policy::tighten(
            pending.decision,
            result.assessment.as_ref(),
        );
    }
    if matches!(pending.decision, ExecutionDecision::Allow { .. }) {
        answer_pending_action(
            api,
            state,
            session.ok_or(ChatFailure::InvalidInput)?,
            true,
            None,
            worker,
        )?;
    }
    Ok(())
}

fn awaiting_action_approval(state: &ChatState) -> bool {
    state.pending_action.as_ref().is_some_and(|action| {
        action.receipt.status == "pending"
            && action.receipt.matches(&action.request)
            && action
                .assessment
                .as_ref()
                .is_none_or(|gate| !gate.pending())
    }) || state.pending_delegation.is_some()
}

fn refresh_command_assessment(
    api: &dyn ChatApi,
    state: &mut ChatState,
    session: Option<&str>,
    worker: &mut ActionWorker,
    surface: &mut Surface,
    out: &mut impl Write,
    child: bool,
) -> io::Result<bool> {
    let Some(result) = state
        .pending_action
        .as_ref()
        .and_then(|action| action.assessment.as_ref())
        .and_then(|gate| gate.take_notice())
    else {
        return Ok(false);
    };
    if let Some(action) = state.pending_action.as_mut() {
        action.decision = crate::domain::services::command_safety_policy::tighten(
            action.decision,
            result.assessment.as_ref(),
        );
    }
    surface.work(&result.summary);
    auto_run_pending_action(api, state, session, worker).map_err(failure)?;
    if let Some(action) = state
        .pending_action
        .as_ref()
        .filter(|_| worker.thread.is_none() && worker.result.is_none())
    {
        surface.approval(out, action, child)?;
    }
    Ok(true)
}

fn show_permission_notice(
    out: &mut impl Write,
    surface: &mut Surface,
    request: Option<&crate::domain::models::tools::ToolRequest>,
    mode: ExecutionMode,
) -> io::Result<()> {
    if let Some(request) = request {
        match request.name {
            ToolName::ViewFile
            | ToolName::GrepSearch
            | ToolName::RequestDecision
            | ToolName::ProcessStatus
            | ToolName::ProcessStop => {
                return Ok(());
            }
            ToolName::InvokeSubagent => {
                surface.operation_start(
                    out,
                    "Delegate",
                    request.arguments["role"].as_str().unwrap_or(""),
                )?;
            }
            ToolName::RunCommand | ToolName::ReplaceFileContent => {}
        }

        let root = std::env::current_dir()?;
        if let Ok(facts) = crate::domain::services::execution::facts_for_request(request, &root) {
            let notice = match crate::domain::services::execution::decide(mode, facts) {
                ExecutionDecision::Allow { notice } | ExecutionDecision::Ask { notice } => notice,
                ExecutionDecision::Deny(_) => None,
            };
            if let Some(notice) = notice {
                surface.text(out, &format!("\n{}\n", notice.message()))?;
            }
        }
    }
    Ok(())
}

fn record_cli_operation(
    state: &mut ChatState,
    request: &crate::domain::models::tools::ToolRequest,
    output: &str,
    elapsed: Duration,
) -> String {
    record_cli_operation_status(state, request, output, elapsed, None)
}

fn record_cli_operation_status(
    state: &mut ChatState,
    request: &crate::domain::models::tools::ToolRequest,
    output: &str,
    elapsed: Duration,
    trusted_status: Option<&str>,
) -> String {
    if request.name == ToolName::RunCommand
        && (output.starts_with("exit code:") || output.starts_with("terminated by signal:"))
    {
        if let (Some(args), Some(cwd)) = (
            request.arguments["argv"].as_array(),
            request.arguments["cwd"].as_str(),
        ) {
            let mut lines = output.lines().take(6).collect::<Vec<_>>().join("\n");
            lines = crate::core::terminal_text::tool_display(
                &lines.chars().take(400).collect::<String>(),
            );
            state
                .command_observations
                .push(crate::domain::models::command_safety::Observation {
                    argv: args
                        .iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect(),
                    cwd: cwd.into(),
                    output: lines,
                    status: output.lines().next().unwrap_or("observed").into(),
                });
            if state.command_observations.len() > 12 {
                state.command_observations.remove(0);
            }
        }
    }

    let (kind, target): (&str, String) = match request.name {
        ToolName::ViewFile => (
            "Read",
            request.arguments["path"]
                .as_str()
                .unwrap_or("file")
                .to_owned(),
        ),
        ToolName::GrepSearch => {
            let paths = request.arguments["paths"]
                .as_array()
                .map(|paths| {
                    paths
                        .iter()
                        .filter_map(serde_json::Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            let query = request.arguments["query"].as_str().unwrap_or("");
            return record_cli_operation_with_target(
                state,
                request.name,
                "Search",
                &format!("{paths} for {query:?}"),
                output,
                elapsed,
                trusted_status,
            );
        }
        ToolName::RunCommand => {
            let argv = request.arguments["argv"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let command = terminal::command_preview(&argv).unwrap_or_else(|| {
                serde_json::to_string(&request.arguments["argv"]).unwrap_or_default()
            });
            ("Command", command)
        }
        ToolName::ReplaceFileContent => (
            "File change",
            request.arguments["path"]
                .as_str()
                .unwrap_or("file")
                .to_owned(),
        ),
        ToolName::InvokeSubagent => (
            "Child task",
            request.arguments["role"].as_str().unwrap_or("").to_owned(),
        ),
        ToolName::RequestDecision => (
            "Decision",
            request.arguments["question"]
                .as_str()
                .unwrap_or("")
                .to_owned(),
        ),
        ToolName::ProcessStatus => (
            "Process status",
            request
                .arguments
                .get("process_id")
                .and_then(|v| v.as_str())
                .map(str::to_owned)
                .or_else(|| request.arguments.get("pid").and_then(|v| v.as_u64()).map(|n| n.to_string()))
                .unwrap_or_else(|| "unknown".into()),
        ),
        ToolName::ProcessStop => (
            "Process stop",
            request
                .arguments
                .get("process_id")
                .and_then(|v| v.as_str())
                .map(str::to_owned)
                .or_else(|| request.arguments.get("pid").and_then(|v| v.as_u64()).map(|n| n.to_string()))
                .unwrap_or_else(|| "unknown".into()),
        ),
    };
    record_cli_operation_with_target(
        state,
        request.name,
        kind,
        &target,
        output,
        elapsed,
        trusted_status,
    )
}

fn apply_chat_event(
    state: &mut ChatState,
    event: &StreamEvent,
    elapsed: Option<Duration>,
    surface: &mut Surface,
    out: &mut impl Write,
) -> Result<bool, ChatFailure> {
    let recovered = if event.name == "tool_result_accepted" {
        state
            .pending_action
            .as_ref()
            .filter(|action| {
                event.data["call_id"] == action.request.call_id
                    && event.data["name"] == action.request.name.as_str()
            })
            .and_then(|action| {
                action
                    .completed_result
                    .as_ref()
                    .map(|result| (action.request.clone(), result.clone()))
            })
    } else {
        None
    };
    let applied = state.apply(event)?;
    if applied {
        surface.record_event(state, &event.name);
        if event.name == "step"
            && event.data["step"] == "context.reduced"
            && let Some(activity) = state.activity.last()
        {
            surface
                .context_notice(out, activity)
                .map_err(|_| ChatFailure::Connection)?;
        }
    }
    if applied
        && state.pending_action.is_none()
        && let Some((request, result)) = recovered
    {
        // A lost HTTP response does not erase an observed local effect. The
        // validated journal marker is the result-delivery confirmation.
        record_cli_operation(state, &request, &result, elapsed.unwrap_or_default());
        if let Some(entry) = state.operations.last() {
            surface
                .operation_result(out, entry)
                .map_err(|_| ChatFailure::Connection)?;
        }
    }
    Ok(applied)
}

fn record_cli_operation_with_target(
    state: &mut ChatState,
    operation: ToolName,
    kind: &str,
    target: &str,
    output: &str,
    elapsed: Duration,
    trusted_status: Option<&str>,
) -> String {
    let target = crate::core::terminal_text::tool_display(target);
    let status = if let Some(status) = trusted_status {
        status.to_owned()
    } else {
        match operation {
            ToolName::RunCommand => {
                if output.contains("outcome_kind: no_matches")
                    || output.contains("status: NoMatches")
                {
                    "No matches".to_owned()
                } else if let Ok(val) = serde_json::from_str::<Value>(output.trim())
                    && (val["status"] == "running"
                        || val["status"] == "exited"
                        || val["status"] == "stopped"
                        || val.get("exit_code").is_some()
                        || val.get("signal").is_some()
                        || val.get("outcome_kind").is_some())
                {
                    if val["status"] == "running" {
                        "Running".to_owned()
                    } else if val["outcome_kind"] == "no_matches" {
                        "No matches".to_owned()
                    } else if let Some(code) = val["exit_code"].as_i64() {
                        format!("exit code {code}")
                    } else if let Some(sig) = val["signal"].as_i64().filter(|s| *s > 0) {
                        format!("signal {sig}")
                    } else if val["status"] == "stopped" {
                        "Stopped".to_owned()
                    } else if val["outcome_kind"] == "failed" {
                        "Failed".to_owned()
                    } else {
                        "Returned".to_owned()
                    }
                } else if let Some(code) = output
                    .strip_prefix("exit code: ")
                    .and_then(|s| s.lines().next())
                    .filter(|code| code.parse::<i32>().is_ok())
                {
                    format!("exit code {code}")
                } else if let Some(signal) = output
                    .strip_prefix("terminated by signal: ")
                    .and_then(|rest| rest.lines().next())
                    .filter(|signal| signal.parse::<i32>().is_ok_and(|number| number > 0))
                {
                    format!("signal {signal}")
                } else if output.starts_with("Command was stopped at its time limit;") {
                    "Stopped at time limit".to_owned()
                } else if output.starts_with("The approved action may have a partial effect.") {
                    "Outcome unknown".to_owned()
                } else if output.starts_with(REJECTED_PREFIX) {
                    "Denied".to_owned()
                } else if output.starts_with("Not executed:") {
                    "Not executed".to_owned()
                } else {
                    "Returned".to_owned()
                }
            }
            ToolName::ReplaceFileContent => {
                if output == "File change applied." || output.starts_with("File change applied.\n")
                {
                    "Applied".to_owned()
                } else if output.starts_with(REJECTED_PREFIX) {
                    "Denied".to_owned()
                } else if output.starts_with("The approved action may have a partial effect.") {
                    "Outcome unknown".to_owned()
                } else if output.starts_with("Not executed:") {
                    "Not executed".to_owned()
                } else {
                    "Returned".to_owned()
                }
            }
            ToolName::ViewFile
            | ToolName::GrepSearch
            | ToolName::InvokeSubagent
            | ToolName::RequestDecision
            | ToolName::ProcessStatus
            | ToolName::ProcessStop => "Returned".into(),
        }
    };
    let output = crate::core::terminal_text::tool_display(output);
    let elapsed_ms = elapsed.as_millis().min(u128::from(u64::MAX)) as u64;
    if state.operations.len() == 256 {
        state.operations.remove(0);
    }
    state
        .operations
        .push(crate::domain::services::chat::OperationTranscriptEntry {
            kind: kind.to_owned(),
            target: target.clone(),
            status: status.clone(),
            elapsed_ms,
            output: output.clone(),
            ..Default::default()
        });
    let preview = output
        .lines()
        .next()
        .filter(|line| !line.trim().is_empty())
        .map(|line| clipped(line, 46))
        .unwrap_or_else(|| "No output".to_owned());
    let duration = if elapsed_ms > 0 {
        format!(" · {:.1}s", elapsed_ms as f64 / 1000.0)
    } else {
        String::new()
    };
    format!("{kind} {target} · {status}{duration} · {preview}")
}

#[cfg(test)]
fn approval_card(
    action: &crate::domain::services::chat::PendingOutputAction,
    child: bool,
) -> String {
    let heading = match action.request.name {
        ToolName::RunCommand => "Approve command?",
        ToolName::ReplaceFileContent => "Approve file change?",
        _ => "Approve action?",
    };
    let mut lines = vec![if child {
        format!("Child · {heading}")
    } else {
        heading.to_owned()
    }];
    lines.extend(
        clean(&action.receipt.display)
            .lines()
            .map(|line| format!("  {line}")),
    );
    match action.request.name {
        ToolName::RunCommand => {
            lines.push(format!(
                "  Directory: {}",
                clean(action.request.arguments["cwd"].as_str().unwrap_or("."))
            ));
            lines.push(format!(
                "  Arguments: {}",
                clean(
                    &serde_json::to_string(&action.request.arguments["argv"]).unwrap_or_default()
                )
            ));
        }
        ToolName::ReplaceFileContent => {
            let path = action.request.arguments["path"].as_str().unwrap_or("file");
            let before = action.request.arguments["find"].as_str().unwrap_or("");
            let after = action.request.arguments["replace"].as_str().unwrap_or("");
            lines.push(format!("  File: {}", clean(path)));
            lines.push("  Proposed literal change:".to_owned());
            lines.push(format!(
                "  - {}",
                serde_json::to_string(before).unwrap_or_default()
            ));
            lines.push(format!(
                "  + {}",
                serde_json::to_string(after).unwrap_or_default()
            ));
        }
        _ => {}
    }
    lines.push(String::new());
    lines.push("Y approve   N deny".to_owned());
    format!("\n{}\n", lines.join("\n"))
}

/// Start of every rejection result, so the history can label it.
const REJECTED_PREFIX: &str = "Not executed: the user rejected this action.";

/// What the model reads when the user says no (Cortex 1.7). It says that
/// nothing ran and gives the user's instruction when there is one.
fn rejection_result(note: Option<&str>) -> String {
    let mut result = format!(
        "{REJECTED_PREFIX} Nothing ran, so this result gives no information about the files."
    );
    if let Some(note) = note.map(str::trim).filter(|note| !note.is_empty()) {
        result.push_str(" The user said what to do instead: ");
        result.push_str(note);
    } else {
        result.push_str(" Do not try the same action again without asking.");
    }
    result
}

fn answer_pending_action(
    api: &dyn ChatApi,
    state: &mut ChatState,
    remote_session: &str,
    approved: bool,
    note: Option<&str>,
    worker: &mut ActionWorker,
) -> Result<(), ChatFailure> {
    let pending = state
        .pending_action
        .as_ref()
        .cloned()
        .ok_or(ChatFailure::InvalidResponse)?;
    if approved
        && pending
            .assessment
            .as_ref()
            .is_some_and(|gate| gate.pending())
    {
        return Err(ChatFailure::CommandAssessmentPending);
    }

    let (chat, output) = match (state.chat_id.clone(), state.output_id.clone()) {
        (Some(chat), Some(output)) => (chat, output),
        _ => return Err(ChatFailure::InvalidResponse),
    };
    if let Some(result) = pending.completed_result {
        api.submit_tool_result(
            &chat,
            &output,
            &ToolResult {
                call_id: pending.request.call_id.clone(),
                name: pending.request.name,
                output: result.clone(),
            },
        )?;
        record_cli_operation(
            state,
            &pending.request,
            &result,
            worker.result_elapsed.unwrap_or_default(),
        );
        state.pending_action = None;
        worker.result_elapsed = None;
        return Ok(());
    }
    let current =
        api.get_output_action(remote_session, &chat, &output, &pending.receipt.action_id)?;
    if !current.matches(&pending.request) {
        return Err(ChatFailure::InvalidResponse);
    }
    if approved
        && current.status == "pending"
        && worker.owns_progress(&pending.receipt.action_id, &pending.request.call_id)
        && worker
            .progress_failed
            .as_ref()
            .is_some_and(|failed| failed.load(Ordering::Acquire))
    {
        let denied = api.answer_output_action(
            remote_session,
            &chat,
            &output,
            &pending.receipt.action_id,
            false,
        )?;
        if !denied.matches(&pending.request) || denied.status != "denied" {
            return Err(ChatFailure::ExecutionOutcomeUncertain);
        }
        let result = "Not executed: the server stopped confirming this approval before the action was claimed.".to_owned();
        api.submit_tool_result(
            &chat,
            &output,
            &ToolResult {
                call_id: pending.request.call_id.clone(),
                name: pending.request.name,
                output: result.clone(),
            },
        )?;
        record_cli_operation_status(
            state,
            &pending.request,
            &result,
            Duration::ZERO,
            Some("Not run"),
        );
        state.pending_action = None;
        worker.cancel();
        worker.join();
        return Ok(());
    }
    if current.status == "claimed"
        && worker.owns_approval(
            &pending.receipt.action_id,
            &pending.request.call_id,
            approved,
        )
    {
        return Ok(());
    }
    let effective_approval =
        effective_approval(&current.status, approved).ok_or(ChatFailure::InvalidResponse)?;
    let answered = if current.status == "pending" {
        api.answer_output_action(
            remote_session,
            &chat,
            &output,
            &pending.receipt.action_id,
            effective_approval,
        )?
    } else {
        current
    };
    if !answered.matches(&pending.request)
        || answered.status
            != if effective_approval {
                "approved"
            } else {
                "denied"
            }
    {
        return Err(ChatFailure::InvalidResponse);
    }
    if let Some(action) = state.pending_action.as_mut() {
        action.receipt = answered;
    }
    let output_text = if effective_approval {
        let claimed = api.claim_output_action(
            remote_session,
            &chat,
            &output,
            &pending.receipt.action_id,
            &pending.request,
        )?;
        if !claimed.matches(&pending.request) || claimed.status != "claimed" {
            return Err(ChatFailure::InvalidResponse);
        }
        if let Some(action) = state.pending_action.as_mut() {
            action.receipt = claimed;
        }
        let progress_started = Instant::now();
        let progress_api = api.clone_for_progress();
        let (deadline, progress) = if let Some(progress_api) = progress_api {
            let progress_receipt =
                progress_api.report_tool_progress(&chat, &output, &pending.request)?;
            if progress_receipt.state != "running" {
                return Err(ChatFailure::InvalidResponse);
            }
            let deadline = progress_started
                .checked_add(Duration::from_millis(progress_receipt.remaining_ms))
                .ok_or(ChatFailure::InvalidResponse)?;
            (
                deadline,
                Some((
                    progress_api,
                    chat.clone(),
                    output.clone(),
                    pending.request.clone(),
                )),
            )
        } else {
            (Instant::now() + Duration::from_secs(30), None)
        };
        worker.start(
            pending.request.clone(),
            pending.preimage.clone(),
            pending.receipt.action_id.clone(),
            true,
            deadline,
            progress,
            state.process_registry.clone(),
        );
        return Ok(());
    } else {
        rejection_result(note)
    };
    let action = state
        .pending_action
        .as_mut()
        .ok_or(ChatFailure::InvalidResponse)?;
    action.completed_result = Some(output_text);
    submit_completed_action_result(api, state, &chat, &output, worker)
}

fn submit_completed_action_result(
    api: &dyn ChatApi,
    state: &mut ChatState,
    chat: &str,
    output: &str,
    worker: &mut ActionWorker,
) -> Result<(), ChatFailure> {
    let pending = state
        .pending_action
        .as_ref()
        .ok_or(ChatFailure::InvalidResponse)?;
    let result = pending
        .completed_result
        .as_ref()
        .ok_or(ChatFailure::InvalidResponse)?;
    let request = pending.request.clone();
    let detail = result.clone();
    api.submit_tool_result(
        chat,
        output,
        &ToolResult {
            call_id: pending.request.call_id.clone(),
            name: pending.request.name,
            output: detail.clone(),
        },
    )?;
    record_cli_operation(
        state,
        &request,
        &detail,
        worker.result_elapsed.unwrap_or_default(),
    );
    state.pending_action = None;
    worker.retry_at = Instant::now();
    worker.result_elapsed = None;
    Ok(())
}

fn poll_action_worker(
    api: &impl ChatApi,
    state: &mut ChatState,
    worker: &mut ActionWorker,
    turn_id: Option<&str>,
    publisher: Option<&RemotePublisher>,
) -> bool {
    if state.pending_action.is_none() {
        return false;
    }
    if let Some(result) = worker.take_result() {
        match result {
            Ok(result) => {
                if let Some(action) = state.pending_action.as_mut() {
                    action.completed_result = Some(result);
                }
            }
            Err(crate::domain::services::tools::ToolError::ActionCancelled)
                if worker
                    .progress_failed
                    .as_ref()
                    .is_some_and(|failed| failed.load(Ordering::Acquire)) =>
            {
                if let Some(action) = state.pending_action.as_mut() {
                    action.completed_result = Some(
                        "Tool progress confirmation failed while the action was running; it may have partial effects and will not be rerun.".into(),
                    );
                }
            }
            Err(crate::domain::services::tools::ToolError::ActionCancelled) => {
                if let (Some(command_id), Some(publisher)) =
                    (worker.cancel_command.take(), publisher)
                {
                    publish_turn_event(
                        Some(publisher),
                        RemoteEventKind::Progress,
                        json!({"status":"cancelled","command_id":command_id}),
                        turn_id,
                    );
                }
                state.pending_action = None;
                return false;
            }
            Err(crate::domain::services::tools::ToolError::ActionTimedOut) => {
                if let Some(action) = state.pending_action.as_mut() {
                    action.completed_result = Some(
                        "Command was stopped at its time limit; it may have partial side effects. It will not be rerun automatically.".into(),
                    );
                }
            }
            Err(crate::domain::services::tools::ToolError::ActionOutcomeUnknown) => {
                if let Some(action) = state.pending_action.as_mut() {
                    action.completed_result = Some(
                        "The approved action may have a partial effect. Its result will be reported without running it again.".into(),
                    );
                }
            }
            Err(error) => {
                if let Some(action) = state.pending_action.as_mut() {
                    action.completed_result = Some(format!("Not executed: {error}"));
                }
            }
        }
    }
    if worker.result.is_some() || Instant::now() < worker.retry_at {
        return false;
    }
    let Some((chat, output)) = state.chat_id.clone().zip(state.output_id.clone()) else {
        return false;
    };
    if state
        .pending_action
        .as_ref()
        .is_some_and(|action| action.completed_result.is_some())
    {
        match submit_completed_action_result(api, state, &chat, &output, worker) {
            Ok(()) => return true,
            Err(_) => worker.retry_at = Instant::now() + Duration::from_secs(1),
        }
    }
    false
}

fn effective_approval(status: &str, requested: bool) -> Option<bool> {
    match status {
        "approved" => Some(true),
        "denied" => Some(false),
        "pending" => Some(requested),
        _ => None,
    }
}

fn targeted_cancel_status(
    payload: &Value,
    active: bool,
    active_output: Option<&str>,
) -> Option<&'static str> {
    match payload.get("turn_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(target)) if !target.is_empty() && valid_id(target) => {
            if !active {
                Some("no_active_turn")
            } else if !active_output.is_some_and(|output| output.eq_ignore_ascii_case(target)) {
                Some("output_not_active")
            } else {
                None
            }
        }
        Some(_) => Some("no_active_turn"),
    }
}

impl RemoteCommandQueue {
    fn enqueue(&mut self, event: RemoteEvent, acknowledged_cursor: u64) {
        if event.id > acknowledged_cursor && self.seen.insert(event.id) {
            self.pending.push_back(event);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn poll(
        &mut self,
        remote: &RemoteSessionGuard,
        state: &mut ChatState,
        mut child_state: Option<&mut ChatState>,
        controls: &mut TurnControl,
        worker: &mut ActionWorker,
        out: &mut impl Write,
        surface: &mut Surface,
    ) -> io::Result<()> {
        while let Ok(event) = remote.receiver.try_recv() {
            self.enqueue(event, remote.cursor.load(Ordering::Relaxed));
        }
        if Instant::now() < self.retry_at {
            return Ok(());
        }
        while let Some(event) = self.pending.front() {
            if event.id <= remote.cursor.load(Ordering::Relaxed) {
                let event = self.pending.pop_front().expect("front exists");
                self.seen.remove(&event.id);
                continue;
            }
            let event = event.clone();
            let mut accepted_prompt = None;
            let status = match event.kind {
                RemoteEventKind::Prompt => match queued_remote_prompt(&event) {
                    Some(prompt) => {
                        accepted_prompt = Some(prompt);
                        "command_received"
                    }
                    None => "invalid_prompt",
                },
                RemoteEventKind::Cancel => {
                    let targeted_status = targeted_cancel_status(
                        &event.payload,
                        controls.active,
                        state.output_id.as_deref(),
                    );
                    if let Some(status) = targeted_status {
                        status
                    } else if controls.active {
                        if let (Some(chat), Some(output)) =
                            (state.chat_id.as_deref(), state.output_id.as_deref())
                        {
                            worker.cancel();
                            match remote.commands.cancel_output(chat, output) {
                                Ok(()) => {
                                    controls.stop_requested = true;
                                    worker.cancel_command = Some(event.id);
                                    surface.text(out, "\nCancellation requested from phone.\n")?;
                                    "cancel_requested"
                                }
                                Err(_) => "cancel_failed",
                            }
                        } else {
                            controls.cancel_pending = true;
                            "cancel_pending"
                        }
                    } else {
                        "no_active_turn"
                    }
                }
                RemoteEventKind::ApprovalAnswer if controls.stop_requested || !controls.active => {
                    "output_not_active"
                }
                RemoteEventKind::ApprovalAnswer => {
                    let decision = event.payload["approved"].as_bool();
                    let action_id = event.payload["approval_id"].as_str();
                    match (decision, action_id) {
                        (Some(approved), Some(action_id)) => {
                            let child_matches = child_state
                                .as_ref()
                                .and_then(|child| child.pending_action.as_ref())
                                .is_some_and(|pending| action_id == pending.receipt.action_id);
                            let parent_matches = state
                                .pending_action
                                .as_ref()
                                .is_some_and(|pending| action_id == pending.receipt.action_id);
                            if child_matches || parent_matches {
                                let target = if child_matches {
                                    child_state.as_deref_mut().expect("matched child action")
                                } else {
                                    &mut *state
                                };
                                match answer_pending_action(
                                    remote.commands.chat_api(),
                                    target,
                                    &remote.session_id,
                                    approved,
                                    None,
                                    worker,
                                ) {
                                    Ok(()) => "approval_received",
                                    Err(_) => "approval_failed",
                                }
                            } else if state.pending_action.is_none()
                                && child_state
                                    .as_ref()
                                    .is_none_or(|child| child.pending_action.is_none())
                                && worker.owned_action_id.as_deref() == Some(action_id)
                                && worker.owned_approval == Some(approved)
                            {
                                // The exact locally claimed action already received this decision.
                                "approval_received"
                            } else {
                                "stale_approval_answer"
                            }
                        }
                        _ => "invalid_approval_answer",
                    }
                }
                RemoteEventKind::CommandExpired => "command_expired",
                _ => "unsupported_command",
            };
            if status == "approval_failed" {
                self.retry_at = Instant::now() + reconnect_delay(self.retry_attempt);
                self.retry_attempt = self.retry_attempt.saturating_add(1);
                break;
            }
            match remote
                .commands
                .acknowledge_command(&remote.session_id, event.id, status)
            {
                Ok(()) => {}
                Err(ChatFailure::Rejected(Some(1065))) => {
                    remote.cursor.fetch_max(event.id, Ordering::Relaxed);
                    self.pending.pop_front();
                    self.seen.remove(&event.id);
                    self.retry_attempt = 0;
                    continue;
                }
                Err(_) => {
                    self.retry_at = Instant::now() + reconnect_delay(self.retry_attempt);
                    self.retry_attempt = self.retry_attempt.saturating_add(1);
                    break;
                }
            }
            self.retry_attempt = 0;
            self.retry_at = Instant::now();
            remote.cursor.fetch_max(event.id, Ordering::Relaxed);
            self.pending.pop_front();
            self.seen.remove(&event.id);
            if status == "approval_received" {
                surface.text(
                    out,
                    if event.payload["approved"].as_bool() == Some(true) {
                        "\nPhone sent an approval response: approved.\n"
                    } else {
                        "\nPhone sent an approval response: denied.\n"
                    },
                )?;
            }
            if let Some(prompt) = accepted_prompt {
                self.prompts.push_back(prompt);
                if controls.active {
                    surface.text(out, "\nA remote prompt is queued.\n")?;
                }
            } else if status == "invalid_prompt" {
                surface.text(out, "\nIgnored an invalid remote prompt.\n")?;
            }
            if status == "cancel_failed" {
                surface.error(out, "The phone cancellation request failed.")?;
            }
            if status == "cancel_pending" {
                surface.text(
                    out,
                    "\nPhone cancellation is waiting for output acceptance.\n",
                )?;
            }
        }
        Ok(())
    }
}

pub fn execute(mut options: ChatOptions, out: &mut impl Write) -> io::Result<()> {
    if options.prompt.is_none() && (!io::stdin().is_terminal() || !io::stdout().is_terminal()) {
        return out.write_all(super::formatters::help().as_bytes());
    }
    if !options.note_ids.is_empty() && !settings::ANNOTATIONS_SOURCE_ENABLED {
        return Err(failure(ChatFailure::SourceUnavailable));
    }
    if options.prompt.is_none() {
        super::update::startup(out)?;
    }
    let signed_in = session()?;
    let context = if options.note_ids.is_empty() {
        SelectedContext {
            text: String::new(),
            omissions: Vec::new(),
        }
    } else {
        let notes = AnnotationsClient::new(signed_in.clone()).map_err(failure)?;
        selected_context(&notes, &options.note_ids).map_err(failure)?
    };
    if let Some(notice) = context.omission_notice() {
        writeln!(out, "{notice}")?;
        if options.prompt.is_some() {
            return Err(failure(ChatFailure::PartialNoteContextNonInteractive));
        }
        writeln!(
            out,
            "Only selected typed text and note titles will be attached."
        )?;
        out.flush()?;
    }
    let telemetry = telemetry_for(&signed_in);
    let mut client = CortexClient::new(signed_in).map_err(failure)?;
    if options.provider == Some(crate::domain::models::provider::Provider::OpenRouter) {
        let model = options
            .model
            .as_deref()
            .ok_or_else(|| failure(ChatFailure::InvalidInput))?;
        client = client.with_openrouter_model(model).map_err(failure)?;
    }
    let mut api = Arc::new(client);
    if options.resume_selector {
        let chats = sorted_cli_chats(api.as_ref()).map_err(failure)?;
        if chats.is_empty() {
            writeln!(out, "No saved CLI conversations were found.")?;
            return Ok(());
        }
        let chosen = if io::stdin().is_terminal() && io::stderr().is_terminal() {
            let _raw = RawTerminal::enter(out)?;
            pick_resume_interactive(&chats, out)?
        } else {
            pick_resume_interactive(&chats, out)?
        };
        match chosen {
            None => {
                writeln!(out, "Resume canceled.")?;
                return Ok(());
            }
            Some(None) => {
                options.resume_selector = false;
                options.conversation = None;
            }
            Some(Some(target)) => {
                options.resume_selector = false;
                options.conversation = Some(target);
            }
        }
    }
    let chat = if options.continue_latest {
        latest_chat(api.as_ref()).map_err(failure)?
    } else {
        options.conversation
    };
    let history = chat
        .as_deref()
        .map(|id| owned_history_all(api.as_ref(), id))
        .transpose()
        .map_err(failure)?;
    if options.provider.is_none() {
        if let Some(model) = history
            .as_ref()
            .and_then(|page| page.chat.model_id.as_deref())
            .and_then(|id| id.strip_prefix("openrouter:"))
        {
            api = Arc::new(
                api.as_ref()
                    .clone()
                    .with_openrouter_model(model)
                    .map_err(failure)?,
            );
        }
    }
    if options.continue_latest && chat.is_none() {
        return Err(failure("No Cortex conversation is available to continue."));
    }
    let mut attachments = Vec::new();
    if options.attachment_paths.len() > super::attachments::MAX_ATTACHMENTS {
        return Err(failure(format!(
            "At most {} attachments can be included per prompt.",
            super::attachments::MAX_ATTACHMENTS
        )));
    }
    for path in options.attachment_paths {
        let file = super::attachments::upload(api.as_ref(), std::path::Path::new(&path))
            .map_err(failure)?;
        if options.prompt.is_none() {
            writeln!(
                out,
                "Attached {} to the next local prompt.",
                terminal::visible_literal(file.name.as_deref().unwrap_or(&file.file_id))
            )?;
        }
        attachments.push(file);
    }
    if let Some(prompt) = options.prompt {
        if history
            .as_ref()
            .map(running_output)
            .transpose()
            .map_err(failure)?
            .flatten()
            .is_some()
        {
            return Err(failure(ChatFailure::RunningOutput));
        }
        let mut files = upload_context(&context, false, |document| {
            api.upload_temporary_text("selected-annotations.txt", document)
        })
        .map_err(failure)?;
        files.extend(attachments.into_iter().map(|f| f.file_id));
        if options.format == super::commands::OutputFormat::Json {
            let action_api = api.clone();
            return run_headless_print_json(
                api,
                Some(action_api),
                chat,
                &prompt,
                &files,
                options.execution_mode,
                options.web,
                telemetry,
                out,
            );
        }
        let mut state = ChatState {
            chat_id: chat.clone(),
            ..Default::default()
        };
        let mut text = TerminalText::default();
        let stream = api
            .send_with_files(chat.as_deref(), &prompt, &files)
            .map_err(failure)?;
        let result = follow(api.as_ref(), stream, &mut state, |event| {
            if event.name == "token" {
                out.write_all(
                    text.push(event.data["text"].as_str().unwrap_or(""))
                        .as_bytes(),
                )
                .map_err(|_| ChatFailure::Connection)?;
                out.flush().map_err(|_| ChatFailure::Connection)?;
            }
            Ok(())
        });
        if let Some(telemetry) = telemetry {
            telemetry.chat_result(result);
        }
        result.map_err(failure)?;
        return writeln!(out);
    }
    let remote_api = Some(api.clone());
    let action_api = api.clone();
    interactive(
        api,
        chat,
        history,
        telemetry,
        out,
        InteractiveRuntime {
            attachments,
            mode: options.execution_mode,
            web: options.web,
            phone_api: remote_api,
            remote_at_start: options.remote_control,
            action_api: Some(action_api),
        },
        context,
    )
}

fn parse_active_steer_input(raw: &str) -> Result<Option<(String, &'static str)>, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.starts_with('/') {
        return match slash::parse(trimmed) {
            Ok(Some(SlashCommand::Steer { replan, text })) => {
                let text = text.trim();
                if text.is_empty() {
                    Err("Use /steer <message> or /steer --replan <message>.")
                } else {
                    Ok(Some((
                        text.to_owned(),
                        if replan {
                            "replan_abort_pending"
                        } else {
                            "inject_next_step"
                        },
                    )))
                }
            }
            _ => Err("Finish the active turn before running other slash commands, or use /steer <note>."),
        };
    }
    Ok(Some((trimmed.to_owned(), "inject_next_step")))
}

fn is_redundant_tool_commentary(text: &str) -> bool {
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

fn send_steer_and_resume_if_paused(
    api: &dyn ChatApi,
    chat: &str,
    output: &str,
    steer_text: &str,
    steer_mode: &str,
    controls: &mut TurnControl,
    surface: &mut Surface,
    out: &mut impl Write,
) -> io::Result<()> {
    match api.steer_output(chat, output, steer_text, steer_mode) {
        Ok(()) => {
            surface.clear_steers();
            if controls.paused {
                match api.patch_execution(chat, output, false) {
                    Ok(()) => {
                        controls.paused = false;
                        surface.set_execution_paused(false);
                        surface.commentary(out, "Resumed with steering.")?;
                    }
                    Err(err) => {
                        surface.error(
                            out,
                            &format!("Steer queued, but could not resume turn: {err}"),
                        )?;
                    }
                }
            }
        }
        Err(error) => {
            surface.error(out, &format!("Could not send steer note: {error}"))?;
        }
    }
    Ok(())
}

fn dispatch_pending_steers(
    api: &dyn ChatApi,
    state: &ChatState,
    controls: &mut TurnControl,
    pending: &mut std::collections::VecDeque<(String, &'static str)>,
    surface: &mut Surface,
    out: &mut impl Write,
) -> io::Result<()> {
    let (Some(chat), Some(output)) = (state.chat_id.as_deref(), state.output_id.as_deref()) else {
        return Ok(());
    };
    while let Some((text, mode)) = pending.pop_front() {
        send_steer_and_resume_if_paused(api, chat, output, &text, mode, controls, surface, out)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_headless_print_json<G: ChatApi + 'static>(
    api: Arc<G>,
    action_api: Option<Arc<CortexClient>>,
    chat: Option<String>,
    prompt: &str,
    files: &[String],
    mode: ExecutionMode,
    web: bool,
    telemetry: Option<Arc<Telemetry>>,
    out: &mut impl Write,
) -> io::Result<()> {
    if mode != ExecutionMode::Full {
        return Err(failure(
            "--format json requires --dangerously-skip-permissions.",
        ));
    }
    let started = Instant::now();
    let prepared_context = match prepare_workspace_context_for_turn(api.as_ref()) {
        Ok(ctx) => Some(ctx),
        Err(error) => {
            let payload = json!({
                "session_id": chat,
                "output_id": Value::Null,
                "model_id": api.preferred_model(),
                "answer": "",
                "tool_calls": [],
                "errors": [clean(&error.to_string())],
                "input_tokens": Value::Null,
                "output_tokens": Value::Null,
                "total_ms": started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
                "exit_status": "error",
            });
            serde_json::to_writer(&mut *out, &payload).map_err(|_| failure(ChatFailure::Connection))?;
            writeln!(out)?;
            return Err(failure(error));
        }
    };
    let mut agent_options = AgentOptions {
        decisions: false,
        needs_web: web,
        permissions_mode: Some(mode.env_mode()),
        ..AgentOptions::default()
    };
    if let Some(selected) = api.preferred_model() {
        agent_options.model_id = Some(selected);
    }
    let mut state = ChatState {
        chat_id: chat.clone(),
        human_messages: vec![prompt.to_owned()],
        command_assessor: Some(Arc::new(crate::dal::local::command_safety::Supervisor::default())),
        command_safety_first_party: super::safety::first_party_allowed(),
        workspace_root: prepared_context.as_ref().map(|c| c.root.clone()),
        workspace_instructions: prepared_context
            .as_ref()
            .map(|c| c.instructions.clone())
            .unwrap_or_default(),
        workspace_context_file_id: prepared_context.as_ref().and_then(|c| c.file_id.clone()),
        workspace_context_required: true,
        workspace_context_known: true,
        ..Default::default()
    };
    let mut local_actions = LocalActionSession::new(action_api);
    let mut action_worker = ActionWorker::default();
    let mut text = TerminalText::default();
    let mut answer = String::new();
    let mut errors: Vec<String> = Vec::new();
    let mut exit_status = "complete";

    let receiver = begin_agent_turn(
        api.clone(),
        chat,
        AgentInput {
            text: prompt.to_owned(),
            file_ids: files.to_vec(),
            workspace_context_file_id: prepared_context.and_then(|c| c.file_id),
            options: agent_options.clone(),
        },
        None,
        None,
        telemetry,
    );
    let mut pump = ParentEventPump::default();
    let mut failure_out: Option<ChatFailure> = None;

    loop {
        sync_approval_progress(api.as_ref(), &state, None, &mut action_worker);
        let turn_id = state.output_id.clone();
        poll_action_worker(
            api.as_ref(),
            &mut state,
            &mut action_worker,
            turn_id.as_deref(),
            None,
        );
        if let Some(gate) = state
            .pending_action
            .as_ref()
            .and_then(|action| action.assessment.as_ref())
            && let Some(result) = gate.take_notice()
            && let Some(action) = state.pending_action.as_mut()
        {
            action.decision = crate::domain::services::command_safety_policy::tighten(
                action.decision,
                result.assessment.as_ref(),
            );
        }
        let session = local_actions.session_id.clone();
        if let Err(err) = auto_run_pending_action(api.as_ref(), &mut state, session.as_deref(), &mut action_worker) {
            errors.push(clean(&err.to_string()));
            exit_status = "error";
            failure_out = Some(err);
            break;
        }
        if awaiting_action_approval(&state) && action_worker.thread.is_none() && action_worker.result.is_none() {
            if let Some(session_id) = local_actions.session_id.clone() {
                let _ = answer_pending_action(
                    api.as_ref(),
                    &mut state,
                    &session_id,
                    false,
                    Some("Headless JSON runner cannot prompt interactively for confirmation."),
                    &mut action_worker,
                );
            }
            errors.push("Headless JSON runner cannot prompt interactively for confirmation.".to_owned());
            exit_status = "error";
        }

        match pump.poll(&receiver, false) {
            ParentEventPoll::Event(Ok(event)) => {
                if let Err(err) = state.apply(&event) {
                    errors.push(clean(&err.to_string()));
                    exit_status = "error";
                    failure_out = Some(err);
                    break;
                }
                if event.name == "token" {
                    answer.push_str(&text.push(event.data["text"].as_str().unwrap_or("")));
                }
                if state.tool_request.is_some() && state.replay_through.is_none() {
                    let req = state.tool_request.clone();
                    let session_id = match action_session_for(None, &mut local_actions, req.as_ref(), mode) {
                        Ok(id) => id,
                        Err(err) => {
                            errors.push(clean(&err.to_string()));
                            exit_status = "error";
                            failure_out = Some(err);
                            break;
                        }
                    };
                    if let Err(err) = submit_tool_call(
                        api.as_ref(),
                        &mut state,
                        session_id.as_deref(),
                        false,
                        mode,
                        true,
                    ) {
                        errors.push(clean(&err.to_string()));
                        exit_status = "error";
                        failure_out = Some(err);
                        break;
                    }
                    if let Err(err) = auto_run_pending_action(
                        api.as_ref(),
                        &mut state,
                        session_id.as_deref(),
                        &mut action_worker,
                    ) {
                        errors.push(clean(&err.to_string()));
                        exit_status = "error";
                        failure_out = Some(err);
                        break;
                    }
                }
                if state.complete {
                    break;
                }
            }
            ParentEventPoll::Event(Err(err)) => {
                errors.push(clean(&err.to_string()));
                exit_status = "error";
                failure_out = Some(err);
                break;
            }
            ParentEventPoll::Disconnected => {
                if !state.complete {
                    errors.push(clean(&ChatFailure::IncompleteStream.to_string()));
                    exit_status = "error";
                    failure_out = Some(ChatFailure::IncompleteStream);
                }
                break;
            }
            ParentEventPoll::Empty | ParentEventPoll::WaitingForChild => {
                thread::sleep(Duration::from_millis(15));
            }
            ParentEventPoll::Failed => {
                if !state.complete {
                    errors.push(clean(&ChatFailure::IncompleteStream.to_string()));
                    exit_status = "error";
                    failure_out.get_or_insert(ChatFailure::IncompleteStream);
                }
                break;
            }
        }
    }
    action_worker.cancel();

    let tool_calls: Vec<Value> = state
        .operations
        .iter()
        .map(|entry| {
            json!({
                "kind": clean(&entry.kind),
                "target": clean(&entry.target),
                "status": clean(&entry.status),
                "elapsed_ms": entry.elapsed_ms,
            })
        })
        .collect();
    let payload = json!({
        "session_id": state.chat_id,
        "output_id": state.output_id,
        "model_id": state.model_id.or(agent_options.model_id).map(|m| clean(&m)),
        "answer": clean(&answer),
        "tool_calls": tool_calls,
        "errors": errors,
        "input_tokens": state.input_tokens,
        "output_tokens": state.output_tokens,
        "total_ms": started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
        "exit_status": exit_status,
    });
    serde_json::to_writer(&mut *out, &payload).map_err(|_| failure(ChatFailure::Connection))?;
    writeln!(out)?;
    if let Some(err) = failure_out {
        return Err(failure(err));
    }
    Ok(())
}

fn selected_context_files_for_submission(
    api: &dyn ChatApi,
    context: &SelectedContext,
    prompt: &str,
    uploaded: &mut bool,
) -> Result<Vec<String>, ChatFailure> {
    if prompt.trim().is_empty() || *uploaded {
        return Ok(Vec::new());
    }
    let files = upload_context(context, true, |document| {
        api.upload_temporary_text("selected-annotations.txt", document)
    })?;
    *uploaded = true;
    Ok(files)
}

fn telemetry_for(session: &Arc<Session>) -> Option<Arc<Telemetry>> {
    use sha2::Digest;

    let api = Arc::new(GatewayClient::new(settings::GATEWAY_URL).ok()?);
    let mut digest = sha2::Sha256::digest(session.session_id.as_bytes());
    let fingerprint = digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    digest.fill(0);
    let interactive = io::stdin().is_terminal() && io::stderr().is_terminal();
    let record = establish_consent(
        api.as_ref(),
        &OsTelemetryConsentStore,
        session,
        &fingerprint,
        interactive,
        ask_telemetry_consent,
    );
    record.as_ref()?;
    let tracking: Arc<dyn TrackingApi> = api;
    Telemetry::new(tracking, session.clone()).map(Arc::new)
}

fn ask_telemetry_consent(version: &str) -> Option<bool> {
    let mut output = io::stderr().lock();
    writeln!(
        output,
        "\nCortex can send limited, optional usage telemetry (policy version {version}). This choice is separate from accepting legal documents."
    )
    .ok()?;
    writeln!(output, "It includes chat request counts and success or failure categories. It never includes prompts, responses, reasoning, file contents, or credentials.").ok()?;
    writeln!(output, "Read: https://asodya.com/privacy-policy").ok()?;
    loop {
        write!(output, "Allow this telemetry? [y/N] ").ok()?;
        output.flush().ok()?;
        let mut answer = String::new();
        io::stdin().read_line(&mut answer).ok()?;
        match answer.trim().to_ascii_lowercase().as_str() {
            "y" | "yes" => return Some(true),
            "" | "n" | "no" => return Some(false),
            _ => writeln!(output, "Enter yes or no.").ok()?,
        }
    }
}

fn apply_account_preferences(defaults: &Value, options: &mut AgentOptions) {
    options.model_id = defaults["model_id"].as_str().map(str::to_owned);
    if let Some(effort) = defaults["effort"].as_str() {
        options.effort = Some(effort.to_owned());
    }
    if let Some(scope) = defaults["memory_scope"].as_str() {
        options.memory_scope = Some(scope.to_owned());
        options.use_memory = scope != "off";
    }
    if let Some(enabled) = defaults["thinking"].as_bool() {
        options.thinking = enabled;
    }
    if let Some(enabled) = defaults["needs_web"].as_bool() {
        options.needs_web = enabled;
    }
    if let Some(mode) = defaults["web_mode"].as_str() {
        options.web_mode = mode.to_owned();
    }
    // A topic from the previously selected conversation is not an account default.
    options.memory_topic = None;
}

fn apply_chat_preferences(
    chat: &crate::domain::models::chat::ChatSummary,
    options: &mut AgentOptions,
    restore_web: bool,
) {
    options.model_id = chat.model_id.clone();
    if let Some(effort) = &chat.effort_override {
        options.effort = Some(effort.clone());
    }
    if let Some(scope) = &chat.memory_scope_override {
        options.memory_scope = Some(scope.clone());
        options.use_memory = scope != "off";
    }
    if let Some(enabled) = chat.thinking_override {
        options.thinking = enabled;
    }
    if restore_web {
        if let Some(enabled) = chat.needs_web_override {
            options.needs_web = enabled;
        }
    }
    if let Some(mode) = &chat.web_mode_override {
        options.web_mode = mode.clone();
    }
}

#[derive(Default)]
struct PasteStore {
    next_id: usize,
    entries: Vec<(String, String)>,
}

impl PasteStore {
    fn add(&mut self, text: &str) -> String {
        let line_count = text.lines().count();
        if line_count > 5 || text.len() > 600 {
            self.next_id += 1;
            let placeholder = format!(
                "[Pasted text #{} · +{} lines · Ctrl+O to inspect]",
                self.next_id,
                line_count.max(1)
            );
            self.entries.push((placeholder.clone(), text.to_owned()));
            placeholder
        } else {
            text.to_owned()
        }
    }

    fn expand(&mut self, input: &str) -> (String, String) {
        let display = input.to_owned();
        let mut expanded = input.to_owned();
        for (placeholder, original) in self.entries.drain(..) {
            if expanded.contains(&placeholder) {
                expanded = expanded.replace(&placeholder, &original);
            }
        }
        (display, expanded)
    }

    fn clear(&mut self) {
        self.entries.clear();
    }
}

fn interactive<G: ChatApi + 'static>(
    api: Arc<G>,
    mut chat: Option<String>,
    history: Option<ChatPage>,
    telemetry: Option<Arc<Telemetry>>,
    out: &mut impl Write,
    runtime: InteractiveRuntime,
    context: SelectedContext,
) -> io::Result<()> {
    let mode = runtime.mode;
    let mut agent_options = AgentOptions {
        needs_web: runtime.web,
        ..AgentOptions::default()
    };
    if let Ok(settings) = api.account_settings() {
        let d = &settings["data"];
        apply_account_preferences(d, &mut agent_options);
        if runtime.web {
            agent_options.needs_web = true;
        }
        if let Some(auto) = d["cli_auto_update"].as_bool() {
            let _ = super::update::set_auto_update_enabled(auto);
            if auto {
                super::update::startup_if_auto_enabled(out)?;
            }
        }
    }
    if let Some(page) = history.as_ref() {
        apply_chat_preferences(&page.chat, &mut agent_options, !runtime.web);
    }
    if let Some(selected) = api.preferred_model() {
        agent_options.model_id = Some(selected);
    }
    let mut local_actions = LocalActionSession::new(runtime.action_api);
    let remote_api = runtime.phone_api.clone();
    let mut remote = if runtime.remote_at_start {
        remote_api
            .clone()
            .map(|remote_api| RemoteSessionGuard::start(remote_api, chat.as_deref(), out))
            .transpose()?
    } else {
        None
    };
    let mut remote_publisher = remote.as_ref().map(|session| session.publisher.clone());
    if let Some(publisher) = remote_publisher.as_ref() {
        publish_command_catalog(publisher);
    }
    let _raw = RawTerminal::enter(out)?;
    let reports_key_releases = _raw.reports_key_releases();
    let colour = std::env::var_os("NO_COLOR").is_none();
    terminal::logo_with_metadata(out, colour, Some(mode.label()))?;
    if mode == ExecutionMode::Full {
        writeln!(
            out,
            "Operations run as your OS account without approval prompts. Risk notices remain visible."
        )?;
    }
    let (width, mut height) = crossterm::terminal::size()?;
    let mut surface = Surface::new(width, height, colour);
    surface.enable_tty_size_sync();
    let running = history
        .as_ref()
        .map(running_output)
        .transpose()
        .map_err(failure)?
        .flatten();
    let prior_human = history
        .as_ref()
        .map(|page| {
            page.inputs
                .iter()
                .rev()
                .map(|input| input.text.clone())
                .collect()
        })
        .unwrap_or_default();
    let command_assessor = Arc::new(crate::dal::local::command_safety::Supervisor::default());
    if let Some(page) = history {
        render_history(&page, &mut surface, out)?;
    }
    let mut state = ChatState {
        command_assessor: Some(command_assessor.clone()),
        command_safety_first_party: super::safety::first_party_allowed(),
        human_messages: prior_human,
        chat_id: chat.clone(),
        output_id: running.clone(),
        awaiting_replay_boundary: running.is_some(),
        ..Default::default()
    };
    if running.is_some() {
        state.workspace_context_required = true;
        match prepare_workspace_context_for_turn(api.as_ref()) {
            Ok(prepared) => {
                state.workspace_root = Some(prepared.root);
                state.workspace_instructions = prepared.instructions;
                state.workspace_context_file_id = prepared.file_id;
                // A restarted CLI cannot infer what the backend already accepted.
                // The first live scoped call must bind the current local snapshot.
                state.workspace_context_known = false;
            }
            Err(error) => {
                surface.error(
                    out,
                    &format!("Project instructions could not be prepared; tool actions stay paused: {error}"),
                )?;
            }
        }
    }
    let mut active_remote_turn = remote_publisher
        .as_ref()
        .map(|_| RemoteTurnContext::new(running.as_deref(), None));
    let mut saved_work: Option<SavedWorkPump> = None;
    let mut hydrated_chat: Option<String> = None;
    let mut earlier_work_before: Option<String> = None;
    let mut saved_work_loading = false;
    let mut background_tasks = super::background::Tasks::default();
    let mut editor = Editor::default();
    let mut paste_store = PasteStore::default();
    let mut command_selection = slash::Selection::default();
    let mut remote_connect_offer = false;
    let mut resume_choices = Vec::new();
    let mut thinking_visible = true;
    let mut context_uploaded = context.text.is_empty();
    let mut local_attachments = runtime.attachments;
    let mut pending_context_files: Option<Vec<String>> = None;
    let mut expanded = false;
    let mut receiver: Option<mpsc::Receiver<Result<StreamEvent, ChatFailure>>> = None;
    let mut parent_pump = ParentEventPump::default();
    let mut child_tracker: Option<BoundChildTracker> = None;
    let mut child_state: Option<ChatState> = None;
    let mut watched_child: Option<String> = None;
    let mut parent_done_pending = false;
    let mut finish_pending = false;
    let mut started: Option<Instant> = None;
    let mut completion_rendered = false;
    let mut cleaner = TerminalText::default();
    let mut assistant_started = false;
    let mut child_answer_started = false;
    let mut controls = TurnControl::default();
    let mut pending_steers: std::collections::VecDeque<(String, &'static str)> =
        std::collections::VecDeque::new();
    let mut remote_commands = RemoteCommandQueue::default();
    let mut action_worker = ActionWorker::default();
    let mut remote_online = true;
    let mut remote_delivery_reported = false;
    let mut dirty = true;
    let mut pending_space: Option<Instant> = None;
    let mut recording: Option<(crate::dal::local::voice::Recorder, Instant, bool)> = None;
    let mut last_repeat: Option<Instant> = None;
    let mut voice_job: Option<VoiceJob> = None;
    let mut voice_status: Option<String> = None;
    let mut exit_after_voice = false;
    let user_events_rx: mpsc::Receiver<String> = {
        let (tx, rx) = mpsc::channel();
        let events_api = api.clone();
        thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match events_api.open_user_events() {
                    Ok(mut stream) => {
                        let mut decoder = SseDecoder::default();
                        loop {
                            match stream.read(&mut buf) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => {
                                    let Ok(events) = decoder.feed(&buf[..n]) else {
                                        break;
                                    };
                                    for event in events {
                                        if event.name == "chat_deleted"
                                            && let Some(sid) = event.data["session_id"].as_str()
                                            && tx.send(sid.to_owned()).is_err()
                                        {
                                            return;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Err(ChatFailure::SourceUnavailable | ChatFailure::Unauthorized) => return,
                    Err(_) => {}
                }
                thread::sleep(Duration::from_secs(5));
            }
        });
        rx
    };
    if let (Some(chat_id), Some(output_id)) = (chat.clone(), running) {
        let (tx, rx) = mpsc::channel();
        receiver = Some(rx);
        parent_pump = ParentEventPump::default();
        started = Some(Instant::now());
        spawn_reconnect_turn(
            api.clone(),
            chat_id,
            output_id,
            remote_publisher.clone(),
            active_remote_turn.clone(),
            telemetry.clone(),
            tx,
        );
    }
    loop {
        if let Ok((width, new_height)) = crossterm::terminal::size() {
            dirty |= surface.sync_size(out, width, new_height)?;
            height = new_height;
        }
        while let Ok(deleted_id) = user_events_rx.try_recv() {
            if chat
                .as_deref()
                .is_some_and(|c| c.eq_ignore_ascii_case(&deleted_id))
            {
                reset_active_conversation(
                    &mut chat,
                    &mut state,
                    &mut receiver,
                    &mut child_tracker,
                    &mut child_state,
                    &mut watched_child,
                    &mut parent_done_pending,
                    &mut finish_pending,
                    &mut controls,
                    &mut active_remote_turn,
                    &mut started,
                    &mut local_attachments,
                    &mut surface,
                    out,
                    "\nConversation deleted from another device. Started a new prompt.\n",
                )?;
                dirty = true;
            }
        }
        let _ = local_actions.heartbeat();
        state.command_assessor = Some(command_assessor.clone());
        state.command_safety_first_party = super::safety::first_party_allowed();
        if let Some(child) = child_state.as_mut() {
            child.command_assessor = Some(command_assessor.clone());
            child.command_safety_first_party = state.command_safety_first_party;
            child.human_messages = state.human_messages.clone();
        }
        dirty |= refresh_local_execution_indicator(&mut local_actions, &mut surface);
        let assessment_session = remote
            .as_ref()
            .map(|r| r.session_id.as_str())
            .or(local_actions.session_id.as_deref());
        dirty |= refresh_command_assessment(
            api.as_ref(),
            &mut state,
            assessment_session,
            &mut action_worker,
            &mut surface,
            out,
            false,
        )?;
        if let Some(child) = child_state.as_mut() {
            dirty |= refresh_command_assessment(
                api.as_ref(),
                child,
                assessment_session,
                &mut action_worker,
                &mut surface,
                out,
                true,
            )?;
        }

        if let Some(remote) = remote.as_ref() {
            let online = remote.listener_online.load(Ordering::Relaxed);
            if online != remote_online {
                remote_online = online;
                surface.diagnostic(if online {
                    "Phone connection restored."
                } else {
                    "Phone connection interrupted. Reconnecting."
                });
                dirty = true;
            }
            controls.active = receiver.is_some();
            remote_commands.poll(
                remote,
                &mut state,
                child_state.as_mut(),
                &mut controls,
                &mut action_worker,
                out,
                &mut surface,
            )?;
            if remote.publisher.failed.load(Ordering::Relaxed) && !remote_delivery_reported {
                remote_delivery_reported = true;
                surface.diagnostic("Phone updates stopped after a connection error.");
                dirty = true;
            }
        } else {
            remote_online = true;
            remote_delivery_reported = false;
            remote_commands = RemoteCommandQueue::default();
        }
        sync_approval_progress(
            api.as_ref(),
            &state,
            child_state.as_ref(),
            &mut action_worker,
        );
        if chat != hydrated_chat {
            saved_work = chat.clone().map(|id| begin_saved_work(api.clone(), id));
            earlier_work_before = None;
            saved_work_loading = saved_work.is_some();
            hydrated_chat = chat.clone();
        }
        if let Some(pump) = saved_work.as_ref() {
            if chat.as_deref() == Some(pump.chat.as_str()) {
                while let Ok(batch) = pump.receiver.try_recv() {
                    saved_work_loading = false;
                    earlier_work_before = batch.before;
                    let mut rows = vec![];
                    if batch.failed {
                        surface.work("Earlier work could not be read. Ctrl+L retries the read; no operation was repeated.");
                    } else {
                        rows.push(
                            "Retained work by original output · chronological · view only".into(),
                        );
                        for turn in batch.turns {
                            rows.push(format!(
                                "Saved output {} · {} · input {}",
                                turn.output, turn.status, turn.input
                            ));
                            rows.push(format!(
                                "Original question: {}",
                                crate::core::terminal_text::tool_display(
                                    &turn.question.chars().take(180).collect::<String>()
                                )
                            ));
                            rows.extend(
                                turn.lines
                                    .into_iter()
                                    .map(|line| crate::core::terminal_text::tool_display(&line)),
                            );
                        }
                        if earlier_work_before.is_some() {
                            rows.push(
                                "Ctrl+L loads earlier work without executing operations.".into(),
                            );
                        } else {
                            rows.push("All saved input turns have been read.".into());
                        }
                        if batch.prepend {
                            surface.prepend_work(&rows);
                        } else {
                            for row in rows {
                                surface.work(&row);
                            }
                        }
                    }
                    dirty = true;
                }
            }
        }
        for notice in background_tasks.poll() {
            surface.text(
                out,
                &format!("\n{}\n", crate::core::terminal_text::tool_display(&notice)),
            )?;
            dirty = true;
        }
        let active_turn_id = active_remote_turn
            .as_ref()
            .and_then(RemoteTurnContext::turn_id);
        let parent_result_recorded = poll_action_worker(
            api.as_ref(),
            &mut state,
            &mut action_worker,
            active_turn_id.as_deref(),
            remote.as_ref().map(|remote| &remote.publisher),
        );
        if parent_result_recorded && let Some(entry) = state.operations.last() {
            surface.operation_result(out, entry)?;
        }
        if let Some(child_state) = child_state.as_mut() {
            let child_result_recorded = poll_action_worker(
                api.as_ref(),
                child_state,
                &mut action_worker,
                active_turn_id.as_deref(),
                remote.as_ref().map(|remote| &remote.publisher),
            );
            if child_result_recorded && let Some(entry) = child_state.operations.last_mut() {
                entry.depth = 1;
                entry.parent_call_id = state.child_call_id.clone();
                surface.operation_result(out, entry)?;
            }
        }
        if let (Some(session), Some(child), Some(chat), Some(output), Some(call)) = (
            remote
                .as_ref()
                .map(|remote| remote.session_id.as_str())
                .or(local_actions.session_id.as_deref()),
            state.child_id.as_ref(),
            state.chat_id.as_ref(),
            state.output_id.as_ref(),
            state.child_call_id.as_ref(),
        ) && watched_child.as_deref() != Some(child)
        {
            watched_child = Some(child.clone());
            child_tracker = Some(begin_bound_child_tracker(
                api.clone(),
                session.to_owned(),
                child.clone(),
                chat.clone(),
                output.clone(),
                call.clone(),
            ));
        }
        let child_messages = child_tracker
            .as_ref()
            .map(|tracker| {
                let mut messages = Vec::new();
                while let Ok(message) = tracker.receiver.try_recv() {
                    messages.push(message);
                }
                messages
            })
            .unwrap_or_default();
        for message in child_messages {
            match message {
                BoundChildMessage::Bound(chat, output) => {
                    child_answer_started = false;
                    child_state = Some(ChatState {
                        command_assessor: Some(command_assessor.clone()),
                        command_safety_first_party: super::safety::first_party_allowed(),
                        human_messages: state.human_messages.clone(),
                        chat_id: Some(chat),
                        output_id: Some(output),
                        awaiting_replay_boundary: true,
                        replay_effects_owned: true,
                        workspace_root: state.workspace_root.clone(),
                        workspace_instructions: state.workspace_instructions.clone(),
                        workspace_context_file_id: state.workspace_context_file_id.clone(),
                        workspace_context_required: state.workspace_context_required,
                        workspace_context_known: state.workspace_context_known,
                        process_registry: state.process_registry.clone(),
                        ..Default::default()
                    });
                    if child_tracker
                        .as_ref()
                        .is_some_and(|tracker| !tracker.terminal)
                    {
                        publish_child_progress(
                            remote.as_ref().map(|session| &session.publisher),
                            state.output_id.as_deref(),
                            "running",
                        );
                    }
                }
                BoundChildMessage::Output(event) => {
                    if let Some(child_state) = child_state.as_mut()
                        && apply_chat_event(
                            child_state,
                            &event,
                            action_worker.result_elapsed,
                            &mut surface,
                            out,
                        )
                        .map_err(failure)?
                    {
                        if event.name == "token" {
                            if !child_answer_started {
                                surface.begin_child_turn(out)?;
                                child_answer_started = true;
                            }
                            surface.child_text(
                                out,
                                &clean(event.data["text"].as_str().unwrap_or("")),
                            )?;
                        }
                        if !controls.stop_requested
                            && child_state.tool_request.is_some()
                            && child_state.replay_through.is_none()
                        {
                            child_answer_started = false;
                            show_permission_notice(
                                out,
                                &mut surface,
                                child_state.tool_request.as_ref(),
                                mode,
                            )?;
                            let action_session =
                                if child_state.tool_request.as_ref().is_some_and(|request| {
                                    child_state.replayed_tool_calls.contains(&request.call_id)
                                }) {
                                    // A cold historical effect has no proven execution owner.
                                    // Do not create a fresh SID before reporting that uncertainty.
                                    None
                                } else {
                                    action_session_for(
                                        remote.as_ref(),
                                        &mut local_actions,
                                        child_state.tool_request.as_ref(),
                                        mode,
                                    )
                                    .map_err(failure)?
                                };

                            let result = submit_tool_call(
                                api.as_ref(),
                                child_state,
                                action_session.as_deref(),
                                false,
                                mode,
                                false,
                            );
                            match result {
                                Ok(Some(_)) => {
                                    if let Some(entry) = child_state.operations.last_mut() {
                                        entry.depth = 1;
                                        entry.parent_call_id = state.child_call_id.clone();
                                        surface.operation_result(out, entry)?;
                                    }
                                }
                                Ok(None) => {}
                                Err(error) => {
                                    surface.error(out, &format!("Child tool failed: {error}"))?;
                                    child_state.pending_action = None;
                                }
                            }
                            let session = remote
                                .as_ref()
                                .map(|s| s.session_id.as_str())
                                .or(local_actions.session_id.as_deref());
                            auto_run_pending_action(
                                api.as_ref(),
                                child_state,
                                session,
                                &mut action_worker,
                            )
                            .map_err(failure)?;
                            if let Some(action) = child_state
                                .pending_action
                                .as_ref()
                                .filter(|_| action_worker.result.is_none())
                            {
                                expanded = false;
                                surface.close_inspect_view(out)?;
                                surface.approval(out, action, true)?;
                            }
                        }
                        dirty = true;
                    }
                }
                BoundChildMessage::Lifecycle(event) => {
                    let message = event.data["message"].as_str().unwrap_or("");
                    match event.name.as_str() {
                        "progress" if !message.is_empty() => {
                            surface.work(&format!("Child: {}", clean(message)));
                        }
                        "completed" => {
                            surface.work("Child task completed.");
                            if child_tracker
                                .as_mut()
                                .is_some_and(|tracker| observe_child_lifecycle(tracker, &event))
                            {
                                publish_child_progress(
                                    remote.as_ref().map(|session| &session.publisher),
                                    state.output_id.as_deref(),
                                    "completed",
                                );
                            }
                        }
                        "failed" => {
                            surface.error(out, "Child task failed.")?;
                            if child_tracker
                                .as_mut()
                                .is_some_and(|tracker| observe_child_lifecycle(tracker, &event))
                            {
                                publish_child_progress(
                                    remote.as_ref().map(|session| &session.publisher),
                                    state.output_id.as_deref(),
                                    "failed",
                                );
                            }
                        }
                        "cancelled" => {
                            surface.text(out, "\nChild stopped after confirmed cancellation.\n")?;
                            if child_tracker
                                .as_mut()
                                .is_some_and(|tracker| observe_child_lifecycle(tracker, &event))
                            {
                                publish_child_progress(
                                    remote.as_ref().map(|session| &session.publisher),
                                    state.output_id.as_deref(),
                                    "cancelled",
                                );
                            }
                        }
                        _ => {}
                    }
                    dirty = true;
                }
                BoundChildMessage::ConfirmedTerminal(status) => {
                    if let Some(tracker) = child_tracker.as_mut()
                        && !tracker.terminal
                    {
                        tracker.terminal = true;
                        publish_child_progress(
                            remote.as_ref().map(|session| &session.publisher),
                            state.output_id.as_deref(),
                            &status,
                        );
                    }
                    surface.work(&format!("Child status confirmed by Cortex: {status}."));
                    dirty = true;
                }
                BoundChildMessage::Error(error) => {
                    surface.error(out, &format!("Child stream error: {error}"))?;
                    dirty = true;
                }
            }
        }
        let now = Instant::now();
        if let Some(pending) = pending_space {
            if reports_key_releases && now.duration_since(pending) >= KITTY_HOLD_THRESHOLD {
                pending_space = None;
                match crate::dal::local::voice::Recorder::start() {
                    Ok(recorder) => {
                        start_recording(&mut recording, &mut last_repeat, recorder, now, true)
                    }
                    Err(error) => voice_status = Some(error.to_string()),
                }
            } else if !reports_key_releases && now.duration_since(pending) >= FALLBACK_TAP_TIMEOUT {
                pending_space = None;
                editor.insert(" ");
                dirty = true;
            }
        }
        if let Some((recorder, started_at, hold_mode)) = recording.as_ref() {
            voice_status = Some(terminal::recording_meter(
                started_at.elapsed(),
                recorder.levels(),
                crossterm::terminal::size().map_or(true, |size| size.0 < 80),
                *hold_mode,
            ));
        }
        if let Some(result) = pause_recording(
            &mut recording,
            &mut last_repeat,
            now,
            transcribe_in_background,
        ) {
            match result {
                Ok(job) => {
                    voice_job = Some(job);
                    voice_status = Some("Transcribing locally...".into());
                }
                Err(error) => voice_status = Some(error.to_string()),
            }
        }
        if let Some(job) = voice_job.as_ref() {
            match job.receiver.try_recv() {
                Ok(result) => {
                    if let Some(job) = voice_job.take() {
                        voice_status = complete_voice_job(job, result, &mut editor);
                    }
                    dirty = true;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    if let Some(job) = voice_job.take() {
                        job.join_completed();
                    }
                    voice_status = Some("Local speech transcription failed.".into());
                    dirty = true;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(rx) = receiver.as_ref() {
            let mut finished = false;
            loop {
                let child_live = child_tracker
                    .as_ref()
                    .is_some_and(|tracker| !tracker.terminal);
                let result = match parent_pump.poll(rx, child_live) {
                    ParentEventPoll::Event(value) => value,
                    ParentEventPoll::Empty | ParentEventPoll::WaitingForChild => break,
                    ParentEventPoll::Failed => {
                        if let Some(context) = active_remote_turn.as_ref() {
                            context.record_failure(ChatFailure::IncompleteStream);
                        }
                        finished = true;
                        break;
                    }
                    ParentEventPoll::Disconnected => {
                        if !state.complete {
                            let error = ChatFailure::IncompleteStream;
                            surface.error(out, &error.to_string())?;
                            if let Some(context) = active_remote_turn.as_ref() {
                                context.record_failure(error);
                                publish_turn_event(
                                    remote.as_ref().map(|session| &session.publisher),
                                    RemoteEventKind::Progress,
                                    json!({"stage":"parent_error","message":error.to_string()}),
                                    context.turn_id().as_deref(),
                                );
                            }
                            if matches!(parent_pump.fail(child_live), ParentEventPoll::Failed) {
                                finished = true;
                            }
                        }
                        break;
                    }
                };
                match result {
                    Ok(event) => {
                        let is_accept = event.name == "stage"
                            && event.data["stage"] == "accept"
                            && event.data["status"] == "started";
                        let accepted_id = active_remote_turn
                            .as_ref()
                            .and_then(|context| context.accepted_chat_for(&event));
                        let bound = if is_accept {
                            match (remote.as_mut(), accepted_id.as_deref()) {
                                (Some(remote), Some(id)) => {
                                    (remote.bound_chat_session_id.as_deref() == Some(id)
                                        || remote.bind_chat(id).is_ok())
                                        && remote.bound_chat_session_id.as_deref() == Some(id)
                                }
                                _ => false,
                            }
                        } else {
                            false
                        };
                        if is_accept {
                            if let Some(context) = active_remote_turn.as_ref() {
                                context.resolve_binding(bound);
                            }
                            if bound {
                                if let Some(remote) = remote.as_ref() {
                                    publish_chat_event(
                                        Some(&remote.publisher),
                                        active_remote_turn.as_ref(),
                                        active_remote_turn
                                            .as_ref()
                                            .and_then(RemoteTurnContext::turn_id)
                                            .as_deref(),
                                        &event,
                                    );
                                }
                            } else if accepted_id.is_some() {
                                surface.error(
                                    out,
                                    "The CLI conversation could not be linked to phone history. The terminal chat can continue, but remote transcript sync is unavailable.",
                                )?;
                            }
                        }
                        match apply_chat_event(
                            &mut state,
                            &event,
                            action_worker.result_elapsed,
                            &mut surface,
                            out,
                        ) {
                            Ok(true) => {
                                if controls.cancel_pending
                                    && let (Some(chat_id), Some(output_id)) =
                                        (state.chat_id.as_deref(), state.output_id.as_deref())
                                {
                                    match api.cancel(chat_id, output_id) {
                                        Ok(()) => {
                                            controls.cancel_pending = false;
                                            controls.stop_requested = true;
                                            surface.text(
                                                out,
                                                "\nCancellation requested from phone.\n",
                                            )?;
                                        }
                                        Err(error) => {
                                            controls.cancel_pending = false;
                                            surface.error(out, &error.to_string())?;
                                        }
                                    }
                                }
                                if event.name == "commentary"
                                    && let Some(commentary) = state.commentary.last().cloned()
                                {
                                    if is_redundant_tool_commentary(&commentary) {
                                        surface.work(&format!("● {commentary}"));
                                    } else {
                                        assistant_started = false;
                                        surface.commentary(out, &commentary)?;
                                    }
                                }
                                if !pending_steers.is_empty() {
                                    dispatch_pending_steers(
                                        api.as_ref(),
                                        &state,
                                        &mut controls,
                                        &mut pending_steers,
                                        &mut surface,
                                        out,
                                    )?;
                                }
                                if event.name == "token" {
                                    if !assistant_started {
                                        surface.begin_assistant_turn(out)?;
                                        assistant_started = true;
                                    }
                                    surface.assistant_text(
                                        out,
                                        &cleaner.push(event.data["text"].as_str().unwrap_or("")),
                                    )?;
                                }
                                if !controls.stop_requested
                                    && state.tool_request.is_some()
                                    && state.replay_through.is_none()
                                {
                                    assistant_started = false;
                                    let dispatched_request = state.tool_request.clone();
                                    show_permission_notice(
                                        out,
                                        &mut surface,
                                        dispatched_request.as_ref(),
                                        mode,
                                    )?;
                                    let action_session =
                                        if dispatched_request.as_ref().is_some_and(|request| {
                                            state.replayed_tool_calls.contains(&request.call_id)
                                        }) {
                                            // A cold historical effect has no proven execution owner.
                                            // Do not create a fresh SID before reporting that uncertainty.
                                            None
                                        } else {
                                            action_session_for(
                                                remote.as_ref(),
                                                &mut local_actions,
                                                dispatched_request.as_ref(),
                                                mode,
                                            )
                                            .map_err(failure)?
                                        };

                                    match submit_tool_call(
                                        api.as_ref(),
                                        &mut state,
                                        action_session.as_deref(),
                                        true,
                                        mode,
                                        false,
                                    ) {
                                        Ok(Some(_)) => {
                                            if let Some(entry) = state.operations.last() {
                                                surface.operation_result(out, entry)?;
                                            }
                                        }
                                        Ok(None) => {}
                                        Err(ChatFailure::ExecutionOutcomeUncertain) => {
                                            state.execution_waiting = true;
                                            surface.error(
                                                out,
                                                &ChatFailure::ExecutionOutcomeUncertain.to_string(),
                                            )?;
                                        }
                                        Err(error) => {
                                            surface.error(out, &error.to_string())?;
                                            finished = true;
                                            break;
                                        }
                                    };
                                    auto_run_pending_action(
                                        api.as_ref(),
                                        &mut state,
                                        action_session.as_deref(),
                                        &mut action_worker,
                                    )
                                    .map_err(failure)?;
                                    if let (
                                        Some(action_session),
                                        Some(child_id),
                                        Some(parent_chat),
                                        Some(parent_output),
                                        Some(parent_call),
                                    ) = (
                                        action_session.as_ref(),
                                        state.child_id.as_ref(),
                                        state.chat_id.as_ref(),
                                        state.output_id.as_ref(),
                                        state.child_call_id.as_ref(),
                                    ) && watched_child.as_deref() != Some(child_id)
                                    {
                                        watched_child = Some(child_id.clone());
                                        child_tracker = Some(begin_bound_child_tracker(
                                            api.clone(),
                                            action_session.clone(),
                                            child_id.clone(),
                                            parent_chat.clone(),
                                            parent_output.clone(),
                                            parent_call.clone(),
                                        ));
                                    }
                                    if let Some(pending) = state.pending_decision.as_ref() {
                                        expanded = false;
                                        surface.close_inspect_view(out)?;
                                        surface.decision(out, pending)?;
                                    } else if let Some(request) = state.pending_delegation.as_ref()
                                    {
                                        expanded = false;
                                        surface.close_inspect_view(out)?;
                                        surface.text(out, &format!("\n  ? Start child agent?\n    Role: {}\n    Task: {}\n", clean(request.arguments["role"].as_str().unwrap_or("task")), clean(request.arguments["task"].as_str().unwrap_or(""))))?;
                                    } else if let Some(action) = state
                                        .pending_action
                                        .as_ref()
                                        .filter(|_| action_worker.result.is_none())
                                    {
                                        expanded = false;
                                        surface.close_inspect_view(out)?;
                                        surface.approval(out, action, false)?;
                                    } else if state.child_id.is_some() {
                                        surface.work(&format!(
                                            "Child · {} · started\n{}",
                                            dispatched_request
                                                .as_ref()
                                                .and_then(
                                                    |request| request.arguments["role"].as_str()
                                                )
                                                .map(clean)
                                                .unwrap_or_else(|| "task".to_owned()),
                                            dispatched_request
                                                .as_ref()
                                                .and_then(
                                                    |request| request.arguments["task"].as_str()
                                                )
                                                .map(clean)
                                                .unwrap_or_default()
                                        ));
                                    }
                                }
                                if state.complete {
                                    if !completion_rendered {
                                        let elapsed_ms = state.total_ms.unwrap_or_else(|| {
                                            started.map_or(0, |s| {
                                                s.elapsed()
                                                    .as_millis()
                                                    .min(u128::from(u64::MAX))
                                                    as u64
                                            })
                                        });
                                        let outcome = if controls.stop_requested {
                                            TurnOutcome::Cancelled
                                        } else if state
                                            .answer
                                            .contains("INCOMPLETE_TOOL_VERIFICATION")
                                        {
                                            TurnOutcome::Partial
                                        } else {
                                            TurnOutcome::Completed
                                        };
                                        surface.finish_live_turn(out, outcome, elapsed_ms)?;
                                        completion_rendered = true;
                                    }
                                    state.task_progress = None;
                                    state.child_id = None;
                                    state.child_call_id = None;
                                    state.active_tool = None;
                                    state.task = None;
                                    assistant_started = false;
                                    chat = state.chat_id.clone();
                                    parent_done_pending = true;
                                    if parent_can_finish(
                                        parent_done_pending,
                                        child_tracker.as_ref(),
                                    ) {
                                        finished = true;
                                        break;
                                    }
                                }
                            }
                            Ok(false) => {}
                            Err(error) => {
                                surface.error(out, &error.to_string())?;
                                if let Some(context) = active_remote_turn.as_ref() {
                                    context.record_failure(error);
                                    if context.mark_parent_error_published() {
                                        publish_turn_event(
                                            remote.as_ref().map(|session| &session.publisher),
                                            RemoteEventKind::Progress,
                                            json!({"stage":"parent_error","message":clean(&error.to_string())}),
                                            context.turn_id().as_deref(),
                                        );
                                    }
                                }
                                let child_live = child_tracker
                                    .as_ref()
                                    .is_some_and(|tracker| !tracker.terminal);
                                if matches!(parent_pump.fail(child_live), ParentEventPoll::Failed) {
                                    finished = true;
                                }
                                break;
                            }
                        }
                    }
                    Err(error) => {
                        if error == ChatFailure::ChatDeleted {
                            chat = None;
                            state = ChatState::default();
                            surface.reset_conversation_state();
                            local_attachments.clear();
                            surface
                                .text(out, "\nConversation was deleted. Started a new prompt.\n")?;
                            finished = true;
                            break;
                        }
                        surface.error(out, &error.to_string())?;
                        let child_live = child_tracker
                            .as_ref()
                            .is_some_and(|tracker| !tracker.terminal);
                        if matches!(parent_pump.fail(child_live), ParentEventPoll::Failed) {
                            finished = true;
                        }
                        break;
                    }
                }
            }
            if parent_can_finish(parent_done_pending, child_tracker.as_ref()) {
                finished = true;
            }
            if finished && action_worker.result.is_some() {
                finish_pending = true;
                action_worker.cancel();
                controls.stop_requested = true;
                finished = false;
                // Drain the already-claimed local effect before dropping its
                // state. No successor may be dispatched during this drain.
            }
            if action_worker.result.is_none()
                && cleanup_remote_turn(
                    &mut finish_pending,
                    finished,
                    &mut receiver,
                    &mut child_tracker,
                    &mut child_state,
                    remote.as_ref().map(|session| &session.publisher),
                    active_remote_turn.as_ref(),
                )
            {
                state.tool_request = None;
                state.pending_delegation = None;
                state.pending_decision = None;
                // A finished/failed stream cannot authorize new work. A
                // previously claimed operation is stopped and drained by its
                // worker; it must never be recreated by a later Y key.
                action_worker.cancel();
                if let Some(action) = state.pending_action.as_ref().cloned()
                    && let Some(result) = action.completed_result
                {
                    let summary =
                        record_cli_operation(&mut state, &action.request, &result, Duration::ZERO);
                    surface.text(out, &format!("\n{summary}\nLocal outcome retained; model delivery was not confirmed before the output ended. The action will not run again.\n"))?;
                    state.pending_action = None;
                }
                if action_worker.result.is_none()
                    && state
                        .pending_action
                        .as_ref()
                        .is_some_and(|action| action.completed_result.is_none())
                {
                    state.pending_action = None;
                }
                if !completion_rendered && let Some(started_at) = started {
                    let elapsed_ms = state.total_ms.unwrap_or_else(|| {
                        started_at
                            .elapsed()
                            .as_millis()
                            .min(u128::from(u64::MAX)) as u64
                    });
                    let outcome = if controls.stop_requested {
                        TurnOutcome::Cancelled
                    } else {
                        TurnOutcome::Failed
                    };
                    surface.finish_live_turn(out, outcome, elapsed_ms)?;
                    completion_rendered = true;
                }
                state.task_progress = None;
                state.child_id = None;
                state.child_call_id = None;
                state.active_tool = None;
                state.task = None;
                state.stage.clear();
                active_remote_turn = None;
                started = None;
                parent_done_pending = false;
                parent_pump = ParentEventPump::default();
                controls.stop_requested = false;
                controls.paused = false;
                surface.set_execution_paused(false);
                surface.clear_steers();
                pending_steers.clear();
                dirty = true;
            }
        }
        if receiver.is_none()
            && Instant::now() >= remote_commands.retry_at
            && let Some(prompt) = remote_commands.prompts.pop_front()
        {
            let prompt_intent = slash::classify(&prompt.text);
            if prompt_intent != slash::InputIntent::Prompt {
                surface.begin_input_turn(out, prompt.source)?;
                surface.user_prompt_text(out, &prompt.text)?;
                match prompt_intent {
                    slash::InputIntent::Command(command) => {
                        if matches!(command, SlashCommand::Resume(_))
                            && (active_remote_turn.is_some()
                                || child_tracker
                                    .as_ref()
                                    .is_some_and(|tracker| !tracker.terminal)
                                || state.pending_action.is_some()
                                || state.pending_delegation.is_some()
                                || action_worker.thread.is_some()
                                || action_worker.result.is_some())
                        {
                            let message = "Finish the active turn, child task, and approval before resuming another conversation.";
                            surface.error(out, message)?;
                            if let Some(publisher) = remote_publisher.as_ref() {
                                publisher.publish(
                                    RemoteEventKind::Progress,
                                    command_result_payload(&prompt, "failed", message),
                                );
                            }
                            continue;
                        }
                        let action = execute_slash(
                            command,
                            &prompt.text,
                            true,
                            Some(&prompt),
                            remote_api.as_ref(),
                            Some(api.as_ref()),
                            &mut remote,
                            &mut remote_publisher,
                            &mut thinking_visible,
                            &mut agent_options,
                            mode,
                            chat.as_deref(),
                            &mut resume_choices,
                            &mut surface,
                            out,
                        )?;
                        match action {
                            SlashAction::Quit => {
                                surface.close_inspect_view(out)?;
                                let stopped_pids = state.process_registry.shutdown_all();
                                surface.clear(out)?;
                                if !stopped_pids.is_empty() {
                                    let list = stopped_pids
                                        .iter()
                                        .map(u32::to_string)
                                        .collect::<Vec<_>>()
                                        .join(", ");
                                    surface.text(
                                        out,
                                        &format!("\nStopped managed background process(es): {list}.\n"),
                                    )?;
                                }
                                return surface.text(out, "\n");
                            }
                            SlashAction::NewChat => {
                                match api.account_settings() {
                                    Ok(settings) => {
                                        let mut fresh = AgentOptions::default();
                                        apply_account_preferences(&settings["data"], &mut fresh);
                                        if runtime.web {
                                            fresh.needs_web = true;
                                        }
                                        agent_options = fresh;
                                    }
                                    Err(error) => {
                                        surface.error(out,&format!("Could not load defaults; current conversation retained: {error}"))?;
                                        continue;
                                    }
                                }
                                reset_active_conversation(
                                    &mut chat,
                                    &mut state,
                                    &mut receiver,
                                    &mut child_tracker,
                                    &mut child_state,
                                    &mut watched_child,
                                    &mut parent_done_pending,
                                    &mut finish_pending,
                                    &mut controls,
                                    &mut active_remote_turn,
                                    &mut started,
                                    &mut local_attachments,
                                    &mut surface,
                                    out,
                                    "\nStarted a new conversation.\n",
                                )?;
                            }
                            SlashAction::Resume(target) => {
                                let switched = switch_to_conversation(
                                    target,
                                    api.clone(),
                                    runtime.web,
                                    &mut remote,
                                    remote_publisher.clone(),
                                    &mut chat,
                                    &mut state,
                                    &mut receiver,
                                    &mut active_remote_turn,
                                    telemetry.clone(),
                                    &mut started,
                                    &mut parent_pump,
                                    &mut child_tracker,
                                    &mut child_state,
                                    &mut watched_child,
                                    &mut parent_done_pending,
                                    &mut finish_pending,
                                    &mut controls,
                                    &mut agent_options,
                                    &mut cleaner,
                                    &mut assistant_started,
                                    &mut surface,
                                    out,
                                )?;
                                if switched {
                                    local_attachments.clear();
                                    pending_context_files = None;
                                    context_uploaded = context.text.is_empty();
                                }
                                if let Some(publisher) = remote_publisher.as_ref() {
                                    let message = if switched {
                                        "Conversation resumed on CLI."
                                    } else {
                                        "Conversation could not be resumed; the current selection was kept."
                                    };
                                    publisher.publish(
                                        RemoteEventKind::Progress,
                                        command_result_payload(
                                            &prompt,
                                            if switched { "completed" } else { "failed" },
                                            message,
                                        ),
                                    );
                                }
                            }
                            SlashAction::ShowLogs => {
                                expanded = true;
                                surface.latest_work(true);
                                surface.open_inspect_view(out)?;
                            }
                            SlashAction::Update(_) => unreachable!("remote /update is blocked"),
                            SlashAction::Continue => {}
                        }
                    }
                    slash::InputIntent::UnknownCommand | slash::InputIntent::Prompt => {
                        let message = "Unknown command. Try /help.";
                        surface.error(out, message)?;
                        if let Some(publisher) = remote_publisher.as_ref() {
                            publisher.publish(
                                RemoteEventKind::Progress,
                                command_result_payload(&prompt, "unsupported", message),
                            );
                        }
                    }
                }
                dirty = true;
                continue;
            }
            let command_observations = state.command_observations.clone();
            let mut human_messages = state.human_messages.clone();
            human_messages.push(prompt.text.clone());
            let process_registry = state.process_registry.clone();
            state = ChatState {
                human_messages,
                command_observations,
                command_assessor: Some(command_assessor.clone()),
                command_safety_first_party: super::safety::first_party_allowed(),
                chat_id: chat.clone(),
                process_registry,
                ..Default::default()
            };
            completion_rendered = false;
            active_remote_turn = remote_publisher
                .as_ref()
                .map(|_| RemoteTurnContext::new(None, Some(prompt.command_id)));
            cleaner = TerminalText::default();
            started = Some(Instant::now());
            let prepared_context = match prepare_workspace_context_for_turn(api.as_ref()) {
                Ok(context) => context,
                Err(error) => {
                    surface.error(out, &format!("Phone prompt was not sent: project context could not be prepared: {error}"))?;
                    remote_commands.prompts.push_front(prompt);
                    started = None;
                    // No chat POST was sent. Back off preflight retries instead
                    // of spinning/re-uploading on every paint.
                    remote_commands.retry_at = Instant::now() + Duration::from_secs(15);
                    continue;
                }
            };
            surface.work_turn(&prompt.text);
            surface.begin_input_turn(out, prompt.source)?;
            surface.user_prompt_text(out, &prompt.text)?;
            for file_id in &prompt.file_ids {
                let metadata = prompt.attachments.iter().find(|f| &f.file_id == file_id);
                show_attachment(&mut surface, out, file_id, metadata)?;
            }
            state.workspace_root = Some(prepared_context.root.clone());
            state.workspace_instructions = prepared_context.instructions.clone();
            state.workspace_context_file_id = prepared_context.file_id.clone();
            state.workspace_context_required = true;
            state.workspace_context_known = true;
            receiver = Some(begin_agent_turn(
                api.clone(),
                chat.clone(),
                AgentInput {
                    options: AgentOptions {
                        permissions_mode: Some(mode.env_mode()),
                        ..agent_options.clone()
                    },
                    text: prompt.text,
                    file_ids: prompt.file_ids,
                    workspace_context_file_id: prepared_context.file_id,
                },
                remote_publisher.clone(),
                active_remote_turn.clone(),
                telemetry.clone(),
            ));
            parent_pump = ParentEventPump::default();
            dirty = true;
        }
        if dirty
            || receiver.is_some()
            || recording.is_some()
            || voice_job.is_some()
            || background_tasks.active() > 0
        {
            if let Some(pending) = state.pending_decision.as_ref() {
                surface.set_awaiting_decision(pending);
            } else {
                surface.set_awaiting_approval(
                    awaiting_action_approval(&state)
                        || child_state.as_ref().is_some_and(awaiting_action_approval),
                );
            }
            command_selection.update(&editor.text);
            let command_suggestions = slash::suggestions(&editor.text);
            let visible_suggestions =
                command_selection.visible(&command_suggestions, usize::from(height));
            surface.set_link(remote.as_ref().map(|r| {
                r.listener_online.load(Ordering::Relaxed)
                    && !r.publisher.failed.load(Ordering::Relaxed)
            }));
            surface.set_permission_mode(mode);
            surface.set_runtime_metadata_full(
                agent_options.model_id.as_deref().unwrap_or("default model"),
                agent_options.effort.as_deref().unwrap_or("default effort"),
                state.context_usage,
                agent_options.needs_web,
                agent_options
                    .use_memory
                    .then(|| agent_options.memory_scope.as_deref())
                    .flatten(),
                child_state.is_some() || state.child_id.is_some(),
            );
            let background_status = background_tasks.indicator();
            let awaiting_modal = receiver.is_some()
                && (state.pending_decision.is_some()
                    || state.pending_delegation.is_some()
                    || state.pending_action.is_some()
                    || child_state.as_ref().is_some_and(|child| child.pending_action.is_some()));
            surface.paint_with_commands(
                out,
                &state,
                expanded,
                started.map(|t| t.elapsed()),
                if !awaiting_modal && !controls.stop_requested {
                    Some(&editor)
                } else {
                    None
                },
                voice_status.as_deref().or(background_status.as_deref()),
                visible_suggestions,
                command_selection.selected(visible_suggestions.len()),
                slash::valid_token(&editor.text),
                thinking_visible,
            )?;
            dirty = false;
        }
        if exit_after_voice && voice_job.is_none() {
            surface.clear(out)?;
            return surface.text(out, "\n");
        }
        let poll_timeout = if recording.is_some() || voice_job.is_some() {
            Duration::from_millis(100)
        } else if receiver.is_some() || background_tasks.active() > 0 {
            if started.is_some_and(|t| t.elapsed() < Duration::from_secs(10)) {
                Duration::from_millis(125)
            } else {
                Duration::from_millis(1000)
            }
        } else {
            Duration::from_millis(500)
        };
        if !event::poll(poll_timeout)? {
            continue;
        }
        dirty = true;
        match event::read()? {
            Event::Resize(w, h) => {
                let (width, new_height) = crossterm::terminal::size().unwrap_or((w, h));
                surface.sync_size(out, width, new_height)?;
                height = new_height;
            }
            Event::Paste(text)
                if !(receiver.is_some()
                    && (state.pending_decision.is_some()
                        || state.pending_delegation.is_some()
                        || state.pending_action.is_some()
                        || child_state
                            .as_ref()
                            .is_some_and(|child| child.pending_action.is_some()))) =>
            {
                surface.close_stats();
                let inserted = paste_store.add(&text);
                if inserted != text {
                    surface.work(&format!("  {inserted}\n{text}"));
                }
                editor.insert(&inserted);
            }
            Event::Key(key)
                if !cfg!(target_os = "android")
                    && key.kind == KeyEventKind::Release
                    && reports_key_releases
                    && key.code == KeyCode::Char(' ') =>
            {
                if let Some(recorder) = release_recording(&mut recording) {
                    match transcribe_in_background(recorder) {
                        Ok(job) => {
                            voice_job = Some(job);
                            voice_status = Some("Transcribing locally...".into());
                        }
                        Err(error) => voice_status = Some(error.to_string()),
                    }
                } else if pending_space.take().is_some() {
                    editor.insert(" ");
                }
            }
            Event::Key(key)
                if !cfg!(target_os = "android")
                    && key.kind != KeyEventKind::Release
                    && receiver.is_none()
                    && voice_job.is_none()
                    && key.code == KeyCode::Char(' ') =>
            {
                let now = Instant::now();
                match handle_space_repeat(
                    &mut recording,
                    &mut pending_space,
                    &mut last_repeat,
                    now,
                    reports_key_releases,
                    crate::dal::local::voice::Recorder::start,
                ) {
                    Ok(_) => {}
                    Err(error) => voice_status = Some(error.to_string()),
                }
            }
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                flush_pending_space(
                    &mut pending_space,
                    &mut editor,
                    Instant::now(),
                    reports_key_releases,
                );
                let control = key.modifiers.contains(KeyModifiers::CONTROL);
                if remote_connect_offer && editor.text != "/rc on" {
                    remote_connect_offer = false;
                }
                if remote_connect_offer && key.code == KeyCode::Esc {
                    editor.take();
                    command_selection.dismiss();
                    remote_connect_offer = false;
                    continue;
                }
                if surface.stats_open() {
                    match key.code {
                        KeyCode::PageUp | KeyCode::Up => {
                            surface.stats_page(false);
                            continue;
                        }
                        KeyCode::PageDown | KeyCode::Down => {
                            surface.stats_page(true);
                            continue;
                        }
                        KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => {
                            surface.close_stats();
                            continue;
                        }
                        _ => surface.close_stats(),
                    }
                }
                if expanded && control && matches!(key.code, KeyCode::Char('l' | 'L')) {
                    if !saved_work_loading {
                        if let (Some(id), Some(before)) =
                            (chat.clone(), earlier_work_before.clone())
                        {
                            saved_work = Some(begin_saved_work_page(api.clone(), id, Some(before)));
                            saved_work_loading = true;
                        } else {
                            surface.work("All saved input turns have been read.");
                        }
                    }
                    continue;
                }
                if expanded && matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) {
                    surface.scroll_details(if key.code == KeyCode::PageUp { 1 } else { -1 });
                    continue;
                }
                if expanded && key.code == KeyCode::Esc && recording.is_none() && voice_job.is_none() {
                    expanded = false;
                    surface.close_inspect_view(out)?;
                    dirty = true;
                    continue;
                }
                if control && matches!(key.code, KeyCode::Char('o' | 'O')) {
                    expanded = !expanded;
                    if expanded {
                        surface.latest_work(false);
                        surface.open_inspect_view(out)?;
                    } else {
                        surface.close_inspect_view(out)?;
                    }
                    #[cfg(test)]
                    tests::DETAIL_STATES.lock().unwrap().push(expanded);
                    dirty = true;
                    continue;
                }
                if control && matches!(key.code, KeyCode::Char('t' | 'T')) {
                    thinking_visible = !expanded || !thinking_visible;
                    expanded = true;
                    surface.latest_work(false);
                    surface.open_inspect_view(out)?;
                    dirty = true;
                    continue;
                }
                if recording.is_some() {
                    if key.code == KeyCode::Esc {
                        cancel_voice_capture(&mut recording);
                        last_repeat = None;
                        voice_status = Some("Recording cancelled.".into());
                    }
                    continue;
                }
                if let Some(job) = voice_job.as_ref() {
                    handle_voice_job_key(
                        job,
                        key.code,
                        key.modifiers,
                        &mut exit_after_voice,
                        &mut voice_status,
                    );
                    continue;
                }
                if control && matches!(key.code, KeyCode::Char('c' | 'C')) {
                    if receiver.is_some() {
                        if let (Some(chat), Some(output)) =
                            (state.chat_id.as_deref(), state.output_id.as_deref())
                        {
                            if !controls.stop_requested {
                                action_worker.cancel();
                                api.cancel(chat, output).map_err(failure)?;
                                controls.stop_requested = true;
                                surface.text(out, "\nCancellation requested.\n")?;
                            }
                        } else {
                            surface.text(out, "\nDisconnected. The remote output continues.\n")?;
                            return Ok(());
                        }
                    } else {
                        editor.take();
                    }
                    continue;
                }
                if controls.stop_requested && receiver.is_some() {
                    continue;
                }
                // Approvals use one choice list: arrows and Enter, digits, Y/N,
                // and a typed instruction for "No, and tell Cortex" (1.7).
                // A decision uses the same list with its own options (1.8).
                let choice_outcome = if receiver.is_some()
                    && (state.pending_decision.is_some()
                        || state.pending_delegation.is_some()
                        || state.pending_action.is_some()
                        || child_state
                            .as_ref()
                            .is_some_and(|child| child.pending_action.is_some()))
                {
                    if control || key.modifiers.contains(KeyModifiers::ALT) {
                        continue;
                    }
                    if state
                        .pending_action
                        .as_ref()
                        .and_then(|a| a.assessment.as_ref())
                        .is_some_and(|g| g.pending())
                        || child_state
                            .as_ref()
                            .and_then(|s| s.pending_action.as_ref())
                            .and_then(|a| a.assessment.as_ref())
                            .is_some_and(|g| g.pending())
                    {
                        continue;
                    }
                    match surface.approval_key(key) {
                        None => continue,
                        outcome => outcome,
                    }
                } else {
                    None
                };
                if let Some(outcome) = choice_outcome.as_ref()
                    && state.pending_decision.is_some()
                {
                    let pending = state.pending_decision.take().expect("decision pending");
                    let summary = answer_decision(api.as_ref(), &mut state, &pending, outcome)
                        .map_err(failure)?;
                    surface.set_awaiting_approval(false);
                    surface.text(out, &format!("\n{summary}\n"))?;
                    dirty = true;
                    continue;
                }
                let approval_answer = choice_outcome.map(|outcome| match outcome {
                    ChoiceOutcome::Chosen(index) => (index == 0, None),
                    ChoiceOutcome::Typed(text) => (false, Some(text)),
                });
                if let Some((approved, note)) = approval_answer.as_ref()
                    && state.pending_delegation.is_some()
                {
                    let request = state.pending_delegation.take().expect("delegation pending");
                    if *approved {
                        state.tool_request = Some(request);
                        let session = action_session_for(
                            remote.as_ref(),
                            &mut local_actions,
                            state.tool_request.as_ref(),
                            mode,
                        )
                        .map_err(failure)?;
                        submit_tool_call(
                            api.as_ref(),
                            &mut state,
                            session.as_deref(),
                            true,
                            mode,
                            true,
                        )
                        .map_err(failure)?;
                        surface.text(out, "\nChild task approved and registered.\n")?;
                    } else {
                        let typed;
                        let result = match note {
                            Some(note) => {
                                typed = format!(
                                    "Not executed: child delegation was denied. The user said what to do instead: {note}"
                                );
                                typed.as_str()
                            }
                            None => "Not executed: child delegation was denied.",
                        };
                        api.submit_tool_result(
                            state
                                .chat_id
                                .as_deref()
                                .ok_or_else(|| failure(ChatFailure::InvalidResponse))?,
                            state
                                .output_id
                                .as_deref()
                                .ok_or_else(|| failure(ChatFailure::InvalidResponse))?,
                            &ToolResult {
                                call_id: request.call_id.clone(),
                                name: request.name,
                                output: result.into(),
                            },
                        )
                        .map_err(failure)?;
                        let summary =
                            record_cli_operation(&mut state, &request, result, Duration::ZERO);
                        surface.text(out, &format!("\n{summary}\n"))?;
                    }
                    continue;
                }
                if let Some((approved, note)) = approval_answer {
                    let session = remote
                        .as_ref()
                        .map(|remote| remote.session_id.as_str())
                        .or(local_actions.session_id.as_deref());
                    let Some(session) = session else {
                        surface.error(out, "Approval session unavailable; action not executed.")?;
                        if let Some(child) = child_state.as_mut()
                            && child.pending_action.is_some()
                        {
                            child.pending_action = None;
                        } else {
                            state.pending_action = None;
                        }
                        continue;
                    };
                    let target = if state.pending_action.is_some() {
                        &mut state
                    } else {
                        child_state.as_mut().expect("child action is pending")
                    };
                    match answer_pending_action(
                        api.as_ref(),
                        target,
                        session,
                        approved,
                        note.as_deref(),
                        &mut action_worker,
                    ) {
                        Ok(()) => surface.text(
                            out,
                            if approved {
                                "\n  Approval accepted; action is running.\n"
                            } else if note.is_some() {
                                "\n  Action rejected; your instruction goes to Cortex.\n"
                            } else {
                                "\n  Action denied; returning its result to Cortex.\n"
                            },
                        )?,
                        Err(error) => {
                            surface.error(
                                out,
                                &format!(
                                    "{}: {error}",
                                    if state.pending_action.as_ref().is_some_and(|action| action.completed_result.is_some()) {
                                        "Action result delivery is pending; the action will not run again"
                                    } else {
                                        "Approval or claim was not confirmed; this client will not retry execution automatically"
                                    }
                                ),
                            )?
                        }
                    }
                    continue;
                }
                if receiver.is_some() {
                    if (control && matches!(key.code, KeyCode::Char('p' | 'P')))
                        || (key.code == KeyCode::Esc && editor.text.is_empty())
                    {
                        if controls.paused && key.code == KeyCode::Esc {
                            if let (Some(chat), Some(output)) =
                                (state.chat_id.as_deref(), state.output_id.as_deref())
                            {
                                action_worker.cancel();
                                api.cancel(chat, output).map_err(failure)?;
                                controls.stop_requested = true;
                                controls.paused = false;
                                surface.set_execution_paused(false);
                                surface.text(out, "\nCancellation requested.\n")?;
                            }
                        } else if !controls.paused {
                            if let (Some(chat), Some(output)) =
                                (state.chat_id.as_deref(), state.output_id.as_deref())
                            {
                                match api.patch_execution(chat, output, true) {
                                    Ok(()) => {
                                        controls.paused = true;
                                        surface.set_execution_paused(true);
                                    }
                                    Err(err) => {
                                        surface.error(out, &format!("Could not pause turn: {err}"))?;
                                    }
                                }
                            }
                        }
                        continue;
                    }
                    if controls.paused
                        && editor.text.is_empty()
                        && !control
                        && !key.modifiers.contains(KeyModifiers::ALT)
                        && matches!(key.code, KeyCode::Char('r' | 'R'))
                    {
                        if let (Some(chat), Some(output)) =
                            (state.chat_id.as_deref(), state.output_id.as_deref())
                        {
                            match api.patch_execution(chat, output, false) {
                                Ok(()) => {
                                    controls.paused = false;
                                    surface.set_execution_paused(false);
                                }
                                Err(err) => {
                                    surface.error(out, &format!("Could not resume turn: {err}"))?;
                                }
                            }
                        }
                        continue;
                    }
                    match key.code {
                        KeyCode::Char('j' | 'J') if control => editor.insert("\n"),
                        KeyCode::Enter
                            if key.modifiers.contains(KeyModifiers::ALT)
                                || (reports_key_releases
                                    && key.modifiers.contains(KeyModifiers::SHIFT)) =>
                        {
                            editor.insert("\n");
                        }
                        KeyCode::Enter => {
                            let raw = editor.text.clone();
                            match parse_active_steer_input(&raw) {
                                Ok(None) => {}
                                Err(msg) => surface.error(out, msg)?,
                                Ok(Some((steer_text, steer_mode))) => {
                                    editor.take();
                                    let (_display, expanded_steer) = paste_store.expand(&steer_text);
                                    surface.begin_user_turn(out)?;
                                    surface.user_prompt_text(
                                        out,
                                        &format!("[Steer] {expanded_steer}"),
                                    )?;
                                    if let (Some(chat), Some(output)) =
                                        (state.chat_id.as_deref(), state.output_id.as_deref())
                                    {
                                        send_steer_and_resume_if_paused(
                                            api.as_ref(),
                                            chat,
                                            output,
                                            &expanded_steer,
                                            steer_mode,
                                            &mut controls,
                                            &mut surface,
                                            out,
                                        )?;
                                    } else {
                                        surface.push_steer(expanded_steer.clone());
                                        pending_steers.push_back((expanded_steer, steer_mode));
                                    }
                                }
                            }
                        }
                        KeyCode::Char(c)
                            if !control && !key.modifiers.contains(KeyModifiers::ALT) =>
                        {
                            editor.insert(&c.to_string());
                        }
                        KeyCode::Backspace => editor.backspace(),
                        KeyCode::Delete => editor.delete(),
                        KeyCode::Left => editor.left(),
                        KeyCode::Right => editor.right(),
                        KeyCode::Up => {
                            editor.up(surface.editor_wrap_width());
                        }
                        KeyCode::Down => {
                            editor.down(surface.editor_wrap_width());
                        }
                        KeyCode::Home => editor.home(),
                        KeyCode::End => editor.end(),
                        _ => {}
                    }
                    continue;
                }
                match key.code {
                    KeyCode::Char('d' | 'D') if control && editor.text.is_empty() => {
                        surface.close_inspect_view(out)?;
                        surface.clear(out)?;
                        if let Some(remote) = remote.as_ref() {
                            remote.publisher.flush();
                        }
                        return surface.text(out, "\n");
                    }
                    KeyCode::Char('j' | 'J') if control => editor.insert("\n"),
                    KeyCode::Enter
                        if key.modifiers.contains(KeyModifiers::ALT)
                            || (reports_key_releases
                                && key.modifiers.contains(KeyModifiers::SHIFT)) =>
                    {
                        editor.insert("\n");
                    }
                    KeyCode::Enter => {
                        let text = if editor.text.trim().is_empty() {
                            if local_attachments.is_empty() {
                                continue;
                            }
                            "Describe the attached files.".to_owned()
                        } else {
                            editor.text.clone()
                        };
                        let suggestions = slash::suggestions(&text);
                        let visible = command_selection.visible(&suggestions, usize::from(height));
                        match slash::enter_intent(
                            &text,
                            visible,
                            command_selection.selected(visible.len()),
                        ) {
                            slash::InputIntent::Command(SlashCommand::Attach(path)) => {
                                if path.is_empty() {
                                    surface.text(
                                        out,
                                        "\nUse /attach <file path>, then send your prompt.\n",
                                    )?;
                                } else if local_attachments.len()
                                    >= super::attachments::MAX_ATTACHMENTS
                                {
                                    surface.error(
                                        out,
                                        &format!(
                                            "At most {} attachments can be queued per prompt.",
                                            super::attachments::MAX_ATTACHMENTS
                                        ),
                                    )?;
                                } else {
                                    let path = super::attachments::selected_path(&path);
                                    match super::attachments::upload(api.as_ref(), &path) {
                                        Ok(file) => {
                                            surface.text(
                                                out,
                                                &format!(
                                                    "\nAttached {} to the next local prompt.\n",
                                                    terminal::visible_literal(
                                                        file.name
                                                            .as_deref()
                                                            .unwrap_or(&file.file_id)
                                                    )
                                                ),
                                            )?;
                                            local_attachments.push(file);
                                        }
                                        Err(error) => {
                                            surface.error(out, &error)?;
                                            continue;
                                        }
                                    }
                                }
                                editor.take();
                                command_selection.update(&editor.text);
                                dirty = true;
                                continue;
                            }
                            slash::InputIntent::Command(command) => {
                                editor.take();
                                command_selection.update(&editor.text);
                                if matches!(&command, SlashCommand::RemoteStatus)
                                    && remote.is_none()
                                {
                                    surface.text(out,"\nPhone control is off. Press Enter to connect with /rc on, or Esc to keep it off.\n")?;
                                    editor.insert("/rc on");
                                    remote_connect_offer = true;
                                    command_selection.update(&editor.text);
                                    dirty = true;
                                    continue;
                                }
                                if matches!(&command, SlashCommand::Tasks(_)) {
                                    let message = background_tasks.command(
                                        api.clone(),
                                        &text,
                                        &agent_options,
                                    );
                                    surface.text(
                                        out,
                                        &format!(
                                            "\n{}\n",
                                            crate::core::terminal_text::tool_display(&message)
                                        ),
                                    )?;
                                    dirty = true;
                                    continue;
                                }
                                if matches!(&command, SlashCommand::Resume(_))
                                    && (state.pending_action.is_some()
                                        || state.pending_delegation.is_some()
                                        || child_state.as_ref().is_some_and(|child| {
                                            child.pending_action.is_some()
                                                || child.pending_delegation.is_some()
                                        })
                                        || child_tracker
                                            .as_ref()
                                            .is_some_and(|tracker| !tracker.terminal)
                                        || action_worker.thread.is_some()
                                        || action_worker.result.is_some()
                                        || !remote_commands.prompts.is_empty()
                                        || !remote_commands.pending.is_empty())
                                {
                                    surface.error(
                                        out,
                                        "Finish the active turn, approval, and queued phone requests before switching conversations.",
                                    )?;
                                    continue;
                                }
                                if expanded && !matches!(&command, SlashCommand::Logs) {
                                    expanded = false;
                                    surface.close_inspect_view(out)?;
                                }
                                let action = execute_slash(
                                    command,
                                    &text,
                                    false,
                                    None,
                                    remote_api.as_ref(),
                                    Some(api.as_ref()),
                                    &mut remote,
                                    &mut remote_publisher,
                                    &mut thinking_visible,
                                    &mut agent_options,
                                    mode,
                                    chat.as_deref(),
                                    &mut resume_choices,
                                    &mut surface,
                                    out,
                                )?;
                                match action {
                                    SlashAction::Quit => {
                                        surface.close_inspect_view(out)?;
                                        let stopped_pids = state.process_registry.shutdown_all();
                                        surface.clear(out)?;
                                        if !stopped_pids.is_empty() {
                                            let list = stopped_pids
                                                .iter()
                                                .map(u32::to_string)
                                                .collect::<Vec<_>>()
                                                .join(", ");
                                            surface.text(
                                                out,
                                                &format!("\nStopped managed background process(es): {list}.\n"),
                                            )?;
                                        }
                                        return surface.text(out, "\n");
                                    }
                                    SlashAction::NewChat => {
                                        match api.account_settings() {
                                            Ok(settings) => {
                                                let mut fresh = AgentOptions::default();
                                                apply_account_preferences(
                                                    &settings["data"],
                                                    &mut fresh,
                                                );
                                                if runtime.web {
                                                    fresh.needs_web = true;
                                                }
                                                agent_options = fresh;
                                            }
                                            Err(error) => {
                                                surface.error(out,&format!("Could not load defaults; current conversation retained: {error}"))?;
                                                continue;
                                            }
                                        }
                                        reset_active_conversation(
                                            &mut chat,
                                            &mut state,
                                            &mut receiver,
                                            &mut child_tracker,
                                            &mut child_state,
                                            &mut watched_child,
                                            &mut parent_done_pending,
                                            &mut finish_pending,
                                            &mut controls,
                                            &mut active_remote_turn,
                                            &mut started,
                                            &mut local_attachments,
                                            &mut surface,
                                            out,
                                            "\nStarted a new conversation.\n",
                                        )?;
                                        paste_store.clear();
                                    }
                                    SlashAction::Resume(target) => {
                                        resume_choices.clear();
                                        local_attachments.clear();
                                        paste_store.clear();
                                        pending_context_files = None;
                                        context_uploaded = context.text.is_empty();
                                        switch_to_conversation(
                                            target,
                                            api.clone(),
                                            runtime.web,
                                            &mut remote,
                                            remote_publisher.clone(),
                                            &mut chat,
                                            &mut state,
                                            &mut receiver,
                                            &mut active_remote_turn,
                                            telemetry.clone(),
                                            &mut started,
                                            &mut parent_pump,
                                            &mut child_tracker,
                                            &mut child_state,
                                            &mut watched_child,
                                            &mut parent_done_pending,
                                            &mut finish_pending,
                                            &mut controls,
                                            &mut agent_options,
                                            &mut cleaner,
                                            &mut assistant_started,
                                            &mut surface,
                                            out,
                                        )?;
                                    }
                                    SlashAction::ShowLogs => {
                                        expanded = true;
                                        surface.latest_work(true);
                                        surface.open_inspect_view(out)?;
                                    }
                                    SlashAction::Update(release) => {
                                        surface.clear(out)?;
                                        drop(_raw);
                                        drop(remote);
                                        return super::update::install_and_relaunch(&release, out);
                                    }
                                    SlashAction::Continue => {}
                                }
                                dirty = true;
                                continue;
                            }
                            slash::InputIntent::UnknownCommand => {
                                surface.error(out, "Unknown command. Try /help.")?;
                                continue;
                            }
                            slash::InputIntent::Prompt => {}
                        }
                        let mut file_ids = if let Some(files) = pending_context_files.as_ref() {
                            files.clone()
                        } else {
                            match selected_context_files_for_submission(
                                api.as_ref(),
                                &context,
                                &text,
                                &mut context_uploaded,
                            ) {
                                Ok(files) => {
                                    pending_context_files = Some(files.clone());
                                    files
                                }
                                Err(error) => {
                                    surface.error(out, &error.to_string())?;
                                    continue;
                                }
                            }
                        };
                        active_remote_turn = remote_publisher
                            .as_ref()
                            .map(|_| RemoteTurnContext::new(None, None));
                        let prepared_context = match prepare_workspace_context_for_turn(
                            api.as_ref(),
                        ) {
                            Ok(context) => context,
                            Err(error) => {
                                surface.error(out, &format!("Project instructions could not be prepared; no chat request was sent: {error}"))?;
                                continue;
                            }
                        };
                        editor.take();
                        let (display_text, text) = paste_store.expand(&text);
                        pending_context_files = None;
                        surface.work_turn(&display_text);
                        surface.begin_user_turn(out)?;
                        surface.user_prompt_text(out, &display_text)?;
                        for file in local_attachments.drain(..) {
                            show_attachment(&mut surface, out, &file.file_id, Some(&file))?;
                            file_ids.push(file.file_id);
                        }
                        assistant_started = false;
                        let command_observations = state.command_observations.clone();
                        let mut human_messages = state.human_messages.clone();
                        human_messages.push(text.clone());
                        let process_registry = state.process_registry.clone();
                        state = ChatState {
                            human_messages,
                            command_observations,
                            command_assessor: Some(command_assessor.clone()),
                            command_safety_first_party: super::safety::first_party_allowed(),
                            chat_id: chat.clone(),
                            workspace_root: Some(prepared_context.root.clone()),
                            workspace_instructions: prepared_context.instructions.clone(),
                            workspace_context_file_id: prepared_context.file_id.clone(),
                            workspace_context_required: true,
                            workspace_context_known: true,
                            process_registry,
                            ..Default::default()
                        };
                        completion_rendered = false;
                        cleaner = TerminalText::default();
                        started = Some(Instant::now());
                        receiver = Some(begin_agent_turn(
                            api.clone(),
                            chat.clone(),
                            AgentInput {
                                // Typed prompts can ask for decisions unless
                                // permissions are skipped (Cortex 1.8). Phone
                                // prompts cannot answer one, so they never do.
                                options: AgentOptions {
                                    decisions: mode != ExecutionMode::Full,
                                    permissions_mode: Some(mode.env_mode()),
                                    ..agent_options.clone()
                                },
                                text,
                                file_ids,
                                workspace_context_file_id: prepared_context.file_id,
                            },
                            remote_publisher.clone(),
                            active_remote_turn.clone(),
                            telemetry.clone(),
                        ));
                        parent_pump = ParentEventPump::default();
                    }
                    KeyCode::Char(c) if !control && !key.modifiers.contains(KeyModifiers::ALT) => {
                        editor.insert(&c.to_string())
                    }
                    KeyCode::Tab => {
                        let suggestions = slash::suggestions(&editor.text);
                        if let Some(suggestion) =
                            suggestions.get(command_selection.selected(suggestions.len()))
                        {
                            editor.text = slash::complete(suggestion);
                            editor.cursor = editor.text.len();
                            command_selection.update(&editor.text);
                        } else {
                            editor.insert("\t");
                        }
                    }
                    KeyCode::Backspace => editor.backspace(),
                    KeyCode::Delete => editor.delete(),
                    KeyCode::Left => editor.left(),
                    KeyCode::Right => editor.right(),
                    KeyCode::Up if !slash::suggestions(&editor.text).is_empty() => {
                        command_selection.move_by(-1, slash::suggestions(&editor.text).len());
                    }
                    KeyCode::Down if !slash::suggestions(&editor.text).is_empty() => {
                        command_selection.move_by(1, slash::suggestions(&editor.text).len());
                    }
                    KeyCode::Up => {
                        editor.up(surface.editor_wrap_width());
                    }
                    KeyCode::Down => {
                        editor.down(surface.editor_wrap_width());
                    }
                    KeyCode::Esc if editor.text.starts_with('/') => {
                        command_selection.dismiss();
                    }
                    KeyCode::Home => editor.home(),
                    KeyCode::End => editor.end(),
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

/// The `PATCH /me/settings` body for `/settings <field> <value>`. The parser
/// accepts only valid values, so every field maps to its account default key.
fn account_default_patch(field: &str, value: &str) -> Value {
    match (field, value) {
        ("effort", v) => json!({ "effort": v }),
        ("memory", v) => json!({ "memory_scope": v }),
        ("web", "off") => json!({ "needs_web": false }),
        ("web", v) => json!({ "needs_web": true, "web_mode": v }),
        (_, v) => json!({ "thinking": v == "on" }),
    }
}

/// The tool result for a request whose path check failed before it ran. It
/// names the path and says that nothing ran, so the model never reads it as a
/// fact about other files (Cortex 1.6).
fn path_check_observation(
    request: &crate::domain::models::tools::ToolRequest,
    root: &std::path::Path,
    error: &std::io::Error,
) -> String {
    let field = |key: &str| request.arguments[key].as_str().unwrap_or("").to_owned();
    let (what, path) = match request.name {
        ToolName::RunCommand => ("working directory", field("cwd")),
        ToolName::GrepSearch => (
            "search path list",
            request.arguments["paths"]
                .as_array()
                .map(|paths| {
                    paths
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default(),
        ),
        _ => ("path", field("path")),
    };
    let state = match error.kind() {
        std::io::ErrorKind::NotFound if request.name == ToolName::GrepSearch => {
            "contains a path that does not exist on this computer"
        }
        std::io::ErrorKind::NotFound => "does not exist on this computer",
        std::io::ErrorKind::PermissionDenied => "cannot be opened: permission denied",
        std::io::ErrorKind::InvalidInput => "is missing or not valid",
        _ => "could not be checked",
    };
    let consequence = if request.name == ToolName::RunCommand {
        " The command did not run, so this result gives no information about the paths in its arguments."
    } else {
        " Nothing ran."
    };
    format!(
        "Not executed: the {what} \"{path}\" {state}.{consequence} The current working directory is {}.",
        root.display()
    )
}

fn current_settings_text(
    options: &AgentOptions,
    mode: ExecutionMode,
    remote: bool,
    auto_update: bool,
) -> String {
    let on = |value| if value { "on" } else { "off" };
    let memory = if options.use_memory {
        options.memory_scope.as_deref().unwrap_or("local")
    } else {
        "off"
    };
    let mut text = format!(
        "Current chat:\n  Model: {}\n  Effort: {} · Permissions: {}\n  Web: {} · Memory: {} · Thinking: {}\n  Auto-update: {} · Phone control: {}",
        options.model_id.as_deref().unwrap_or("server default"),
        options.effort.as_deref().unwrap_or("account default"),
        mode.label(),
        if options.needs_web {
            options.web_mode.as_str()
        } else {
            "off"
        },
        memory,
        on(options.thinking),
        on(auto_update),
        on(remote)
    );
    if options.use_memory {
        text.push_str(&format!(
            "\n  Topic: {}",
            options
                .memory_topic
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("default")
        ));
    }
    text
}

/// Account defaults use the existing response, with unknown older fields
/// explicitly inherited. This readout never changes settings or permissions.
fn account_defaults_text(d: &Value) -> String {
    let on = |key: &str| {
        d[key]
            .as_bool()
            .map_or("server default", |value| if value { "on" } else { "off" })
    };
    let web = match d["needs_web"].as_bool() {
        Some(false) => "off",
        Some(true) => d["web_mode"].as_str().unwrap_or("fast"),
        None => "server default",
    };
    format!(
        "New chat defaults:\n  Model: {}\n  Effort: {} · Web: {}\n  Memory: {} · Thinking: {}\n  Auto-update: {}\n\nChange model: /connect\nChange defaults: /settings <field> <value>",
        d["model_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("server default"),
        d["effort"].as_str().unwrap_or("server default"),
        web,
        d["memory_scope"].as_str().unwrap_or("server default"),
        on("thinking"),
        on("cli_auto_update")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restored_history_preserves_verified_origins_and_uses_neutral_legacy_labels() {
        let page: ChatPage = serde_json::from_value(json!({
            "chat":{"session_id":"s","app_id":"cortex","title":"Origins","updated_at":"t"},
            "inputs":[{"input_id":"p","text":"phone text"},{"input_id":"w","text":"web text"},{"input_id":"l","text":"legacy text"}],
            "input_origins":{"p":"phone","w":"web","l":"untrusted unknown"},"outputs":[]
        })).unwrap();
        let mut out = Vec::new();
        render_history(&page, &mut Surface::new(80, 24, false), &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("Phone"));
        assert!(text.contains("Web"));
        assert!(text.contains("Input"));
        assert!(!text.contains("untrusted unknown"));
        assert!(text.find("Phone").unwrap() < text.find("phone text").unwrap());
        assert!(text.find("Web").unwrap() < text.find("web text").unwrap());
        assert!(text.find("Input").unwrap() < text.find("legacy text").unwrap());
    }

    #[test]
    fn restored_failed_and_cancelled_answers_keep_their_incomplete_status() {
        for (status, error, expected) in [
            ("failed", Some(1076), "provider reached its output limit"),
            ("cancelled", None, "Saved response cancelled"),
        ] {
            let page:ChatPage=serde_json::from_value(json!({"chat":{"session_id":"s","app_id":"cortex","title":"Partial","updated_at":"t"},"inputs":[{"input_id":"i","text":"Fixture question"}],"outputs":[{"output_id":"o","input_id":"i","status":status,"text":"Partial fixture answer","run":{"total_ms":1,"error_number":error}}]})).unwrap();
            let mut out = Vec::new();
            render_history(&page, &mut Surface::new(100, 24, false), &mut out).unwrap();
            let text = String::from_utf8(out).unwrap();
            assert!(text.contains("Partial fixture answer"));
            assert!(text.contains(expected), "{text}");
        }
    }

    #[test]
    fn context_reduction_is_visible_by_default_once_per_accepted_event() {
        let event = StreamEvent {
            id: Some(1),
            name: "step".into(),
            message: "Some earlier context did not fit".into(),
            data: json!({"step":"context.reduced","params":{"history_total_known":true,"history_total":25,"history_fetched":4,"history_included":4,"history_summarized":21,"history_summary_available":21,"unexpected_text":"synthetic-secret-must-not-display"}}),
        };
        let mut state = ChatState::default();
        let mut surface = Surface::new(120, 24, false);
        let mut out = Vec::new();
        assert!(apply_chat_event(&mut state, &event, None, &mut surface, &mut out).unwrap());
        let text = String::from_utf8(out.clone()).unwrap();
        assert!(text.contains("21 turns summarized (lossy)"));
        assert!(!text.contains("synthetic-secret"));
        let before = out.len();
        assert!(!apply_chat_event(&mut state, &event, None, &mut surface, &mut out).unwrap());
        assert_eq!(out.len(), before);
    }

    #[test]
    fn attachments_belong_to_the_prompt_and_resumed_input() {
        let attachment = json!({"file_id":"resource-1","name":"contract.doc","content_type":"application/msword","size_bytes":1450});
        let remote = RemoteEvent {
            id: 5,
            kind: RemoteEventKind::Prompt,
            created_at_ms: 10,
            payload: json!({"prompt":"Read this","file_ids":["resource-1"],"attachments":[attachment,{"file_id":"foreign","name":"unrelated.txt"}]}),
        };
        let prompt = queued_remote_prompt(&remote).unwrap();
        assert_eq!(prompt.attachments.len(), 1);
        assert_eq!(prompt.attachments[0].name.as_deref(), Some("contract.doc"));
        let page: ChatPage = serde_json::from_value(json!({
            "chat":{"session_id":"s","app_id":"cortex","title":"Docs","updated_at":"t"},
            "inputs":[{"input_id":"first","text":"One"},{"input_id":"second","text":"Two"}],
            "input_attachments":{"first":[attachment]}, "outputs":[]
        }))
        .unwrap();
        let mut surface = Surface::new(100, 30, false);
        let mut out = Vec::new();
        render_history(&page, &mut surface, &mut out).unwrap();
        let display = String::from_utf8(out).unwrap();
        let position = display
            .find("contract.doc · application/msword · 1450 B")
            .unwrap();
        assert!(display.find("One").unwrap() < position && position < display.find("Two").unwrap());
        assert!(!display.contains("/content?"));
    }

    /// cortex_cli#21: a keyring failure is named before a new sign-in; a
    /// missing session needs no reason, and a restored one needs no sign-in.
    #[test]
    fn a_new_sign_in_names_a_keyring_failure_apart_from_the_account() {
        let keyring = sign_in_reason(&Err(AuthFailure::Keyring)).unwrap();
        assert!(keyring.contains("OS keyring"));
        assert!(keyring.contains("Always Allow"));
        assert!(sign_in_reason(&Err(AuthFailure::Invalid)).is_some());
        assert_eq!(sign_in_reason(&Ok(false)), None);
        assert_eq!(sign_in_reason(&Ok(true)), None);
    }

    #[test]
    fn refused_tool_requests_name_the_path_and_say_nothing_ran() {
        use crate::domain::models::execution::DenyReason;
        let root = std::path::Path::new("/Users/dev/project");
        let request = |name: &str, arguments: Value| {
            crate::domain::models::tools::ToolRequest::from_event(&json!({
                "call_id": "30000000-0000-4000-8000-000000000017",
                "name": name,
                "arguments": arguments
            }))
            .unwrap()
        };
        let missing = std::io::Error::from(std::io::ErrorKind::NotFound);
        let text = path_check_observation(
            &request(
                "run_command",
                json!({"cwd": "/home/ubuntu", "argv": ["find", "/tmp"]}),
            ),
            root,
            &missing,
        );
        assert_eq!(
            text,
            "Not executed: the working directory \"/home/ubuntu\" does not exist on this computer. The command did not run, so this result gives no information about the paths in its arguments. The current working directory is /Users/dev/project."
        );
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let text = path_check_observation(
            &request("view_file", json!({"path": "/root/notes.txt"})),
            root,
            &denied,
        );
        assert!(text.starts_with(
            "Not executed: the path \"/root/notes.txt\" cannot be opened: permission denied. Nothing ran."
        ));
        let text = path_check_observation(
            &request(
                "grep_search",
                json!({"query": "x", "paths": ["src", "gone"]}),
            ),
            root,
            &missing,
        );
        assert!(text.contains("\"src, gone\" contains a path that does not exist"));
        assert!(
            DenyReason::ReadOnlyMode
                .message()
                .contains("read-only permission mode")
        );
        assert!(
            DenyReason::ProtectedPath
                .message()
                .contains("security policy")
        );
    }

    #[test]
    fn settings_rows_show_actual_host_permission_and_omit_redundant_disabled_scope() {
        let options = AgentOptions {
            model_id: Some("bonsai25-uncensored".into()),
            effort: Some("high".into()),
            use_memory: false,
            memory_scope: Some("global".into()),
            ..AgentOptions::default()
        };
        for mode in [
            ExecutionMode::ReadOnly,
            ExecutionMode::Supervised,
            ExecutionMode::Project,
            ExecutionMode::Full,
        ] {
            let text = current_settings_text(&options, mode, false, false);
            assert!(text.contains(&format!("Permissions: {}", mode.label())));
            assert!(text.contains("Memory: off"));
            assert!(!text.contains("off (off)"));
            assert!(!text.contains("Topic:"));
        }
        assert!(account_defaults_text(&json!({})).contains("server default"));
    }

    #[test]
    fn settings_defaults_patch_the_account_keys() {
        assert_eq!(
            account_default_patch("effort", "high"),
            json!({"effort": "high"})
        );
        assert_eq!(
            account_default_patch("memory", "global"),
            json!({"memory_scope": "global"})
        );
        assert_eq!(
            account_default_patch("web", "off"),
            json!({"needs_web": false})
        );
        assert_eq!(
            account_default_patch("web", "deep"),
            json!({"needs_web": true, "web_mode": "deep"})
        );
        assert_eq!(
            account_default_patch("thinking", "on"),
            json!({"thinking": true})
        );
        assert_eq!(
            account_default_patch("thinking", "off"),
            json!({"thinking": false})
        );
        let text = account_defaults_text(&json!({
            "effort": "medium", "memory_scope": "global", "needs_web": true,
            "web_mode": "deep", "thinking": true, "cli_auto_update": false
        }));
        for row in [
            "New chat defaults:",
            "Effort: medium · Web: deep",
            "Memory: global · Thinking: on",
            "Auto-update: off",
        ] {
            assert!(text.contains(row));
        }
    }
    use crate::domain::models::chat::ChatSummary;
    use serde_json::json;
    use std::{
        collections::VecDeque,
        io::{Cursor, Read},
    };
    pub(super) static DETAIL_STATES: std::sync::Mutex<Vec<bool>> =
        std::sync::Mutex::new(Vec::new());
    static CONTEXT_UPLOADS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    static CANCELLATIONS: std::sync::Mutex<Vec<(String, String)>> =
        std::sync::Mutex::new(Vec::new());
    type SubmittedToolResult = (String, String, String, String, String);

    #[test]
    fn command_catalog_uses_typed_progress_payload_with_human_message() {
        let payload = command_catalog_payload();
        assert_eq!(payload["stage"], "cli_commands_v1");
        assert_eq!(payload["message"], "CLI commands available");
        assert_eq!(payload["command_catalog"]["version"], 1);
        assert!(payload["command_catalog"]["commands"].is_array());
        assert_eq!(
            payload["command_catalog"]["commands"],
            slash::remote_catalog()["commands"]
        );
    }

    #[test]
    fn accepted_phone_prompt_keeps_its_command_id_on_its_exact_output_turn() {
        let (sender, receiver) = mpsc::sync_channel(8);
        let publisher = RemotePublisher {
            sender,
            failed: Arc::new(AtomicBool::new(false)),
        };
        let make_prompt = |id| RemoteEvent {
            id,
            kind: RemoteEventKind::Prompt,
            payload: json!({"prompt":"same text","file_ids":[]}),
            created_at_ms: id,
        };
        let first = queued_remote_prompt(&make_prompt(41)).unwrap();
        let second = queued_remote_prompt(&make_prompt(42)).unwrap();
        let context = RemoteTurnContext::new(None, Some(second.command_id));
        let accepted = StreamEvent {
            id: None,
            name: "stage".into(),
            message: "accepted".into(),
            data: json!({
                "stage":"accept",
                "status":"started",
                "session_id":"10000000-0000-4000-8000-000000000001",
                "output_id":"20000000-0000-4000-8000-000000000002"
            }),
        };
        let turn_id = context.observe_event(&accepted);
        assert_eq!(
            turn_id.as_deref(),
            Some("20000000-0000-4000-8000-000000000002")
        );
        assert_eq!(
            context.accepted_chat_for(&accepted).as_deref(),
            Some("10000000-0000-4000-8000-000000000001")
        );
        publish_chat_event(
            Some(&publisher),
            Some(&context),
            turn_id.as_deref(),
            &accepted,
        );
        let PublishMessage::Event(RemoteEventKind::Progress, payload) =
            receiver.try_recv().unwrap()
        else {
            panic!("acceptance is published as progress");
        };
        assert_eq!(payload["stage"], "accept");
        assert_eq!(payload["command_id"], second.command_id);
        assert_eq!(payload["turn_id"], turn_id.unwrap());
        assert_ne!(first.command_id, second.command_id);

        let local = RemoteTurnContext::new(None, None);
        let mut local_accept = accepted;
        local_accept.data["output_id"] = json!("70000000-0000-4000-8000-000000000007");
        let local_turn = local.observe_event(&local_accept);
        publish_chat_event(
            Some(&publisher),
            Some(&local),
            local_turn.as_deref(),
            &local_accept,
        );
        let PublishMessage::Event(RemoteEventKind::Progress, local_payload) =
            receiver.try_recv().unwrap()
        else {
            panic!("local acceptance is published as progress");
        };
        assert!(local_payload.get("command_id").is_none());
    }

    #[test]
    fn remote_acceptance_binding_gates_following_publication_until_cas_resolves() {
        let context = RemoteTurnContext::new(None, Some(17));
        let accepted = StreamEvent {
            id: None,
            name: "stage".into(),
            message: "accepted".into(),
            data: json!({
                "stage":"accept",
                "status":"started",
                "session_id":"10000000-0000-4000-8000-000000000001",
                "output_id":"10000000-0000-4000-8000-000000000002"
            }),
        };
        context.observe_event(&accepted);
        let waiting = context.clone();
        let (sender, receiver) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || sender.send(waiting.wait_for_binding()).unwrap());
        assert!(receiver.try_recv().is_err());
        context.resolve_binding(true);
        assert!(receiver.recv_timeout(Duration::from_secs(1)).unwrap());
        thread.join().unwrap();

        let failed = RemoteTurnContext::new(None, Some(18));
        failed.observe_event(&accepted);
        failed.resolve_binding(false);
        assert!(!failed.wait_for_binding());
    }

    #[test]
    fn child_progress_uses_parent_output_and_terminal_confirmation_is_deduplicated() {
        let (sender, receiver) = mpsc::sync_channel(8);
        let publisher = RemotePublisher {
            sender,
            failed: Arc::new(AtomicBool::new(false)),
        };
        let parent_output = "20000000-0000-4000-8000-000000000002";
        let (_tx, child_messages) = mpsc::channel();
        let mut tracker = BoundChildTracker {
            receiver: child_messages,
            stop: Arc::new(AtomicBool::new(false)),
            terminal: false,
        };

        publish_child_progress(Some(&publisher), Some(parent_output), "running");
        let PublishMessage::Event(RemoteEventKind::Progress, running) =
            receiver.try_recv().unwrap()
        else {
            panic!("bound child start should be progress");
        };
        assert_eq!(running["stage"], "child_running");
        assert_eq!(running["status"], "running");
        assert_eq!(running["turn_id"], parent_output);

        let completed = StreamEvent {
            id: None,
            name: "completed".into(),
            message: "completed".into(),
            data: json!({}),
        };
        assert!(observe_child_lifecycle(&mut tracker, &completed));
        publish_child_progress(Some(&publisher), Some(parent_output), "completed");
        assert!(!observe_child_lifecycle(&mut tracker, &completed));
        assert!(parent_can_finish(true, Some(&tracker)));
        let PublishMessage::Event(RemoteEventKind::Progress, finished) =
            receiver.try_recv().unwrap()
        else {
            panic!("confirmed child completion should be progress");
        };
        assert_eq!(finished["stage"], "child_complete");
        assert_eq!(finished["status"], "completed");
        assert_eq!(finished["turn_id"], parent_output);
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn slash_stats_and_model_selection_use_real_cortex_contract_values() {
        let fixture = PaletteFixture;
        let group = |g| {
            stats_summary(&stats_display_lines(
                Some(&fixture),
                Some("10000000-0000-4000-8000-000000000001"),
                g,
            ))
        };
        let overview = group(StatsGroup::Overview);
        assert!(overview.contains("1m 44s") && overview.contains("120 / 155"));
        assert!(group(StatsGroup::Session).contains("1m 44s"));
        assert!(group(StatsGroup::Runs).contains("1m 1s"));
        assert!(!overview.contains("Expected timing"));
        assert!(group(StatsGroup::Session).contains("Token coverage"));
        assert!(group(StatsGroup::Runs).contains("Success"));
        assert!(group(StatsGroup::Timing).contains("1h 1m 1s"));
        assert!(group(StatsGroup::Usage).contains("rolling 24 h"));
        assert_eq!(
            select_model(Some(&fixture), "cortex-t0").unwrap(),
            Some("cortex-t0".into())
        );
        assert!(select_model(Some(&fixture), "not-in-catalog").is_err());
    }

    #[test]
    #[ignore = "interactive stats collector fixture; synthetic Cortex telemetry only"]
    fn terminal_stats_collector_review_fixture() {
        use std::io::IsTerminal;
        assert!(std::io::stdin().is_terminal());
        let mut out = std::io::stdout().lock();
        let guard = RawTerminal::enter(&mut out).unwrap();
        write!(out, "\x1b[2J\x1b[H").unwrap();
        let (width, height) = crossterm::terminal::size().unwrap();
        let mut surface = Surface::new(width, height, std::env::var_os("NO_COLOR").is_none());
        let lines = stats_display_lines(
            Some(&PaletteFixture),
            Some("10000000-0000-4000-8000-000000000001"),
            StatsGroup::Overview,
        );
        surface.stats(&mut out, &lines).unwrap();
        let _ = crossterm::event::read().unwrap();
        drop(guard);
    }

    #[test]
    fn resume_picker_accepts_two_digit_selection_and_searches_beyond_first_page() {
        let chats = (1..=30)
            .map(|index| ChatSummary {
                session_id: format!("10000000-0000-4000-8000-{index:012}"),
                app_id: "cortex".into(),
                chat_origin: "cli".into(),
                title: format!("Project {index}"),
                updated_at: "2026-12-10T00:00:00Z".into(),
                model_id: None,
                ..Default::default()
            })
            .collect::<Vec<_>>();
        assert_eq!(resume_query_selection(&chats, "1"), 1);
        assert_eq!(resume_query_selection(&chats, "12"), 12);
        assert_eq!(resume_number("13", 12), None);
        assert_eq!(resume_number("0", 12), Some(0));
        let found = resume_matches(&chats, "PROJECT 30");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].session_id, chats[29].session_id);
        assert_eq!(resume_query_selection(&chats, "PROJECT 30"), 1);
        assert!(resume_matches(&chats, "unmatched").is_empty());
        assert_eq!(resume_query_selection(&chats, ""), 0);
    }

    #[test]
    fn resume_picker_enter_follows_the_highlight_after_typing_and_arrow_navigation() {
        let chats = (1..=12)
            .map(|index| ChatSummary {
                session_id: format!("10000000-0000-4000-8000-{index:012}"),
                app_id: "cortex".into(),
                chat_origin: "cli".into(),
                title: format!("Project {index}"),
                updated_at: "2026-12-10T00:00:00Z".into(),
                model_id: None,
                ..Default::default()
            })
            .collect::<Vec<_>>();
        let key = |code| crossterm::event::KeyEvent::new(code, KeyModifiers::NONE);
        let mut picker = ResumePicker::default();
        for code in [KeyCode::Char('1'), KeyCode::Char('0'), KeyCode::Down] {
            assert_eq!(picker.key(&chats, key(code)), None);
        }
        assert_eq!(picker.selected, 11);
        assert_eq!(
            picker.key(&chats, key(KeyCode::Enter)),
            Some(ResumeSelection::Chat(chats[10].session_id.clone()))
        );
        let mut picker = ResumePicker::default();
        for c in "12".chars() {
            picker.key(&chats, key(KeyCode::Char(c)));
        }
        assert_eq!(
            picker.key(&chats, key(KeyCode::Enter)),
            Some(ResumeSelection::Chat(chats[11].session_id.clone()))
        );
        let mut picker = ResumePicker::default();
        for c in "missing".chars() {
            picker.key(&chats, key(KeyCode::Char(c)));
        }
        assert_eq!(picker.key(&chats, key(KeyCode::Enter)), None);
        picker.key(&chats, key(KeyCode::Down));
        assert_eq!(
            picker.key(&chats, key(KeyCode::Enter)),
            Some(ResumeSelection::New)
        );
    }

    #[test]
    fn resume_picker_aligns_short_dates_and_ellipsizes_titles_before_date() {
        use unicode_width::UnicodeWidthStr;
        let chats = [
            ChatSummary {
                title:
                    "A very long saved conversation title that exceeds the available title column"
                        .into(),
                updated_at: "2026-12-10T12:34:56.123Z".into(),
                ..Default::default()
            },
            ChatSummary {
                title: "Short".into(),
                updated_at: "2026-12-09T11:20:44Z".into(),
                ..Default::default()
            },
        ];
        let list = chats.iter().collect::<Vec<_>>();
        let wide = resume_menu_lines(&list, 1, "", 80, 24);
        let rows = wide
            .iter()
            .filter(|line| line.contains("[1]") || line.contains("[2]"))
            .collect::<Vec<_>>();
        assert_eq!(rows.len(), 2);
        assert!(rows[0].contains('…'));
        let first = rows[0].find("10 Dec").unwrap();
        let second = rows[1].find("09 Dec").unwrap();
        assert_eq!(rows[0][..first].width(), rows[1][..second].width());
        assert!(!rows[0].contains(":56"));
        assert!(
            wide.iter()
                .any(|line| line == "↑↓ move · Enter open · Esc back")
        );
        let narrow = resume_menu_lines(&list, 1, "", 40, 16);
        assert!(narrow.iter().any(|line| line.starts_with("Updated ")));
        assert!(narrow.iter().any(|line| line.starts_with("> [1]")));
        assert!(narrow.len() < 16);
    }

    #[test]
    fn resume_picker_fits_narrow_terminal_and_scrolls_selected_row_into_view() {
        use unicode_width::UnicodeWidthStr;
        let chats = (1..=12)
            .map(|index| ChatSummary {
                session_id: format!("10000000-0000-4000-8000-{index:012}"),
                app_id: "cortex".into(),
                chat_origin: "cli".into(),
                title:
                    "Long title with Unicode 日本語 and a lot of extra text that wraps on phones"
                        .into(),
                updated_at: "2026-12-10T00:00:00Z".into(),
                model_id: None,
                ..Default::default()
            })
            .collect::<Vec<_>>();
        let list = chats.iter().collect::<Vec<_>>();
        for selected in 0..=12 {
            let lines = resume_menu_lines(&list, selected, "long title", 32, 10);
            assert!(lines.len() <= 9);
            assert!(
                lines
                    .iter()
                    .all(|line| UnicodeWidthStr::width(line.as_str()) < 32)
            );
            assert!(
                lines
                    .iter()
                    .any(|line| line.contains(&format!("> [{selected}]")))
            );
        }
    }

    #[test]
    fn phone_resume_requires_an_owner_listed_top_level_cli_chat() {
        let uuid = "10000000-0000-4000-8000-000000000001";
        let chats = vec![ChatSummary {
            session_id: uuid.into(),
            app_id: "cortex".into(),
            chat_origin: "cli".into(),
            title: "Saved CLI chat".into(),
            updated_at: "2026-12-05T00:00:00Z".into(),
            model_id: None,
            ..Default::default()
        }];
        assert_eq!(resume_target("1", &chats), Ok(uuid.into()));
        assert_eq!(resume_target("sAvEd", &chats), Ok(uuid.into()));
        assert_eq!(resume_target(uuid, &chats), Ok(uuid.into()));
        assert!(resume_target("saved", &[chats[0].clone(), chats[0].clone()]).is_err());
        assert_eq!(remote_resume_target(uuid, &chats), Ok(uuid.into()));
        assert!(remote_resume_target("not-a-uuid", &chats).is_err());
        assert!(remote_resume_target("20000000-0000-4000-8000-000000000002", &chats).is_err());
        let mut foreign = chats.clone();
        foreign[0].chat_origin = "web".into();
        assert!(remote_resume_target(uuid, &foreign).is_err());
        foreign[0].chat_origin = "cli".into();
        foreign[0].app_id = "annotations".into();
        assert!(remote_resume_target(uuid, &foreign).is_err());
    }

    #[test]
    fn remote_result_serialization_keeps_model_and_stats_text_in_bounded_typed_field() {
        let fixture = PaletteFixture;
        let prompt = QueuedRemotePrompt {
            attachments: Vec::new(),
            source: "Phone",
            command_id: 77,
            text: "/stats".into(),
            file_ids: Vec::new(),
        };
        for full_text in [
            model_summary(Some(&fixture), Some("cortex-t0")),
            stats_summary(&stats_display_lines(
                Some(&fixture),
                Some("10000000-0000-4000-8000-000000000001"),
                StatsGroup::Overview,
            )),
        ] {
            assert!(full_text.contains('\n'));
            let payload = command_result_payload(&prompt, "completed", &full_text);
            let message = payload["message"].as_str().unwrap();
            let result = payload["command_result"]["text"].as_str().unwrap();
            assert!(message.len() <= 256);
            assert!(!message.chars().any(char::is_control));
            assert_eq!(payload["command_result"]["version"], 1);
            assert_eq!(result, full_text);
            assert_eq!(payload["command_id"], 77);
            assert_eq!(payload["status"], "completed");
        }
        let oversized = format!("{}\0tail", "x".repeat(16 * 1024));
        let payload = command_result_payload(&prompt, "failed", &oversized);
        let result = payload["command_result"]["text"].as_str().unwrap();
        assert!(result.len() <= 16 * 1024);
        assert!(result.ends_with("[Command result truncated at 16 KiB.]"));
        assert!(!result.chars().any(|character| character == '\0'));
        assert_eq!(payload["message"], "Command failed");
    }

    #[test]
    fn remote_slash_results_keep_each_originating_prompt_id_and_terminal_status() {
        let event = |id, text| RemoteEvent {
            id,
            kind: RemoteEventKind::Prompt,
            payload: json!({"prompt":text,"file_ids":[]}),
            created_at_ms: 1,
        };
        let first = queued_remote_prompt(&event(41, "/help")).unwrap();
        let second = queued_remote_prompt(&event(42, "/unknown")).unwrap();
        assert_eq!(first.text, "/help");
        assert_eq!(second.text, "/unknown");
        let first_result = command_result_payload(&first, "completed", "help text");
        let second_result = command_result_payload(&second, "unsupported", "unknown command");
        assert_eq!(first_result["stage"], "cli_command_result_v1");
        assert_eq!(first_result["command_id"], 41);
        assert_eq!(first_result["status"], "completed");
        assert_eq!(second_result["command_id"], 42);
        assert_eq!(second_result["status"], "unsupported");
        assert_eq!(second_result["stage"], "cli_command_result_v1");
    }

    #[test]
    fn command_result_statuses_match_the_remote_contract_for_all_outcomes() {
        let prompt = QueuedRemotePrompt {
            attachments: Vec::new(),
            source: "Phone",
            command_id: 101,
            text: "/help".into(),
            file_ids: Vec::new(),
        };
        let outcomes = [
            ("completed", "help text", "Command completed"),
            ("failed", "connection failed", "Command failed"),
            (
                "unsupported",
                "Unknown command. Try /help.",
                "Command unavailable",
            ),
            (
                "unsupported",
                "That command is available only in the local terminal.",
                "Command unavailable",
            ),
        ];
        for (status, text, message) in outcomes {
            let payload = command_result_payload(&prompt, status, text);
            assert_eq!(payload["status"], status);
            assert_eq!(payload["message"], message);
            assert_eq!(payload["command_result"]["version"], 1);
            assert_eq!(payload["command_result"]["text"], text);
            assert_eq!(payload["command_id"], 101);
            assert_eq!(payload["stage"], "cli_command_result_v1");
        }
        let statuses = outcomes
            .iter()
            .map(|(status, text, _)| {
                command_result_payload(&prompt, status, text)["status"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            statuses,
            ["completed", "failed", "unsupported"]
                .into_iter()
                .map(str::to_owned)
                .collect()
        );
        assert!(!slash::remote_safe("/unknown"));
        assert!(!slash::remote_safe("/quit"));
    }

    #[derive(Clone)]
    struct RetryProgressFixture {
        responses: Arc<Mutex<VecDeque<Result<String, ChatFailure>>>>,
        calls: Arc<Mutex<Vec<(Instant, String, String, String)>>>,
        authority_calls: Arc<std::sync::atomic::AtomicUsize>,
        remaining_ms: u64,
    }
    impl RetryProgressFixture {
        fn new(responses: Vec<Result<&str, ChatFailure>>, remaining_ms: u64) -> Self {
            Self {
                responses: Arc::new(Mutex::new(
                    responses
                        .into_iter()
                        .map(|r| r.map(str::to_owned))
                        .collect(),
                )),
                calls: Arc::default(),
                authority_calls: Arc::default(),
                remaining_ms,
            }
        }
    }
    impl ChatApi for RetryProgressFixture {
        fn clone_for_progress(&self) -> Option<Arc<dyn ChatApi>> {
            Some(Arc::new(self.clone()))
        }
        fn report_tool_progress(
            &self,
            chat: &str,
            output: &str,
            request: &crate::domain::models::tools::ToolRequest,
        ) -> Result<crate::domain::services::chat::ToolProgressReceipt, ChatFailure> {
            self.calls.lock().unwrap().push((
                Instant::now(),
                chat.into(),
                output.into(),
                request.call_id.clone(),
            ));
            let state = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Ok("awaiting_approval".into()))?;
            Ok(crate::domain::services::chat::ToolProgressReceipt {
                protocol_version: 1,
                session_id: chat.into(),
                output_id: output.into(),
                call_id: request.call_id.clone(),
                name: request.name.as_str().into(),
                state,
                remaining_ms: self.remaining_ms,
            })
        }
        fn send(&self, _: Option<&str>, _: &str) -> Result<Box<dyn Read + Send>, ChatFailure> {
            unreachable!()
        }
        fn chats(&self) -> Result<Vec<ChatSummary>, ChatFailure> {
            unreachable!()
        }
        fn history(&self, _: &str) -> Result<crate::domain::models::chat::ChatPage, ChatFailure> {
            unreachable!()
        }
        fn reconnect(&self, _: &str, _: &str, _: u64) -> Result<Box<dyn Read + Send>, ChatFailure> {
            unreachable!()
        }
        fn cancel(&self, _: &str, _: &str) -> Result<(), ChatFailure> {
            unreachable!()
        }
        fn claim_output_action(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
            _: &crate::domain::models::tools::ToolRequest,
        ) -> Result<crate::domain::models::tools::OutputActionReceipt, ChatFailure> {
            self.authority_calls.fetch_add(1, Ordering::SeqCst);
            unreachable!("progress never claims execution")
        }
    }
    fn progress_request() -> crate::domain::models::tools::ToolRequest {
        crate::domain::models::tools::ToolRequest::from_event(&json!({"call_id":"30000000-0000-4000-8000-000000000003","name":"run_command","arguments":{"cwd":".","argv":["printf","fixture"]}})).unwrap()
    }
    fn wait_progress_calls(api: &RetryProgressFixture, count: usize, limit: Duration) {
        let until = Instant::now() + limit;
        while api.calls.lock().unwrap().len() < count && Instant::now() < until {
            thread::sleep(Duration::from_millis(2));
        }
        assert!(api.calls.lock().unwrap().len() >= count);
    }
    #[test]
    fn approval_heartbeat_honors_retry_after_and_recovers_without_any_execution_claim() {
        let api = Arc::new(RetryProgressFixture::new(
            vec![
                Err(ChatFailure::ProgressRetry {
                    status: 429,
                    retry_after_ms: 1200,
                }),
                Ok("awaiting_delegation"),
                Err(ChatFailure::Connection),
                Ok("awaiting_approval"),
            ],
            30000,
        ));
        let mut worker = ActionWorker::default();
        worker.start_approval_progress_with_interval(
            api.clone(),
            "chat".into(),
            "output".into(),
            progress_request(),
            "action".into(),
            Duration::from_millis(5),
        );
        wait_progress_calls(&api, 4, Duration::from_secs(4));
        worker.cancel();
        worker.join();
        let calls = api.calls.lock().unwrap();
        assert!(calls[1].0.duration_since(calls[0].0) >= Duration::from_millis(1200));
        assert!(calls[3].0.duration_since(calls[2].0) >= Duration::from_secs(1));
        assert_eq!(api.authority_calls.load(Ordering::SeqCst), 0);
        assert!(worker.thread.is_none() && worker.result.is_none());
        assert!(
            !worker
                .progress_failed
                .as_ref()
                .unwrap()
                .load(Ordering::Acquire)
        );
    }
    #[test]
    fn heartbeat_never_retries_beyond_confirmed_lease_or_after_authorization_denial() {
        for responses in [
            vec![
                Ok("awaiting_approval"),
                Err(ChatFailure::ProgressRetry {
                    status: 503,
                    retry_after_ms: 1000,
                }),
            ],
            vec![Err(ChatFailure::Unauthorized)],
        ] {
            let expected = responses.len();
            let api = Arc::new(RetryProgressFixture::new(responses, 30));
            let mut worker = ActionWorker::default();
            worker.start_approval_progress_with_interval(
                api.clone(),
                "chat".into(),
                "output".into(),
                progress_request(),
                "action".into(),
                Duration::from_millis(2),
            );
            wait_progress_calls(&api, expected, Duration::from_secs(1));
            thread::sleep(Duration::from_millis(30));
            assert_eq!(api.calls.lock().unwrap().len(), expected);
            assert!(
                worker
                    .progress_failed
                    .as_ref()
                    .unwrap()
                    .load(Ordering::Acquire)
            );
            assert_eq!(api.authority_calls.load(Ordering::SeqCst), 0);
            worker.cancel();
            worker.join();
        }
    }
    #[test]
    fn cancellation_during_server_retry_after_is_prompt_and_does_not_repeat_request() {
        let api = Arc::new(RetryProgressFixture::new(
            vec![Err(ChatFailure::ProgressRetry {
                status: 429,
                retry_after_ms: 5000,
            })],
            30000,
        ));
        let mut worker = ActionWorker::default();
        worker.start_approval_progress_with_interval(
            api.clone(),
            "chat".into(),
            "output".into(),
            progress_request(),
            "action".into(),
            Duration::from_millis(2),
        );
        wait_progress_calls(&api, 1, Duration::from_secs(1));
        let start = Instant::now();
        worker.cancel();
        worker.join();
        assert!(start.elapsed() < Duration::from_millis(200));
        assert_eq!(api.calls.lock().unwrap().len(), 1);
    }
    #[test]
    fn progress_moves_from_parent_delegation_to_exact_child_action_and_stops_after_completion() {
        let api = RetryProgressFixture::new(vec![], 30000);
        let mut parent=ChatState{chat_id:Some("parent-chat".into()),output_id:Some("parent-output".into()),pending_delegation:Some(crate::domain::models::tools::ToolRequest::from_event(&json!({"call_id":"30000000-0000-4000-8000-000000000003","name":"invoke_subagent","arguments":{"role":"validator","task":"Inspect fixture","context":null}})).unwrap()),..Default::default()};
        let mut worker = ActionWorker::default();
        sync_approval_progress(&api, &parent, None, &mut worker);
        wait_progress_calls(&api, 1, Duration::from_secs(1));
        let request = progress_request();
        let child = ChatState {
            chat_id: Some("child-chat".into()),
            output_id: Some("child-output".into()),
            pending_action: Some(crate::domain::services::chat::PendingOutputAction {
                receipt: crate::domain::models::tools::OutputActionReceipt {
                    action_id: "child-action".into(),
                    call_id: request.call_id.clone(),
                    name: "run_command".into(),
                    action_kind: "command".into(),
                    action_digest: request.action_digest(),
                    display: "Fixture".into(),
                    expires_at: "2099-01-01T00:00:00Z".into(),
                    status: "pending".into(),
                },
                request,
                decision: ExecutionDecision::Ask { notice: None },
                preimage: crate::domain::services::tools::ActionPreimage::Command {
                    cwd: std::env::current_dir().unwrap(),
                },
                assessment: None,
                completed_result: None,
            }),
            ..Default::default()
        };
        sync_approval_progress(&api, &parent, Some(&child), &mut worker);
        wait_progress_calls(&api, 2, Duration::from_secs(1));
        assert_eq!(worker.owned_action_id.as_deref(), Some("child-action"));
        let calls = api.calls.lock().unwrap();
        assert_eq!(calls[0].1, "parent-chat");
        assert_eq!(calls[1].1, "child-chat");
        drop(calls);
        parent.pending_delegation = None;
        sync_approval_progress(&api, &parent, None, &mut worker);
        assert!(worker.progress_thread.is_none());
        assert_eq!(api.authority_calls.load(Ordering::SeqCst), 0);
    }

    struct ApprovalProgressFixture {
        states: Mutex<VecDeque<String>>,
        calls: std::sync::atomic::AtomicUsize,
    }

    impl ChatApi for ApprovalProgressFixture {
        fn report_tool_progress(
            &self,
            chat: &str,
            output: &str,
            request: &crate::domain::models::tools::ToolRequest,
        ) -> Result<crate::domain::services::chat::ToolProgressReceipt, ChatFailure> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let state = self
                .states
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| "awaiting_approval".into());
            Ok(crate::domain::services::chat::ToolProgressReceipt {
                protocol_version: 1,
                session_id: chat.into(),
                output_id: output.into(),
                call_id: request.call_id.clone(),
                name: request.name.as_str().into(),
                state,
                remaining_ms: 300_000,
            })
        }

        fn send(&self, _: Option<&str>, _: &str) -> Result<Box<dyn Read + Send>, ChatFailure> {
            unreachable!()
        }
        fn chats(&self) -> Result<Vec<ChatSummary>, ChatFailure> {
            unreachable!()
        }
        fn history(&self, _: &str) -> Result<crate::domain::models::chat::ChatPage, ChatFailure> {
            unreachable!()
        }
        fn reconnect(&self, _: &str, _: &str, _: u64) -> Result<Box<dyn Read + Send>, ChatFailure> {
            unreachable!()
        }
        fn cancel(&self, _: &str, _: &str) -> Result<(), ChatFailure> {
            unreachable!()
        }
    }

    #[test]
    fn approval_progress_keeps_waiting_and_running_alive_then_stops_at_terminal() {
        let baseline = Instant::now();
        assert!(progress_state_is_live("awaiting_approval"));
        assert!(progress_state_is_live("running"));
        assert_eq!(
            progress_deadline_for_state("awaiting_approval", None, baseline, 120_000),
            None,
            "approval expiry only bounds waiting and claim"
        );
        let original_deadline =
            progress_deadline_for_state("running", None, baseline, 300_000).unwrap();
        assert_eq!(prior_action_deadline(false, Some(original_deadline)), None);
        assert_eq!(
            prior_action_deadline(true, Some(original_deadline)),
            Some(original_deadline)
        );
        let after_idle_timeout = baseline + Duration::from_secs(121);
        let preserved_deadline = progress_deadline_for_state(
            "running",
            Some(original_deadline),
            after_idle_timeout,
            179_000,
        )
        .unwrap();
        assert_eq!(preserved_deadline, original_deadline);
        assert!(!progress_state_is_live("completed"));
        let api = Arc::new(ApprovalProgressFixture {
            states: Mutex::new(VecDeque::from([
                "awaiting_approval".into(),
                "awaiting_approval".into(),
                "running".into(),
                "completed".into(),
            ])),
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let request = crate::domain::models::tools::ToolRequest::from_event(&json!({
            "call_id":"30000000-0000-4000-8000-000000000003",
            "name":"run_command",
            "arguments":{"cwd":".","argv":["printf","x"]}
        }))
        .unwrap();
        let mut worker = ActionWorker::default();
        worker.start_approval_progress_with_interval(
            api.clone(),
            "10000000-0000-4000-8000-000000000001".into(),
            "20000000-0000-4000-8000-000000000002".into(),
            request,
            "50000000-0000-4000-8000-000000000005".into(),
            Duration::from_millis(2),
        );
        let cutoff = Instant::now() + Duration::from_secs(1);
        while !worker
            .progress_failed
            .as_ref()
            .is_some_and(|failed| failed.load(Ordering::Acquire))
            && Instant::now() < cutoff
        {
            thread::sleep(Duration::from_millis(1));
        }
        assert!(
            worker
                .progress_failed
                .as_ref()
                .is_some_and(|failed| failed.load(Ordering::Acquire))
        );
        assert!(api.calls.load(Ordering::SeqCst) >= 4);
        worker.cancel();
        worker.join();

        let cancel_api = Arc::new(ApprovalProgressFixture {
            states: Mutex::new(VecDeque::new()),
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let cancel_request = crate::domain::models::tools::ToolRequest::from_event(&json!({
            "call_id":"30000000-0000-4000-8000-000000000003",
            "name":"run_command",
            "arguments":{"cwd":".","argv":["printf","x"]}
        }))
        .unwrap();
        let mut cancelled = ActionWorker::default();
        cancelled.start_approval_progress_with_interval(
            cancel_api.clone(),
            "10000000-0000-4000-8000-000000000001".into(),
            "20000000-0000-4000-8000-000000000002".into(),
            cancel_request,
            "50000000-0000-4000-8000-000000000005".into(),
            Duration::from_secs(10),
        );
        let cutoff = Instant::now() + Duration::from_secs(1);
        while cancel_api.calls.load(Ordering::SeqCst) == 0 && Instant::now() < cutoff {
            thread::sleep(Duration::from_millis(1));
        }
        cancelled.cancel();
        cancelled.join();
        assert_eq!(cancel_api.calls.load(Ordering::SeqCst), 1);
        assert!(
            !cancelled
                .progress_failed
                .as_ref()
                .is_some_and(|failed| failed.load(Ordering::Acquire))
        );
    }

    #[test]
    fn failed_approval_progress_does_not_leak_into_a_successor_action() {
        let first_action = "50000000-0000-4000-8000-000000000005";
        let first_call = "30000000-0000-4000-8000-000000000003";
        let second_action = "60000000-0000-4000-8000-000000000006";
        let second_call = "40000000-0000-4000-8000-000000000004";
        let prior_deadline = Instant::now() + Duration::from_secs(1);
        assert!(progress_matches_action(
            true,
            Some(first_action),
            Some(first_call),
            first_action,
            first_call,
        ));
        assert!(!progress_matches_action(
            true,
            Some(first_action),
            Some(first_call),
            second_action,
            second_call,
        ));
        assert_eq!(
            prior_action_deadline(
                progress_matches_action(
                    true,
                    Some(first_action),
                    Some(first_call),
                    second_action,
                    second_call,
                ),
                Some(prior_deadline),
            ),
            None
        );
    }

    #[derive(Default)]
    struct PolicyFixture {
        request: Mutex<Option<crate::domain::models::tools::ToolRequest>>,
        results: Mutex<Vec<ToolResult>>,
        children: std::sync::atomic::AtomicUsize,
        reject_creation: bool,
        uploaded_contexts: Mutex<Vec<String>>,
        context_requests: Mutex<Vec<(String, String, String, String)>>,
    }
    impl PolicyFixture {
        fn receipt(&self, status: &str) -> crate::domain::models::tools::OutputActionReceipt {
            let request = self.request.lock().unwrap().clone().unwrap();
            crate::domain::models::tools::OutputActionReceipt {
                action_id: "50000000-0000-4000-8000-000000000005".into(),
                call_id: request.call_id.clone(),
                name: request.name.as_str().into(),
                action_kind: if request.name == ToolName::RunCommand {
                    "command"
                } else {
                    "file_change"
                }
                .into(),
                action_digest: request.action_digest(),
                display: "Fixture operation".into(),
                expires_at: "2030-01-01T00:00:00Z".into(),
                status: status.into(),
            }
        }
    }
    impl ChatApi for PolicyFixture {
        fn upload_temporary_text(&self, _: &str, text: &str) -> Result<String, ChatFailure> {
            self.uploaded_contexts.lock().unwrap().push(text.to_owned());
            Ok("90000000-0000-4000-8000-000000000009".into())
        }
        fn require_workspace_context(
            &self,
            chat: &str,
            output: &str,
            request: &crate::domain::models::tools::ToolRequest,
            file_id: &str,
        ) -> Result<crate::domain::services::chat::ContextRequiredReceipt, ChatFailure> {
            self.context_requests.lock().unwrap().push((
                chat.into(),
                output.into(),
                request.call_id.clone(),
                file_id.into(),
            ));
            Ok(crate::domain::services::chat::ContextRequiredReceipt {
                protocol_version: 1,
                session_id: chat.into(),
                output_id: output.into(),
                call_id: request.call_id.clone(),
                name: request.name.as_str().into(),
                disposition: "context_required".into(),
                action_digest: request.action_digest(),
                context_digest: "a".repeat(64),
            })
        }
        fn send(&self, _: Option<&str>, _: &str) -> Result<Box<dyn Read + Send>, ChatFailure> {
            panic!("no prompt")
        }
        fn chats(&self) -> Result<Vec<ChatSummary>, ChatFailure> {
            panic!("no selection")
        }
        fn history(&self, _: &str) -> Result<ChatPage, ChatFailure> {
            panic!("no selection")
        }
        fn reconnect(&self, _: &str, _: &str, _: u64) -> Result<Box<dyn Read + Send>, ChatFailure> {
            panic!("no reconnect")
        }
        fn cancel(&self, _: &str, _: &str) -> Result<(), ChatFailure> {
            panic!("no cancellation")
        }
        fn submit_tool_result(
            &self,
            _: &str,
            _: &str,
            result: &ToolResult,
        ) -> Result<(), ChatFailure> {
            self.results.lock().unwrap().push(result.clone());
            Ok(())
        }
        fn create_output_action(
            &self,
            _: &str,
            _: &str,
            _: &str,
            request: &crate::domain::models::tools::ToolRequest,
        ) -> Result<crate::domain::models::tools::OutputActionReceipt, ChatFailure> {
            if self.reject_creation {
                return Err(ChatFailure::Rejected(Some(1003)));
            }
            *self.request.lock().unwrap() = Some(request.clone());
            Ok(self.receipt("pending"))
        }
        fn get_output_action(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<crate::domain::models::tools::OutputActionReceipt, ChatFailure> {
            Ok(self.receipt("pending"))
        }
        fn answer_output_action(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
            approved: bool,
        ) -> Result<crate::domain::models::tools::OutputActionReceipt, ChatFailure> {
            Ok(self.receipt(if approved { "approved" } else { "denied" }))
        }
        fn claim_output_action(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
            _: &crate::domain::models::tools::ToolRequest,
        ) -> Result<crate::domain::models::tools::OutputActionReceipt, ChatFailure> {
            Ok(self.receipt("claimed"))
        }
        fn register_bound_child(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<String, ChatFailure> {
            self.children.fetch_add(1, Ordering::SeqCst);
            Ok("60000000-0000-4000-8000-000000000006".into())
        }
    }
    fn policy_state(name: &str, arguments: Value) -> ChatState {
        ChatState {
            chat_id:Some("10000000-0000-4000-8000-000000000001".into()),output_id:Some("20000000-0000-4000-8000-000000000002".into()),
            tool_request:Some(crate::domain::models::tools::ToolRequest::from_event(&json!({"call_id":"30000000-0000-4000-8000-000000000003","name":name,"arguments":arguments})).unwrap()),..Default::default()
        }
    }

    #[cfg(unix)]
    #[test]
    fn scoped_rules_accept_the_same_physical_workspace_through_a_root_alias() {
        use std::os::unix::fs::symlink;
        let base = std::env::temp_dir().join(format!(
            "cortex-scoped-root-alias-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let real = base.join("real");
        let alias = base.join("alias");
        std::fs::create_dir_all(real.join("src")).unwrap();
        std::fs::create_dir_all(real.join(".git")).unwrap();
        symlink(&real, &alias).unwrap();
        std::fs::write(
            real.join("src/AGENTS.md"),
            "Read the local fixture before editing.",
        )
        .unwrap();
        std::fs::write(real.join("src/file.txt"), "fixture").unwrap();
        let api = PolicyFixture::default();
        let request=crate::domain::models::tools::ToolRequest::from_event(&json!({"call_id":"30000000-0000-4000-8000-000000000003","name":"view_file","arguments":{"path":"src/file.txt"}})).unwrap();
        let mut state = ChatState {
            chat_id: Some("10000000-0000-4000-8000-000000000001".into()),
            output_id: Some("20000000-0000-4000-8000-000000000002".into()),
            workspace_root: Some(alias.clone()),
            workspace_instructions: crate::domain::services::workspace::load_for(&alias, &alias)
                .unwrap(),
            workspace_context_required: true,
            workspace_context_known: true,
            ..Default::default()
        };
        assert!(defer_for_new_target_instructions(&api, &mut state, &request, &alias).unwrap());
        assert_eq!(api.uploaded_contexts.lock().unwrap().len(), 1);
        assert!(api.results.lock().unwrap().is_empty());
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn newly_scoped_target_rules_are_uploaded_and_deferred_without_tool_output() {
        let root = std::env::temp_dir().join(format!(
            "cortex-context-deferral-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("src/nested")).unwrap();
        std::fs::create_dir_all(root.join("tests")).unwrap();
        std::fs::write(
            root.join("src/nested/AGENTS.md"),
            "Inspect nested tests before editing.",
        )
        .unwrap();
        std::fs::write(root.join("src/nested/file.rs"), "fixture").unwrap();
        std::fs::write(root.join("tests/AGENTS.md"), "Run the narrow fixture set.").unwrap();
        std::fs::write(root.join("tests/smoke.rs"), "fixture").unwrap();
        let api = PolicyFixture::default();
        let request = crate::domain::models::tools::ToolRequest::from_event(&json!({
            "call_id":"30000000-0000-4000-8000-000000000003",
            "name":"view_file",
            "arguments":{"path":"src/nested/file.rs"}
        }))
        .unwrap();
        let mut state = ChatState {
            chat_id: Some("10000000-0000-4000-8000-000000000001".into()),
            output_id: Some("20000000-0000-4000-8000-000000000002".into()),
            workspace_root: Some(root.clone()),
            workspace_instructions: crate::domain::services::workspace::load_for(&root, &root)
                .unwrap(),
            workspace_context_required: true,
            workspace_context_known: true,
            ..Default::default()
        };
        assert!(defer_for_new_target_instructions(&api, &mut state, &request, &root).unwrap());
        assert_eq!(api.results.lock().unwrap().len(), 0);
        assert_eq!(api.uploaded_contexts.lock().unwrap().len(), 1);
        assert!(
            api.uploaded_contexts.lock().unwrap()[0]
                .contains("Inspect nested tests before editing")
        );
        assert_eq!(
            api.context_requests.lock().unwrap().as_slice(),
            &[(
                "10000000-0000-4000-8000-000000000001".into(),
                "20000000-0000-4000-8000-000000000002".into(),
                request.call_id.clone(),
                "90000000-0000-4000-8000-000000000009".into(),
            )]
        );
        assert_eq!(
            state.workspace_context_file_id.as_deref(),
            Some("90000000-0000-4000-8000-000000000009")
        );
        assert_eq!(
            state.workspace_instructions.sources,
            ["src/nested/AGENTS.md"]
        );
        assert!(!defer_for_new_target_instructions(&api, &mut state, &request, &root).unwrap());
        assert_eq!(api.uploaded_contexts.lock().unwrap().len(), 1);
        let missing_request = crate::domain::models::tools::ToolRequest::from_event(&json!({
            "call_id":"30000000-0000-4000-8000-000000000030",
            "name":"run_command",
            "arguments":{"cwd":"/nonexistent-cortex-path/ubuntu","argv":["ls"]}
        }))
        .unwrap();
        assert!(
            !defer_for_new_target_instructions(&api, &mut state, &missing_request, &root).unwrap()
        );
        let sibling_request = crate::domain::models::tools::ToolRequest::from_event(&json!({
            "call_id":"30000000-0000-4000-8000-000000000031",
            "name":"view_file",
            "arguments":{"path":"tests/smoke.rs"}
        }))
        .unwrap();
        assert!(
            defer_for_new_target_instructions(&api, &mut state, &sibling_request, &root).unwrap()
        );
        assert_eq!(api.uploaded_contexts.lock().unwrap().len(), 2);
        let latest = api.uploaded_contexts.lock().unwrap()[1].clone();
        assert!(latest.contains("Inspect nested tests before editing"));
        assert!(latest.contains("Run the narrow fixture set"));
        let mut retained_sources = state.workspace_instructions.sources.clone();
        retained_sources.sort();
        assert_eq!(
            retained_sources,
            ["src/nested/AGENTS.md", "tests/AGENTS.md"]
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn context_acceptance_retires_old_call_before_fresh_call() {
        let root = std::env::temp_dir().join(format!(
            "cortex-context-resume-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("src/nested")).unwrap();
        std::fs::write(root.join("src/nested/AGENTS.md"), "Read nested guidance.").unwrap();
        std::fs::write(root.join("src/nested/file.rs"), "fixture").unwrap();
        let api = PolicyFixture::default();
        let mut state = ChatState {
            chat_id: Some("10000000-0000-4000-8000-000000000001".into()),
            output_id: Some("20000000-0000-4000-8000-000000000002".into()),
            workspace_root: Some(root.clone()),
            workspace_instructions: crate::domain::services::workspace::load_for(&root, &root)
                .unwrap(),
            workspace_context_required: true,
            workspace_context_known: true,
            ..Default::default()
        };
        let first = StreamEvent {
            id: Some(1),
            name: "tool_call".into(),
            message: "Tool requested".into(),
            data: json!({
                "call_id":"30000000-0000-4000-8000-000000000003",
                "name":"view_file",
                "arguments":{"path":"src/nested/file.rs"}
            }),
        };
        assert!(state.apply(&first).unwrap());
        let request = state.tool_request.take().unwrap();
        assert!(defer_for_new_target_instructions(&api, &mut state, &request, &root).unwrap());
        assert!(api.results.lock().unwrap().is_empty());
        let accepted = StreamEvent {
            id: Some(2),
            name: "tool_context_accepted".into(),
            message: "Workspace context accepted; tool deferred".into(),
            data: json!({
                "protocol_version":1,
                "session_id":"10000000-0000-4000-8000-000000000001",
                "output_id":"20000000-0000-4000-8000-000000000002",
                "call_id":request.call_id,
                "name":"view_file",
                "action_digest":request.action_digest(),
                "context_digest":"a".repeat(64)
            }),
        };
        assert!(state.apply(&accepted).unwrap());
        assert!(state.active_tool.is_none());
        assert!(state.tool_request.is_none());
        assert_eq!(state.accepted_context_calls.len(), 1);
        let fresh = StreamEvent {
            id: Some(3),
            name: "tool_call".into(),
            message: "Tool requested".into(),
            data: json!({
                "call_id":"30000000-0000-4000-8000-000000000031",
                "name":"view_file",
                "arguments":{"path":"src/nested/file.rs"}
            }),
        };
        assert!(state.apply(&fresh).unwrap());
        assert_eq!(
            state
                .tool_request
                .as_ref()
                .map(|request| request.call_id.as_str()),
            Some("30000000-0000-4000-8000-000000000031")
        );
        assert_eq!(api.context_requests.lock().unwrap().len(), 1);
        assert!(api.results.lock().unwrap().is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cold_resume_binds_current_workspace_before_same_scope_tool_result() {
        let root = std::env::temp_dir().join(format!(
            "cortex-context-cold-resume-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join("AGENTS.md"), "Current root guidance.").unwrap();
        std::fs::write(root.join("file.rs"), "fixture").unwrap();
        let api = PolicyFixture::default();
        let mut state = ChatState {
            chat_id: Some("10000000-0000-4000-8000-000000000001".into()),
            output_id: Some("20000000-0000-4000-8000-000000000002".into()),
            awaiting_replay_boundary: true,
            workspace_root: Some(root.clone()),
            workspace_instructions: crate::domain::services::workspace::load_for(&root, &root)
                .unwrap(),
            workspace_context_required: true,
            workspace_context_known: false,
            ..Default::default()
        };
        let boundary = StreamEvent {
            id: None,
            name: "replay_boundary".into(),
            message: "Replay boundary".into(),
            data: json!({
                "protocol_version":1,
                "session_id":"10000000-0000-4000-8000-000000000001",
                "output_id":"20000000-0000-4000-8000-000000000002",
                "replay_through":0
            }),
        };
        assert!(state.apply(&boundary).unwrap());
        let fresh = StreamEvent {
            id: Some(1),
            name: "tool_call".into(),
            message: "Tool requested".into(),
            data: json!({
                "call_id":"30000000-0000-4000-8000-000000000003",
                "name":"view_file",
                "arguments":{"path":"file.rs"}
            }),
        };
        assert!(state.apply(&fresh).unwrap());
        let request = state.tool_request.take().unwrap();
        assert!(defer_for_new_target_instructions(&api, &mut state, &request, &root).unwrap());
        assert!(state.workspace_context_known);
        assert!(api.results.lock().unwrap().is_empty());
        assert_eq!(api.context_requests.lock().unwrap().len(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn read_only_denies_effects_before_registration_or_execution() {
        let api = PolicyFixture::default();
        for (name, args) in [
            (
                "run_command",
                json!({"cwd":".","argv":["printf","must not run"]}),
            ),
            (
                "replace_file_content",
                json!({"path":"Cargo.toml","find":"[package]","replace":"replacement"}),
            ),
            (
                "invoke_subagent",
                json!({"role":"coder","task":"Change a file"}),
            ),
        ] {
            let mut state = policy_state(name, args);
            submit_tool_call(
                &api,
                &mut state,
                Some("40000000-0000-4000-8000-000000000004"),
                true,
                ExecutionMode::ReadOnly,
                false,
            )
            .unwrap();
            assert!(state.pending_action.is_none() && state.pending_delegation.is_none());
        }
        assert!(api.request.lock().unwrap().is_none());
        assert_eq!(api.children.load(Ordering::SeqCst), 0);
        let results = api.results.lock().unwrap();
        assert_eq!(results.len(), 3);
        assert!(results.iter().all(|r| r.output.contains("read-only")));
    }

    #[test]
    fn supervised_and_project_commands_wait_but_explicit_full_runs_the_same_command() {
        const SESSION: &str = "40000000-0000-4000-8000-000000000004";
        for mode in [
            ExecutionMode::Supervised,
            ExecutionMode::Project,
            ExecutionMode::Full,
        ] {
            let api = PolicyFixture::default();
            let mut state = policy_state(
                "run_command",
                json!({"cwd":".","argv":["printf","harness-policy-fixture"]}),
            );
            let mut worker = ActionWorker::default();
            submit_tool_call(&api, &mut state, Some(SESSION), true, mode, false).unwrap();
            auto_run_pending_action(&api, &mut state, Some(SESSION), &mut worker).unwrap();
            if mode == ExecutionMode::Full {
                let deadline = Instant::now() + Duration::from_secs(3);
                while state.pending_action.is_some() && Instant::now() < deadline {
                    poll_action_worker(&api, &mut state, &mut worker, None, None);
                    thread::sleep(Duration::from_millis(1));
                }
                assert!(state.pending_action.is_none());
                let results = api.results.lock().unwrap();
                assert_eq!(results.len(), 1);
                assert!(results[0].output.starts_with("exit code: 0"));
                assert!(results[0].output.contains("harness-policy-fixture"));
            } else {
                assert!(state.pending_action.is_some());
                assert!(worker.result.is_none());
                assert!(api.results.lock().unwrap().is_empty());
            }
        }
    }

    #[test]
    fn pending_assessment_blocks_manual_and_autonomous_dispatch_and_failure_requires_review() {
        const SESSION: &str = "40000000-0000-4000-8000-000000000004";
        let api = PolicyFixture::default();
        let mut state = policy_state(
            "run_command",
            json!({"cwd":".","argv":["printf","assessment-fixture"]}),
        );
        submit_tool_call(
            &api,
            &mut state,
            Some(SESSION),
            true,
            ExecutionMode::Full,
            false,
        )
        .unwrap();
        let (gate, sender) = crate::domain::services::command_safety::Gate::controlled_fixture();
        state.pending_action.as_mut().unwrap().assessment = Some(gate);
        assert!(
            !awaiting_action_approval(&state),
            "choice controls must stay hidden while assessment is pending"
        );
        let mut worker = ActionWorker::default();
        auto_run_pending_action(&api, &mut state, Some(SESSION), &mut worker).unwrap();
        assert_eq!(
            answer_pending_action(&api, &mut state, SESSION, true, None, &mut worker),
            Err(ChatFailure::CommandAssessmentPending)
        );
        assert!(worker.thread.is_none() && worker.result.is_none());
        assert!(api.results.lock().unwrap().is_empty());
        sender
            .send(crate::domain::services::command_safety::Result {
                assessment: None,
                summary: "Unavailable".into(),
            })
            .unwrap_or_else(|_| panic!("fixture disconnected"));
        auto_run_pending_action(&api, &mut state, Some(SESSION), &mut worker).unwrap();
        assert!(matches!(
            state.pending_action.as_ref().unwrap().decision,
            ExecutionDecision::Ask { .. }
        ));
        assert!(
            awaiting_action_approval(&state),
            "manual choices become available only after assessment completes"
        );
        assert!(worker.thread.is_none() && worker.result.is_none());
        assert!(api.results.lock().unwrap().is_empty());
    }

    #[test]
    fn completed_assessment_preserves_parent_or_child_label_and_manual_choices() {
        const SESSION: &str = "40000000-0000-4000-8000-000000000004";
        for child in [false, true] {
            let api = PolicyFixture::default();
            let mut state = policy_state(
                "run_command",
                json!({"cwd":".","argv":["printf","assessment-fixture"]}),
            );
            submit_tool_call(
                &api,
                &mut state,
                Some(SESSION),
                true,
                ExecutionMode::Supervised,
                false,
            )
            .unwrap();
            let (gate, sender) =
                crate::domain::services::command_safety::Gate::controlled_fixture();
            state.pending_action.as_mut().unwrap().assessment = Some(gate);
            sender
                .send(crate::domain::services::command_safety::Result {
                    assessment: None,
                    summary: "Manual command review: unavailable".into(),
                })
                .unwrap_or_else(|_| panic!("fixture disconnected"));
            let mut surface = Surface::new(80, 24, false);
            let mut out = Vec::new();
            let mut worker = ActionWorker::default();
            assert!(
                refresh_command_assessment(
                    &api,
                    &mut state,
                    Some(SESSION),
                    &mut worker,
                    &mut surface,
                    &mut out,
                    child
                )
                .unwrap()
            );
            let text = String::from_utf8(out).unwrap();
            assert_eq!(text.contains("Child · Run this command?"), child);
            assert!(text.contains("Run this command?"));
            assert!(awaiting_action_approval(&state));
            assert!(worker.thread.is_none() && api.results.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn auto_run_follows_the_stored_guarded_decision() {
        const SESSION: &str = "40000000-0000-4000-8000-000000000004";
        let api = PolicyFixture::default();
        let mut state = policy_state(
            "run_command",
            json!({"cwd":".","argv":["printf","harness-policy-fixture"]}),
        );
        let mut worker = ActionWorker::default();
        submit_tool_call(
            &api,
            &mut state,
            Some(SESSION),
            true,
            ExecutionMode::Full,
            false,
        )
        .unwrap();
        assert!(matches!(
            state.pending_action.as_ref().unwrap().decision,
            ExecutionDecision::Allow { .. }
        ));
        // A guarded decision that asks must stop auto run, even in full access.
        state.pending_action.as_mut().unwrap().decision = ExecutionDecision::Ask {
            notice: Some(
                crate::domain::models::execution::ExecutionNotice::PackageOrNetworkCommand,
            ),
        };
        auto_run_pending_action(&api, &mut state, Some(SESSION), &mut worker).unwrap();
        assert!(state.pending_action.is_some());
        assert!(worker.result.is_none());
        assert!(api.results.lock().unwrap().is_empty());
    }

    #[test]
    fn a_decision_waits_for_the_user_and_returns_the_choice_as_the_result() {
        let arguments = json!({
            "question":"Which database should the cache use?",
            "recommended":"Keep SQLite",
            "recommended_reason":"One user needs no server.",
            "alternative":"Move to Postgres"
        });
        for (outcome, expected, status) in [
            (
                ChoiceOutcome::Chosen(0),
                "The user chose option 1, the recommended option: Keep SQLite",
                "Option 1",
            ),
            (
                ChoiceOutcome::Chosen(1),
                "The user chose option 2, the alternative: Move to Postgres",
                "Option 2",
            ),
            (
                ChoiceOutcome::Typed("use DuckDB".into()),
                "The user did not choose an option and gave this instruction: use DuckDB",
                "Instruction",
            ),
        ] {
            let api = PolicyFixture::default();
            let mut state = policy_state("request_decision", arguments.clone());
            // Nothing runs and nothing is sent before the answer, in any mode.
            assert_eq!(
                submit_tool_call(&api, &mut state, None, true, ExecutionMode::Full, false).unwrap(),
                None
            );
            assert!(api.results.lock().unwrap().is_empty());
            assert!(api.request.lock().unwrap().is_none(), "no output action");
            assert!(state.pending_action.is_none());
            // A second tool call cannot start while the decision waits.
            let next = StreamEvent {
                id: Some(1),
                name: "tool_call".into(),
                message: "Tool requested".into(),
                data: json!({
                    "call_id":"30000000-0000-4000-8000-000000000009",
                    "name":"view_file",
                    "arguments":{"path":"README.md"}
                }),
            };
            assert!(state.apply(&next).is_err());
            let pending = state.pending_decision.clone().unwrap();
            assert_eq!(pending.decision.recommended, "Keep SQLite");
            state.pending_decision = None;
            answer_decision(&api, &mut state, &pending, &outcome).unwrap();
            let results = api.results.lock().unwrap();
            assert_eq!(results.len(), 1);
            assert_eq!(results[0].output, expected);
            assert_eq!(results[0].name, ToolName::RequestDecision);
            assert_eq!(state.operations.last().unwrap().kind, "Decision");
            assert_eq!(state.operations.last().unwrap().status, status);
        }
        assert!(progress_state_is_live("awaiting_decision"));
    }

    #[test]
    fn an_accepted_decision_result_clears_the_waiting_decision() {
        let api = PolicyFixture::default();
        let mut state = policy_state(
            "request_decision",
            json!({"question":"Q?","recommended":"A","recommended_reason":"R","alternative":"B"}),
        );
        state.active_tool = state.tool_request.clone();
        submit_tool_call(
            &api,
            &mut state,
            None,
            true,
            ExecutionMode::Supervised,
            false,
        )
        .unwrap();
        assert!(state.pending_decision.is_some());
        let accepted = StreamEvent::from_payload(
            Some(1),
            "tool_result_accepted".into(),
            json!({"message":"fixture","data":{
                "protocol_version":1,"session_id":"10000000-0000-4000-8000-000000000001",
                "output_id":"20000000-0000-4000-8000-000000000002",
                "call_id":"30000000-0000-4000-8000-000000000003","name":"request_decision"
            }})
            .to_string()
            .as_bytes(),
        )
        .unwrap();
        state.apply(&accepted).unwrap();
        assert!(state.pending_decision.is_none());
    }

    #[test]
    fn a_rejection_says_nothing_ran_and_carries_the_users_instruction() {
        const SESSION: &str = "40000000-0000-4000-8000-000000000004";
        for note in [None, Some("  use rg in src instead  ")] {
            let api = PolicyFixture::default();
            let mut state = policy_state(
                "run_command",
                json!({"cwd":".","argv":["printf","harness-policy-fixture"]}),
            );
            let mut worker = ActionWorker::default();
            submit_tool_call(
                &api,
                &mut state,
                Some(SESSION),
                true,
                ExecutionMode::Supervised,
                false,
            )
            .unwrap();
            answer_pending_action(&api, &mut state, SESSION, false, note, &mut worker).unwrap();
            assert!(state.pending_action.is_none());
            let results = api.results.lock().unwrap();
            assert_eq!(results.len(), 1);
            let output = &results[0].output;
            assert!(output.starts_with(REJECTED_PREFIX), "{output}");
            assert!(output.contains("Nothing ran"), "{output}");
            match note {
                Some(_) => assert!(
                    output.ends_with("The user said what to do instead: use rg in src instead"),
                    "{output}"
                ),
                None => assert!(output.contains("without asking"), "{output}"),
            }
            assert_eq!(state.operations.last().unwrap().status, "Denied");
        }
    }

    #[test]
    fn supervised_child_is_registered_only_after_the_local_decision() {
        let api = PolicyFixture::default();
        let mut state = policy_state(
            "invoke_subagent",
            json!({"role":"coder","task":"Inspect the project"}),
        );
        submit_tool_call(
            &api,
            &mut state,
            Some("40000000-0000-4000-8000-000000000004"),
            true,
            ExecutionMode::Supervised,
            false,
        )
        .unwrap();
        assert_eq!(api.children.load(Ordering::SeqCst), 0);
        state.tool_request = state.pending_delegation.take();
        submit_tool_call(
            &api,
            &mut state,
            Some("40000000-0000-4000-8000-000000000004"),
            true,
            ExecutionMode::Supervised,
            true,
        )
        .unwrap();
        assert_eq!(api.children.load(Ordering::SeqCst), 1);
        assert!(state.child_id.is_some());
    }

    #[test]
    fn signal_result_is_taken_from_executor_header_not_command_stdout() {
        let mut state = policy_state("run_command", json!({"cwd":".","argv":["test-command"]}));
        let request = state.tool_request.take().unwrap();
        record_cli_operation(
            &mut state,
            &request,
            "terminated by signal: 15\nstdout:\nexit code: 0\nstderr:\nlast diagnostic",
            Duration::from_millis(25),
        );
        assert_eq!(state.operations[0].status, "signal 15");
    }

    #[test]
    fn recovered_acceptance_records_only_its_matching_completed_action() {
        const A: &str = "30000000-0000-4000-8000-000000000003";
        const B: &str = "30000000-0000-4000-8000-000000000004";
        let mut state = policy_state("run_command", json!({"cwd":".","argv":["printf","B"]}));
        let mut request = state.tool_request.take().unwrap();
        request.call_id = B.into();
        state.active_tool = Some(request.clone());
        state
            .accepted_tool_calls
            .push((A.into(), ToolName::RunCommand));
        let api = PolicyFixture::default();
        *api.request.lock().unwrap() = Some(request.clone());
        state.pending_action = Some(crate::domain::services::chat::PendingOutputAction {
            request,
            receipt: api.receipt("claimed"),
            preimage: crate::domain::services::tools::ActionPreimage::Command {
                cwd: std::path::PathBuf::from("."),
            },
            completed_result: Some("exit code: 0\nstdout:\nB".into()),
            assessment: None,
            decision: crate::domain::models::execution::ExecutionDecision::Ask { notice: None },
        });
        let accepted = |id, call| {
            StreamEvent::from_payload(
                Some(id),
                "tool_result_accepted".into(),
                json!({"message":"fixture","data":{
                    "protocol_version":1,"session_id":"10000000-0000-4000-8000-000000000001",
                    "output_id":"20000000-0000-4000-8000-000000000002",
                    "call_id":call,"name":"run_command"
                }})
                .to_string()
                .as_bytes(),
            )
            .unwrap()
        };
        let mut surface = Surface::new(80, 24, false);
        let mut out = Vec::new();
        apply_chat_event(
            &mut state,
            &accepted(1, A),
            Some(Duration::from_millis(12)),
            &mut surface,
            &mut out,
        )
        .unwrap();
        assert!(state.pending_action.is_some());
        assert!(state.operations.is_empty() && out.is_empty());
        apply_chat_event(
            &mut state,
            &accepted(2, B),
            Some(Duration::from_millis(37)),
            &mut surface,
            &mut out,
        )
        .unwrap();
        assert!(state.pending_action.is_none());
        assert_eq!(state.operations.len(), 1);
        assert_eq!(state.operations[0].elapsed_ms, 37);
        assert!(state.operations[0].output.contains('B'));
        let shown = out.len();
        apply_chat_event(
            &mut state,
            &accepted(3, B),
            Some(Duration::from_millis(50)),
            &mut surface,
            &mut out,
        )
        .unwrap();
        assert_eq!(state.operations.len(), 1);
        assert_eq!(out.len(), shown);
    }

    #[test]
    fn cold_process_effect_replay_never_registers_or_posts_a_fabricated_result() {
        for mode in [
            ExecutionMode::ReadOnly,
            ExecutionMode::Supervised,
            ExecutionMode::Project,
            ExecutionMode::Full,
        ] {
            let api = PolicyFixture::default();
            for (name, args) in [
                (
                    "run_command",
                    json!({"cwd":".","argv":["printf","must not run"]}),
                ),
                (
                    "replace_file_content",
                    json!({"path":"Cargo.toml","find":"[package]","replace":"changed"}),
                ),
                (
                    "invoke_subagent",
                    json!({"role":"coder","task":"must not repeat"}),
                ),
            ] {
                let mut state = policy_state(name, args);
                state
                    .replayed_tool_calls
                    .push(state.tool_request.as_ref().unwrap().call_id.clone());
                assert_eq!(
                    submit_tool_call(
                        &api,
                        &mut state,
                        Some("40000000-0000-4000-8000-000000000004"),
                        true,
                        mode,
                        false
                    ),
                    Err(ChatFailure::ExecutionOutcomeUncertain)
                );
                assert!(state.pending_action.is_none() && state.pending_delegation.is_none());
            }
            assert!(api.results.lock().unwrap().is_empty());
            assert!(api.request.lock().unwrap().is_none());
            assert_eq!(api.children.load(Ordering::SeqCst), 0);
        }
    }

    #[test]
    fn unconfirmed_registration_is_not_reported_as_not_executed() {
        let api = PolicyFixture {
            reject_creation: true,
            ..Default::default()
        };
        let mut state = policy_state(
            "replace_file_content",
            json!({"path":"Cargo.toml","find":"not in this file","replace":"replacement"}),
        );
        assert_eq!(
            submit_tool_call(
                &api,
                &mut state,
                Some("40000000-0000-4000-8000-000000000004"),
                true,
                ExecutionMode::Full,
                false
            ),
            Err(ChatFailure::ExecutionOutcomeUncertain)
        );
        assert!(api.results.lock().unwrap().is_empty());
        assert!(state.operations.is_empty());
    }

    #[test]
    fn invoke_subagent_registers_server_child_without_fake_parent_result() {
        use std::sync::Mutex;

        struct ChildApi {
            registered: Mutex<Vec<(String, String, String, String)>>,
            submitted: Mutex<Vec<SubmittedToolResult>>,
        }
        impl ChatApi for ChildApi {
            fn send(&self, _: Option<&str>, _: &str) -> Result<Box<dyn Read + Send>, ChatFailure> {
                Err(ChatFailure::InvalidInput)
            }
            fn register_bound_child(
                &self,
                remote: &str,
                chat: &str,
                output: &str,
                call_id: &str,
            ) -> Result<String, ChatFailure> {
                self.registered.lock().unwrap().push((
                    remote.into(),
                    chat.into(),
                    output.into(),
                    call_id.into(),
                ));
                Ok("50000000-0000-4000-8000-000000000005".into())
            }
            fn submit_tool_result(
                &self,
                chat: &str,
                output: &str,
                result: &crate::domain::models::tools::ToolResult,
            ) -> Result<(), ChatFailure> {
                self.submitted.lock().unwrap().push((
                    chat.into(),
                    output.into(),
                    result.call_id.clone(),
                    result.name.as_str().to_owned(),
                    result.output.clone(),
                ));
                Ok(())
            }
            fn chats(&self) -> Result<Vec<crate::domain::models::chat::ChatSummary>, ChatFailure> {
                Ok(Vec::new())
            }
            fn history(
                &self,
                _: &str,
            ) -> Result<crate::domain::models::chat::ChatPage, ChatFailure> {
                Err(ChatFailure::InvalidInput)
            }
            fn reconnect(
                &self,
                _: &str,
                _: &str,
                _: u64,
            ) -> Result<Box<dyn Read + Send>, ChatFailure> {
                Err(ChatFailure::InvalidInput)
            }
            fn cancel(&self, _: &str, _: &str) -> Result<(), ChatFailure> {
                Ok(())
            }
        }

        let call_id = "30000000-0000-4000-8000-000000000003";
        let api = ChildApi {
            registered: Mutex::new(Vec::new()),
            submitted: Mutex::new(Vec::new()),
        };
        let request = crate::domain::models::tools::ToolRequest::from_event(&json!({
            "call_id":call_id,
            "name":"invoke_subagent",
            "arguments":{"role":"reviewer","task":"Inspect selected workspace"}
        }))
        .unwrap();
        let mut state = ChatState {
            chat_id: Some("10000000-0000-4000-8000-000000000001".into()),
            output_id: Some("20000000-0000-4000-8000-000000000002".into()),
            tool_request: Some(request),
            ..Default::default()
        };

        submit_tool_call(
            &api,
            &mut state,
            Some("40000000-0000-4000-8000-000000000004"),
            true,
            ExecutionMode::Full,
            false,
        )
        .unwrap();

        assert_eq!(
            *api.registered.lock().unwrap(),
            vec![(
                "40000000-0000-4000-8000-000000000004".into(),
                "10000000-0000-4000-8000-000000000001".into(),
                "20000000-0000-4000-8000-000000000002".into(),
                call_id.into()
            )]
        );
        assert_eq!(
            state.child_id.as_deref(),
            Some("50000000-0000-4000-8000-000000000005")
        );
        assert!(api.submitted.lock().unwrap().is_empty());

        let nested_call = "60000000-0000-4000-8000-000000000006";
        let nested_request = crate::domain::models::tools::ToolRequest::from_event(&json!({
            "call_id":nested_call,
            "name":"invoke_subagent",
            "arguments":{"role":"planner","task":"Try to delegate again"}
        }))
        .unwrap();
        let mut child_state = ChatState {
            chat_id: Some("70000000-0000-4000-8000-000000000007".into()),
            output_id: Some("80000000-0000-4000-8000-000000000008".into()),
            tool_request: Some(nested_request),
            ..Default::default()
        };
        submit_tool_call(
            &api,
            &mut child_state,
            Some("40000000-0000-4000-8000-000000000004"),
            false,
            ExecutionMode::Full,
            false,
        )
        .unwrap();
        assert_eq!(api.registered.lock().unwrap().len(), 1);
        let submitted = api.submitted.lock().unwrap();
        assert_eq!(submitted.len(), 1);
        assert_eq!(submitted[0].0, "70000000-0000-4000-8000-000000000007");
        assert_eq!(submitted[0].1, "80000000-0000-4000-8000-000000000008");
        assert_eq!(submitted[0].2, nested_call);
        assert_eq!(submitted[0].3, "invoke_subagent");
        assert!(submitted[0].4.contains("nested child delegation"));
    }

    #[test]
    fn bound_child_uses_actual_bare_lifecycle_dto_and_child_chat_sse() {
        struct ChildStreamApi {
            terminal: &'static str,
        }
        const REMOTE: &str = "40000000-0000-4000-8000-000000000004";
        const PARENT_CHAT: &str = "10000000-0000-4000-8000-000000000001";
        const PARENT_OUTPUT: &str = "20000000-0000-4000-8000-000000000002";
        const CALL: &str = "30000000-0000-4000-8000-000000000003";
        const CHILD: &str = "50000000-0000-4000-8000-000000000005";
        const CHILD_CHAT: &str = "70000000-0000-4000-8000-000000000007";
        const CHILD_OUTPUT: &str = "80000000-0000-4000-8000-000000000008";
        fn lifecycle_frame(
            seq: u64,
            kind: &str,
            message: Option<&str>,
            result: Option<&str>,
            error_code: Option<&str>,
        ) -> String {
            let event_id = format!("90000000-0000-4000-8000-{seq:012}");
            let payload = json!({
                "seq": seq,
                "event_id": event_id,
                "kind": kind,
                "message": message,
                "result": result,
                "error_code": error_code,
                "action_id": null,
                "action_kind": null,
                "payload_digest": null,
                "display": null,
                "approved": null,
                "created_at": "2026-11-26T00:00:00Z"
            });
            format!("id: {seq}\nevent: {kind}\ndata: {payload}\n\n")
        }

        struct FragmentedReader {
            cursor: Cursor<Vec<u8>>,
            max_chunk: usize,
        }
        impl Read for FragmentedReader {
            fn read(&mut self, target: &mut [u8]) -> io::Result<usize> {
                let length = target.len().min(self.max_chunk);
                self.cursor.read(&mut target[..length])
            }
        }

        impl ChatApi for ChildStreamApi {
            fn send(&self, _: Option<&str>, _: &str) -> Result<Box<dyn Read + Send>, ChatFailure> {
                Err(ChatFailure::InvalidInput)
            }
            fn bound_child_detail(
                &self,
                _: &str,
                child: &str,
            ) -> Result<crate::domain::services::chat::BoundChildDetail, ChatFailure> {
                Ok(crate::domain::services::chat::BoundChildDetail {
                    child_id: child.into(),
                    parent_chat_session_id: Some(PARENT_CHAT.into()),
                    parent_output_id: Some(PARENT_OUTPUT.into()),
                    parent_call_id: Some(CALL.into()),
                    child_chat_session_id: Some(CHILD_CHAT.into()),
                    child_output_id: Some(CHILD_OUTPUT.into()),
                    status: "running".into(),
                })
            }
            fn bound_child_events(
                &self,
                _: &str,
                _: &str,
                after: u64,
            ) -> Result<Box<dyn Read + Send>, ChatFailure> {
                assert_eq!(after, 0);
                let sse = [
                    lifecycle_frame(1, "queued", None, None, None),
                    lifecycle_frame(2, "progress", Some("processing ไทย"), None, None),
                    lifecycle_frame(
                        3,
                        self.terminal,
                        None,
                        (self.terminal == "completed").then_some("finished"),
                        (self.terminal == "failed").then_some("fixture"),
                    ),
                ]
                .concat();
                Ok(Box::new(FragmentedReader {
                    cursor: Cursor::new(sse.into_bytes()),
                    max_chunk: 3,
                }))
            }
            fn chats(&self) -> Result<Vec<crate::domain::models::chat::ChatSummary>, ChatFailure> {
                Ok(Vec::new())
            }
            fn history(
                &self,
                _: &str,
            ) -> Result<crate::domain::models::chat::ChatPage, ChatFailure> {
                Err(ChatFailure::InvalidInput)
            }
            fn reconnect(
                &self,
                chat: &str,
                output: &str,
                _: u64,
            ) -> Result<Box<dyn Read + Send>, ChatFailure> {
                assert_eq!(chat, CHILD_CHAT);
                assert_eq!(output, CHILD_OUTPUT);
                let sse = format!(
                    "id: 1\nevent: tool_call\ndata: {{\"message\":\"Tool requested\",\"data\":{{\"call_id\":\"{CALL}\",\"name\":\"view_file\",\"arguments\":{{\"path\":\"README.md\",\"start_line\":1}}}}}}\n\nid: 2\nevent: done\ndata: {{\"message\":\"Done\",\"data\":{{\"session_id\":\"{CHILD_CHAT}\",\"output_id\":\"{CHILD_OUTPUT}\",\"total_ms\":10}}}}\n\n"
                );
                Ok(Box::new(Cursor::new(sse.into_bytes())))
            }
            fn cancel(&self, _: &str, _: &str) -> Result<(), ChatFailure> {
                Ok(())
            }
        }

        for terminal in ["completed", "failed", "cancelled"] {
            let mut tracker = begin_bound_child_tracker(
                Arc::new(ChildStreamApi { terminal }),
                REMOTE.into(),
                CHILD.into(),
                PARENT_CHAT.into(),
                PARENT_OUTPUT.into(),
                CALL.into(),
            );
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut bound = false;
            let mut tool_call = false;
            let mut output_done = false;
            let mut queued = false;
            let mut progress = false;
            let mut lifecycle_done = false;
            while Instant::now() < deadline
                && !(bound && tool_call && output_done && queued && progress && lifecycle_done)
            {
                match tracker.receiver.recv_timeout(Duration::from_millis(100)) {
                    Ok(BoundChildMessage::Bound(chat, output)) => {
                        assert_eq!(chat, CHILD_CHAT);
                        assert_eq!(output, CHILD_OUTPUT);
                        bound = true;
                    }
                    Ok(BoundChildMessage::Output(event)) if event.name == "tool_call" => {
                        assert_eq!(event.data["call_id"], CALL);
                        tool_call = true;
                    }
                    Ok(BoundChildMessage::Output(event)) if event.name == "done" => {
                        output_done = true;
                    }
                    Ok(BoundChildMessage::Lifecycle(event)) if event.name == "queued" => {
                        assert!(event.data["message"].is_null());
                        queued = true;
                    }
                    Ok(BoundChildMessage::Lifecycle(event)) if event.name == "progress" => {
                        assert_eq!(event.message, "processing ไทย");
                        progress = true;
                    }
                    Ok(BoundChildMessage::Lifecycle(event)) if event.name == terminal => {
                        assert_eq!(event.id, Some(3));
                        assert_eq!(
                            event.data["result"],
                            if terminal == "completed" {
                                json!("finished")
                            } else {
                                json!(null)
                            }
                        );
                        assert_eq!(
                            event.data["error_code"],
                            if terminal == "failed" {
                                json!("fixture")
                            } else {
                                json!(null)
                            }
                        );
                        tracker.terminal = observe_child_lifecycle(&mut tracker, &event);
                        lifecycle_done = true;
                    }
                    Ok(BoundChildMessage::Error(error)) => {
                        panic!("child tracker failed: {error}")
                    }
                    Ok(_) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            assert!(bound && tool_call && output_done && queued && progress && lifecycle_done);
            assert!(tracker.terminal);
        }
    }

    #[test]
    fn child_lifecycle_reconnects_after_transport_eof_and_confirms_cancel_terminal() {
        struct RecoveryApi {
            cancelled: Arc<AtomicBool>,
            cursors: std::sync::Mutex<Vec<u64>>,
            reconnected: mpsc::Sender<()>,
        }
        const REMOTE: &str = "40000000-0000-4000-8000-000000000004";
        const PARENT_CHAT: &str = "10000000-0000-4000-8000-000000000001";
        const PARENT_OUTPUT: &str = "20000000-0000-4000-8000-000000000002";
        const CALL: &str = "30000000-0000-4000-8000-000000000003";
        const CHILD: &str = "50000000-0000-4000-8000-000000000005";

        impl ChatApi for RecoveryApi {
            fn send(&self, _: Option<&str>, _: &str) -> Result<Box<dyn Read + Send>, ChatFailure> {
                Err(ChatFailure::InvalidInput)
            }
            fn bound_child_detail(
                &self,
                _: &str,
                child: &str,
            ) -> Result<crate::domain::services::chat::BoundChildDetail, ChatFailure> {
                Ok(crate::domain::services::chat::BoundChildDetail {
                    child_id: child.into(),
                    parent_chat_session_id: Some(PARENT_CHAT.into()),
                    parent_output_id: Some(PARENT_OUTPUT.into()),
                    parent_call_id: Some(CALL.into()),
                    child_chat_session_id: None,
                    child_output_id: None,
                    status: if self.cancelled.load(Ordering::Acquire) {
                        "cancelled"
                    } else {
                        "queued"
                    }
                    .into(),
                })
            }
            fn bound_child_events(
                &self,
                _: &str,
                _: &str,
                after: u64,
            ) -> Result<Box<dyn Read + Send>, ChatFailure> {
                self.cursors.lock().unwrap().push(after);
                if after == 1 {
                    let _ = self.reconnected.send(());
                }
                let frames = if after == 0 {
                    let payload = json!({
                        "seq":1,
                        "event_id":"90000000-0000-4000-8000-000000000001",
                        "kind":"queued",
                        "message":null,
                        "result":null,
                        "error_code":null,
                        "action_id":null,
                        "action_kind":null,
                        "payload_digest":null,
                        "display":null,
                        "approved":null,
                        "created_at":"2026-11-26T00:00:00Z"
                    });
                    format!("id: 1\nevent: queued\ndata: {payload}\n\n")
                } else if self.cancelled.load(Ordering::Acquire) {
                    let payload = json!({
                        "seq":2,
                        "event_id":"90000000-0000-4000-8000-000000000002",
                        "kind":"cancelled",
                        "message":null,
                        "result":null,
                        "error_code":null,
                        "action_id":null,
                        "action_kind":null,
                        "payload_digest":null,
                        "display":null,
                        "approved":null,
                        "created_at":"2026-11-26T00:00:00Z"
                    });
                    format!("id: 2\nevent: cancelled\ndata: {payload}\n\n")
                } else {
                    String::new()
                };
                Ok(Box::new(Cursor::new(frames.into_bytes())))
            }
            fn chats(&self) -> Result<Vec<crate::domain::models::chat::ChatSummary>, ChatFailure> {
                Ok(Vec::new())
            }
            fn history(
                &self,
                _: &str,
            ) -> Result<crate::domain::models::chat::ChatPage, ChatFailure> {
                Err(ChatFailure::InvalidInput)
            }
            fn reconnect(
                &self,
                _: &str,
                _: &str,
                _: u64,
            ) -> Result<Box<dyn Read + Send>, ChatFailure> {
                Err(ChatFailure::InvalidInput)
            }
            fn cancel(&self, _: &str, _: &str) -> Result<(), ChatFailure> {
                self.cancelled.store(true, Ordering::Release);
                Ok(())
            }
        }

        let (reconnected_tx, reconnected_rx) = mpsc::channel();
        let api = Arc::new(RecoveryApi {
            cancelled: Arc::new(AtomicBool::new(false)),
            cursors: std::sync::Mutex::new(Vec::new()),
            reconnected: reconnected_tx,
        });
        let mut tracker = begin_bound_child_tracker(
            api.clone(),
            REMOTE.into(),
            CHILD.into(),
            PARENT_CHAT.into(),
            PARENT_OUTPUT.into(),
            CALL.into(),
        );
        assert!(matches!(
            tracker.receiver.recv_timeout(Duration::from_secs(2)),
            Ok(BoundChildMessage::Lifecycle(StreamEvent { ref name, .. })) if name == "queued"
        ));

        // Observe the EOF reconnect before cancelling. Cancellation is also allowed to
        // finish from the detail endpoint, so cancelling at the first queued event
        // races that legitimate terminal path instead of testing reconnect recovery.
        reconnected_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("child lifecycle must reconnect from its accepted cursor");
        // The parent cancellation is requested while child lifecycle is still nonterminal.
        api.cancel(PARENT_CHAT, PARENT_OUTPUT).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut terminal = false;
        while Instant::now() < deadline && !terminal {
            match tracker.receiver.recv_timeout(Duration::from_millis(100)) {
                Ok(BoundChildMessage::Lifecycle(event)) if event.name == "cancelled" => {
                    tracker.terminal = observe_child_lifecycle(&mut tracker, &event);
                    terminal = true;
                }
                Ok(BoundChildMessage::ConfirmedTerminal(status)) if status == "cancelled" => {
                    tracker.terminal = true;
                    terminal = true;
                }
                Ok(BoundChildMessage::Error(error)) => panic!("child tracker failed: {error}"),
                Ok(_) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        assert!(terminal && tracker.terminal);
        let cursors = api.cursors.lock().unwrap();
        assert_eq!(cursors.first(), Some(&0));
        assert!(cursors.contains(&1));
    }

    #[test]
    fn bound_child_detail_rejects_a_foreign_parent_session_or_call() {
        let detail = crate::domain::services::chat::BoundChildDetail {
            child_id: "50000000-0000-4000-8000-000000000005".into(),
            parent_chat_session_id: Some("10000000-0000-4000-8000-000000000001".into()),
            parent_output_id: Some("20000000-0000-4000-8000-000000000002".into()),
            parent_call_id: Some("30000000-0000-4000-8000-000000000003".into()),
            child_chat_session_id: None,
            child_output_id: None,
            status: "queued".into(),
        };
        assert!(
            verify_child_binding(
                &detail,
                "50000000-0000-4000-8000-000000000005",
                "10000000-0000-4000-8000-000000000001",
                "20000000-0000-4000-8000-000000000002",
                "30000000-0000-4000-8000-000000000003"
            )
            .is_ok()
        );
        assert_eq!(
            verify_child_binding(
                &detail,
                "50000000-0000-4000-8000-000000000005",
                "90000000-0000-4000-8000-000000000009",
                "20000000-0000-4000-8000-000000000002",
                "30000000-0000-4000-8000-000000000003"
            ),
            Err(ChatFailure::InvalidResponse)
        );
        assert_eq!(
            verify_child_binding(
                &detail,
                "50000000-0000-4000-8000-000000000005",
                "10000000-0000-4000-8000-000000000001",
                "20000000-0000-4000-8000-000000000002",
                "60000000-0000-4000-8000-000000000006"
            ),
            Err(ChatFailure::InvalidResponse)
        );
    }

    #[test]
    fn parent_completion_waits_for_child_failure_or_cancel_terminal_event() {
        let (_sender, receiver) = mpsc::channel();
        let mut tracker = BoundChildTracker {
            receiver,
            stop: Arc::new(AtomicBool::new(false)),
            terminal: false,
        };
        assert!(!parent_can_finish(true, Some(&tracker)));
        for status in ["failed", "cancelled"] {
            let event = StreamEvent {
                id: Some(1),
                name: status.into(),
                message: status.into(),
                data: json!({}),
            };
            assert!(observe_child_lifecycle(&mut tracker, &event));
            assert!(parent_can_finish(true, Some(&tracker)));
            tracker.terminal = false;
        }
        assert!(parent_can_finish(true, None));
    }

    #[test]
    fn parent_event_pump_keeps_done_turn_active_after_sender_drop_until_child_terminal() {
        let (sender, receiver) = mpsc::channel();
        sender
            .send(Ok(StreamEvent {
                id: Some(1),
                name: "done".into(),
                message: "complete".into(),
                data: json!({
                    "session_id":"10000000-0000-4000-8000-000000000001",
                    "output_id":"20000000-0000-4000-8000-000000000002",
                    "total_ms":12
                }),
            }))
            .unwrap();
        drop(sender);

        let mut parent_state = ChatState::default();
        let mut child_terminal = false;
        let (_child_sender, child_receiver) = mpsc::channel();
        let mut child_tracker = BoundChildTracker {
            receiver: child_receiver,
            stop: Arc::new(AtomicBool::new(false)),
            terminal: false,
        };
        let mut parent_pump = ParentEventPump::default();
        let parent_done_pending = match parent_pump.poll(&receiver, !child_terminal) {
            ParentEventPoll::Event(Ok(event)) => {
                assert!(parent_state.apply(&event).unwrap());
                parent_state.complete
            }
            other => panic!("expected parent done event, got {}", poll_name(&other)),
        };
        assert!(parent_done_pending);
        assert!(parent_state.complete);

        assert!(matches!(
            parent_pump.poll(&receiver, !child_terminal),
            ParentEventPoll::WaitingForChild
        ));
        assert!(!parent_can_finish(
            parent_done_pending,
            Some(&child_tracker)
        ));

        child_terminal = true;
        child_tracker.terminal = child_terminal;
        assert!(matches!(
            parent_pump.poll(&receiver, !child_terminal),
            ParentEventPoll::Disconnected
        ));
        assert!(parent_can_finish(parent_done_pending, Some(&child_tracker)));
    }

    #[test]
    fn consecutive_remote_turns_keep_answer_and_terminal_ids_separate() {
        let (sender, receiver) = mpsc::sync_channel(8);
        let publisher = RemotePublisher {
            sender,
            failed: Arc::new(AtomicBool::new(false)),
        };
        for (turn_id, answer) in [
            (
                "20000000-0000-4000-8000-000000000002",
                "answer for first turn",
            ),
            (
                "70000000-0000-4000-8000-000000000007",
                "answer for second turn",
            ),
        ] {
            let context = RemoteTurnContext::new(None, None);
            let receipt = StreamEvent {
                id: Some(1),
                name: "stage".into(),
                message: "accepted".into(),
                data: json!({
                    "stage":"accept",
                    "status":"started",
                    "session_id":"10000000-0000-4000-8000-000000000001",
                    "output_id":turn_id
                }),
            };
            assert_eq!(context.observe_event(&receipt).as_deref(), Some(turn_id));
            publish_turn_event(
                Some(&publisher),
                RemoteEventKind::AnswerPart,
                json!({"text":answer}),
                context.turn_id().as_deref(),
            );
            context.record(RemoteTurnOutcome::Complete {
                session_id: receipt.data["session_id"].as_str().map(str::to_owned),
                output_id: Some(turn_id.to_owned()),
                total_ms: Some(25),
            });
            let mut finish_pending = false;
            let mut no_receiver = None;
            let mut no_child = None;
            let mut no_child_state = None;
            assert!(cleanup_remote_turn(
                &mut finish_pending,
                true,
                &mut no_receiver,
                &mut no_child,
                &mut no_child_state,
                Some(&publisher),
                Some(&context),
            ));
        }

        let events = std::iter::from_fn(|| receiver.try_recv().ok()).collect::<Vec<_>>();
        assert_eq!(events.len(), 4);
        assert!(matches!(
            &events[0],
            PublishMessage::Event(RemoteEventKind::AnswerPart, payload)
                if payload["turn_id"] == "20000000-0000-4000-8000-000000000002"
                    && payload["text"] == "answer for first turn"
        ));
        assert!(matches!(
            &events[1],
            PublishMessage::Terminal(payload)
                if payload["turn_id"] == "20000000-0000-4000-8000-000000000002"
                    && payload["status"] == "complete"
        ));
        assert!(matches!(
            &events[2],
            PublishMessage::Event(RemoteEventKind::AnswerPart, payload)
                if payload["turn_id"] == "70000000-0000-4000-8000-000000000007"
                    && payload["text"] == "answer for second turn"
        ));
        assert!(matches!(
            &events[3],
            PublishMessage::Terminal(payload)
                if payload["turn_id"] == "70000000-0000-4000-8000-000000000007"
                    && payload["status"] == "complete"
        ));
    }

    #[test]
    fn initial_reconnect_publishes_bound_answer_and_waits_for_cleanup() {
        const CHAT: &str = "10000000-0000-4000-8000-000000000001";
        const OUTPUT: &str = "20000000-0000-4000-8000-000000000002";

        struct ResumeApi;
        impl ChatApi for ResumeApi {
            fn send(&self, _: Option<&str>, _: &str) -> Result<Box<dyn Read + Send>, ChatFailure> {
                Err(ChatFailure::InvalidInput)
            }
            fn chats(&self) -> Result<Vec<crate::domain::models::chat::ChatSummary>, ChatFailure> {
                Ok(Vec::new())
            }
            fn history(&self, _: &str) -> Result<ChatPage, ChatFailure> {
                Err(ChatFailure::InvalidInput)
            }
            fn reconnect(
                &self,
                chat: &str,
                output: &str,
                after: u64,
            ) -> Result<Box<dyn Read + Send>, ChatFailure> {
                assert_eq!((chat, output, after), (CHAT, OUTPUT, 0));
                let frames = [
                    (
                        1,
                        "stage",
                        json!({"stage":"answer","status":"started"}),
                        "resuming",
                    ),
                    (2, "token", json!({"text":"resumed answer"}), "answer"),
                    (
                        3,
                        "done",
                        json!({"session_id":CHAT,"output_id":OUTPUT,"total_ms":80}),
                        "complete",
                    ),
                ];
                let bytes = frames
                    .into_iter()
                    .map(|(id, name, data, message)| {
                        format!(
                            "id: {id}\nevent: {name}\ndata: {}\n\n",
                            json!({"message":message,"data":data})
                        )
                    })
                    .collect::<String>()
                    .into_bytes();
                Ok(Box::new(Cursor::new(bytes)))
            }
            fn cancel(&self, _: &str, _: &str) -> Result<(), ChatFailure> {
                Ok(())
            }
        }

        let (publish_sender, publish_receiver) = mpsc::sync_channel(8);
        let publisher = RemotePublisher {
            sender: publish_sender,
            failed: Arc::new(AtomicBool::new(false)),
        };
        let context = RemoteTurnContext::new(Some(OUTPUT), None);
        let (sender, receiver) = mpsc::channel();
        spawn_reconnect_turn(
            Arc::new(ResumeApi),
            CHAT.into(),
            OUTPUT.into(),
            Some(publisher.clone()),
            Some(context.clone()),
            None,
            sender,
        );
        let mut saw_done = false;
        while let Ok(Ok(event)) = receiver.recv_timeout(Duration::from_secs(2)) {
            saw_done |= event.name == "done";
            if saw_done {
                break;
            }
        }
        assert!(saw_done);
        let progress_and_answer =
            std::iter::from_fn(|| publish_receiver.try_recv().ok()).collect::<Vec<_>>();
        assert!(progress_and_answer.iter().any(|message| matches!(
            message,
            PublishMessage::Event(RemoteEventKind::Progress, payload)
                if payload["turn_id"] == OUTPUT
        )));
        assert!(progress_and_answer.iter().any(|message| matches!(
            message,
            PublishMessage::Event(RemoteEventKind::AnswerPart, payload)
                if payload["turn_id"] == OUTPUT && payload["text"] == "resumed answer"
        )));
        assert!(
            progress_and_answer
                .iter()
                .all(|message| !matches!(message, PublishMessage::Terminal(_payload)))
        );

        let mut finish_pending = false;
        let mut no_receiver = None;
        let mut no_child = None;
        let mut no_child_state = None;
        assert!(cleanup_remote_turn(
            &mut finish_pending,
            true,
            &mut no_receiver,
            &mut no_child,
            &mut no_child_state,
            Some(&publisher),
            Some(&context),
        ));
        assert!(matches!(
            publish_receiver.try_recv(),
            Ok(PublishMessage::Terminal(payload))
                if payload["turn_id"] == OUTPUT && payload["status"] == "complete"
        ));
        assert!(publish_receiver.try_recv().is_err());
    }

    #[test]
    fn send_failure_before_stream_publishes_one_unbound_terminal_at_common_cleanup() {
        struct SendErrorApi;
        impl ChatApi for SendErrorApi {
            fn send(&self, _: Option<&str>, _: &str) -> Result<Box<dyn Read + Send>, ChatFailure> {
                Err(ChatFailure::Connection)
            }
            fn chats(&self) -> Result<Vec<crate::domain::models::chat::ChatSummary>, ChatFailure> {
                Ok(Vec::new())
            }
            fn history(&self, _: &str) -> Result<ChatPage, ChatFailure> {
                Err(ChatFailure::InvalidInput)
            }
            fn reconnect(
                &self,
                _: &str,
                _: &str,
                _: u64,
            ) -> Result<Box<dyn Read + Send>, ChatFailure> {
                Err(ChatFailure::Connection)
            }
            fn cancel(&self, _: &str, _: &str) -> Result<(), ChatFailure> {
                Ok(())
            }
        }

        let (publish_sender, publish_receiver) = mpsc::sync_channel(8);
        let publisher = RemotePublisher {
            sender: publish_sender,
            failed: Arc::new(AtomicBool::new(false)),
        };
        let context = RemoteTurnContext::new(None, None);
        let mut receiver = Some(begin_turn_with_context(
            Arc::new(SendErrorApi),
            None,
            "unaccepted prompt".into(),
            Vec::new(),
            Some(publisher.clone()),
            Some(context.clone()),
            None,
        ));
        let mut parent_pump = ParentEventPump::default();
        let deadline = Instant::now() + Duration::from_secs(2);
        let failure = loop {
            match parent_pump.poll(receiver.as_ref().unwrap(), false) {
                ParentEventPoll::Event(Err(error)) => break error,
                ParentEventPoll::Empty if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(5));
                }
                other => panic!(
                    "expected pre-stream send failure, got {}",
                    poll_name(&other)
                ),
            }
        };
        assert_eq!(failure, ChatFailure::Connection);
        assert!(matches!(parent_pump.fail(false), ParentEventPoll::Failed));
        assert!(context.turn_id().is_none());

        let mut finish_pending = false;
        let mut child_tracker = None;
        let mut child_state = None;
        assert!(cleanup_remote_turn(
            &mut finish_pending,
            true,
            &mut receiver,
            &mut child_tracker,
            &mut child_state,
            Some(&publisher),
            Some(&context),
        ));
        assert!(receiver.is_none());
        assert!(matches!(
            publish_receiver.try_recv(),
            Ok(PublishMessage::Terminal(payload))
                if payload["status"] == "incomplete"
                    && payload.get("turn_id").is_none()
        ));
        assert!(cleanup_remote_turn(
            &mut finish_pending,
            true,
            &mut receiver,
            &mut child_tracker,
            &mut child_state,
            Some(&publisher),
            Some(&context),
        ));
        assert!(
            publish_receiver.try_recv().is_err(),
            "terminal is emitted once"
        );
    }

    #[test]
    fn reconnect_failure_publishes_bound_incomplete_terminal_at_common_cleanup() {
        const CHAT: &str = "10000000-0000-4000-8000-000000000001";
        const OUTPUT: &str = "20000000-0000-4000-8000-000000000002";

        struct ReconnectErrorApi;
        impl ChatApi for ReconnectErrorApi {
            fn send(&self, _: Option<&str>, _: &str) -> Result<Box<dyn Read + Send>, ChatFailure> {
                Err(ChatFailure::InvalidInput)
            }
            fn chats(&self) -> Result<Vec<crate::domain::models::chat::ChatSummary>, ChatFailure> {
                Ok(Vec::new())
            }
            fn history(&self, _: &str) -> Result<ChatPage, ChatFailure> {
                Err(ChatFailure::InvalidInput)
            }
            fn reconnect(
                &self,
                _: &str,
                _: &str,
                _: u64,
            ) -> Result<Box<dyn Read + Send>, ChatFailure> {
                Err(ChatFailure::Connection)
            }
            fn cancel(&self, _: &str, _: &str) -> Result<(), ChatFailure> {
                Ok(())
            }
        }

        let (publish_sender, publish_receiver) = mpsc::sync_channel(8);
        let publisher = RemotePublisher {
            sender: publish_sender,
            failed: Arc::new(AtomicBool::new(false)),
        };
        let context = RemoteTurnContext::new(Some(OUTPUT), None);
        let (sender, receiver) = mpsc::channel();
        spawn_reconnect_turn(
            Arc::new(ReconnectErrorApi),
            CHAT.into(),
            OUTPUT.into(),
            Some(publisher.clone()),
            Some(context.clone()),
            None,
            sender,
        );
        let mut receiver = Some(receiver);
        let mut parent_pump = ParentEventPump::default();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match parent_pump.poll(receiver.as_ref().unwrap(), false) {
                ParentEventPoll::Event(Err(ChatFailure::Connection)) => break,
                ParentEventPoll::Empty if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(5));
                }
                other => panic!("expected reconnect failure, got {}", poll_name(&other)),
            }
        }
        assert!(matches!(parent_pump.fail(false), ParentEventPoll::Failed));
        assert_eq!(context.turn_id().as_deref(), Some(OUTPUT));

        let mut finish_pending = false;
        let mut child_tracker = None;
        let mut child_state = None;
        assert!(cleanup_remote_turn(
            &mut finish_pending,
            true,
            &mut receiver,
            &mut child_tracker,
            &mut child_state,
            Some(&publisher),
            Some(&context),
        ));
        assert!(receiver.is_none());
        assert!(matches!(
            publish_receiver.try_recv(),
            Ok(PublishMessage::Terminal(payload))
                if payload["turn_id"] == OUTPUT && payload["status"] == "incomplete"
        ));
        assert!(publish_receiver.try_recv().is_err());
    }

    #[test]
    fn tool_result_submit_failure_waits_for_live_child_before_fallback_terminal() {
        use std::sync::atomic::{AtomicBool as TestAtomicBool, AtomicUsize};

        const REMOTE: &str = "40000000-0000-4000-8000-000000000004";
        const CHILD: &str = "50000000-0000-4000-8000-000000000005";
        const CHAT: &str = "10000000-0000-4000-8000-000000000001";
        const OUTPUT: &str = "20000000-0000-4000-8000-000000000002";
        const CHILD_CHAT: &str = "60000000-0000-4000-8000-000000000006";
        const CHILD_OUTPUT: &str = "70000000-0000-4000-8000-000000000007";
        const CALL: &str = "30000000-0000-4000-8000-000000000003";

        struct LiveChildApi {
            terminal: TestAtomicBool,
            detail_reads: AtomicUsize,
        }
        impl ChatApi for LiveChildApi {
            fn send(&self, _: Option<&str>, _: &str) -> Result<Box<dyn Read + Send>, ChatFailure> {
                Err(ChatFailure::InvalidInput)
            }
            fn chats(&self) -> Result<Vec<crate::domain::models::chat::ChatSummary>, ChatFailure> {
                Ok(Vec::new())
            }
            fn history(&self, _: &str) -> Result<ChatPage, ChatFailure> {
                Err(ChatFailure::InvalidInput)
            }
            fn reconnect(
                &self,
                _: &str,
                _: &str,
                _: u64,
            ) -> Result<Box<dyn Read + Send>, ChatFailure> {
                Err(ChatFailure::InvalidInput)
            }
            fn cancel(&self, _: &str, _: &str) -> Result<(), ChatFailure> {
                Ok(())
            }
            fn bound_child_events(
                &self,
                _: &str,
                _: &str,
                _: u64,
            ) -> Result<Box<dyn Read + Send>, ChatFailure> {
                Ok(Box::new(Cursor::new(Vec::<u8>::new())))
            }
            fn bound_child_detail(
                &self,
                _: &str,
                child: &str,
            ) -> Result<crate::domain::services::chat::BoundChildDetail, ChatFailure> {
                self.detail_reads.fetch_add(1, Ordering::AcqRel);
                Ok(crate::domain::services::chat::BoundChildDetail {
                    child_id: child.into(),
                    parent_chat_session_id: Some(CHAT.into()),
                    parent_output_id: Some(OUTPUT.into()),
                    parent_call_id: Some(CALL.into()),
                    child_chat_session_id: Some(CHILD_CHAT.into()),
                    child_output_id: Some(CHILD_OUTPUT.into()),
                    status: if self.terminal.load(Ordering::Acquire) {
                        "completed"
                    } else {
                        "running"
                    }
                    .into(),
                })
            }
        }

        let api = Arc::new(LiveChildApi {
            terminal: TestAtomicBool::new(false),
            detail_reads: AtomicUsize::new(0),
        });
        let mut child_tracker = Some(begin_bound_child_tracker(
            api.clone(),
            REMOTE.into(),
            CHILD.into(),
            CHAT.into(),
            OUTPUT.into(),
            CALL.into(),
        ));
        let detail_deadline = Instant::now() + Duration::from_secs(2);
        while api.detail_reads.load(Ordering::Acquire) == 0 && Instant::now() < detail_deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(api.detail_reads.load(Ordering::Acquire) > 0);

        let request = crate::domain::models::tools::ToolRequest::from_event(&json!({
            "call_id":"30000000-0000-4000-8000-000000000009",
            "name":"view_file",
            "arguments":{"path":"Cargo.toml","start_line":1}
        }))
        .unwrap();
        let mut state = ChatState {
            chat_id: Some(CHAT.into()),
            output_id: Some(OUTPUT.into()),
            child_id: Some(CHILD.into()),
            child_call_id: Some(CALL.into()),
            tool_request: Some(request),
            ..Default::default()
        };
        assert!(
            submit_tool_call(
                api.as_ref(),
                &mut state,
                Some(REMOTE),
                true,
                ExecutionMode::Full,
                false
            )
            .is_err()
        );

        let (publish_sender, publish_receiver) = mpsc::sync_channel(8);
        let publisher = RemotePublisher {
            sender: publish_sender,
            failed: Arc::new(AtomicBool::new(false)),
        };
        let context = RemoteTurnContext::new(Some(OUTPUT), None);
        let (parent_sender, parent_receiver) = mpsc::channel();
        drop(parent_sender);
        let mut receiver = Some(parent_receiver);
        let mut parent_pump = ParentEventPump::default();
        assert!(matches!(
            parent_pump.fail(true),
            ParentEventPoll::WaitingForChild
        ));
        let mut finish_pending = false;
        let mut child_state = Some(ChatState::default());
        assert!(!cleanup_remote_turn(
            &mut finish_pending,
            true,
            &mut receiver,
            &mut child_tracker,
            &mut child_state,
            Some(&publisher),
            Some(&context),
        ));
        assert!(receiver.is_some());
        assert!(child_tracker.is_some());
        assert!(publish_receiver.try_recv().is_err());

        api.terminal.store(true, Ordering::Release);
        let terminal_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < terminal_deadline && !child_tracker.as_ref().unwrap().terminal {
            match child_tracker
                .as_ref()
                .unwrap()
                .receiver
                .recv_timeout(Duration::from_millis(50))
            {
                Ok(BoundChildMessage::ConfirmedTerminal(status)) => {
                    assert_eq!(status, "completed");
                    child_tracker.as_mut().unwrap().terminal = true;
                }
                Ok(BoundChildMessage::Lifecycle(event)) => {
                    let tracker = child_tracker.as_mut().unwrap();
                    tracker.terminal = observe_child_lifecycle(tracker, &event);
                }
                Ok(
                    BoundChildMessage::Error(_)
                    | BoundChildMessage::Bound(_, _)
                    | BoundChildMessage::Output(_),
                )
                | Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        assert!(child_tracker.as_ref().unwrap().terminal);
        assert!(matches!(parent_pump.fail(false), ParentEventPoll::Failed));
        assert!(cleanup_remote_turn(
            &mut finish_pending,
            true,
            &mut receiver,
            &mut child_tracker,
            &mut child_state,
            Some(&publisher),
            Some(&context),
        ));
        assert!(receiver.is_none());
        assert!(child_tracker.is_none());
        assert!(child_state.is_none());
        assert!(matches!(
            publish_receiver.try_recv(),
            Ok(PublishMessage::Terminal(payload))
                if payload["turn_id"] == OUTPUT && payload["status"] == "incomplete"
        ));
        assert!(
            publish_receiver.try_recv().is_err(),
            "terminal is emitted once"
        );
    }

    #[test]
    fn parent_receiver_error_keeps_child_tracking_until_terminal_confirmation() {
        use std::sync::atomic::{AtomicBool as TestAtomicBool, AtomicUsize};

        const REMOTE: &str = "40000000-0000-4000-8000-000000000004";
        const CHILD: &str = "50000000-0000-4000-8000-000000000005";
        const PARENT_CHAT: &str = "10000000-0000-4000-8000-000000000001";
        const PARENT_OUTPUT: &str = "20000000-0000-4000-8000-000000000002";
        const CHILD_CHAT: &str = "60000000-0000-4000-8000-000000000006";
        const CHILD_OUTPUT: &str = "70000000-0000-4000-8000-000000000007";
        const CALL: &str = "30000000-0000-4000-8000-000000000003";

        struct FailAfterFrame(Cursor<Vec<u8>>);
        impl Read for FailAfterFrame {
            fn read(&mut self, target: &mut [u8]) -> io::Result<usize> {
                if self.0.position() == self.0.get_ref().len() as u64 {
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionReset,
                        "fixture loss",
                    ));
                }
                self.0.read(target)
            }
        }

        struct ParentErrorApi {
            child_terminal: TestAtomicBool,
            detail_reads: AtomicUsize,
        }
        impl ChatApi for ParentErrorApi {
            fn send(&self, _: Option<&str>, _: &str) -> Result<Box<dyn Read + Send>, ChatFailure> {
                let frame = format!(
                    "id: 1\nevent: stage\ndata: {}\n\n",
                    json!({
                        "message": "accepted",
                        "data": {
                            "stage": "accept",
                            "status": "started",
                            "expected_ms": null,
                            "session_id": PARENT_CHAT,
                            "output_id": PARENT_OUTPUT
                        }
                    })
                );
                Ok(Box::new(FailAfterFrame(Cursor::new(frame.into_bytes()))))
            }
            fn chats(&self) -> Result<Vec<crate::domain::models::chat::ChatSummary>, ChatFailure> {
                Ok(Vec::new())
            }
            fn history(&self, _: &str) -> Result<ChatPage, ChatFailure> {
                Err(ChatFailure::InvalidInput)
            }
            fn reconnect(
                &self,
                _: &str,
                _: &str,
                _: u64,
            ) -> Result<Box<dyn Read + Send>, ChatFailure> {
                Err(ChatFailure::Connection)
            }
            fn cancel(&self, _: &str, _: &str) -> Result<(), ChatFailure> {
                Ok(())
            }
            fn bound_child_events(
                &self,
                _: &str,
                _: &str,
                _: u64,
            ) -> Result<Box<dyn Read + Send>, ChatFailure> {
                Ok(Box::new(Cursor::new(Vec::<u8>::new())))
            }
            fn bound_child_detail(
                &self,
                _: &str,
                _: &str,
            ) -> Result<crate::domain::services::chat::BoundChildDetail, ChatFailure> {
                self.detail_reads.fetch_add(1, Ordering::AcqRel);
                Ok(crate::domain::services::chat::BoundChildDetail {
                    child_id: CHILD.into(),
                    parent_chat_session_id: Some(PARENT_CHAT.into()),
                    parent_output_id: Some(PARENT_OUTPUT.into()),
                    parent_call_id: Some(CALL.into()),
                    child_chat_session_id: Some(CHILD_CHAT.into()),
                    child_output_id: Some(CHILD_OUTPUT.into()),
                    status: if self.child_terminal.load(Ordering::Acquire) {
                        "completed"
                    } else {
                        "running"
                    }
                    .into(),
                })
            }
        }

        let api = Arc::new(ParentErrorApi {
            child_terminal: TestAtomicBool::new(false),
            detail_reads: AtomicUsize::new(0),
        });
        let mut child_tracker = Some(begin_bound_child_tracker(
            api.clone(),
            REMOTE.into(),
            CHILD.into(),
            PARENT_CHAT.into(),
            PARENT_OUTPUT.into(),
            CALL.into(),
        ));
        let deadline = Instant::now() + Duration::from_secs(2);
        while api.detail_reads.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(api.detail_reads.load(Ordering::Acquire) > 0);

        // begin_turn exercises the actual spawn_turn -> follow path. The
        // accepted identity is read, then the fake transport drops and refuses
        // reconnect, producing the same parent Err(Connection) as production.
        let (publish_sender, publish_receiver) = mpsc::sync_channel(16);
        let publisher = RemotePublisher {
            sender: publish_sender,
            failed: Arc::new(AtomicBool::new(false)),
        };
        let turn_context = RemoteTurnContext::new(None, None);
        let mut receiver = Some(begin_turn_with_context(
            api.clone(),
            None,
            "parent fixture".into(),
            Vec::new(),
            Some(publisher.clone()),
            Some(turn_context.clone()),
            None,
        ));
        let mut parent_pump = ParentEventPump::default();
        let mut child_state = Some(ChatState::default());
        let mut finish_pending = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut parent_error_received = false;
        while Instant::now() < deadline && !parent_error_received {
            match parent_pump.poll(receiver.as_ref().unwrap(), true) {
                ParentEventPoll::Event(Err(ChatFailure::Connection)) => {
                    parent_error_received = true;
                    break;
                }
                ParentEventPoll::Event(Ok(event)) => {
                    if event.name == "stage"
                        && event.data["stage"] == "accept"
                        && event.data["status"] == "started"
                    {
                        // This focused worker test has no interactive main
                        // loop; model its successful binding acknowledgement.
                        turn_context.resolve_binding(true);
                    }
                }
                ParentEventPoll::Empty => {
                    thread::sleep(Duration::from_millis(5));
                }
                other => panic!(
                    "expected actual parent transport error, got {}",
                    poll_name(&other)
                ),
            }
        }
        assert!(parent_error_received);
        assert!(matches!(
            parent_pump.fail(true),
            ParentEventPoll::WaitingForChild
        ));
        assert!(!child_tracker.as_ref().unwrap().terminal);
        assert_eq!(turn_context.turn_id().as_deref(), Some(PARENT_OUTPUT));
        let early_events =
            std::iter::from_fn(|| publish_receiver.try_recv().ok()).collect::<Vec<_>>();
        assert!(early_events.iter().any(|message| matches!(
            message,
            PublishMessage::Event(RemoteEventKind::Progress, payload)
                if payload["turn_id"] == PARENT_OUTPUT && payload["stage"] == "parent_error"
        )));
        assert!(
            early_events
                .iter()
                .all(|message| !matches!(message, PublishMessage::Terminal(_payload)))
        );
        // Exercise the same cleanup seam used by the interactive loop after
        // parent errors. The error is visible, but it cannot release the
        // receiver, child recovery state, or block the next remote prompt.
        assert!(!cleanup_remote_turn(
            &mut finish_pending,
            true,
            &mut receiver,
            &mut child_tracker,
            &mut child_state,
            Some(&publisher),
            Some(&turn_context),
        ));
        assert!(receiver.is_some());
        assert!(child_tracker.is_some());
        assert!(child_state.is_some());
        assert!(finish_pending);
        assert!(matches!(
            parent_pump.poll(receiver.as_ref().unwrap(), true),
            ParentEventPoll::WaitingForChild
        ));
        assert!(publish_receiver.try_recv().is_err());

        api.child_terminal.store(true, Ordering::Release);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && !child_tracker.as_ref().unwrap().terminal {
            match child_tracker
                .as_ref()
                .unwrap()
                .receiver
                .recv_timeout(Duration::from_millis(50))
            {
                Ok(BoundChildMessage::ConfirmedTerminal(status)) => {
                    assert_eq!(status, "completed");
                    child_tracker.as_mut().unwrap().terminal = true;
                }
                Ok(BoundChildMessage::Lifecycle(event)) => {
                    let tracker = child_tracker.as_mut().unwrap();
                    tracker.terminal = observe_child_lifecycle(tracker, &event);
                }
                Ok(
                    BoundChildMessage::Error(_)
                    | BoundChildMessage::Bound(_, _)
                    | BoundChildMessage::Output(_),
                )
                | Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        assert!(child_tracker.as_ref().unwrap().terminal);
        assert!(matches!(
            parent_pump.poll(receiver.as_ref().unwrap(), false),
            ParentEventPoll::Failed
        ));
        assert!(cleanup_remote_turn(
            &mut finish_pending,
            false,
            &mut receiver,
            &mut child_tracker,
            &mut child_state,
            Some(&publisher),
            Some(&turn_context),
        ));
        assert!(receiver.is_none());
        assert!(child_tracker.is_none());
        assert!(child_state.is_none());
        assert!(!finish_pending);
        assert!(matches!(
            publish_receiver.try_recv(),
            Ok(PublishMessage::Terminal(payload))
                if payload["turn_id"] == PARENT_OUTPUT
                    && payload["status"] == "incomplete"
        ));
        assert!(
            publish_receiver.try_recv().is_err(),
            "terminal is emitted once"
        );
    }

    #[test]
    fn child_lifecycle_decoder_rejects_cursor_kind_and_dto_mismatches() {
        let payload = json!({
            "seq": 2,
            "event_id": "90000000-0000-4000-8000-000000000002",
            "kind": "progress",
            "message": null,
            "result": null,
            "error_code": null,
            "action_id": null,
            "action_kind": null,
            "payload_digest": null,
            "display": null,
            "approved": null,
            "created_at": "2026-11-26T00:00:00Z"
        });
        let frame = || crate::dal::remote::sse::SseFrame {
            id: Some(2),
            name: "progress".into(),
            data: serde_json::to_vec(&payload).unwrap(),
        };
        assert!(decode_child_lifecycle_frame(frame(), 1).is_ok());
        assert!(matches!(
            decode_child_lifecycle_frame(frame(), 2),
            Err(ChatFailure::InvalidResponse)
        ));
        let mut wrong_cursor = frame();
        wrong_cursor.id = Some(3);
        assert!(matches!(
            decode_child_lifecycle_frame(wrong_cursor, 1),
            Err(ChatFailure::InvalidResponse)
        ));
        let mut wrong_kind = frame();
        wrong_kind.name = "queued".into();
        assert!(matches!(
            decode_child_lifecycle_frame(wrong_kind, 1),
            Err(ChatFailure::InvalidResponse)
        ));
        let mut missing_nullable_field = frame();
        let mut missing: Value = serde_json::from_slice(&missing_nullable_field.data).unwrap();
        missing.as_object_mut().unwrap().remove("message");
        missing_nullable_field.data = serde_json::to_vec(&missing).unwrap();
        assert!(matches!(
            decode_child_lifecycle_frame(missing_nullable_field, 1),
            Err(ChatFailure::InvalidResponse)
        ));
    }

    fn poll_name(poll: &ParentEventPoll) -> &'static str {
        match poll {
            ParentEventPoll::Event(_) => "event",
            ParentEventPoll::Empty => "empty",
            ParentEventPoll::WaitingForChild => "waiting_for_child",
            ParentEventPoll::Disconnected => "disconnected",
            ParentEventPoll::Failed => "failed",
        }
    }

    struct AckWaitReader {
        frame: Cursor<Vec<u8>>,
        cursor: Arc<AtomicU64>,
    }

    impl Read for AckWaitReader {
        fn read(&mut self, target: &mut [u8]) -> io::Result<usize> {
            let count = self.frame.read(target)?;
            if count > 0 {
                return Ok(count);
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            while self.cursor.load(Ordering::Relaxed) == 0 && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(1));
            }
            Ok(0)
        }
    }

    #[test]
    fn remote_listener_reconnects_after_the_acknowledged_command_cursor() {
        let cursor = Arc::new(AtomicU64::new(0));
        let online = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let (sender, receiver) = mpsc::channel();
        let requested_cursors = Arc::new(std::sync::Mutex::new(Vec::new()));
        let requests = requested_cursors.clone();
        let reader_cursor = cursor.clone();
        let listener_cursor = cursor.clone();
        let reconnect_stop = stop.clone();
        let listener = thread::spawn(move || {
            remote_listener_with(
                move |after| {
                    let mut seen = requests.lock().unwrap();
                    seen.push(after);
                    if seen.len() == 1 {
                        let frame = "id: 7\ndata: {\"id\":7,\"kind\":\"prompt\",\"payload\":{\"prompt\":\"hello\",\"file_ids\":[]},\"created_at_ms\":7}\n\n";
                        Ok::<Box<dyn Read + Send>, ChatFailure>(Box::new(AckWaitReader {
                            frame: Cursor::new(frame.as_bytes().to_vec()),
                            cursor: reader_cursor.clone(),
                        }))
                    } else {
                        reconnect_stop.store(true, Ordering::Relaxed);
                        Ok(Box::new(Cursor::new(Vec::new())))
                    }
                },
                listener_cursor,
                sender,
                online,
                stop,
            );
        });

        let event = receiver.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(event.id, 7);
        cursor.store(event.id, Ordering::Relaxed);
        listener.join().unwrap();
        assert_eq!(*requested_cursors.lock().unwrap(), vec![0, 7]);
    }

    #[test]
    fn remote_listener_stops_when_session_is_deleted_1051() {
        let cursor = Arc::new(AtomicU64::new(0));
        let online = Arc::new(AtomicBool::new(true));
        let stop = Arc::new(AtomicBool::new(false));
        let (sender, _receiver) = mpsc::channel();
        let attempts = Arc::new(AtomicU64::new(0));
        let counter = attempts.clone();
        remote_listener_with(
            move |_| {
                counter.fetch_add(1, Ordering::Relaxed);
                Err(ChatFailure::Rejected(Some(1051)))
            },
            cursor,
            sender,
            online.clone(),
            stop,
        );
        assert_eq!(attempts.load(Ordering::Relaxed), 1);
        assert!(!online.load(Ordering::Relaxed));
    }

    #[test]
    fn follow_remote_turn_flushes_answer_parts_under_1024_bytes() {
        struct StubApi;
        impl ChatApi for StubApi {
            fn chats(&self) -> Result<Vec<crate::domain::models::chat::ChatSummary>, ChatFailure> {
                Ok(Vec::new())
            }
            fn send(&self, _: Option<&str>, _: &str) -> Result<Box<dyn Read + Send>, ChatFailure> {
                unreachable!()
            }
            fn history(&self, _: &str) -> Result<ChatPage, ChatFailure> {
                unreachable!()
            }
            fn reconnect(
                &self,
                _: &str,
                _: &str,
                _: u64,
            ) -> Result<Box<dyn Read + Send>, ChatFailure> {
                unreachable!()
            }
            fn cancel(&self, _: &str, _: &str) -> Result<(), ChatFailure> {
                Ok(())
            }
        }

        let chunk = "a".repeat(120);
        let payload = format!(
            concat!(
                "id: 1\nevent: token\ndata: {{\"message\":\"tok\",\"data\":{{\"text\":\"{chunk}\"}}}}\n\n",
                "id: 2\nevent: token\ndata: {{\"message\":\"tok\",\"data\":{{\"text\":\"tail\"}}}}\n\n",
                "id: 3\nevent: done\ndata: {{\"message\":\"done\",\"data\":{{\"session_id\":\"10000000-0000-4000-8000-000000000001\",\"output_id\":\"20000000-0000-4000-8000-000000000002\",\"total_ms\":10}}}}\n\n",
            ),
            chunk = chunk
        );
        let (sender, receiver) = mpsc::sync_channel(8);
        let publisher = RemotePublisher {
            sender,
            failed: Arc::new(AtomicBool::new(false)),
        };
        let mut state = ChatState::default();
        follow_remote_turn(
            &StubApi,
            Box::new(Cursor::new(payload.into_bytes())),
            &mut state,
            Some(&publisher),
            None,
            |_| Ok(()),
        )
        .unwrap();

        let events = std::iter::from_fn(|| receiver.try_recv().ok()).collect::<Vec<_>>();
        let answer_chunks: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                PublishMessage::Event(RemoteEventKind::AnswerPart, v) => {
                    v["text"].as_str().map(str::to_owned)
                }
                _ => None,
            })
            .collect();
        assert_eq!(answer_chunks, vec![chunk, "tail".to_string()]);
    }

    #[test]
    fn command_queue_deduplicates_replayed_prompts_across_acknowledged_cursor() {
        let make_prompt = |id| RemoteEvent {
            id,
            kind: RemoteEventKind::Prompt,
            payload: json!({"prompt":"hello", "file_ids":[]}),
            created_at_ms: id,
        };
        let mut queue = RemoteCommandQueue::default();
        queue.enqueue(make_prompt(1), 0);
        queue.enqueue(make_prompt(1), 0);
        assert_eq!(queue.pending.len(), 1);

        let accepted = queue.pending.pop_front().unwrap();
        queue.seen.remove(&accepted.id);
        queue.enqueue(make_prompt(1), 1);
        queue.enqueue(make_prompt(2), 1);
        assert_eq!(queue.pending.len(), 1);
        assert_eq!(queue.pending.front().unwrap().id, 2);
    }

    #[test]
    fn first_server_decision_wins_over_a_later_terminal_or_phone_answer() {
        assert_eq!(effective_approval("pending", true), Some(true));
        assert_eq!(effective_approval("pending", false), Some(false));
        assert_eq!(effective_approval("approved", false), Some(true));
        assert_eq!(effective_approval("denied", true), Some(false));
        assert_eq!(effective_approval("cancelled", true), None);
        assert_eq!(effective_approval("expired", true), None);
        assert_eq!(effective_approval("claimed", false), None);
    }

    #[test]
    fn remote_cancel_targets_only_the_matching_active_output() {
        let active = "20000000-0000-4000-8000-000000000002";
        assert_eq!(targeted_cancel_status(&json!({}), true, Some(active)), None);
        assert_eq!(
            targeted_cancel_status(&json!({"turn_id":null}), true, Some(active)),
            None
        );
        assert_eq!(
            targeted_cancel_status(
                &json!({"turn_id":"70000000-0000-4000-8000-000000000007"}),
                true,
                Some(active),
            ),
            Some("output_not_active")
        );
        assert_eq!(
            targeted_cancel_status(&json!({"turn_id":active}), true, Some(active)),
            None
        );
        assert_eq!(
            targeted_cancel_status(
                &json!({"turn_id":"20000000-0000-4000-8000-000000000002".to_uppercase()}),
                true,
                Some(active),
            ),
            None
        );
        assert_eq!(
            targeted_cancel_status(&json!({"turn_id":active}), false, Some(active)),
            Some("no_active_turn")
        );
        assert_eq!(
            targeted_cancel_status(&json!({"turn_id":"bad-id"}), true, Some(active)),
            Some("no_active_turn")
        );
        assert_eq!(
            targeted_cancel_status(&json!({"turn_id":""}), true, Some(active)),
            Some("no_active_turn")
        );
        assert_eq!(
            targeted_cancel_status(&json!({"turn_id":42}), true, Some(active)),
            Some("no_active_turn")
        );
    }

    #[test]
    fn terminal_event_retries_transient_delivery_with_stable_turn_id() {
        let payload = json!({
            "turn_id":"20000000-0000-4000-8000-000000000002",
            "status":"complete",
            "output_id":"30000000-0000-4000-8000-000000000003"
        });
        let attempts = AtomicU64::new(0);
        let mut sent = Vec::new();
        let mut waits = Vec::new();
        let delivered = deliver_terminal_with_retry(
            &payload,
            |payload| {
                sent.push(payload.clone());
                if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    Err(ChatFailure::Connection)
                } else {
                    Ok(())
                }
            },
            |delay| waits.push(delay),
        );
        assert!(delivered);
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert_eq!(sent, vec![payload.clone(), payload.clone()]);
        assert_eq!(waits, vec![Duration::from_millis(250)]);

        let attempts = AtomicU64::new(0);
        let mut waits = Vec::new();
        let delivered = deliver_terminal_with_retry(
            &payload,
            |_| {
                attempts.fetch_add(1, Ordering::SeqCst);
                Err(ChatFailure::Connection)
            },
            |delay| waits.push(delay),
        );
        assert!(!delivered);
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
        assert_eq!(
            waits,
            vec![Duration::from_millis(250), Duration::from_millis(750)]
        );

        let attempts = AtomicU64::new(0);
        let mut waits = Vec::new();
        let delivered = deliver_terminal_with_retry(
            &payload,
            |_| {
                attempts.fetch_add(1, Ordering::SeqCst);
                Err(ChatFailure::Unauthorized)
            },
            |delay| waits.push(delay),
        );
        assert!(!delivered);
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert!(waits.is_empty());

        let unbound_context = RemoteTurnContext::new(None, None);
        unbound_context.record_failure(ChatFailure::Connection);
        let unbound_terminal = unbound_context.take_terminal().unwrap();
        assert!(unbound_terminal.get("turn_id").is_none());
        assert_eq!(unbound_terminal["status"], "incomplete");
        let attempts = AtomicU64::new(0);
        let mut waits = Vec::new();
        let delivered = deliver_terminal_with_retry(
            &unbound_terminal,
            |_| {
                attempts.fetch_add(1, Ordering::SeqCst);
                Err(ChatFailure::Connection)
            },
            |delay| waits.push(delay),
        );
        assert!(!delivered);
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert!(waits.is_empty());
    }

    #[test]
    fn manager_replayed_phone_approval_acknowledges_inflight_worker() {
        use crate::domain::models::{chat::ChatPage, tools::OutputActionReceipt};
        use std::sync::atomic::AtomicUsize;

        struct RetryApi {
            request: crate::domain::models::tools::ToolRequest,
            submissions: AtomicUsize,
            outputs: std::sync::Mutex<Vec<String>>,
            claim_response_lost: bool,
            claim_is_ambiguous: AtomicBool,
            claims: AtomicUsize,
            acknowledgements: AtomicUsize,
            fail_first_ack: bool,
            cancellations: AtomicUsize,
        }
        impl RetryApi {
            fn receipt(&self, status: &str) -> OutputActionReceipt {
                let request = &self.request;
                OutputActionReceipt {
                    action_id: "30000000-0000-4000-8000-000000000003".into(),
                    call_id: request.call_id.clone(),
                    name: request.name.as_str().into(),
                    action_kind: "command".into(),
                    action_digest: request.action_digest(),
                    display: "fixture command".into(),
                    expires_at: "later".into(),
                    status: status.into(),
                }
            }
        }
        impl ChatApi for RetryApi {
            fn send(&self, _: Option<&str>, _: &str) -> Result<Box<dyn Read + Send>, ChatFailure> {
                Err(ChatFailure::InvalidInput)
            }
            fn submit_tool_result(
                &self,
                _: &str,
                _: &str,
                result: &ToolResult,
            ) -> Result<(), ChatFailure> {
                self.outputs.lock().unwrap().push(result.output.clone());
                if self.submissions.fetch_add(1, Ordering::SeqCst) == 0 {
                    Err(ChatFailure::Connection)
                } else {
                    Ok(())
                }
            }
            fn get_output_action(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<OutputActionReceipt, ChatFailure> {
                Ok(
                    self.receipt(if self.claim_is_ambiguous.load(Ordering::SeqCst) {
                        "claimed"
                    } else {
                        "pending"
                    }),
                )
            }
            fn answer_output_action(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
                approved: bool,
            ) -> Result<OutputActionReceipt, ChatFailure> {
                Ok(self.receipt(if approved { "approved" } else { "denied" }))
            }
            fn claim_output_action(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
                _: &crate::domain::models::tools::ToolRequest,
            ) -> Result<OutputActionReceipt, ChatFailure> {
                self.claims.fetch_add(1, Ordering::SeqCst);
                if self.claim_response_lost {
                    self.claim_is_ambiguous.store(true, Ordering::SeqCst);
                    Err(ChatFailure::Connection)
                } else {
                    self.claim_is_ambiguous.store(true, Ordering::SeqCst);
                    Ok(self.receipt("claimed"))
                }
            }
            fn chats(&self) -> Result<Vec<crate::domain::models::chat::ChatSummary>, ChatFailure> {
                Ok(Vec::new())
            }
            fn history(&self, _: &str) -> Result<ChatPage, ChatFailure> {
                Err(ChatFailure::InvalidInput)
            }
            fn reconnect(
                &self,
                _: &str,
                _: &str,
                _: u64,
            ) -> Result<Box<dyn Read + Send>, ChatFailure> {
                Err(ChatFailure::InvalidInput)
            }
            fn cancel(&self, _: &str, _: &str) -> Result<(), ChatFailure> {
                Ok(())
            }
        }

        impl RemoteCommandApi for RetryApi {
            fn chat_api(&self) -> &dyn ChatApi {
                self
            }
            fn cancel_output(&self, _: &str, _: &str) -> Result<(), ChatFailure> {
                self.cancellations.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            fn acknowledge_command(&self, _: &str, _: u64, _: &str) -> Result<(), ChatFailure> {
                let attempt = self.acknowledgements.fetch_add(1, Ordering::SeqCst);
                if self.fail_first_ack && attempt == 0 {
                    Err(ChatFailure::Connection)
                } else {
                    Ok(())
                }
            }
        }

        let request = crate::domain::models::tools::ToolRequest::from_event(&json!({
                "call_id":"10000000-0000-4000-8000-000000000001",
                "name":"run_command",
                "arguments":{"cwd":".","argv":["sh","-c","sleep 0.3; printf x >> .cache_retry_action_fixture"]}
            })).unwrap();
        let marker = std::path::Path::new(".cache_retry_action_fixture");
        let _ = std::fs::remove_file(marker);
        std::fs::write(marker, "").unwrap();
        let preimage = crate::domain::services::tools::prepare_action(&request).unwrap();
        let api = RetryApi {
            request: request.clone(),
            submissions: AtomicUsize::new(0),
            outputs: std::sync::Mutex::new(Vec::new()),
            claim_response_lost: false,
            claim_is_ambiguous: AtomicBool::new(false),
            claims: AtomicUsize::new(0),
            acknowledgements: AtomicUsize::new(0),
            fail_first_ack: false,
            cancellations: AtomicUsize::new(0),
        };
        let mut state = ChatState {
            chat_id: Some("10000000-0000-4000-8000-000000000001".into()),
            output_id: Some("20000000-0000-4000-8000-000000000002".into()),
            pending_action: Some(crate::domain::services::chat::PendingOutputAction {
                request: request.clone(),
                receipt: api.receipt("pending"),
                preimage,
                completed_result: None,
                assessment: None,
                decision: crate::domain::models::execution::ExecutionDecision::Ask { notice: None },
            }),
            ..Default::default()
        };
        let mut worker = ActionWorker::default();
        let started = Instant::now();
        answer_pending_action(
            &api,
            &mut state,
            "40000000-0000-4000-8000-000000000004",
            true,
            None,
            &mut worker,
        )
        .unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(150),
            "approval handling must not wait for the effect"
        );
        let deadline = Instant::now() + Duration::from_secs(4);
        while state.pending_action.is_some() && Instant::now() < deadline {
            poll_action_worker(&api, &mut state, &mut worker, None, None);
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            state.pending_action.is_none(),
            "result delivery should retry after the first failure"
        );
        assert_eq!(std::fs::read_to_string(marker).unwrap(), "x");
        let outputs = api.outputs.lock().unwrap();
        assert_eq!(outputs.len(), 2);
        assert_eq!(outputs[0], outputs[1]);
        drop(outputs);
        std::fs::remove_file(marker).unwrap();

        let cancel_marker = std::path::Path::new(".cache_replayed_approval_cancel_fixture");
        let _ = std::fs::remove_file(cancel_marker);
        let replay_request = crate::domain::models::tools::ToolRequest::from_event(&json!({
            "call_id":"60000000-0000-4000-8000-000000000006",
            "name":"run_command",
            "arguments":{"cwd":".","argv":["sh","-c","sleep 5; printf x > .cache_replayed_approval_cancel_fixture"]}
        })).unwrap();
        let replay_api = Arc::new(RetryApi {
            request: replay_request.clone(),
            submissions: AtomicUsize::new(0),
            outputs: std::sync::Mutex::new(Vec::new()),
            claim_response_lost: false,
            claim_is_ambiguous: AtomicBool::new(false),
            claims: AtomicUsize::new(0),
            acknowledgements: AtomicUsize::new(0),
            fail_first_ack: true,
            cancellations: AtomicUsize::new(0),
        });
        let mut replay_state = ChatState {
            chat_id: Some("10000000-0000-4000-8000-000000000001".into()),
            output_id: Some("20000000-0000-4000-8000-000000000002".into()),
            pending_action: Some(crate::domain::services::chat::PendingOutputAction {
                request: replay_request.clone(),
                receipt: replay_api.receipt("pending"),
                preimage: crate::domain::services::tools::prepare_action(&replay_request).unwrap(),
                completed_result: None,
                assessment: None,
                decision: crate::domain::models::execution::ExecutionDecision::Ask { notice: None },
            }),
            ..Default::default()
        };
        let session_id = "40000000-0000-4000-8000-000000000004".to_owned();
        let (command_tx, command_rx) = mpsc::channel();
        let approval = RemoteEvent {
            id: 20,
            kind: RemoteEventKind::ApprovalAnswer,
            payload: json!({"approval_id":"30000000-0000-4000-8000-000000000003","approved":true}),
            created_at_ms: 20,
        };
        command_tx.send(approval).unwrap();
        let replay_cursor = Arc::new(AtomicU64::new(0));
        let (publish_tx, publish_rx) = mpsc::sync_channel(4);
        let test_client = Arc::new(
            CortexClient::new(Arc::new(crate::domain::models::native_auth::Session {
                session_id: "test-session".into(),
                csrf_token: "test-csrf".into(),
            }))
            .unwrap(),
        );
        let remote = RemoteSessionGuard {
            api: test_client,
            commands: replay_api.clone(),
            registered: false,
            session_id,
            bound_chat_session_id: None,
            receiver: command_rx,
            cursor: replay_cursor.clone(),
            listener_online: Arc::new(AtomicBool::new(true)),
            publisher: RemotePublisher {
                sender: publish_tx,
                failed: Arc::new(AtomicBool::new(false)),
            },
            stop: Arc::new(AtomicBool::new(false)),
        };
        let mut controls = TurnControl {
            active: true,
            ..Default::default()
        };
        let mut queue = RemoteCommandQueue::default();
        let mut action_worker = ActionWorker::default();
        let mut surface = Surface::new(80, 24, false);
        let mut screen = Vec::new();
        queue
            .poll(
                &remote,
                &mut replay_state,
                None,
                &mut controls,
                &mut action_worker,
                &mut screen,
                &mut surface,
            )
            .unwrap();
        assert_eq!(
            replay_cursor.load(Ordering::Relaxed),
            0,
            "failed ACK keeps the approval command queued"
        );
        assert_eq!(replay_api.claims.load(Ordering::SeqCst), 1);
        assert!(
            action_worker.result.is_some(),
            "first approval starts the local worker"
        );
        let worker_cancel = Arc::clone(action_worker.cancel.as_ref().unwrap());
        command_tx
            .send(RemoteEvent {
                id: 21,
                kind: RemoteEventKind::Cancel,
                payload: json!({"turn_id":"70000000-0000-4000-8000-000000000007"}),
                created_at_ms: 21,
            })
            .unwrap();
        queue.retry_at = Instant::now();
        queue
            .poll(
                &remote,
                &mut replay_state,
                None,
                &mut controls,
                &mut action_worker,
                &mut screen,
                &mut surface,
            )
            .unwrap();
        assert_eq!(replay_cursor.load(Ordering::Relaxed), 21);
        assert_eq!(replay_api.cancellations.load(Ordering::SeqCst), 0);
        assert!(!worker_cancel.load(Ordering::Relaxed));
        assert!(controls.active);

        command_tx
            .send(RemoteEvent {
                id: 22,
                kind: RemoteEventKind::Cancel,
                payload: json!({"turn_id":"20000000-0000-4000-8000-000000000002"}),
                created_at_ms: 22,
            })
            .unwrap();
        queue.retry_at = Instant::now();
        queue
            .poll(
                &remote,
                &mut replay_state,
                None,
                &mut controls,
                &mut action_worker,
                &mut screen,
                &mut surface,
            )
            .unwrap();
        assert_eq!(
            replay_cursor.load(Ordering::Relaxed),
            22,
            "matching targeted cancellation is acknowledged"
        );
        assert_eq!(
            replay_api.claims.load(Ordering::SeqCst),
            1,
            "replay never claims or starts a second effect"
        );
        assert_eq!(replay_api.acknowledgements.load(Ordering::SeqCst), 4);
        assert_eq!(replay_api.cancellations.load(Ordering::SeqCst), 1);
        let deadline = Instant::now() + Duration::from_secs(4);
        while replay_state.pending_action.is_some() && Instant::now() < deadline {
            poll_action_worker(
                replay_api.as_ref(),
                &mut replay_state,
                &mut action_worker,
                None,
                Some(&remote.publisher),
            );
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            replay_state.pending_action.is_none(),
            "the cancelled worker reaches terminal stopped state"
        );
        assert!(
            !cancel_marker.exists(),
            "the post-sleep effect did not run after cancellation"
        );
        assert!(
            matches!(publish_rx.try_recv(), Ok(PublishMessage::Event(RemoteEventKind::Progress, payload)) if payload["status"] == "cancelled" && payload["command_id"] == 22)
        );
        drop(remote);

        let ambiguous_marker = std::path::Path::new(".cache_ambiguous_claim_fixture");
        let _ = std::fs::remove_file(ambiguous_marker);
        let ambiguous_request = crate::domain::models::tools::ToolRequest::from_event(&json!({
            "call_id":"50000000-0000-4000-8000-000000000005",
            "name":"run_command",
            "arguments":{"cwd":".","argv":["sh","-c","printf x > .cache_ambiguous_claim_fixture"]}
        }))
        .unwrap();
        let ambiguous_api = RetryApi {
            request: ambiguous_request.clone(),
            submissions: AtomicUsize::new(0),
            outputs: std::sync::Mutex::new(Vec::new()),
            claim_response_lost: true,
            claim_is_ambiguous: AtomicBool::new(false),
            claims: AtomicUsize::new(0),
            acknowledgements: AtomicUsize::new(0),
            fail_first_ack: false,
            cancellations: AtomicUsize::new(0),
        };
        let ambiguous_preimage =
            crate::domain::services::tools::prepare_action(&ambiguous_request).unwrap();
        let mut ambiguous_state = ChatState {
            chat_id: Some("10000000-0000-4000-8000-000000000001".into()),
            output_id: Some("20000000-0000-4000-8000-000000000002".into()),
            pending_action: Some(crate::domain::services::chat::PendingOutputAction {
                request: ambiguous_request,
                receipt: ambiguous_api.receipt("pending"),
                preimage: ambiguous_preimage,
                completed_result: None,
                assessment: None,
                decision: crate::domain::models::execution::ExecutionDecision::Ask { notice: None },
            }),
            ..Default::default()
        };
        let mut ambiguous_worker = ActionWorker::default();
        assert!(
            answer_pending_action(
                &ambiguous_api,
                &mut ambiguous_state,
                "40000000-0000-4000-8000-000000000004",
                true,
                None,
                &mut ambiguous_worker
            )
            .is_err()
        );
        assert!(
            ambiguous_worker.result.is_none(),
            "lost claim response must not start execution"
        );
        assert!(
            answer_pending_action(
                &ambiguous_api,
                &mut ambiguous_state,
                "40000000-0000-4000-8000-000000000004",
                true,
                None,
                &mut ambiguous_worker
            )
            .is_err()
        );
        assert!(
            ambiguous_worker.result.is_none(),
            "a claimed action remains fail-closed after reconnect"
        );
        assert!(!ambiguous_marker.exists());
    }
    static SENDS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    struct CaptureProbe {
        samples: Vec<f32>,
        dropped: Arc<std::sync::atomic::AtomicBool>,
    }

    struct FakeCapture(Arc<std::sync::atomic::AtomicUsize>);

    fn transcribe_fake(capture: FakeCapture) -> Result<&'static str, ()> {
        capture.0.fetch_add(1, Ordering::SeqCst);
        Ok("editable transcript")
    }

    impl Drop for CaptureProbe {
        fn drop(&mut self) {
            crate::dal::local::voice::clear_audio_samples(&mut self.samples);
            self.dropped.store(
                self.samples.iter().all(|sample| *sample == 0.0),
                std::sync::atomic::Ordering::SeqCst,
            );
        }
    }

    struct Fixture;
    struct PaletteFixture;
    struct SlowFrames {
        frames: VecDeque<Vec<u8>>,
        offset: usize,
    }
    impl Read for SlowFrames {
        fn read(&mut self, target: &mut [u8]) -> io::Result<usize> {
            let Some(frame) = self.frames.front() else {
                return Ok(0);
            };
            if self.offset == 0 {
                thread::sleep(Duration::from_millis(400));
            }
            let count = target.len().min(frame.len() - self.offset);
            target[..count].copy_from_slice(&frame[self.offset..self.offset + count]);
            self.offset += count;
            if self.offset == frame.len() {
                self.frames.pop_front();
                self.offset = 0;
            }
            Ok(count)
        }
    }
    impl ChatApi for Fixture {
        fn upload_temporary_text(&self, _: &str, _: &str) -> Result<String, ChatFailure> {
            CONTEXT_UPLOADS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok("10000000-0000-4000-8000-000000000001".into())
        }
        fn send(&self, _: Option<&str>, _: &str) -> Result<Box<dyn Read + Send>, ChatFailure> {
            SENDS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let steps = [
                (
                    "stage",
                    json!({"stage":"accept","status":"started","expected_ms":null,"session_id":"10000000-0000-4000-8000-000000000001","output_id":"20000000-0000-4000-8000-000000000002"}),
                ),
                (
                    "step",
                    json!({"stage":"gather","step":"file.read.page","params":{"file":"example.txt"},"progress":[3,10],"elapsed_ms":400}),
                ),
                (
                    "tool_call",
                    json!({"call_id":"30000000-0000-4000-8000-000000000031","name":"view_file","arguments":{"path":"example.txt","start_line":1}}),
                ),
                (
                    "tool_result_accepted",
                    json!({"protocol_version":1,"session_id":"10000000-0000-4000-8000-000000000001","output_id":"20000000-0000-4000-8000-000000000002","call_id":"30000000-0000-4000-8000-000000000031","name":"view_file"}),
                ),
                ("stage", json!({"stage":"answer","status":"started"})),
                (
                    "step",
                    json!({"stage":"answer","step":"model.ready","params":{"model":"fixture-model"},"elapsed_ms":800}),
                ),
                (
                    "token",
                    json!({"text":"A clear explanation from the supplied source.\nคำอธิบายจากแหล่งข้อมูลที่เลือก"}),
                ),
                (
                    "done",
                    json!({"session_id":"10000000-0000-4000-8000-000000000001","output_id":"20000000-0000-4000-8000-000000000002","total_ms":2400}),
                ),
            ];
            let frames = steps
                .into_iter()
                .enumerate()
                .map(|(index, (name, data))| {
                    format!(
                        "id: {}\nevent: {name}\ndata: {}\n\n",
                        index + 1,
                        json!({"message":"Reading the supplied source","data":data})
                    )
                    .into_bytes()
                })
                .collect();
            Ok(Box::new(SlowFrames { frames, offset: 0 }))
        }
        fn chats(&self) -> Result<Vec<ChatSummary>, ChatFailure> {
            Ok(Vec::new())
        }
        fn history(&self, _: &str) -> Result<ChatPage, ChatFailure> {
            Err(ChatFailure::InvalidInput)
        }
        fn reconnect(&self, _: &str, _: &str, _: u64) -> Result<Box<dyn Read + Send>, ChatFailure> {
            Err(ChatFailure::InvalidInput)
        }
        fn cancel(&self, chat: &str, output: &str) -> Result<(), ChatFailure> {
            CANCELLATIONS
                .lock()
                .unwrap()
                .push((chat.into(), output.into()));
            Ok(())
        }
        fn submit_tool_result(&self, _: &str, _: &str, _: &ToolResult) -> Result<(), ChatFailure> {
            Ok(())
        }
    }

    impl ChatApi for PaletteFixture {
        fn send_agent_with_options(
            &self,
            chat: Option<&str>,
            text: &str,
            _file_ids: &[String],
            _workspace_context_file_id: Option<&str>,
            _options: &AgentOptions,
        ) -> Result<Box<dyn Read + Send>, ChatFailure> {
            self.send(chat, text)
        }

        fn upload_temporary_text(&self, _: &str, _: &str) -> Result<String, ChatFailure> {
            Ok("10000000-0000-4000-8000-000000000001".into())
        }

        fn send(&self, _: Option<&str>, _: &str) -> Result<Box<dyn Read + Send>, ChatFailure> {
            let events = [
                (
                    "stage",
                    json!({"stage":"accept","status":"started","session_id":"10000000-0000-4000-8000-000000000001","output_id":"20000000-0000-4000-8000-000000000002"}),
                ),
                (
                    "thinking",
                    json!({"text":"synthetic server-provided reasoning"}),
                ),
                ("token", json!({"text":"Synthetic final answer."})),
                (
                    "done",
                    json!({"session_id":"10000000-0000-4000-8000-000000000001","output_id":"20000000-0000-4000-8000-000000000002","total_ms":1200}),
                ),
            ];
            let frames = events
                .into_iter()
                .enumerate()
                .map(|(index, (name, data))| {
                    format!(
                        "id: {}\nevent: {name}\ndata: {}\n\n",
                        index + 1,
                        json!({"message":"Synthetic UI fixture","data":data})
                    )
                    .into_bytes()
                })
                .collect();
            Ok(Box::new(SlowFrames { frames, offset: 0 }))
        }

        fn chats(&self) -> Result<Vec<ChatSummary>, ChatFailure> {
            Ok(vec![
                self.history("10000000-0000-4000-8000-000000000001")?.chat,
            ])
        }
        fn history(&self, _: &str) -> Result<ChatPage, ChatFailure> {
            Ok(ChatPage {
                input_origins: Default::default(),
                input_attachments: Default::default(),
                chat: ChatSummary {
                    session_id: "10000000-0000-4000-8000-000000000001".into(),
                    app_id: "cortex".into(),
                    chat_origin: "cli".into(),
                    title: "Synthetic capture conversation".into(),
                    updated_at: "2026-12-05T00:00:00Z".into(),
                    model_id: Some("cortex-t0".into()),
                    ..Default::default()
                },
                inputs: Vec::new(),
                outputs: vec![crate::domain::models::chat::ChatOutput {
                    output_id: "20000000-0000-4000-8000-000000000002".into(),
                    input_id: "30000000-0000-4000-8000-000000000003".into(),
                    status: "completed".into(),
                    text: "Synthetic historical answer".into(),
                    run: Some(crate::domain::models::chat::ChatRunMetadata {
                        stages: vec![],
                        error_number: None,
                        provider_cost: None,
                        total_ms: 104704,
                        tokens: Some(crate::domain::models::chat::ChatRunTokens {
                            input: 48,
                            output: 16,
                            total: 64,
                        }),
                    }),
                }],
            })
        }

        fn model_catalog(&self) -> Result<Value, ChatFailure> {
            Ok(json!({"data": {
                "models": [{"id":"cortex-t0","tier":"t0","name":"Cortex T0","context_tokens":8192,"capabilities":["text"]}],
                "default_model_id":"cortex-t0"
            }}))
        }

        fn telemetry_data(&self, route: &str) -> Result<Value, ChatFailure> {
            match route {
                "/telemetry/usage" => Ok(
                    json!({"data":{"window_hours":24,"tokens":{"input":120,"output":35,"total":155}}}),
                ),
                "/telemetry/stats" => Ok(
                    json!({"data":[{"kind":{"web_mode":"fast","thinking":false},"total_runs":3,"avg_latency_ms":61796.0,"avg_input_tokens":52.0,"avg_output_tokens":18.0}]}),
                ),
                "/telemetry/timing" => Ok(
                    json!({"data":[{"kind":{"web_mode":"fast","thinking":false},"expected_ms":3661000}]}),
                ),
                _ => Err(ChatFailure::InvalidInput),
            }
        }

        fn reconnect(&self, _: &str, _: &str, _: u64) -> Result<Box<dyn Read + Send>, ChatFailure> {
            Err(ChatFailure::InvalidInput)
        }

        fn cancel(&self, _: &str, _: &str) -> Result<(), ChatFailure> {
            Ok(())
        }
    }

    #[test]
    fn provider_cost_distinguishes_reported_zero_missing_and_partial() {
        use crate::domain::models::chat::ChatProviderCost;
        let free = ChatProviderCost {
            usd: Some("0.000000000".into()),
            complete: true,
        };
        let paid = ChatProviderCost {
            usd: Some("0.000001234".into()),
            complete: true,
        };
        let missing = ChatProviderCost {
            usd: None,
            complete: false,
        };
        assert_eq!(provider_cost_display(&[&free]), "$0.000000000");
        assert_eq!(provider_cost_display(&[&paid, &free]), "$0.000001234");
        assert_eq!(provider_cost_display(&[&missing]), "unreported");
        assert_eq!(
            provider_cost_display(&[&paid, &missing]),
            "$0.000001234 (partial reporting)"
        );
    }

    #[test]
    fn synthetic_voice_cancel_drops_samples_without_sending_a_prompt() {
        SENDS.store(0, std::sync::atomic::Ordering::SeqCst);
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut capture = Some(CaptureProbe {
            samples: vec![0.125, -0.25, 0.5],
            dropped: dropped.clone(),
        });

        assert!(cancel_voice_capture(&mut capture));
        assert!(capture.is_none());
        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(SENDS.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn synthetic_voice_transcript_stays_editable_and_preserves_unicode_without_sending() {
        SENDS.store(0, std::sync::atomic::Ordering::SeqCst);
        let transcript = "สวัสดี, olá, hello";
        let mut editor = Editor::default();

        insert_voice_transcript(&mut editor, transcript);

        assert_eq!(editor.text, transcript);
        assert_eq!(editor.cursor, transcript.len());
        assert_eq!(SENDS.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn fallback_repeat_pause_stops_once_and_transcribes_into_editable_text() {
        let t0 = Instant::now();
        let started = t0 + KITTY_HOLD_THRESHOLD;
        let repeated = started + Duration::from_millis(40);
        let stops = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut recording = None;
        let mut pending_space = Some(t0);
        let mut last_repeat = None;

        assert!(
            handle_space_repeat(
                &mut recording,
                &mut pending_space,
                &mut last_repeat,
                started,
                false,
                || Ok::<_, ()>(FakeCapture(stops.clone()))
            )
            .unwrap()
        );
        assert!(recording.is_some());
        assert_eq!(last_repeat, Some(started));

        assert!(
            !handle_space_repeat(
                &mut recording,
                &mut pending_space,
                &mut last_repeat,
                repeated,
                false,
                || -> Result<FakeCapture, ()> {
                    panic!("a repeat must not start a second recorder")
                }
            )
            .unwrap()
        );
        assert_eq!(last_repeat, Some(repeated));
        assert!(
            pause_recording(
                &mut recording,
                &mut last_repeat,
                repeated + FALLBACK_RELEASE_TIMEOUT - Duration::from_millis(1),
                transcribe_fake,
            )
            .is_none()
        );

        let transcript = pause_recording(
            &mut recording,
            &mut last_repeat,
            repeated + FALLBACK_RELEASE_TIMEOUT,
            transcribe_fake,
        )
        .unwrap()
        .unwrap();
        assert_eq!(transcript, "editable transcript");
        let mut editor = Editor::default();
        insert_voice_transcript(&mut editor, transcript);
        assert_eq!(editor.text, "editable transcript");
        assert_eq!(editor.cursor, editor.text.len());
        assert!(recording.is_none());
        assert_eq!(last_repeat, None);
        assert!(
            pause_recording(
                &mut recording,
                &mut last_repeat,
                repeated + FALLBACK_RELEASE_TIMEOUT + Duration::from_secs(1),
                transcribe_fake,
            )
            .is_none()
        );
        assert_eq!(stops.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn kitty_release_stops_capture_and_quick_space_stays_text() {
        let t0 = Instant::now();
        let stops = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut recording = None;
        let mut pending_space = Some(t0);
        let mut last_repeat = None;
        assert!(
            handle_space_repeat(
                &mut recording,
                &mut pending_space,
                &mut last_repeat,
                t0 + KITTY_HOLD_THRESHOLD,
                true,
                || Ok::<_, ()>(FakeCapture(stops.clone()))
            )
            .unwrap()
        );
        assert_eq!(last_repeat, None);
        assert_eq!(
            transcribe_fake(release_recording(&mut recording).unwrap()),
            Ok("editable transcript")
        );
        assert!(recording.is_none());
        assert_eq!(stops.load(Ordering::SeqCst), 1);

        let mut editor = Editor::default();
        let mut quick_tap = Some(t0);
        assert!(flush_pending_space(
            &mut quick_tap,
            &mut editor,
            t0 + Duration::from_millis(100),
            false
        ));
        assert_eq!(editor.text, " ");
    }

    #[test]
    fn accepted_cancel_discards_successful_result_from_worker_that_ignores_cancel() {
        let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_entered = Arc::clone(&entered);
        let worker_release = Arc::clone(&release);
        let job = spawn_voice_job(vec![0.25], move |_, _cancel| {
            worker_entered.store(true, Ordering::SeqCst);
            while !worker_release.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(1));
            }
            Ok("cancelled text must not appear".into())
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while !entered.load(Ordering::SeqCst) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        assert!(entered.load(Ordering::SeqCst));
        let mut editor = Editor::default();
        let mut exit_after_voice = false;
        let mut status = None;
        handle_voice_job_key(
            &job,
            KeyCode::Esc,
            KeyModifiers::NONE,
            &mut exit_after_voice,
            &mut status,
        );
        release.store(true, Ordering::SeqCst);
        let result = job.receiver.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(result.as_deref(), Ok("cancelled text must not appear"));
        let status = complete_voice_job(job, result, &mut editor);
        assert_eq!(editor.text, "");
        assert_eq!(
            status.as_deref(),
            Some("Transcription cancelled; no text inserted.")
        );
    }

    #[test]
    fn voice_job_escape_and_ctrl_c_cancel_while_ctrl_d_waits_for_worker_exit() {
        use crate::dal::local::voice::VoiceFailure;

        assert_eq!(
            voice_key_action(KeyCode::Esc, KeyModifiers::NONE),
            VoiceKeyAction::Cancel
        );
        assert_eq!(
            voice_key_action(KeyCode::Char('c'), KeyModifiers::CONTROL),
            VoiceKeyAction::Cancel
        );
        assert_eq!(
            voice_key_action(KeyCode::Char('d'), KeyModifiers::CONTROL),
            VoiceKeyAction::Exit
        );

        let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_started = Arc::clone(&started);
        let worker_stopped = Arc::clone(&stopped);
        let job = spawn_voice_job(vec![0.25, -0.5], move |samples, cancel| {
            assert_eq!(samples, [0.25, -0.5]);
            worker_started.store(true, Ordering::SeqCst);
            while !cancel.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(1));
            }
            worker_stopped.store(true, Ordering::SeqCst);
            Err(VoiceFailure::Cancelled)
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while !started.load(Ordering::SeqCst) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        assert!(started.load(Ordering::SeqCst));
        assert!(matches!(
            job.receiver.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        let mut exit_after_voice = false;
        let mut status = None;
        handle_voice_job_key(
            &job,
            KeyCode::Esc,
            KeyModifiers::NONE,
            &mut exit_after_voice,
            &mut status,
        );
        assert!(job.cancel.load(Ordering::SeqCst));
        assert!(!exit_after_voice);
        assert!(
            status
                .as_deref()
                .unwrap()
                .contains("Cancellation requested")
        );
        handle_voice_job_key(
            &job,
            KeyCode::Char('d'),
            KeyModifiers::CONTROL,
            &mut exit_after_voice,
            &mut status,
        );
        assert!(exit_after_voice);
        assert!(status.as_deref().unwrap().contains("before exit"));
        let result = job.receiver.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(result, Err(VoiceFailure::Cancelled));
        assert!(stopped.load(Ordering::SeqCst));
        job.join_completed();
    }

    #[test]
    #[ignore = "actual model and OS tools; requires loopback staging API with isolated test stores and a PTY"]
    fn live_staging_agent_workflow() {
        assert!(io::stdin().is_terminal());
        assert_eq!(std::env::var("CORTEX_STAGING_QA").as_deref(), Ok("true"));
        let mut client = CortexClient::local_staging_qa().unwrap();
        if let Ok(model) = std::env::var("CORTEX_QA_MODEL") {
            if let Some(model) = model.strip_prefix("openrouter:") {
                client = client.with_openrouter_model(model).unwrap();
            }
        }
        let api = Arc::new(client);
        let selected_chat = std::env::var("CORTEX_QA_CHAT").ok();
        let history = selected_chat
            .as_deref()
            .map(|chat| api.history(chat).unwrap());
        interactive(
            api.clone(),
            selected_chat,
            history,
            None,
            &mut io::stdout().lock(),
            InteractiveRuntime {
                mode: ExecutionMode::Supervised,
                action_api: Some(api),
                ..Default::default()
            },
            SelectedContext {
                text: String::new(),
                omissions: Vec::new(),
            },
        )
        .unwrap();
    }

    #[test]
    #[ignore = "requires an interactive terminal; uses only in-memory fixture events"]
    fn terminal_review_fixture() {
        assert!(io::stdin().is_terminal());
        let mut out = io::stdout().lock();
        write!(out, "\x1b[2J\x1b[H").unwrap();
        interactive(
            Arc::new(Fixture),
            None,
            None,
            None,
            &mut out,
            InteractiveRuntime::default(),
            SelectedContext {
                text: String::new(),
                omissions: Vec::new(),
            },
        )
        .unwrap();
        assert_eq!(*DETAIL_STATES.lock().unwrap(), vec![true, false]);
        assert!(!crossterm::terminal::is_raw_mode_enabled().unwrap());
    }

    #[test]
    #[ignore = "actual interactive UI fixture; synthetic stream only, no account or network"]
    fn terminal_command_palette_fixture() {
        assert!(io::stdin().is_terminal());
        let mut out = io::stdout().lock();
        write!(out, "\x1b[2J\x1b[H").unwrap();
        interactive(
            Arc::new(PaletteFixture),
            Some("10000000-0000-4000-8000-000000000001".into()),
            None,
            None,
            &mut out,
            InteractiveRuntime::default(),
            SelectedContext {
                text: String::new(),
                omissions: Vec::new(),
            },
        )
        .unwrap();
    }
    #[test]
    #[ignore = "requires an interactive terminal; uses only in-memory fixture events"]
    fn terminal_cancel_fixture() {
        assert!(io::stdin().is_terminal());
        let mut out = io::stdout().lock();
        interactive(
            Arc::new(Fixture),
            None,
            None,
            None,
            &mut out,
            InteractiveRuntime::default(),
            SelectedContext {
                text: String::new(),
                omissions: Vec::new(),
            },
        )
        .unwrap();
        assert_eq!(
            *CANCELLATIONS.lock().unwrap(),
            vec![(
                "10000000-0000-4000-8000-000000000001".to_owned(),
                "20000000-0000-4000-8000-000000000002".to_owned()
            )]
        );
        assert!(!crossterm::terminal::is_raw_mode_enabled().unwrap());
    }

    #[test]
    fn operation_transcript_records_validated_target_and_delivered_output() {
        let request = crate::domain::models::tools::ToolRequest::from_event(&json!({
            "call_id":"30000000-0000-4000-8000-000000000019",
            "name":"view_file",
            "arguments":{"path":"example.txt","start_line":1}
        }))
        .unwrap();
        let mut state = ChatState::default();
        let summary = record_cli_operation(
            &mut state,
            &request,
            "1: actual output\n2: more data\n",
            Duration::from_millis(1200),
        );
        assert_eq!(
            summary,
            "Read example.txt · Returned · 1.2s · 1: actual output"
        );
        assert_eq!(state.operations.len(), 1);
        assert_eq!(state.operations[0].target, "example.txt");
        assert_eq!(
            state.operations[0].output,
            "1: actual output\n2: more data\n"
        );
        assert_eq!(state.operations[0].elapsed_ms, 1200);
        let untrusted_text = record_cli_operation(
            &mut state,
            &request,
            "This text mentions that approval was denied, as content only.",
            Duration::ZERO,
        );
        assert!(untrusted_text.contains("Returned"));
    }

    #[test]
    fn replacement_approval_card_shows_unambiguous_literal_diff() {
        let request = crate::domain::models::tools::ToolRequest::from_event(&json!({
            "call_id":"30000000-0000-4000-8000-000000000020",
            "name":"replace_file_content",
            "arguments":{"path":"example.txt","find":"old\nvalue","replace":"new\tvalue"}
        }))
        .unwrap();
        let action = crate::domain::services::chat::PendingOutputAction {
            request,
            receipt: crate::domain::models::tools::OutputActionReceipt {
                action_id: "40000000-0000-4000-8000-000000000020".into(),
                call_id: "30000000-0000-4000-8000-000000000020".into(),
                name: "replace_file_content".into(),
                action_kind: "file_change".into(),
                action_digest: String::new(),
                display: "Replace the selected text in example.txt".into(),
                expires_at: "later".into(),
                status: "pending".into(),
            },
            preimage: crate::domain::services::tools::ActionPreimage::File {
                path: std::path::PathBuf::from("example.txt"),
                digest: String::new(),
            },
            completed_result: None,
            assessment: None,
            decision: crate::domain::models::execution::ExecutionDecision::Ask { notice: None },
        };
        let card = approval_card(&action, false);
        assert!(card.contains("Approve file change?"));
        assert!(card.contains("File: example.txt"));
        assert!(card.contains("- \"old\\nvalue\""));
        assert!(card.contains("+ \"new\\tvalue\""));
        assert!(card.contains("Y approve   N deny"));
    }

    #[test]
    #[ignore = "interactive visual fixture; renders a pending synthetic approval only"]
    fn terminal_approval_review_fixture() {
        assert!(io::stdin().is_terminal());
        let fixture = std::env::var("CORTEX_APPROVAL_FIXTURE_KIND").unwrap_or_default();
        let command = fixture == "command";
        let request = crate::domain::models::tools::ToolRequest::from_event(&json!({
            "call_id":"30000000-0000-4000-8000-000000000020",
            "name":if command { "run_command" } else { "replace_file_content" },
            "arguments":if command {
                json!({"cwd":"workspace/packages/cli","argv":["cargo","test","--package","cortex-cli","--test","cli","--","--nocapture"]})
            } else {
                json!({"path":"src/features/conversation/approval_prompt.rs","find":"fn label() -> &'static str {\n    \"old\"\n}","replace":"fn label() -> &'static str {\n    \"new\"\n}"})
            }
        }))
        .unwrap();
        let digest = request.action_digest();
        let name = request.name.as_str().to_owned();
        let action = crate::domain::services::chat::PendingOutputAction {
            request,
            receipt: crate::domain::models::tools::OutputActionReceipt {
                action_id: "40000000-0000-4000-8000-000000000020".into(),
                call_id: "30000000-0000-4000-8000-000000000020".into(),
                name,
                action_kind: if command { "command" } else { "file_change" }.into(),
                action_digest: digest,
                display: "Replace the selected text in example.txt".into(),
                expires_at: "later".into(),
                status: "pending".into(),
            },
            preimage: if command {
                crate::domain::services::tools::ActionPreimage::Command { cwd: ".".into() }
            } else {
                crate::domain::services::tools::ActionPreimage::File {
                    path: std::path::PathBuf::from("example.txt"),
                    digest: String::new(),
                }
            },
            completed_result: None,
            assessment: None,
            decision: crate::domain::models::execution::ExecutionDecision::Ask { notice: None },
        };
        let mut output = io::stdout().lock();
        crossterm::terminal::enable_raw_mode().unwrap();
        write!(output, "\x1b[2J\x1b[H").unwrap();
        let mut surface = Surface::new(
            crossterm::terminal::size().unwrap_or((80, 24)).0,
            crossterm::terminal::size().unwrap_or((80, 24)).1,
            std::env::var_os("NO_COLOR").is_none(),
        );
        if fixture == "outcome" {
            let state = ChatState {
                stage: "answer".into(),
                operations: vec![crate::domain::services::chat::OperationTranscriptEntry {
                    kind: "Command".into(),
                    target: "cargo test".into(),
                    status: "Denied".into(),
                    elapsed_ms: 0,
                    output: "Not executed: command was rejected.".into(),
                    ..Default::default()
                }],
                ..Default::default()
            };
            surface
                .paint(
                    &mut output,
                    &state,
                    true,
                    Some(Duration::from_secs(1)),
                    None,
                    None,
                )
                .unwrap();
        } else {
            surface
                .approval(&mut output, &action, fixture == "child")
                .unwrap();
            surface
                .paint(&mut output, &ChatState::default(), false, None, None, None)
                .unwrap();
        }
        let _ = crossterm::event::read().unwrap();
        crossterm::terminal::disable_raw_mode().unwrap();
        std::process::exit(0);
    }

    #[test]
    fn selected_context_upload_waits_for_first_nonempty_prompt_submission() {
        CONTEXT_UPLOADS.store(0, std::sync::atomic::Ordering::SeqCst);
        let api = Fixture;
        let context = SelectedContext {
            text: "selected typed note".into(),
            omissions: Vec::new(),
        };
        let mut uploaded = false;
        assert!(
            selected_context_files_for_submission(&api, &context, "", &mut uploaded)
                .unwrap()
                .is_empty()
        );
        assert_eq!(CONTEXT_UPLOADS.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(
            selected_context_files_for_submission(&api, &context, "first prompt", &mut uploaded)
                .unwrap(),
            ["10000000-0000-4000-8000-000000000001"]
        );
        assert_eq!(CONTEXT_UPLOADS.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(
            selected_context_files_for_submission(&api, &context, "second prompt", &mut uploaded)
                .unwrap()
                .is_empty()
        );
        assert_eq!(CONTEXT_UPLOADS.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
}

#[cfg(test)]
mod preference_restore_tests {
    use super::*;
    use crate::domain::models::chat::ChatSummary;

    fn saved_chat(overrides: Value) -> ChatSummary {
        let mut value = json!({"session_id":"10000000-0000-4000-8000-000000000001","app_id":"cortex","chat_origin":"cli","title":"Synthetic preferences","updated_at":"2026-12-10T00:00:00Z","model_id":"openrouter:fixture/model"});
        value
            .as_object_mut()
            .unwrap()
            .extend(overrides.as_object().unwrap().clone());
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn saved_chat_preferences_override_account_defaults_on_resume() {
        let chat = saved_chat(
            json!({"effort_override":"medium","memory_scope_override":"off","thinking_override":false,"needs_web_override":false,"web_mode_override":"deep"}),
        );
        let mut options = AgentOptions {
            thinking: true,
            needs_web: true,
            ..Default::default()
        };
        apply_account_preferences(
            &json!({"effort":"low","memory_scope":"local","thinking":true,"needs_web":true,"web_mode":"fast"}),
            &mut options,
        );
        apply_chat_preferences(&chat, &mut options, true);
        assert_eq!(
            options.model_id.as_deref(),
            Some("openrouter:fixture/model")
        );
        assert_eq!(options.effort.as_deref(), Some("medium"));
        assert_eq!(options.memory_scope.as_deref(), Some("off"));
        assert!(!options.use_memory && !options.thinking && !options.needs_web);
        assert_eq!(options.web_mode, "deep");
    }

    #[test]
    fn inherited_settings_reset_the_previous_chat_preferences() {
        let mut options = AgentOptions {
            effort: Some("high".into()),
            memory_scope: Some("global".into()),
            memory_topic: Some("previous chat".into()),
            ..Default::default()
        };
        let chat = saved_chat(json!({"effort_override":null,"memory_scope_override":null}));
        apply_account_preferences(
            &json!({"effort":"low","memory_scope":"local","thinking":false,"needs_web":false,"web_mode":"fast"}),
            &mut options,
        );
        apply_chat_preferences(&chat, &mut options, true);
        assert_eq!(options.effort.as_deref(), Some("low"));
        assert_eq!(options.memory_scope.as_deref(), Some("local"));
        assert!(options.use_memory && options.memory_topic.is_none());
    }

    #[test]
    fn explicit_web_flag_keeps_web_enabled_with_saved_mode() {
        let chat = saved_chat(json!({"needs_web_override":false,"web_mode_override":"deep"}));
        let mut options = AgentOptions {
            needs_web: true,
            ..Default::default()
        };
        apply_chat_preferences(&chat, &mut options, false);
        assert!(options.needs_web);
        assert_eq!(options.web_mode, "deep");
    }
    struct SwitchFixture {
        settings: Result<Value, ChatFailure>,
    }
    impl ChatApi for SwitchFixture {
        fn send(&self, _: Option<&str>, _: &str) -> Result<Box<dyn Read + Send>, ChatFailure> {
            Err(ChatFailure::InvalidInput)
        }
        fn chats(&self) -> Result<Vec<ChatSummary>, ChatFailure> {
            Ok(vec![])
        }
        fn history(&self, _: &str) -> Result<ChatPage, ChatFailure> {
            Ok(ChatPage {
                chat: saved_chat(json!({"needs_web_override":false,"web_mode_override":"deep"})),
                input_origins: Default::default(),
                input_attachments: Default::default(),
                inputs: vec![],
                outputs: vec![],
            })
        }
        fn reconnect(&self, _: &str, _: &str, _: u64) -> Result<Box<dyn Read + Send>, ChatFailure> {
            Err(ChatFailure::InvalidInput)
        }
        fn cancel(&self, _: &str, _: &str) -> Result<(), ChatFailure> {
            Err(ChatFailure::InvalidInput)
        }
        fn account_settings(&self) -> Result<Value, ChatFailure> {
            self.settings.clone()
        }
    }
    fn switch_fixture(
        explicit_web: bool,
        settings: Result<Value, ChatFailure>,
        options: &mut AgentOptions,
    ) -> (bool, Option<String>, String) {
        let mut chat = Some("20000000-0000-4000-8000-000000000002".to_owned());
        let mut out = Vec::new();
        let switched = switch_to_conversation(
            "10000000-0000-4000-8000-000000000001".into(),
            Arc::new(SwitchFixture { settings }),
            explicit_web,
            &mut None,
            None,
            &mut chat,
            &mut ChatState::default(),
            &mut None,
            &mut None,
            None,
            &mut None,
            &mut ParentEventPump::default(),
            &mut None,
            &mut None,
            &mut None,
            &mut false,
            &mut false,
            &mut TurnControl::default(),
            options,
            &mut TerminalText::default(),
            &mut false,
            &mut Surface::new(80, 24, false),
            &mut out,
        )
        .unwrap();
        (switched, chat, String::from_utf8(out).unwrap())
    }
    #[test]
    fn actual_switch_preserves_explicit_web_and_resets_sparse_preferences() {
        let mut options = AgentOptions {
            needs_web: true,
            thinking: true,
            effort: Some("high".into()),
            memory_scope: Some("global".into()),
            memory_topic: Some("old chat".into()),
            decisions: true,
            ..Default::default()
        };
        let (switched, chat, _) =
            switch_fixture(true, Ok(json!({"data":{"needs_web":false}})), &mut options);
        assert!(switched);
        assert_eq!(
            chat.as_deref(),
            Some("10000000-0000-4000-8000-000000000001")
        );
        assert!(options.needs_web && options.decisions);
        assert!(!options.thinking);
        assert!(
            options.effort.is_none()
                && options.memory_scope.is_none()
                && options.memory_topic.is_none()
        );
        assert_eq!(options.web_mode, "deep");
    }
    #[test]
    fn actual_switch_keeps_current_conversation_when_defaults_are_unavailable() {
        let mut options = AgentOptions {
            effort: Some("high".into()),
            ..Default::default()
        };
        let original = options.clone();
        let (switched, chat, text) =
            switch_fixture(false, Err(ChatFailure::Connection), &mut options);
        assert!(!switched);
        assert_eq!(
            chat.as_deref(),
            Some("20000000-0000-4000-8000-000000000002")
        );
        assert_eq!(options, original);
        assert!(text.contains("Could not restore conversation settings"));
    }
}

#[cfg(test)]
mod heartbeat_connection_tests {
    use super::*;
    fn result(session: &mut LocalActionSession, value: Result<(), ChatFailure>) {
        let (tx, rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            let _ = tx.send(value);
        });
        session.heartbeat_job = Some((rx, worker));
        for _ in 0..100 {
            let _ = session.heartbeat();
            if session.heartbeat_job.is_none() {
                break;
            }
            thread::sleep(Duration::from_millis(1));
        }
    }
    #[test]
    fn idle_without_session_is_quiet_and_failure_recovery_is_reported_once() {
        let mut session = LocalActionSession::new(None);
        for _ in 0..100 {
            assert!(session.heartbeat().is_ok());
            assert!(session.take_connection_change().is_none());
        }
        session.session_id = Some("10000000-0000-4000-8000-000000000001".into());
        result(&mut session, Err(ChatFailure::HttpStatus(502)));
        assert_eq!(session.take_connection_change(), Some(false));
        assert_eq!(session.heartbeat_error, Some(ChatFailure::HttpStatus(502)));
        assert!(session.take_connection_change().is_none());
        result(&mut session, Err(ChatFailure::HttpStatus(502)));
        assert!(session.take_connection_change().is_none());
        result(&mut session, Ok(()));
        assert_eq!(session.take_connection_change(), Some(true));
        assert!(session.take_connection_change().is_none());
        assert_eq!(
            session.session_id.as_deref(),
            Some("10000000-0000-4000-8000-000000000001")
        );
        session.session_id = None;
    }
}

#[cfg(test)]
mod keyed_saved_work_tests {
    use super::*;
    struct Api;
    impl ChatApi for Api {
        fn send(&self, _: Option<&str>, _: &str) -> Result<Box<dyn Read + Send>, ChatFailure> {
            panic!("saved work must not start a model")
        }
        fn chats(&self) -> Result<Vec<crate::domain::models::chat::ChatSummary>, ChatFailure> {
            Ok(vec![])
        }
        fn history(&self, _: &str) -> Result<ChatPage, ChatFailure> {
            Ok(serde_json::from_value(json!({"chat":{"session_id":"10000000-0000-4000-8000-000000000001","app_id":"cortex","title":"fixture","updated_at":"now"},"inputs":[{"input_id":"30000000-0000-4000-8000-000000000002","text":"Second original question"},{"input_id":"30000000-0000-4000-8000-000000000001","text":"First original question"}],"outputs":[{"output_id":"20000000-0000-4000-8000-000000000001","input_id":"30000000-0000-4000-8000-000000000001","status":"done","text":"first answer"},{"output_id":"20000000-0000-4000-8000-000000000002","input_id":"30000000-0000-4000-8000-000000000002","status":"running","text":""}]})).unwrap())
        }
        fn retained_work(&self, _: &str, output: &str) -> Result<Vec<StreamEvent>, ChatFailure> {
            Ok(vec![
                StreamEvent {
                    id: Some(1),
                    name: "tool_call".into(),
                    message: "".into(),
                    data: json!({"call_id":"40000000-0000-4000-8000-000000000001","name":"run_command","arguments":{"cwd":".","argv":["printf",output]}}),
                },
                StreamEvent {
                    id: Some(2),
                    name: "thinking".into(),
                    message: "".into(),
                    data: json!({"text":"PRIVATE-SENTINEL"}),
                },
            ])
        }
        fn reconnect(&self, _: &str, _: &str, _: u64) -> Result<Box<dyn Read + Send>, ChatFailure> {
            panic!("view-only metadata does not attach an action controller")
        }
        fn cancel(&self, _: &str, _: &str) -> Result<(), ChatFailure> {
            panic!("view-only metadata must not change execution")
        }
    }
    struct DurableApi;
    impl ChatApi for DurableApi {
        fn send(&self, _: Option<&str>, _: &str) -> Result<Box<dyn Read + Send>, ChatFailure> {
            panic!("replay cannot generate")
        }
        fn chats(&self) -> Result<Vec<crate::domain::models::chat::ChatSummary>, ChatFailure> {
            Ok(vec![])
        }
        fn history(&self, id: &str) -> Result<ChatPage, ChatFailure> {
            Api.history(id)
        }
        fn reconnect(&self, _: &str, _: &str, _: u64) -> Result<Box<dyn Read + Send>, ChatFailure> {
            panic!("replay cannot reconnect an executor")
        }
        fn cancel(&self, _: &str, _: &str) -> Result<(), ChatFailure> {
            panic!("replay cannot cancel")
        }
        fn public_work(
            &self,
            chat: &str,
            output: &str,
            after: i64,
            after_actions: i64,
        ) -> Result<crate::domain::models::public_work::WorkPage, ChatFailure> {
            assert_eq!(after, 0);
            assert_eq!(after_actions, 0);
            Ok(serde_json::from_value(json!({"schema_version":1,"view_only":true,"app_id":"cortex","session_id":chat,"output_id":output,"output_status":"failed",
                "records":[{"event_id":"30000000-0000-4000-8000-000000000001","sequence":1,"call_id":"40000000-0000-4000-8000-000000000001","kind":"proposal","tool_name":"replace_file_content","recorded_at":"now","payload":{"summary":"Proposed file edit","details":"path: settings.ini","truncated":false,"original_bytes":18}},
                {"event_id":"30000000-0000-4000-8000-000000000002","sequence":2,"call_id":"40000000-0000-4000-8000-000000000001","kind":"observed","tool_name":"replace_file_content","recorded_at":"now","payload":{"summary":"Observed executor result","details":"Updated settings.ini\n@@ -2,1 +2,1 @@\n-development\n+production","truncated":false,"original_bytes":90}}],
                "actions":[{"sequence":1,"call_id":"40000000-0000-4000-8000-000000000001","executor_session_id":"50000000-0000-4000-8000-000000000001","tool_name":"replace_file_content","action_id":"60000000-0000-4000-8000-000000000001","approved":true,"answered_at":"time1","claimed_at":"time2","cancelled_at":null,"proposed_at":"time0"},
                {"sequence":2,"call_id":"40000000-0000-4000-8000-000000000002","executor_session_id":"50000000-0000-4000-8000-000000000001","tool_name":"replace_file_content","action_id":"60000000-0000-4000-8000-000000000002","approved":null,"answered_at":null,"claimed_at":null,"cancelled_at":null,"proposed_at":"time0"}],
                "next_after":null,"next_actions_after":null,"limited":false,"actions_limited":false,"legacy_proposals_limited":false,"legacy_results_unavailable":false})).unwrap())
        }
    }
    struct OlderApi;
    impl ChatApi for OlderApi {
        fn send(&self, _: Option<&str>, _: &str) -> Result<Box<dyn Read + Send>, ChatFailure> {
            panic!("never dispatch")
        }
        fn chats(&self) -> Result<Vec<crate::domain::models::chat::ChatSummary>, ChatFailure> {
            Ok(vec![])
        }
        fn history(&self, id: &str) -> Result<ChatPage, ChatFailure> {
            self.history_page(id, None, 20)
        }
        fn history_page(
            &self,
            id: &str,
            before: Option<&str>,
            _: u32,
        ) -> Result<ChatPage, ChatFailure> {
            let indexes = if before.is_some() {
                vec![1]
            } else {
                vec![5, 4, 3, 2]
            };
            let inputs=indexes.iter().map(|i|json!({"input_id":format!("30000000-0000-4000-8000-{i:012}"),"text":format!("Question {i}")})).collect::<Vec<_>>();
            let mut outputs=indexes.iter().map(|i|json!({"output_id":format!("20000000-0000-4000-8000-{i:012}"),"input_id":format!("30000000-0000-4000-8000-{i:012}"),"status":"done","text":"answer"})).collect::<Vec<_>>();
            if before.is_none() {
                for i in 6..10 {
                    outputs.push(json!({"output_id":format!("20000000-0000-4000-8000-{i:012}"),"input_id":"30000000-0000-4000-8000-000000000002","status":"failed","text":"failed earlier attempt"}));
                }
            }
            Ok(serde_json::from_value(json!({"chat":{"session_id":id,"app_id":"cortex","title":"fixture","updated_at":"now"},"inputs":inputs,"outputs":outputs})).unwrap())
        }
        fn public_work(
            &self,
            chat: &str,
            output: &str,
            after: i64,
            after_actions: i64,
        ) -> Result<crate::domain::models::public_work::WorkPage, ChatFailure> {
            DurableApi.public_work(chat, output, after, after_actions)
        }
        fn reconnect(&self, _: &str, _: &str, _: u64) -> Result<Box<dyn Read + Send>, ChatFailure> {
            panic!("never reconnect")
        }
        fn cancel(&self, _: &str, _: &str) -> Result<(), ChatFailure> {
            panic!("never cancel")
        }
    }
    #[test]
    fn fourth_input_and_fourth_output_are_reachable_and_earlier_page_is_read_only() {
        let chat = "10000000-0000-4000-8000-000000000001";
        let first = begin_saved_work(Arc::new(OlderApi), chat.into())
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert_eq!(first.turns.len(), 8);
        assert!(first.turns.iter().any(|t| t.question == "Question 5"));
        assert!(
            first
                .turns
                .iter()
                .any(|t| t.output == "20000000-0000-4000-8000-000000000009")
        );
        let earlier = begin_saved_work_page(Arc::new(OlderApi), chat.into(), first.before)
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert!(earlier.prepend && !earlier.failed);
        assert_eq!(earlier.turns[0].question, "Question 1");
        assert!(
            earlier.turns[0]
                .lines
                .iter()
                .any(|line| line.contains("@@ -2,1 +2,1 @@"))
        );
    }

    struct AttachmentApi;
    impl ChatApi for AttachmentApi {
        fn send(&self, _: Option<&str>, _: &str) -> Result<Box<dyn Read + Send>, ChatFailure> {
            panic!("attachment replay cannot generate")
        }
        fn chats(&self) -> Result<Vec<crate::domain::models::chat::ChatSummary>, ChatFailure> {
            Ok(vec![])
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
            let mut page = OlderApi.history_page(id, before, limit)?;
            let input = if before.is_some() {
                "30000000-0000-4000-8000-000000000001"
            } else {
                "30000000-0000-4000-8000-000000000005"
            };
            let files = serde_json::from_value(json!([
                {"file_id":"50000000-0000-4000-8000-000000000001","name":"Review brief.doc","content_type":"application/msword","size_bytes":1450},
                {"file_id":"50000000-0000-4000-8000-000000000002","name":"numbers.csv","content_type":"text/csv","size_bytes":32}
            ])).unwrap();
            page.input_attachments.insert(input.into(), files);
            Ok(page)
        }
        fn public_work(
            &self,
            chat: &str,
            output: &str,
            after: i64,
            after_actions: i64,
        ) -> Result<crate::domain::models::public_work::WorkPage, ChatFailure> {
            DurableApi.public_work(chat, output, after, after_actions)
        }
        fn reconnect(&self, _: &str, _: &str, _: u64) -> Result<Box<dyn Read + Send>, ChatFailure> {
            panic!("attachment replay cannot attach executor")
        }
        fn cancel(&self, _: &str, _: &str) -> Result<(), ChatFailure> {
            panic!("attachment replay cannot cancel")
        }
    }

    #[test]
    fn retained_output_and_earlier_input_keep_named_authenticated_attachment_links() {
        let chat = "10000000-0000-4000-8000-000000000001";
        let first = begin_saved_work(Arc::new(AttachmentApi), chat.into())
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        let latest = first
            .turns
            .iter()
            .find(|turn| turn.question == "Question 5")
            .unwrap();
        for marker in [
            "Attached · Review brief.doc · application/msword · 1450 B",
            "Attached · numbers.csv · text/csv · 32 B",
            "/files/50000000-0000-4000-8000-000000000001/content?app_id=cortex",
            "/files/50000000-0000-4000-8000-000000000002/content?app_id=cortex",
            "Download (sign-in required)",
        ] {
            assert!(
                latest.lines.iter().any(|line| line.contains(marker)),
                "missing {marker}"
            );
        }
        assert!(
            first
                .turns
                .iter()
                .filter(|turn| turn.question != "Question 5")
                .all(|turn| !turn.lines.iter().any(|line| line.contains("numbers.csv")))
        );

        let earlier = begin_saved_work_page(Arc::new(AttachmentApi), chat.into(), first.before)
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert!(earlier.prepend && !earlier.failed);
        assert_eq!(earlier.turns[0].question, "Question 1");
        assert!(
            earlier.turns[0]
                .lines
                .iter()
                .any(|line| line.contains("Review brief.doc"))
        );
        assert!(
            earlier.turns[0]
                .lines
                .iter()
                .any(|line| line.contains("Download (sign-in required)"))
        );
        assert!(
            earlier.turns[0]
                .lines
                .iter()
                .any(|line| line.contains("@@ -2,1 +2,1 @@"))
        );
    }

    struct ChildApi;
    impl ChatApi for ChildApi {
        fn send(&self, _: Option<&str>, _: &str) -> Result<Box<dyn Read + Send>, ChatFailure> {
            panic!("child replay cannot generate")
        }
        fn chats(&self) -> Result<Vec<crate::domain::models::chat::ChatSummary>, ChatFailure> {
            Ok(vec![])
        }
        fn history(&self, id: &str) -> Result<ChatPage, ChatFailure> {
            Api.history(id)
        }
        fn reconnect(&self, _: &str, _: &str, _: u64) -> Result<Box<dyn Read + Send>, ChatFailure> {
            panic!("child replay cannot attach executor")
        }
        fn cancel(&self, _: &str, _: &str) -> Result<(), ChatFailure> {
            panic!("child replay cannot cancel")
        }
        fn public_work(
            &self,
            chat: &str,
            output: &str,
            after: i64,
            after_actions: i64,
        ) -> Result<crate::domain::models::public_work::WorkPage, ChatFailure> {
            let mut page = DurableApi.public_work(chat, output, after, after_actions)?;
            let child_output = if output.ends_with('1') {
                "20000000-0000-4000-8000-000000000003"
            } else {
                "20000000-0000-4000-8000-000000000001"
            };
            page.children = vec![crate::domain::models::public_work::WorkChild {
                parent_call_id: "40000000-0000-4000-8000-000000000004".into(),
                child_session_id: chat.into(),
                child_output_id: child_output.into(),
                executor_session_id: "50000000-0000-4000-8000-000000000001".into(),
                child_id: "60000000-0000-4000-8000-000000000003".into(),
                orchestration_status: "failed".into(),
                output_status: "failed".into(),
            }];
            Ok(page)
        }
    }
    #[test]
    fn failed_child_diff_is_restored_and_defensive_cycle_guard_never_dispatches() {
        let lines = saved_public_work(
            &ChildApi,
            "10000000-0000-4000-8000-000000000001",
            "20000000-0000-4000-8000-000000000001",
        )
        .unwrap()
        .join("\n");
        assert!(lines.contains(
            "Child output 20000000-0000-4000-8000-000000000003 · failed · orchestration failed"
        ));
        assert_eq!(lines.matches("@@ -2,1 +2,1 @@").count(), 2);
        assert!(lines.contains("depth/count/cycle boundary"));
    }

    #[test]
    fn completed_edit_diff_restores_without_executing_and_pending_is_distinct() {
        let lines = saved_public_work(
            &DurableApi,
            "10000000-0000-4000-8000-000000000001",
            "20000000-0000-4000-8000-000000000001",
        )
        .unwrap()
        .join("\n");
        for required in [
            "settings.ini",
            "@@ -2,1 +2,1 @@",
            "-development",
            "+production",
            "Approved · replace_file_content · call",
            "Claimed by executor",
            "Approval not recorded",
            "duration was not reported",
            "Actual result/diff unavailable for call 40000000-0000-4000-8000-000000000002",
        ] {
            assert!(lines.contains(required), "missing {required}");
        }
        assert!(!lines.contains(
            "Actual result/diff unavailable for call 40000000-0000-4000-8000-000000000001"
        ));
    }

    #[test]
    fn replay_is_keyed_chronological_includes_running_and_never_dispatches() {
        let pump = begin_saved_work(Arc::new(Api), "10000000-0000-4000-8000-000000000001".into());
        let turns = pump
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .turns;
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].question, "First original question");
        assert_eq!(turns[1].question, "Second original question");
        assert_eq!(turns[1].status, "running");
        assert!(
            turns[0]
                .lines
                .join("\n")
                .contains("Legacy proposal · run_command")
        );
        assert!(!turns[0].lines.join("\n").contains(&turns[1].output));
        assert!(turns[1].lines.join("\n").contains("still running"));
        assert!(
            !turns
                .iter()
                .flat_map(|t| &t.lines)
                .any(|line| line.contains("PRIVATE-SENTINEL"))
        );
    }
}

#[cfg(test)]
mod heartbeat_indicator_render_tests {
    use super::*;
    #[test]
    fn flapping_private_executor_has_zero_normal_transition_history_rows_with_remote_off() {
        let mut session = LocalActionSession::new(None);
        let mut surface = Surface::new(100, 30, false);
        surface.set_link(None);
        let state = ChatState::default();
        let editor = Editor::default();
        let mut normal = vec![];
        for failed in [true, false, true, false] {
            session.heartbeat_failed = failed;
            session.heartbeat_error = failed.then_some(ChatFailure::HttpStatus(502));
            assert!(refresh_local_execution_indicator(
                &mut session,
                &mut surface
            ));
            surface
                .paint(&mut normal, &state, false, None, Some(&editor), None)
                .unwrap();
            assert!(!refresh_local_execution_indicator(
                &mut session,
                &mut surface
            ));
        }
        let text = String::from_utf8_lossy(&normal);
        assert!(!text.contains("Local execution connection"));
        assert!(text.contains("Local actions paused"));
        assert!(!text.contains("Remote off"));
        surface.latest_work(true);
        let mut logs = vec![];
        surface
            .paint(&mut logs, &state, true, None, Some(&editor), None)
            .unwrap();
        let text = String::from_utf8_lossy(&logs);
        assert_eq!(
            text.matches("Local execution connection interrupted")
                .count(),
            2
        );
        assert_eq!(
            text.matches("Local execution connection restored").count(),
            2
        );
    }
}

#[cfg(test)]
mod remote_off_disconnect_tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn rc_off_disconnects_is_idempotent_and_allows_reconnecting() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let registered = Arc::new(AtomicUsize::new(0));
        let unregistered = Arc::new(AtomicUsize::new(0));
        let stop_server = Arc::new(AtomicBool::new(false));
        let reg_srv = registered.clone();
        let unreg_srv = unregistered.clone();
        let stop_srv = stop_server.clone();
        let server = thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            let mut active_streams = Vec::new();
            while !stop_srv.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let mut request_line = String::new();
                        if reader.read_line(&mut request_line).is_err() {
                            continue;
                        }
                        let mut content_len = 0usize;
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).is_err() || line == "\r\n" || line.is_empty() {
                                break;
                            }
                            if let Some((name, val)) = line.split_once(':')
                                && name.eq_ignore_ascii_case("content-length")
                            {
                                content_len = val.trim().parse().unwrap_or(0);
                            }
                        }
                        if content_len > 0 {
                            let mut body = vec![0u8; content_len];
                            let _ = reader.read_exact(&mut body);
                        }
                        let mut parts = request_line.split_whitespace();
                        let method = parts.next().unwrap_or("");
                        let path = parts.next().unwrap_or("");
                        if method == "POST" && path == "/apps/cortex/v1/remote/sessions" {
                            let n = reg_srv.fetch_add(1, Ordering::SeqCst) + 1;
                            let sid = format!("40000000-0000-4000-8000-{n:012}");
                            let body = json!({
                                "data": {
                                    "session_id": sid,
                                    "device_name": "test-host",
                                    "platform": "linux",
                                    "chat_session_id": null,
                                    "online": true,
                                    "phone_control": true,
                                    "last_seen_ms": 1
                                }
                            })
                            .to_string();
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = stream.write_all(resp.as_bytes());
                        } else if method == "DELETE" && path.starts_with("/apps/cortex/v1/remote/sessions/") {
                            unreg_srv.fetch_add(1, Ordering::SeqCst);
                            let body = json!({"data": {"deleted": true}}).to_string();
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = stream.write_all(resp.as_bytes());
                        } else if method == "POST" && path.contains("/events") {
                            let body = json!({"data": {"ok": true}}).to_string();
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = stream.write_all(resp.as_bytes());
                        } else if method == "GET" && path.contains("/commands") {
                            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n");
                            active_streams.push(stream);
                        } else {
                            let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 2\r\n\r\n{}");
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let client = Arc::new(
            CortexClient::with_base(
                &format!("http://{addr}/apps/cortex/v1"),
                Arc::new(crate::domain::models::native_auth::Session {
                    session_id: "test-session".into(),
                    csrf_token: "test-csrf".into(),
                }),
            )
            .unwrap(),
        );
        let mut remote: Option<RemoteSessionGuard> = None;
        let mut publisher: Option<RemotePublisher> = None;
        let mut thinking_visible = true;
        let mut agent_options = AgentOptions::default();
        let mut resume_choices = Vec::new();
        let mut surface = Surface::new(100, 30, false);
        let state = ChatState::default();
        let editor = Editor::default();

        let mut run = |cmd: SlashCommand, raw: &str| {
            let mut out = Vec::new();
            let action = execute_slash(
                cmd,
                raw,
                false,
                None,
                Some(&client),
                Some(client.as_ref()),
                &mut remote,
                &mut publisher,
                &mut thinking_visible,
                &mut agent_options,
                ExecutionMode::Supervised,
                None,
                &mut resume_choices,
                &mut surface,
                &mut out,
            )
            .unwrap();
            assert!(matches!(action, SlashAction::Continue));
            surface.set_link(remote.as_ref().map(|r| {
                r.listener_online.load(Ordering::Relaxed)
                    && !r.publisher.failed.load(Ordering::Relaxed)
            }));
            let mut frame = Vec::new();
            surface
                .paint(&mut frame, &state, false, None, Some(&editor), None)
                .unwrap();
            (
                String::from_utf8_lossy(&out).into_owned(),
                String::from_utf8_lossy(&frame).into_owned(),
                remote.is_some(),
                publisher.is_some(),
            )
        };

        let (out, frame, has_remote, has_pub) = run(SlashCommand::RemoteOff, "/rc off");
        assert!(out.contains("Phone control is already disabled."));
        assert!(!frame.contains("Remote off") && !frame.contains("Phone"));
        assert!(!has_remote && !has_pub);

        let (out, frame, has_remote, has_pub) = run(SlashCommand::RemoteOn, "/rc on");
        assert!(out.contains("Phone control is enabled for this session."));
        assert!(frame.contains("Phone connected"));
        assert!(has_remote && has_pub);
        assert_eq!(registered.load(Ordering::SeqCst), 1);

        let (out, _, _, _) = run(SlashCommand::RemoteStatus, "/rc status");
        assert!(out.contains("Phone control is enabled for this session."));

        let (out, frame, has_remote, has_pub) = run(SlashCommand::RemoteOff, "/rc off");
        assert!(out.contains("Phone control is disabled for this session."));
        assert!(!frame.contains("Remote off") && !frame.contains("Phone"));
        assert!(!has_remote && !has_pub);
        assert_eq!(unregistered.load(Ordering::SeqCst), 1);

        let (out, frame, _, _) = run(SlashCommand::RemoteOff, "/rc off");
        assert!(out.contains("Phone control is already disabled."));
        assert!(!frame.contains("Remote off") && !frame.contains("Phone"));
        assert_eq!(unregistered.load(Ordering::SeqCst), 1);

        let (out, frame, _, _) = run(SlashCommand::RemoteOn, "/rc on");
        assert!(out.contains("Phone control is enabled for this session."));
        assert!(frame.contains("Phone connected"));
        assert_eq!(registered.load(Ordering::SeqCst), 2);

        let (out, frame, _, _) = run(SlashCommand::RemoteOff, "/rc off");
        assert!(out.contains("Phone control is disabled for this session."));
        assert!(!frame.contains("Remote off") && !frame.contains("Phone"));
        assert_eq!(unregistered.load(Ordering::SeqCst), 2);

        stop_server.store(true, Ordering::Relaxed);
        let _ = server.join();
    }

    #[test]
    fn remote_publisher_recovers_from_transient_event_failure() {
        let failed = AtomicBool::new(false);
        let attempts = std::sync::atomic::AtomicUsize::new(0);
        let mut waits = Vec::new();
        let ok = deliver_remote_event_with_retry(
            |_| {
                let n = attempts.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    Err(ChatFailure::HttpStatus(503))
                } else {
                    Ok(())
                }
            },
            &json!({"stage": "accept"}),
            &failed,
            |d| waits.push(d),
        );
        assert!(ok);
        assert!(!failed.load(Ordering::Relaxed));
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert_eq!(waits.len(), 1);

        let non_retry = deliver_remote_event_with_retry(
            |_| Err(ChatFailure::InvalidInput),
            &json!({"stage": "progress"}),
            &failed,
            |_| {},
        );
        assert!(!non_retry);
        assert!(!failed.load(Ordering::Relaxed));

        let next = deliver_remote_event_with_retry(
            |_| Ok(()),
            &json!({"stage": "answer_part"}),
            &failed,
            |_| {},
        );
        assert!(next);
        assert!(!failed.load(Ordering::Relaxed));
    }

    #[test]
    fn pre_stream_http_rejection_publishes_parent_error_and_error_turn_end() {
        use crate::domain::models::chat::ChatPage;
        struct Reject400Api;
        impl ChatApi for Reject400Api {
            fn send(&self, _: Option<&str>, _: &str) -> Result<Box<dyn Read + Send>, ChatFailure> {
                Err(ChatFailure::Rejected(Some(1003)))
            }
            fn send_agent_with_options(
                &self,
                _: Option<&str>,
                _: &str,
                _: &[String],
                _: Option<&str>,
                _: &AgentOptions,
            ) -> Result<Box<dyn Read + Send>, ChatFailure> {
                Err(ChatFailure::Rejected(Some(1003)))
            }
            fn chats(&self) -> Result<Vec<crate::domain::models::chat::ChatSummary>, ChatFailure> {
                Ok(Vec::new())
            }
            fn history(&self, _: &str) -> Result<ChatPage, ChatFailure> {
                Err(ChatFailure::InvalidInput)
            }
            fn reconnect(&self, _: &str, _: &str, _: u64) -> Result<Box<dyn Read + Send>, ChatFailure> {
                Err(ChatFailure::InvalidInput)
            }
            fn cancel(&self, _: &str, _: &str) -> Result<(), ChatFailure> {
                Ok(())
            }
        }

        let (publish_sender, publish_receiver) = mpsc::sync_channel(8);
        let publisher = RemotePublisher {
            sender: publish_sender,
            failed: Arc::new(AtomicBool::new(false)),
        };
        let context = RemoteTurnContext::new(None, Some(99));
        let mut receiver = Some(begin_turn_with_context(
            Arc::new(Reject400Api),
            None,
            "bad input".into(),
            Vec::new(),
            Some(publisher.clone()),
            Some(context.clone()),
            None,
        ));
        let mut parent_pump = ParentEventPump::default();
        let deadline = Instant::now() + Duration::from_secs(2);
        let failure = loop {
            match parent_pump.poll(receiver.as_ref().unwrap(), false) {
                ParentEventPoll::Event(Err(error)) => break error,
                ParentEventPoll::Empty if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(5));
                }
                _ => panic!("expected rejection failure"),
            }
        };
        assert_eq!(failure, ChatFailure::Rejected(Some(1003)));
        let mut finish_pending = false;
        let mut child_tracker = None;
        let mut child_state = None;
        assert!(cleanup_remote_turn(
            &mut finish_pending,
            true,
            &mut receiver,
            &mut child_tracker,
            &mut child_state,
            Some(&publisher),
            Some(&context),
        ));
        let first = publish_receiver.try_recv().unwrap();
        assert!(matches!(
            first,
            PublishMessage::Event(RemoteEventKind::Progress, ref body)
                if body["stage"] == "parent_error"
                    && body["message"].as_str().unwrap_or("").contains("1003")
        ));
        let second = publish_receiver.try_recv().unwrap();
        assert!(matches!(
            second,
            PublishMessage::Terminal(ref body) if body["status"] == "error"
        ));
    }

    #[test]
    fn large_paste_collapses_for_display_and_restores_exact_utf8_bytes() {
        let mut store = PasteStore::default();
        let payload = "line 1 สวัสดี\nline 2 olá\nline 3\nline 4\nline 5\nline 6\nline 7";
        let placeholder = store.add(payload);
        assert!(placeholder.starts_with("[Pasted text #1 · +7 lines · Ctrl+O to inspect]"));
        let (display, expanded) = store.expand(&format!("Summarize:\n{placeholder}"));
        assert!(display.contains("[Pasted text #1 · +7 lines · Ctrl+O to inspect]"));
        assert!(!display.contains("line 6"));
        assert_eq!(expanded, format!("Summarize:\n{payload}"));
    }

    #[test]
    fn resume_picker_builds_relative_timestamps_and_filters_search() {
        use crate::domain::models::chat::ChatSummary;
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-11T15:30:00+00:00")
            .unwrap()
            .with_timezone(&chrono::Local);
        let today = now.to_rfc3339();
        let chats = vec![
            ChatSummary {
                session_id: "10000000-0000-4000-8000-000000000001".into(),
                app_id: "cortex".into(),
                chat_origin: "cli".into(),
                title: "Refactor picker".into(),
                updated_at: today,
                model_id: Some("cortex-m0".into()),
                ..Default::default()
            },
            ChatSummary {
                session_id: "10000000-0000-4000-8000-000000000002".into(),
                app_id: "cortex".into(),
                chat_origin: "cli".into(),
                title: "Database schema".into(),
                updated_at: "2026-12-05T09:15:00+00:00".into(),
                ..Default::default()
            },
        ];
        let mut state = build_resume_picker_state(&chats, now, false);
        let lines = state.render_lines(80, 24);
        let text = lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>().join("\n");
        assert!(text.contains("New conversation"));
        assert!(text.contains("Today,"));
        assert!(text.contains("Refactor picker"));
        state.query = "schema".into();
        let filtered = state.filtered_indices();
        assert_eq!(filtered, vec![1]);
    }

    #[test]
    fn steer_and_pause_requests_patch_output() {
        use crate::domain::models::chat::ChatPage;

        struct SteerApi {
            calls: Mutex<Vec<(String, String, String, String)>>,
        }
        impl ChatApi for SteerApi {
            fn send(&self, _: Option<&str>, _: &str) -> Result<Box<dyn Read + Send>, ChatFailure> {
                Err(ChatFailure::InvalidInput)
            }
            fn chats(&self) -> Result<Vec<crate::domain::models::chat::ChatSummary>, ChatFailure> {
                Ok(Vec::new())
            }
            fn history(&self, _: &str) -> Result<ChatPage, ChatFailure> {
                Err(ChatFailure::InvalidInput)
            }
            fn reconnect(&self, _: &str, _: &str, _: u64) -> Result<Box<dyn Read + Send>, ChatFailure> {
                Err(ChatFailure::InvalidInput)
            }
            fn cancel(&self, _: &str, _: &str) -> Result<(), ChatFailure> {
                Ok(())
            }
            fn patch_execution(&self, chat: &str, output: &str, paused: bool) -> Result<(), ChatFailure> {
                self.calls.lock().unwrap().push((
                    "pause".into(),
                    chat.into(),
                    output.into(),
                    paused.to_string(),
                ));
                Ok(())
            }
            fn steer_output(
                &self,
                chat: &str,
                output: &str,
                text: &str,
                mode: &str,
            ) -> Result<(), ChatFailure> {
                self.calls.lock().unwrap().push((
                    "steer".into(),
                    chat.into(),
                    format!("{output}:{mode}"),
                    text.into(),
                ));
                Ok(())
            }
        }

        assert_eq!(
            parse_active_steer_input("skip tests"),
            Ok(Some(("skip tests".to_owned(), "inject_next_step")))
        );
        assert_eq!(
            parse_active_steer_input("/steer focus on src"),
            Ok(Some(("focus on src".to_owned(), "inject_next_step")))
        );
        assert_eq!(
            parse_active_steer_input("/steer --replan switch to sql"),
            Ok(Some(("switch to sql".to_owned(), "replan_abort_pending")))
        );
        assert!(parse_active_steer_input("/help").is_err());

        let api = SteerApi {
            calls: Mutex::new(Vec::new()),
        };
        let state = ChatState {
            chat_id: Some("10000000-0000-4000-8000-000000000001".into()),
            output_id: Some("20000000-0000-4000-8000-000000000002".into()),
            ..Default::default()
        };
        let mut controls = TurnControl {
            paused: true,
            ..Default::default()
        };
        let mut pending = std::collections::VecDeque::from([
            ("focus on src".to_owned(), "inject_next_step"),
            ("replan db".to_owned(), "replan_abort_pending"),
        ]);
        let mut surface = Surface::new(80, 24, false);
        let mut out = Vec::new();
        api.patch_execution(
            state.chat_id.as_deref().unwrap(),
            state.output_id.as_deref().unwrap(),
            true,
        )
        .unwrap();
        dispatch_pending_steers(&api, &state, &mut controls, &mut pending, &mut surface, &mut out)
            .unwrap();
        assert!(!controls.paused);
        assert!(pending.is_empty());
        let recorded = api.calls.lock().unwrap().clone();
        assert_eq!(recorded.len(), 4);
        assert_eq!(recorded[0].0, "pause");
        assert_eq!(recorded[0].3, "true");
        assert_eq!(recorded[1].2, "20000000-0000-4000-8000-000000000002:inject_next_step");
        assert_eq!(recorded[2].0, "pause");
        assert_eq!(recorded[2].3, "false");
        assert_eq!(recorded[3].2, "20000000-0000-4000-8000-000000000002:replan_abort_pending");
        let rendered = String::from_utf8(out).unwrap();
        assert!(rendered.contains("  ● Resumed with steering."));

        assert!(is_redundant_tool_commentary("Running view_file on src/main.rs."));
        assert!(is_redundant_tool_commentary("Observed view_file result on src/main.rs (42 bytes)."));
        assert!(!is_redundant_tool_commentary("Execution steering queued for next step."));
        assert!(!is_redundant_tool_commentary("Checking tests after refactor."));
    }

    #[test]
    fn headless_json_runner_emits_valid_json_with_tool_calls_and_zero_ansi() {
        use crate::domain::models::chat::ChatPage;
        use std::io::Cursor;

        struct HeadlessApi {
            tool_results: Mutex<Vec<ToolResult>>,
        }
        impl ChatApi for HeadlessApi {
            fn upload_temporary_text(&self, _: &str, _: &str) -> Result<String, ChatFailure> {
                Ok("30000000-0000-4000-8000-000000000003".into())
            }
            fn send(&self, _: Option<&str>, _: &str) -> Result<Box<dyn Read + Send>, ChatFailure> {
                Err(ChatFailure::InvalidInput)
            }
            fn send_agent_with_options(
                &self,
                _: Option<&str>,
                _: &str,
                _: &[String],
                _: Option<&str>,
                options: &AgentOptions,
            ) -> Result<Box<dyn Read + Send>, ChatFailure> {
                assert_eq!(options.permissions_mode.as_deref(), Some("full"));
                assert!(!options.decisions);
                let chat = "10000000-0000-4000-8000-000000000001";
                let output = "20000000-0000-4000-8000-000000000002";
                let call = "40000000-0000-4000-8000-000000000004";
                let sse = format!(
                    "id: 1\nevent: stage\ndata: {{\"message\":\"Accepted\",\"data\":{{\"stage\":\"accept\",\"status\":\"started\",\"session_id\":\"{chat}\",\"output_id\":\"{output}\",\"model_id\":\"cortex-m0\"}}}}\n\nid: 2\nevent: commentary\ndata: {{\"message\":\"Reading Cargo.toml first\",\"data\":{{\"text\":\"Reading Cargo.toml first\"}}}}\n\nid: 3\nevent: tool_call\ndata: {{\"message\":\"Tool\",\"data\":{{\"call_id\":\"{call}\",\"name\":\"view_file\",\"arguments\":{{\"path\":\"Cargo.toml\",\"start_line\":1,\"end_line\":5}}}}}}\n\nid: 4\nevent: token\ndata: {{\"message\":\"tok\",\"data\":{{\"text\":\"\\u001b[31mReady\\u001b[0m\"}}}}\n\nid: 5\nevent: done\ndata: {{\"message\":\"Done\",\"data\":{{\"session_id\":\"{chat}\",\"output_id\":\"{output}\",\"model_id\":\"cortex-m0\",\"tokens\":{{\"input\":42,\"output\":7}},\"total_ms\":15}}}}\n\n"
                );
                Ok(Box::new(Cursor::new(sse.into_bytes())))
            }
            fn submit_tool_result(
                &self,
                _: &str,
                _: &str,
                result: &ToolResult,
            ) -> Result<(), ChatFailure> {
                self.tool_results.lock().unwrap().push(result.clone());
                Ok(())
            }
            fn chats(&self) -> Result<Vec<crate::domain::models::chat::ChatSummary>, ChatFailure> {
                Ok(Vec::new())
            }
            fn history(&self, _: &str) -> Result<ChatPage, ChatFailure> {
                Err(ChatFailure::InvalidInput)
            }
            fn reconnect(&self, _: &str, _: &str, _: u64) -> Result<Box<dyn Read + Send>, ChatFailure> {
                Err(ChatFailure::InvalidInput)
            }
            fn cancel(&self, _: &str, _: &str) -> Result<(), ChatFailure> {
                Ok(())
            }
        }

        let api = Arc::new(HeadlessApi {
            tool_results: Mutex::new(Vec::new()),
        });
        let mut out = Vec::new();
        run_headless_print_json(
            api.clone(),
            None,
            None,
            "inspect cargo",
            &[],
            ExecutionMode::Full,
            false,
            None,
            &mut out,
        )
        .unwrap();
        let raw = String::from_utf8(out).unwrap();
        assert!(!raw.contains('\x1b'));
        let parsed: Value = serde_json::from_str(raw.trim()).unwrap();
        assert_eq!(parsed["session_id"], "10000000-0000-4000-8000-000000000001");
        assert_eq!(parsed["output_id"], "20000000-0000-4000-8000-000000000002");
        assert_eq!(parsed["model_id"], "cortex-m0");
        assert_eq!(parsed["answer"], "Ready");
        assert_eq!(parsed["tool_calls"].as_array().unwrap().len(), 1);
        assert_eq!(parsed["errors"].as_array().unwrap().len(), 0);
        assert_eq!(parsed["input_tokens"], 42);
        assert_eq!(parsed["output_tokens"], 7);
        assert!(parsed["total_ms"].as_u64().is_some());
        assert_eq!(parsed["exit_status"], "complete");
        assert_eq!(api.tool_results.lock().unwrap().len(), 1);
    }

    #[test]
    fn commentary_sse_renders_clean_bullet() {
        let mut state = ChatState::default();
        let event = StreamEvent {
            id: Some(1),
            name: "commentary".into(),
            message: "Checking unit tests next".into(),
            data: json!({"text": "Checking unit tests next"}),
        };
        assert!(state.apply(&event).unwrap());
        assert_eq!(state.commentary, vec!["Checking unit tests next".to_owned()]);
        let mut surface = Surface::new(80, 24, false);
        let mut out = Vec::new();
        surface.commentary(&mut out, state.commentary.last().unwrap()).unwrap();
        surface.commentary(&mut out, state.commentary.last().unwrap()).unwrap();
        let rendered = String::from_utf8(out).unwrap();
        assert_eq!(rendered.matches("  ● Checking unit tests next").count(), 1);
    }

    #[test]
    fn restored_history_omits_saved_phase_from_primary_view_and_formats_completion() {
        let page: ChatPage = serde_json::from_value(json!({
            "chat": {"session_id": "s", "app_id": "cortex", "title": "Clean", "updated_at": "t"},
            "inputs": [{"input_id": "i1", "text": "Inspect repo"}],
            "outputs": [{
                "output_id": "o1",
                "input_id": "i1",
                "status": "done",
                "text": "Repository looks clean.",
                "run": {
                    "total_ms": 2400,
                    "stages": [{"name": "accept", "status": "ok", "time_ms": 12}]
                }
            }]
        }))
        .unwrap();
        let mut surface = Surface::new(100, 30, false);
        let mut out = Vec::new();
        render_history(&page, &mut surface, &mut out).unwrap();
        let rendered = String::from_utf8(out).unwrap();
        assert!(!rendered.contains("Saved phase"));
        assert!(rendered.contains("✓ Completed · 2s"));
        let non_diag = surface.work.page(0, 40, 100, false).join("\n");
        assert!(!non_diag.contains("Saved phase"));
        let diag = surface.work.page(0, 40, 100, true).join("\n");
        assert!(diag.contains("Saved phase · accept · ok"));
    }

    #[test]
    fn command_safety_refresh_does_not_spam_stdout_and_embeds_badge_in_approval_card() {
        struct NoOpApi;
        impl ChatApi for NoOpApi {
            fn send(&self, _: Option<&str>, _: &str) -> Result<Box<dyn Read + Send>, ChatFailure> {
                unreachable!()
            }
            fn reconnect(&self, _: &str, _: &str, _: u64) -> Result<Box<dyn Read + Send>, ChatFailure> {
                unreachable!()
            }
            fn cancel(&self, _: &str, _: &str) -> Result<(), ChatFailure> {
                Ok(())
            }
            fn chats(&self) -> Result<Vec<crate::domain::models::chat::ChatSummary>, ChatFailure> {
                Ok(Vec::new())
            }
            fn history(&self, _: &str) -> Result<ChatPage, ChatFailure> {
                Err(ChatFailure::InvalidInput)
            }
        }
        const SESSION: &str = "40000000-0000-4000-8000-000000000004";
        let api = NoOpApi;
        let request = crate::domain::models::tools::ToolRequest::from_event(&json!({
            "call_id": "30000000-0000-4000-8000-000000000001",
            "name": "run_command",
            "arguments": {"cwd": ".", "argv": ["python3", "-m", "http.server", "8080"], "background": true}
        }))
        .unwrap();
        let receipt = crate::domain::models::tools::OutputActionReceipt {
            action_id: "20000000-0000-4000-8000-000000000002".into(),
            call_id: request.call_id.clone(),
            name: request.name.as_str().into(),
            action_kind: "command".into(),
            action_digest: request.action_digest(),
            display: "Run background server".into(),
            expires_at: "2030-01-01T00:00:00Z".into(),
            status: "pending".into(),
        };
        let (gate, sender) = crate::domain::services::command_safety::Gate::controlled_fixture();
        let mut state = ChatState {
            pending_action: Some(crate::domain::services::chat::PendingOutputAction {
                request,
                receipt,
                preimage: crate::domain::services::tools::ActionPreimage::Command {
                    cwd: std::path::PathBuf::from("."),
                },
                completed_result: None,
                assessment: Some(gate),
                decision: crate::domain::models::execution::ExecutionDecision::Ask { notice: None },
            }),
            ..Default::default()
        };
        let mut worker = ActionWorker::default();
        sender
            .send(crate::domain::services::command_safety::Result {
                assessment: None,
                summary: "Manual command review · local-only; no fallback request.".into(),
            })
            .unwrap();
        let mut surface = Surface::new(100, 30, false);
        let mut out = Vec::new();
        assert!(
            refresh_command_assessment(
                &api,
                &mut state,
                Some(SESSION),
                &mut worker,
                &mut surface,
                &mut out,
                false
            )
            .unwrap()
        );
        let rendered = String::from_utf8(out).unwrap();
        assert!(!rendered.contains("Assessing command"));
        assert!(!rendered.contains("Neither model grants execution authority"));
        assert!(rendered.contains("Action: Run command"));
        assert!(rendered.contains("Mode: Background"));
        assert!(rendered.contains("Safety: Local-only · manual review"));
        assert!(rendered.contains("$ python3 -m http.server 8080"));
        assert!(!rendered.contains("Cortex gave no reason."));
        assert!(rendered.contains("Purpose: Start `python3 -m http.server 8080` as a managed background process"));
    }

    #[test]
    fn operation_recording_formats_shell_command_no_matches_and_process_tools() {
        let mut state = ChatState::default();
        let cmd_req = crate::domain::models::tools::ToolRequest::from_event(&json!({
            "call_id": "30000000-0000-4000-8000-000000000031",
            "name": "run_command",
            "arguments": {"cwd": "/tmp", "argv": ["lsof", "-i", ":8080"]}
        }))
        .unwrap();
        let summary = record_cli_operation(
            &mut state,
            &cmd_req,
            "exit code: 1\noutcome_kind: no_matches\nstdout:\n\nstderr:\n\nNo matching process found.",
            Duration::from_millis(12),
        );
        assert!(summary.contains("lsof -i :8080"), "{summary}");
        assert!(!summary.contains("[\"lsof\""), "{summary}");
        assert_eq!(state.operations.last().unwrap().status, "No matches");

        let proc_req = crate::domain::models::tools::ToolRequest::from_event(&json!({
            "call_id": "30000000-0000-4000-8000-000000000032",
            "name": "process_status",
            "arguments": {"process_id": "1234"}
        }))
        .unwrap();
        record_cli_operation(&mut state, &proc_req, "{\"status\":\"running\"}", Duration::from_millis(3));
        assert_eq!(state.operations.last().unwrap().kind, "Process status");
        assert_eq!(state.operations.last().unwrap().target, "1234");

        let fail_bg_req = crate::domain::models::tools::ToolRequest::from_event(&json!({
            "call_id": "30000000-0000-4000-8000-000000000033",
            "name": "run_command",
            "arguments": {"cwd": "/tmp", "argv": ["python3", "-m", "http.server", "18923"], "background": true}
        }))
        .unwrap();
        record_cli_operation(
            &mut state,
            &fail_bg_req,
            r#"{"exit_code":1,"outcome_kind":"failed","pid":16483,"status":"exited","stderr":"OSError: [Errno 48] Address already in use"}"#,
            Duration::from_millis(810),
        );
        assert_eq!(state.operations.last().unwrap().status, "exit code 1");
    }

    #[test]
    fn restored_1014_blocked_input_renders_error_without_misleading_assistant_text() {
        let page: ChatPage = serde_json::from_value(json!({
            "chat": {"session_id": "s", "app_id": "cortex", "title": "Blocked", "updated_at": "t"},
            "inputs": [{"input_id": "i", "text": "Blocked prompt"}],
            "outputs": [{"output_id": "o", "input_id": "i", "status": "failed", "text": "Should not render as answer", "run": {"total_ms": 50, "error_number": 1014}}]
        }))
        .unwrap();
        let mut out = Vec::new();
        render_history(&page, &mut Surface::new(100, 24, false), &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("Blocked input (error 1014)"));
        assert!(text.contains("security policy"));
        assert!(!text.contains("Should not render as answer"));
        assert!(text.contains("✗ Failed · 0s"));
    }

    #[test]
    fn per_turn_task_progress_resets_unconditionally_across_prompts_and_resume() {
        let mut state = ChatState {
            task_progress: Some(crate::domain::services::chat::TaskProgressState {
                completed: 2,
                total: 2,
                steps: vec![
                    crate::domain::services::chat::TaskProgressItem {
                        id: "1".into(),
                        title: "Step 1".into(),
                        status: crate::domain::services::chat::TaskProgressStatus::Completed,
                    },
                    crate::domain::services::chat::TaskProgressItem {
                        id: "2".into(),
                        title: "Step 2".into(),
                        status: crate::domain::services::chat::TaskProgressStatus::Completed,
                    },
                ],
            }),
            ..Default::default()
        };
        assert!(state.task_progress.is_some());

        // Interactive new prompt reset.
        state = ChatState {
            human_messages: state.human_messages,
            command_observations: state.command_observations,
            command_assessor: state.command_assessor,
            chat_id: state.chat_id,
            process_registry: state.process_registry,
            ..Default::default()
        };
        assert!(state.task_progress.is_none());

        // Done / error SSE transition clears any active task progress.
        let ev = StreamEvent {
            id: Some(1),
            name: "task_progress".into(),
            message: "Task progress".into(),
            data: json!({
                "completed": 1,
                "total": 2,
                "steps": [
                    {"id": "a", "title": "Inspect", "status": "completed"},
                    {"id": "b", "title": "Write", "status": "in_progress"}
                ]
            }),
        };
        assert!(state.apply(&ev).unwrap());
        assert!(state.task_progress.is_some());
        let done = StreamEvent {
            id: Some(2),
            name: "done".into(),
            message: "Done".into(),
            data: json!({
                "session_id": "10000000-0000-4000-8000-000000000001",
                "output_id": "20000000-0000-4000-8000-000000000002",
                "total_ms": 50
            }),
        };
        assert!(state.apply(&done).unwrap());
        assert!(state.task_progress.is_none());
    }
}
