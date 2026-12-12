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
    #[derive(serde::Serialize)]
    struct OperationDigestInput<'a> {
        action_digest: &'a str,
        call_id: &'a str,
        prepared: &'a Request,
    }
    let action_digest = tool.action_digest();
    let bytes = serde_json::to_vec(&OperationDigestInput {
        action_digest: &action_digest,
        call_id: &tool.call_id,
        prepared: &request,
    })
    .ok()?;
    if bytes.len() > 120000 {
        return None;
    }
    request.operation_digest = format!("{:x}", Sha256::digest(bytes));
    Some(request)
}

#[derive(Clone)]
pub struct Binding {
    pub remote: String,
    pub chat: String,
    pub output: String,
    pub action: String,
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
    let assessment = api?
        .assess_command(
            &binding.remote,
            &binding.chat,
            &binding.output,
            &binding.action,
            request,
        )
        .ok()?;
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
}
