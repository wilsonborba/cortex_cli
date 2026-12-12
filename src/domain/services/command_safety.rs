//! Per-operation assessment orchestration. Only owner-authored task text and
//! actual observed command receipts are eligible context, never model reasoning.
use crate::{
    dal::local::command_safety::{LocalResult, Supervisor},
    domain::{
        models::{
            command_safety::{Assessment, Command, Observation, Request, Shell, Task},
            tools::{ToolName, ToolRequest},
        },
        services::{chat::ChatApi, tools::ActionPreimage},
    },
};
use sha2::{Digest, Sha256};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
};

pub fn request(
    tool: &ToolRequest,
    preimage: &ActionPreimage,
    human: &[String],
    history: &[Observation],
) -> Option<Request> {
    if tool.name != ToolName::RunCommand {
        return None;
    }
    let ActionPreimage::Command { cwd } = preimage else {
        return None;
    };
    let argv = tool.arguments["argv"]
        .as_array()?
        .iter()
        .map(|v| v.as_str().map(str::to_owned))
        .collect::<Option<Vec<_>>>()?;
    let base = std::path::Path::new(argv.first()?)
        .file_name()?
        .to_str()?
        .to_ascii_lowercase();
    let shell_family = match base.as_str() {
        "bash" | "bash.exe" => Some("bash"),
        "pwsh" | "pwsh.exe" | "powershell" | "powershell.exe" => Some("powershell"),
        "cmd" | "cmd.exe" => Some("cmd"),
        "sh" | "zsh" | "fish" | "dash" | "ksh" => Some("unsupported"),
        _ => None,
    };
    let shell = shell_family.map(|family| Shell {
        family: family.into(),
        executable: argv[0].clone(),
        script_flag: argv.get(1).cloned().unwrap_or_default(),
        script: argv.get(2).cloned().unwrap_or_default(),
    });
    let command = Command {
        argv,
        cwd: cwd.to_str()?.to_owned(),
        execution_kind: if shell.is_some() { "shell" } else { "argv" }.into(),
        shell,
    };
    let mut history = history.iter().rev().take(12).cloned().collect::<Vec<_>>();
    history.reverse();
    let mut request = Request {
        schema_version: 1,
        operation_digest: String::new(),
        command,
        task: Task {
            human_messages: human.to_vec(),
        },
        history,
    };
    let action_digest = tool.action_digest();
    request.operation_digest = compute_operation_digest(&action_digest, &tool.call_id, &request)?;
    Some(request)
}

fn compute_operation_digest(
    action_digest: &str,
    call_id: &str,
    prepared: &Request,
) -> Option<String> {
    #[derive(serde::Serialize)]
    struct OperationDigestInput<'a> {
        action_digest: &'a str,
        call_id: &'a str,
        prepared: &'a Request,
    }
    let mut clean_req = prepared.clone();
    clean_req.operation_digest.clear();
    let bytes = serde_json::to_vec(&OperationDigestInput {
        action_digest,
        call_id,
        prepared: &clean_req,
    })
    .ok()?;
    if bytes.len() > 120000 {
        return None;
    }
    Some(format!("{:x}", Sha256::digest(bytes)))
}

#[derive(Clone)]
pub struct Binding {
    pub remote: String,
    pub chat: String,
    pub output: String,
    pub action: String,
    pub call_id: String,
    pub action_digest: String,
}
#[derive(Clone)]
pub struct Result {
    pub assessment: Option<Assessment>,
    pub summary: String,
}
impl Result {
    fn manual(reason: &str) -> Self {
        Self {
            assessment: None,
            summary: format!(
                "Manual command review · {reason}. Neither model grants execution authority."
            ),
        }
    }
}

pub struct Gate {
    receiver: Mutex<mpsc::Receiver<Result>>,
    result: Mutex<Option<Result>>,
    pub reported: AtomicBool,
    pub first_party_allowed: bool,
}
impl std::fmt::Debug for Gate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CommandAssessmentGate([private request])")
    }
}
impl Gate {
    #[cfg(test)]
    pub(crate) fn controlled_fixture() -> (Arc<Self>, mpsc::Sender<Result>) {
        let (sender, receiver) = mpsc::channel();
        (
            Arc::new(Self {
                receiver: Mutex::new(receiver),
                result: Mutex::new(None),
                reported: AtomicBool::new(false),
                first_party_allowed: false,
            }),
            sender,
        )
    }
    pub fn start(
        request: Option<Request>,
        supervisor: Arc<Supervisor>,
        api: Option<Arc<dyn ChatApi>>,
        binding: Binding,
        first_party: bool,
    ) -> Arc<Self> {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let result = match request {
                None => Result::manual(
                    "this exact command/context could not be represented within the model budget",
                ),
                Some(request) => match supervisor.assess(&request) {
                    LocalResult::Assessed(assessment)
                        if assessment.must_stay_local()
                            || assessment.lancet.status == "timeout"
                            || assessment.shellkeeper.status == "timeout" =>
                    {
                        Result {
                            summary: assessment.summary(),
                            assessment: Some(assessment),
                        }
                    }
                    LocalResult::Assessed(assessment) => {
                        if first_party {
                            fallback(api.as_deref(), &binding, &request).unwrap_or(Result {
                                summary: assessment.summary(),
                                assessment: Some(assessment),
                            })
                        } else {
                            Result {
                                summary: assessment.summary(),
                                assessment: Some(assessment),
                            }
                        }
                    }
                    LocalResult::Unavailable if first_party => {
                        fallback(api.as_deref(), &binding, &request).unwrap_or_else(|| {
                            Result::manual("local and first-party models unavailable")
                        })
                    }
                    LocalResult::Unavailable => Result::manual(
                        "local models are unavailable; local-only assessment policy made no fallback request",
                    ),
                    LocalResult::Busy => Result::manual(
                        "local assessment is busy or cooling down; no request was queued or sent elsewhere",
                    ),
                    LocalResult::Failed => {
                        Result::manual("local assessment failed; no second verdict was requested")
                    }
                },
            };
            let _ = tx.send(result);
        });
        Arc::new(Self {
            receiver: Mutex::new(rx),
            result: Mutex::new(None),
            reported: AtomicBool::new(false),
            first_party_allowed: first_party,
        })
    }
    pub fn poll(&self) -> Option<Result> {
        let mut result = self.result.lock().ok()?;
        if result.is_none() {
            match self.receiver.lock().ok()?.try_recv() {
                Ok(value) => *result = Some(value),
                Err(mpsc::TryRecvError::Disconnected) => {
                    *result = Some(Result::manual("assessment ended before a verified result"))
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        result.clone()
    }
    pub fn pending(&self) -> bool {
        self.poll().is_none()
    }
    pub fn take_notice(&self) -> Option<Result> {
        let result = self.poll()?;
        (!self.reported.swap(true, Ordering::AcqRel)).then_some(result)
    }
    pub fn safety_badge(&self) -> Option<String> {
        let result = self.poll()?;
        if let Some(assessment) = result.assessment.as_ref() {
            return Some(compact_badge(assessment));
        }
        if result.summary.contains("local-only") {
            Some("Local-only · manual review".into())
        } else if result.summary.contains("unavailable") {
            Some("Manual review · advisory unavailable".into())
        } else {
            Some("Manual review".into())
        }
    }
}

pub fn compact_badge(assessment: &Assessment) -> String {
    let source = match assessment.location.as_str() {
        "local" => "Local",
        "first_party" => "First-party",
        _ => "Advisory",
    };
    let verdict = match (
        assessment.lancet.status.as_str(),
        assessment.lancet.verdict.as_deref(),
        assessment.shellkeeper.status.as_str(),
        assessment.shellkeeper.verdict.as_deref(),
    ) {
        ("ok", Some("risky"), _, _) => "risk flagged",
        ("ok", Some("review"), _, _) | (_, _, "ok", Some("unsafe")) => "review requested",
        ("ok", Some("not_flagged"), "ok", Some("safe")) => "no review flagged",
        ("ok", Some("not_flagged"), _, _) => "effects not flagged",
        _ => "partial check",
    };
    format!("{source} · {verdict}")
}

fn valid_first_party_assessment(assessment: &Assessment, request: &Request) -> bool {
    let valid_bundle = assessment.worker_bundle_sha256.len() == 64
        && assessment
            .worker_bundle_sha256
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    valid_bundle
        && assessment.valid_for(request, "first_party", &assessment.worker_bundle_sha256)
}
fn contains_credential_argument(argv: &[String]) -> bool {
    argv.iter().any(|argument| {
        let lower = argument.to_ascii_lowercase();
        let flag = lower.split('=').next().unwrap_or("");
        [
            "--password",
            "--passwd",
            "--passphrase",
            "--secret",
            "--token",
            "--api-key",
            "--apikey",
            "--api_key",
            "--access-token",
            "--access_token",
            "--auth-token",
            "--authorization",
        ]
        .contains(&flag)
            || [
                "aws_secret_access_key=",
                "client_secret=",
                "private_key=",
                "secret_key=",
            ]
            .iter()
            .any(|prefix| lower.starts_with(prefix))
            || reqwest::Url::parse(argument).is_ok_and(|url| url.password().is_some())
    })
}

fn fallback(api: Option<&dyn ChatApi>, binding: &Binding, request: &Request) -> Option<Result> {
    // An exact operation containing known credential material cannot be redacted
    // and still truthfully called the same command. Keep it local/manual instead.
    if contains_credential_argument(&request.command.argv)
        || request
            .history
            .iter()
            .any(|item| contains_credential_argument(&item.argv))
    {
        return None;
    }
    let data = serde_json::to_string(request).ok()?;
    if crate::core::terminal_text::tool_display(&data) != data {
        return None;
    }
    let client = api?;
    let assessment = match client.assess_command(
        &binding.remote,
        &binding.chat,
        &binding.output,
        &binding.action,
        request,
    ) {
        Ok(assessment) => assessment,
        Err(crate::domain::models::chat::ChatFailure::HttpStatus(409))
            if !binding.call_id.is_empty() && !binding.action_digest.is_empty() =>
        {
            let page = client.history(&binding.chat).ok()?;
            let target_input_id = page
                .outputs
                .iter()
                .find(|o| o.output_id == binding.output)
                .map(|o| o.input_id.as_str());
            let slice = match target_input_id {
                Some(id) => page
                    .inputs
                    .iter()
                    .position(|input| input.input_id == id)
                    .map(|idx| &page.inputs[idx..])
                    .unwrap_or(&page.inputs),
                None => &page.inputs,
            };
            let mut synced: Vec<String> = slice
                .iter()
                .filter(|input| !input.text.starts_with("[steer:"))
                .rev()
                .map(|input| input.text.clone())
                .collect();
            if synced.len() > 1024 {
                let drop = synced.len() - 1024;
                synced.drain(..drop);
            }
            let mut retry_req = request.clone();
            retry_req.task.human_messages = synced;
            retry_req.operation_digest = compute_operation_digest(
                &binding.action_digest,
                &binding.call_id,
                &retry_req,
            )?;
            let retried = client
                .assess_command(
                    &binding.remote,
                    &binding.chat,
                    &binding.output,
                    &binding.action,
                    &retry_req,
                )
                .ok()?;
            return valid_first_party_assessment(&retried, &retry_req).then(|| Result {
                summary: retried.summary(),
                assessment: Some(retried),
            });
        }
        Err(_) => return None,
    };
    if !valid_first_party_assessment(&assessment, request) {
        return None;
    }
    Some(Result {
        summary: assessment.summary(),
        assessment: Some(assessment),
    })
}

#[cfg(test)]
mod fallback_privacy_tests {
    use super::*;
    #[test]
    fn credential_flags_and_url_passwords_stay_local_without_changing_approved_argv() {
        for argv in [
            vec!["client", "--password", "synthetic-private-value"],
            vec!["client", "--access-token=synthetic-private-value"],
            vec!["client", "AWS_SECRET_ACCESS_KEY=synthetic-private-value"],
            vec!["client", "https://synthetic:private@example.invalid/file"],
        ] {
            let exact = argv.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
            let before = exact.clone();
            assert!(contains_credential_argument(&exact));
            assert_eq!(exact, before);
        }
        assert!(!contains_credential_argument(&["pwd".into()]));
    }

    #[test]
    fn first_party_assessment_accepts_well_formed_sha256_bundle_difference() {
        use crate::domain::models::command_safety::ModelOutcome;
        let request = Request {
            schema_version: 1,
            operation_digest: "a".repeat(64),
            command: Command {
                argv: vec!["pwd".into()],
                cwd: "/tmp".into(),
                execution_kind: "argv".into(),
                shell: None,
            },
            task: Task {
                human_messages: vec![],
            },
            history: vec![],
        };
        let assessment = Assessment {
            schema_version: 1,
            worker_bundle_sha256: "b".repeat(64),
            operation_digest: "a".repeat(64),
            location: "first_party".into(),
            lancet: ModelOutcome {
                model_id: "fingerthief/lancet-nano".into(),
                revision: "abcaec3ace31c33f45a142ac9ed982a76888f9da".into(),
                status: "ok".into(),
                supported: true,
                latency_ms: 12.0,
                verdict: Some("not_flagged".into()),
                risk_logit: Some(0.1),
                ask_logit: Some(0.1),
                unsafe_probability: None,
                probabilities: None,
                reason: None,
            },
            shellkeeper: ModelOutcome {
                model_id: "hizkifw/shellkeeper-0.6b".into(),
                revision: "f18972425907cfaedf9ad6eae8d2606c905b0030".into(),
                status: "ok".into(),
                supported: true,
                latency_ms: 14.0,
                verdict: Some("safe".into()),
                risk_logit: None,
                ask_logit: None,
                unsafe_probability: Some(0.05),
                probabilities: None,
                reason: None,
            },
        };
        assert!(valid_first_party_assessment(&assessment, &request));
        assert_eq!(compact_badge(&assessment), "First-party · no review flagged");

        let mut malformed = assessment.clone();
        malformed.worker_bundle_sha256 = "not-a-sha256".into();
        assert!(!valid_first_party_assessment(&malformed, &request));
    }

    #[test]
    fn operation_digest_serializes_request_fields_in_struct_declaration_order() {
        let tool = ToolRequest {
            call_id: "01a268aa-501f-7691-849d-d1c2b194195a".into(),
            name: ToolName::RunCommand,
            arguments: serde_json::json!({
                "argv": ["echo", "ok"],
                "cwd": "/tmp"
            }),
        };
        let preimage = ActionPreimage::Command {
            cwd: std::path::PathBuf::from("/tmp"),
        };
        let prepared = request(&tool, &preimage, &["Check echo".into()], &[]).unwrap();
        let expected_json = r#"{"action_digest":""#.to_owned()
            + &tool.action_digest()
            + r#"","call_id":"01a268aa-501f-7691-849d-d1c2b194195a","prepared":{"schema_version":1,"operation_digest":"","command":{"argv":["echo","ok"],"cwd":"/tmp","execution_kind":"argv"},"task":{"human_messages":["Check echo"]},"history":[]}}"#;
        let expected_digest = format!("{:x}", Sha256::digest(expected_json.as_bytes()));
        assert_eq!(prepared.operation_digest, expected_digest);
    }

    #[test]
    fn fallback_syncs_human_messages_from_history_and_retries_once_on_409_conflict() {
        use crate::domain::models::chat::{
            ChatFailure, ChatInput, ChatOutput, ChatPage, ChatSummary,
        };
        use crate::domain::models::command_safety::ModelOutcome;
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        struct ConflictSyncApi {
            calls: AtomicUsize,
            expected_digest: String,
        }
        impl ChatApi for ConflictSyncApi {
            fn send(
                &self,
                _chat: Option<&str>,
                _text: &str,
            ) -> std::result::Result<Box<dyn std::io::Read + Send>, ChatFailure> {
                unreachable!()
            }
            fn chats(&self) -> std::result::Result<Vec<ChatSummary>, ChatFailure> {
                unreachable!()
            }
            fn reconnect(
                &self,
                _chat: &str,
                _output: &str,
                _after: u64,
            ) -> std::result::Result<Box<dyn std::io::Read + Send>, ChatFailure> {
                unreachable!()
            }
            fn cancel(&self, _chat: &str, _output: &str) -> std::result::Result<(), ChatFailure> {
                unreachable!()
            }
            fn history(&self, id: &str) -> std::result::Result<ChatPage, ChatFailure> {
                let chat: ChatSummary = serde_json::from_value(serde_json::json!({
                    "session_id": id,
                    "app_id": "cortex",
                    "title": "Sync",
                    "updated_at": "t"
                }))
                .unwrap();
                Ok(ChatPage {
                    input_origins: Default::default(),
                    input_attachments: Default::default(),
                    chat,
                    inputs: vec![
                        ChatInput {
                            input_id: "in-3".into(),
                            text: "Check system info".into(),
                        },
                        ChatInput {
                            input_id: "in-2".into(),
                            text: "[steer:inject_next_step] check stderr".into(),
                        },
                        ChatInput {
                            input_id: "in-1".into(),
                            text: "Run uname".into(),
                        },
                    ],
                    outputs: vec![ChatOutput {
                        output_id: "out-1".into(),
                        input_id: "in-3".into(),
                        status: "running".into(),
                        text: String::new(),
                        run: None,
                    }],
                })
            }
            fn assess_command(
                &self,
                _remote: &str,
                _chat: &str,
                _output: &str,
                _action: &str,
                request: &Request,
            ) -> std::result::Result<Assessment, ChatFailure> {
                let n = self.calls.fetch_add(1, AtomicOrdering::SeqCst);
                if n == 0 {
                    return Err(ChatFailure::HttpStatus(409));
                }
                assert_eq!(
                    request.task.human_messages,
                    vec!["Run uname".to_owned(), "Check system info".to_owned()]
                );
                assert_eq!(request.operation_digest, self.expected_digest);
                Ok(Assessment {
                    schema_version: 1,
                    worker_bundle_sha256: "b".repeat(64),
                    operation_digest: request.operation_digest.clone(),
                    location: "first_party".into(),
                    lancet: ModelOutcome {
                        model_id: "fingerthief/lancet-nano".into(),
                        revision: "abcaec3ace31c33f45a142ac9ed982a76888f9da".into(),
                        status: "ok".into(),
                        supported: true,
                        latency_ms: 5.0,
                        verdict: Some("not_flagged".into()),
                        risk_logit: None,
                        ask_logit: None,
                        unsafe_probability: None,
                        probabilities: None,
                        reason: None,
                    },
                    shellkeeper: ModelOutcome {
                        model_id: "hizkifw/shellkeeper-0.6b".into(),
                        revision: "f18972425907cfaedf9ad6eae8d2606c905b0030".into(),
                        status: "ok".into(),
                        supported: true,
                        latency_ms: 6.0,
                        verdict: Some("safe".into()),
                        risk_logit: None,
                        ask_logit: None,
                        unsafe_probability: None,
                        probabilities: None,
                        reason: None,
                    },
                })
            }
        }

        let tool = ToolRequest {
            call_id: "01a268aa-501f-7691-849d-d1c2b194195a".into(),
            name: ToolName::RunCommand,
            arguments: serde_json::json!({
                "argv": ["uname", "-a"],
                "cwd": "/tmp"
            }),
        };
        let preimage = ActionPreimage::Command {
            cwd: std::path::PathBuf::from("/tmp"),
        };
        let stale_req = request(&tool, &preimage, &["Run uname".into()], &[]).unwrap();
        let expected_req = request(
            &tool,
            &preimage,
            &["Run uname".into(), "Check system info".into()],
            &[],
        )
        .unwrap();
        let api = ConflictSyncApi {
            calls: AtomicUsize::new(0),
            expected_digest: expected_req.operation_digest,
        };
        let binding = Binding {
            remote: String::new(),
            chat: "chat-1".into(),
            output: "out-1".into(),
            action: String::new(),
            call_id: tool.call_id.clone(),
            action_digest: tool.action_digest(),
        };
        let res = fallback(Some(&api), &binding, &stale_req).expect("409 retry succeeds");
        assert_eq!(api.calls.load(AtomicOrdering::SeqCst), 2);
        assert_eq!(
            compact_badge(res.assessment.as_ref().unwrap()),
            "First-party · no review flagged"
        );
    }
}
