//! Independent Cortex answer tasks. No local tool dispatcher is constructed.
use crate::domain::{
    models::chat::{ChatFailure, StreamEvent, valid_id},
    services::chat::{AgentOptions, ChatApi, ChatState, follow_transport},
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Instant,
};
const MAX_ACTIVE: usize = 4;
const MAX_RETAINED: usize = 32;
const MAX_ANSWER: usize = 128 * 1024;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    Starting,
    Running,
    CancelRequested,
    Done,
    Cancelled,
    Failed,
    Uncertain,
}
impl Status {
    fn terminal(self) -> bool {
        matches!(
            self,
            Self::Done | Self::Cancelled | Self::Failed | Self::Uncertain
        )
    }
    fn label(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Running => "running",
            Self::CancelRequested => "cancellation requested",
            Self::Done => "completed",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
            Self::Uncertain => "connection lost; outcome unknown",
        }
    }
}
enum Message {
    Event(StreamEvent),
    Finished(Result<(), ChatFailure>, Option<Status>),
}
struct Task {
    api: Arc<dyn ChatApi>,
    id: u64,
    prompt: String,
    started: Instant,
    finished: Option<Instant>,
    status: Status,
    stage: String,
    chat: Option<String>,
    output: Option<String>,
    answer: String,
    truncated: bool,
    error: Option<String>,
    receiver: mpsc::Receiver<Message>,
    cancel: Arc<AtomicBool>,
    cancel_sent: Arc<AtomicBool>,
    notified: bool,
}
impl Task {
    fn elapsed(&self) -> u64 {
        self.finished
            .unwrap_or_else(Instant::now)
            .duration_since(self.started)
            .as_secs()
    }
    fn row(&self) -> String {
        format!(
            "Task {} · {} · {} · {}",
            self.id,
            self.status.label(),
            crate::core::duration::seconds(self.elapsed()),
            self.stage
        )
    }
    fn observe(&mut self, event: StreamEvent) {
        if let (Some(chat), Some(output)) = (
            event.data["session_id"].as_str(),
            event.data["output_id"].as_str(),
        ) {
            if valid_id(chat) && valid_id(output) {
                self.chat = Some(chat.into());
                self.output = Some(output.into());
            }
        }
        match event.name.as_str() {
            "stage" => {
                if !self.cancel.load(Ordering::Relaxed) {
                    self.status = Status::Running;
                }
                let stage = event.data["stage"].as_str().unwrap_or("working");
                let status = event.data["status"].as_str().unwrap_or("");
                self.stage = format!(
                    "{} {}",
                    stage.chars().take(40).collect::<String>(),
                    status.chars().take(30).collect::<String>()
                );
            }
            "step" => {
                self.stage = event.data["step"]
                    .as_str()
                    .unwrap_or("working")
                    .chars()
                    .take(60)
                    .collect();
            }
            "token" => {
                if let Some(text) = event.data["text"].as_str() {
                    let left = MAX_ANSWER.saturating_sub(self.answer.len());
                    let mut end = left.min(text.len());
                    while !text.is_char_boundary(end) {
                        end -= 1;
                    }
                    self.answer.push_str(&text[..end]);
                    self.truncated |= end < text.len();
                }
            }
            "error" => {
                self.status = Status::Failed;
                self.error = Some(format!(
                    "Cortex error {}",
                    event.data["error_number"]
                        .as_u64()
                        .map_or("unreported".into(), |v| v.to_string())
                ));
            }
            "done" => {
                self.stage = "answer received; confirming completion".into();
            }
            _ => {} // Never retain provider thinking or diagnostics as answer text.
        }
    }
}
#[derive(Default)]
pub(super) struct Tasks {
    next: u64,
    tasks: Vec<Task>,
}
impl Tasks {
    pub fn indicator(&self) -> Option<String> {
        let active = self
            .tasks
            .iter()
            .filter(|t| !t.status.terminal())
            .collect::<Vec<_>>();
        (!active.is_empty()).then(|| {
            format!(
                "{} background · longest {} · /task",
                active.len(),
                crate::core::duration::seconds(
                    active.iter().map(|t| t.elapsed()).max().unwrap_or(0)
                )
            )
        })
    }
    pub fn active(&self) -> usize {
        self.tasks.iter().filter(|t| !t.status.terminal()).count()
    }
    pub fn start<G: ChatApi + 'static>(
        &mut self,
        api: Arc<G>,
        prompt: &str,
        options: &AgentOptions,
    ) -> Result<u64, String> {
        if prompt.trim().is_empty() || prompt.len() > 16 * 1024 {
            return Err("Use /task start <question>, up to 16 KiB.".into());
        }
        if self.active() >= MAX_ACTIVE {
            return Err("Four background tasks are active; inspect or cancel one first.".into());
        }
        while self.tasks.len() >= MAX_RETAINED {
            let index = self
                .tasks
                .iter()
                .position(|t| t.status.terminal())
                .ok_or("Task list is full")?;
            self.tasks.remove(index);
        }
        self.next += 1;
        let id = self.next;
        let (sender, receiver) = mpsc::sync_channel(64);
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_sent = Arc::new(AtomicBool::new(false));
        let mut task_options = options.clone();
        task_options.decisions = false; // No user decision or local action channel.
        let text = prompt.to_owned();
        let worker_cancel = cancel.clone();
        let worker_sent = cancel_sent.clone();
        let task_api: Arc<dyn ChatApi> = api.clone();
        thread::spawn(move || {
            let mut state = ChatState::default();
            let mut ids: Option<(String, String)> = None;
            let skipped = worker_cancel.load(Ordering::Relaxed);
            let result = if skipped {
                Err(ChatFailure::Rejected(None))
            } else {
                api.send_background(&text, &task_options)
                    .and_then(|stream| {
                        follow_transport(api.as_ref(), stream, &mut state, |event| {
                            if let (Some(chat), Some(output)) = (
                                event.data["session_id"].as_str(),
                                event.data["output_id"].as_str(),
                            ) {
                                if valid_id(chat) && valid_id(output) {
                                    ids = Some((chat.into(), output.into()));
                                }
                            }
                            if worker_cancel.load(Ordering::Relaxed)
                                && !worker_sent.load(Ordering::Relaxed)
                            {
                                if let Some((chat, output)) = &ids {
                                    if worker_sent
                                        .compare_exchange(
                                            false,
                                            true,
                                            Ordering::SeqCst,
                                            Ordering::SeqCst,
                                        )
                                        .is_ok()
                                        && api.cancel(chat, output).is_err()
                                    {
                                        worker_sent.store(false, Ordering::SeqCst);
                                    }
                                }
                            }
                            // A nonconforming server cannot dispatch a local action from this worker.
                            if event.name == "tool_call" {
                                if let Some((chat, output)) = &ids {
                                    let _ = api.cancel(chat, output);
                                }
                                return Err(ChatFailure::InvalidResponse);
                            }
                            sender
                                .send(Message::Event(event))
                                .map_err(|_| ChatFailure::Connection)
                        })
                    })
            };
            let terminal = if worker_cancel.load(Ordering::Relaxed) {
                match ids.as_ref() {
                    None if skipped => Some(Status::Cancelled),
                    None => None,
                    Some((chat, output)) => api
                        .history(chat)
                        .ok()
                        .and_then(|page| {
                            page.outputs
                                .into_iter()
                                .find(|item| item.output_id == *output)
                        })
                        .and_then(|item| match item.status.as_str() {
                            "done" => Some(Status::Done),
                            "cancelled" => Some(Status::Cancelled),
                            "failed" => Some(Status::Failed),
                            _ => None,
                        }),
                }
            } else if result.is_ok() {
                Some(Status::Done)
            } else {
                None
            };
            let _ = sender.send(Message::Finished(result, terminal));
        });
        self.tasks.push(Task {
            api: task_api,
            id,
            prompt: prompt.into(),
            started: Instant::now(),
            finished: None,
            status: Status::Starting,
            stage: "awaiting Cortex acceptance".into(),
            chat: None,
            output: None,
            answer: String::new(),
            truncated: false,
            error: None,
            receiver,
            cancel,
            cancel_sent,
            notified: false,
        });
        Ok(id)
    }
    pub fn poll(&mut self) -> Vec<String> {
        let mut notices = vec![];
        for task in &mut self.tasks {
            loop {
                match task.receiver.try_recv() {
                    Ok(Message::Event(event)) => task.observe(event),
                    Ok(Message::Finished(result, terminal)) => {
                        if let Some(status) = terminal {
                            task.status = status;
                        }
                        if !task.status.terminal() {
                            task.status = match result {
                                Err(ChatFailure::Connection | ChatFailure::IncompleteStream)
                                | Ok(()) => Status::Uncertain,
                                Err(_) => Status::Failed,
                            };
                            if let Err(error) = result {
                                task.error = Some(error.to_string());
                            }
                        }
                        task.stage = match task.status {
                            Status::Done => "answer complete",
                            Status::Cancelled => "server cancellation confirmed",
                            Status::Failed => "Cortex request failed",
                            _ => "inspect saved conversation before retry",
                        }
                        .into();
                        task.finished = Some(Instant::now());
                        break;
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        if !task.status.terminal() {
                            task.status = Status::Uncertain;
                            task.finished = Some(Instant::now());
                        }
                        break;
                    }
                }
            }
            if task.status.terminal() && !task.notified {
                task.notified = true;
                if task.finished.is_none() {
                    task.finished = Some(Instant::now());
                }
                notices.push(format!("{}; /task inspect {}", task.row(), task.id));
            }
        }
        notices
    }
    pub fn list(&self) -> String {
        if self.tasks.is_empty() {
            "No background tasks. Use /task start <question>. Background answers use separate saved Cortex conversations and cannot run local tools.".into()
        } else {
            self.tasks
                .iter()
                .map(Task::row)
                .collect::<Vec<_>>()
                .join("\n")
        }
    }
    pub fn inspect(&self, id: u64) -> Result<String, String> {
        let task = self
            .tasks
            .iter()
            .find(|t| t.id == id)
            .ok_or("Unknown task ID")?;
        Ok(format!(
            "{}\nQuestion: {}\nConversation: {}\nOutput: {}\n{}{}{}",
            task.row(),
            task.prompt,
            task.chat.as_deref().unwrap_or("not accepted"),
            task.output.as_deref().unwrap_or("not accepted"),
            task.answer,
            if task.truncated {
                "\n[Local preview capped; full answer remains in saved conversation.]"
            } else {
                ""
            },
            task.error
                .as_ref()
                .map(|v| format!("\n{v}"))
                .unwrap_or_default()
        ))
    }
    pub fn cancel<G: ChatApi + 'static>(
        &mut self,
        _api: Arc<G>,
        id: u64,
    ) -> Result<String, String> {
        let task = self
            .tasks
            .iter_mut()
            .find(|t| t.id == id)
            .ok_or("Unknown task ID")?;
        if task.status.terminal() {
            return Ok(task.row());
        }
        task.cancel.store(true, Ordering::Relaxed);
        task.status = Status::CancelRequested;
        if let (Some(chat), Some(output)) = (task.chat.clone(), task.output.clone()) {
            let sent = task.cancel_sent.clone();
            let api = task.api.clone();
            thread::spawn(move || {
                if sent
                    .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                    && api.cancel(&chat, &output).is_err()
                {
                    sent.store(false, Ordering::SeqCst);
                }
            });
        }
        Ok(format!(
            "Cancellation requested for task {id}; waiting for the actual outcome."
        ))
    }
    pub fn command<G: ChatApi + 'static>(
        &mut self,
        api: Arc<G>,
        input: &str,
        options: &AgentOptions,
    ) -> String {
        let rest = input.trim().strip_prefix("/task").unwrap_or("").trim();
        if rest.is_empty() || rest == "list" {
            return self.list();
        }
        if let Some(prompt) = rest.strip_prefix("start ") {
            return self.start(api,prompt,options).map(|id|format!("Task {id} started in background with a separate saved conversation. Local tools are disabled. /task inspect {id}")).unwrap_or_else(|e|e);
        }
        let mut words = rest.split_whitespace();
        match (
            words.next(),
            words.next().and_then(|s| s.parse::<u64>().ok()),
            words.next(),
        ) {
            (Some("inspect"), Some(id), None) => self.inspect(id).unwrap_or_else(|e| e),
            (Some("cancel"), Some(id), None) => self.cancel(api, id).unwrap_or_else(|e| e),
            _ => "Use /task [list|start <question>|inspect <id>|cancel <id>].".into(),
        }
    }
}
impl Drop for Tasks {
    fn drop(&mut self) {
        for task in &self.tasks {
            if !task.status.terminal() {
                task.cancel.store(true, Ordering::Relaxed);
                if let (Some(chat), Some(output)) = (task.chat.clone(), task.output.clone()) {
                    let api = task.api.clone();
                    thread::spawn(move || {
                        let _ = api.cancel(&chat, &output);
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::models::chat::{ChatPage, ChatSummary};
    use serde_json::json;
    use std::{
        collections::{HashMap, HashSet},
        io::{Cursor, Read},
        sync::{Condvar, Mutex, atomic::AtomicUsize},
        time::Duration,
    };
    type Gate = Arc<(Mutex<bool>, Condvar)>;
    #[derive(Default)]
    struct Api {
        calls: AtomicUsize,
        gates: Mutex<HashMap<String, Gate>>,
        cancelled: Mutex<HashSet<String>>,
    }
    struct Reader {
        first: Cursor<Vec<u8>>,
        tail: Cursor<Vec<u8>>,
        gate: Gate,
        waited: bool,
    }
    impl Read for Reader {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            let n = self.first.read(out)?;
            if n > 0 {
                return Ok(n);
            }
            if !self.waited {
                let (lock, ready) = &*self.gate;
                let open = lock.lock().unwrap();
                let (open, timeout) = ready
                    .wait_timeout_while(open, Duration::from_secs(3), |v| !*v)
                    .unwrap();
                assert!(*open && !timeout.timed_out());
                self.waited = true;
            }
            self.tail.read(out)
        }
    }
    fn frame(id: u64, name: &str, data: serde_json::Value) -> String {
        format!(
            "id: {id}\nevent: {name}\ndata: {}\n\n",
            json!({"message":"fixture","data":data})
        )
    }
    impl Api {
        fn release(&self, output: &str) {
            let gate = self.gates.lock().unwrap()[output].clone();
            *gate.0.lock().unwrap() = true;
            gate.1.notify_all();
        }
    }
    impl ChatApi for Api {
        fn send(&self, _: Option<&str>, _: &str) -> Result<Box<dyn Read + Send>, ChatFailure> {
            panic!("background must use explicit no-tool contract")
        }
        fn send_background(
            &self,
            _: &str,
            options: &AgentOptions,
        ) -> Result<Box<dyn Read + Send>, ChatFailure> {
            assert!(!options.decisions);
            let id = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            let chat = format!("10000000-0000-4000-8000-{id:012}");
            let output = format!("20000000-0000-4000-8000-{id:012}");
            let gate: Gate = Default::default();
            self.gates
                .lock()
                .unwrap()
                .insert(output.clone(), gate.clone());
            let first = frame(
                1,
                "stage",
                json!({"stage":"accept","status":"started","session_id":chat,"output_id":output}),
            );
            let tail = frame(2, "thinking", json!({"text":"PRIVATE-THINKING-SENTINEL"}))
                + &frame(3, "token", json!({"text":format!("answer-{id}")}))
                + &frame(
                    4,
                    "done",
                    json!({"session_id":chat,"output_id":output,"total_ms":12}),
                );
            Ok(Box::new(Reader {
                first: Cursor::new(first.into_bytes()),
                tail: Cursor::new(tail.into_bytes()),
                gate,
                waited: false,
            }))
        }
        fn chats(&self) -> Result<Vec<ChatSummary>, ChatFailure> {
            Ok(vec![])
        }
        fn history(&self, chat: &str) -> Result<ChatPage, ChatFailure> {
            let output = chat.replacen("10000000", "20000000", 1);
            let status = if self.cancelled.lock().unwrap().contains(&output) {
                "cancelled"
            } else {
                "done"
            };
            Ok(serde_json::from_value(json!({"chat":{"session_id":chat,"app_id":"cortex","title":"fixture","updated_at":"now"},"inputs":[],"outputs":[{"output_id":output,"input_id":"30000000-0000-4000-8000-000000000001","status":status,"text":"fixture"}]})).unwrap())
        }
        fn reconnect(&self, _: &str, _: &str, _: u64) -> Result<Box<dyn Read + Send>, ChatFailure> {
            Err(ChatFailure::Connection)
        }
        fn cancel(&self, _: &str, output: &str) -> Result<(), ChatFailure> {
            self.cancelled.lock().unwrap().insert(output.into());
            self.release(output);
            Ok(())
        }
    }
    fn pump(tasks: &mut Tasks, condition: impl Fn(&Tasks) -> bool) -> Vec<String> {
        let mut notices = vec![];
        for _ in 0..100 {
            notices.extend(tasks.poll());
            if condition(tasks) {
                return notices;
            }
            thread::sleep(Duration::from_millis(5));
        }
        panic!("task condition timed out");
    }
    #[test]
    fn task_rows_and_indicator_use_shared_minute_and_hour_durations() {
        let api = Arc::new(Api::default());
        let mut tasks = Tasks::default();
        tasks
            .start(api.clone(), "duration fixture", &Default::default())
            .unwrap();
        pump(&mut tasks, |t| t.tasks[0].output.is_some());
        let base = Instant::now();
        let task = &mut tasks.tasks[0];
        task.started = base.checked_sub(Duration::from_secs(61)).unwrap();
        task.finished = Some(base);
        assert!(task.row().contains("1m 1s"));
        task.started = base.checked_sub(Duration::from_secs(3661)).unwrap();
        assert!(task.row().contains("1h 1m 1s"));
        task.finished = None;
        assert!(tasks.indicator().unwrap().contains("longest 1h 1m"));
        assert!(!tasks.indicator().unwrap().contains("3661s"));
    }

    #[test]
    fn independent_concurrent_tasks_report_real_completion_cancel_and_public_answers() {
        let api = Arc::new(Api::default());
        let mut tasks = Tasks::default();
        let opts = AgentOptions::default();
        let a = tasks.start(api.clone(), "first", &opts).unwrap();
        let b = tasks.start(api.clone(), "second", &opts).unwrap();
        pump(&mut tasks, |t| t.tasks.iter().all(|v| v.output.is_some()));
        assert_eq!(tasks.active(), 2);
        let output_b = tasks
            .tasks
            .iter()
            .find(|t| t.id == b)
            .unwrap()
            .output
            .clone()
            .unwrap();
        tasks.cancel(api.clone(), a).unwrap();
        api.release(&output_b);
        let notices = pump(&mut tasks, |t| t.active() == 0);
        assert_eq!(notices.len(), 2);
        assert_eq!(tasks.tasks[0].status, Status::Cancelled);
        assert_eq!(tasks.tasks[1].status, Status::Done);
        assert_eq!(api.calls.load(Ordering::SeqCst), 2);
        assert!(!tasks.inspect(a).unwrap().contains("PRIVATE-THINKING"));
        assert!(tasks.inspect(b).unwrap().contains("answer-"));
        assert!(tasks.poll().is_empty());
    }
    #[test]
    fn active_task_bound_and_exit_cancel_only_the_known_owned_outputs() {
        let api = Arc::new(Api::default());
        let mut tasks = Tasks::default();
        for _ in 0..MAX_ACTIVE {
            tasks
                .start(api.clone(), "question", &Default::default())
                .unwrap();
        }
        assert!(
            tasks
                .start(api.clone(), "one too many", &Default::default())
                .is_err()
        );
        pump(&mut tasks, |t| t.tasks.iter().all(|v| v.output.is_some()));
        drop(tasks);
        for _ in 0..100 {
            if api.cancelled.lock().unwrap().len() == MAX_ACTIVE {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(api.cancelled.lock().unwrap().len(), MAX_ACTIVE);
    }
}
