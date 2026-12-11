//! Command syntax only. Never echo unknown arguments, which can contain secrets.

use crate::domain::models::execution::ExecutionMode;
use crate::domain::models::provider::Provider;
use std::ffi::OsString;

#[derive(PartialEq, Eq)]
pub enum Command {
    Help,
    Version,
    Update,
    Login,
    Logout,
    Provider(ProviderCommand),
    Safety(SafetyCommand),
    RemoveVoiceModel,
    /// Private pipe worker used only for local speech decoding.
    VoiceWorker(String),
    InspectDirectory(String),
    Chat(ChatOptions),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SafetyCommand {
    Status,
    Setup,
    LocalOnly,
    FirstParty,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ProviderCommand {
    Set(Provider),
    Remove(Provider),
    List,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OutputFormat {
    #[default]
    Text,
    Json,
}

#[derive(Default, PartialEq, Eq)]
pub struct ChatOptions {
    pub prompt: Option<String>,
    pub format: OutputFormat,
    pub conversation: Option<String>,
    /// Open the owner-scoped CLI conversation picker before entering chat.
    pub resume_selector: bool,
    pub continue_latest: bool,
    pub remote_control: bool,
    pub attachment_paths: Vec<String>,
    pub note_ids: Vec<String>,
    pub provider: Option<Provider>,
    pub model: Option<String>,
    pub execution_mode: ExecutionMode,
    pub web: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ParseError;

impl ParseError {
    pub fn message(&self) -> &'static str {
        "unsupported arguments; use --help for usage"
    }
}

pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Command, ParseError> {
    let values: Vec<String> = args
        .into_iter()
        .map(|s| s.into_string().map_err(|_| ParseError))
        .collect::<Result<_, _>>()?;
    if values
        .first()
        .is_some_and(|value| value == "__voice-worker")
    {
        return match values.as_slice() {
            [_, model]
                if ["ggml-small-q5_1.bin", "ggml-base-q5_1.bin"].contains(&model.as_str()) =>
            {
                Ok(Command::VoiceWorker(model.clone()))
            }
            _ => Err(ParseError),
        };
    }
    if values
        .first()
        .is_some_and(|value| value == "inspect-directory")
    {
        return match values.as_slice() {
            [_, json, path] if json == "--json" && !path.is_empty() => {
                Ok(Command::InspectDirectory(path.clone()))
            }
            _ => Err(ParseError),
        };
    }
    if values.first().is_some_and(|value| value == "safety") {
        return match values.as_slice() {
            [_] => Ok(Command::Safety(SafetyCommand::Status)),
            [_, option] if option == "status" => Ok(Command::Safety(SafetyCommand::Status)),
            [_, option] if option == "setup" => Ok(Command::Safety(SafetyCommand::Setup)),
            [_, policy, value] if policy == "policy" && value == "local-only" => {
                Ok(Command::Safety(SafetyCommand::LocalOnly))
            }
            [_, policy, value] if policy == "policy" && value == "first-party" => {
                Ok(Command::Safety(SafetyCommand::FirstParty))
            }
            _ => Err(ParseError),
        };
    }
    if values.first().is_some_and(|value| value == "provider") {
        return parse_provider(&values[1..]);
    }
    if values.first().is_some_and(|value| value == "resume") {
        let mut options = ChatOptions::default();
        match &values[1..] {
            [] => options.resume_selector = true,
            [id] if crate::domain::models::chat::valid_id(id) => {
                options.conversation = Some(id.to_ascii_lowercase());
            }
            _ => return Err(ParseError),
        }
        return Ok(Command::Chat(options));
    }
    if values.len() == 2 && values[0] == "voice" && values[1] == "--remove-model" {
        return Ok(Command::RemoveVoiceModel);
    }
    if values.len() == 1 {
        match values[0].as_str() {
            "--help" | "-h" => return Ok(Command::Help),
            "--version" | "-V" => return Ok(Command::Version),
            "update" => return Ok(Command::Update),
            "login" => return Ok(Command::Login),
            "logout" => return Ok(Command::Logout),
            _ => {}
        }
    }
    let mut options = ChatOptions::default();
    let mut execution_mode_given = false;
    let mut args = values.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--web" => {
                if options.web {
                    return Err(ParseError);
                }
                options.web = true;
            }
            "--dangerously-skip-permissions" => {
                if execution_mode_given {
                    return Err(ParseError);
                }
                execution_mode_given = true;
                options.execution_mode = ExecutionMode::Full;
            }
            "--permissions" => {
                if execution_mode_given {
                    return Err(ParseError);
                }
                execution_mode_given = true;
                options.execution_mode = match args.next().map(String::as_str) {
                    Some("read-only") => ExecutionMode::ReadOnly,
                    Some("ask") => ExecutionMode::Supervised,
                    Some("project") => ExecutionMode::Project,
                    _ => return Err(ParseError),
                };
            }
            "--print" | "-p" => {
                if options.prompt.is_some() {
                    return Err(ParseError);
                }
                let prompt = args.next().ok_or(ParseError)?;
                if prompt.trim().is_empty() {
                    return Err(ParseError);
                }
                options.prompt = Some(prompt.clone());
            }
            "--format" => {
                let value = args.next().ok_or(ParseError)?;
                options.format = match value.as_str() {
                    "text" => OutputFormat::Text,
                    "json" => OutputFormat::Json,
                    _ => return Err(ParseError),
                };
            }
            "--continue" | "-c" => {
                if options.continue_latest || options.conversation.is_some() {
                    return Err(ParseError);
                }
                options.continue_latest = true;
            }
            "--attach" => {
                let path = args
                    .next()
                    .filter(|path| !path.is_empty())
                    .ok_or(ParseError)?;
                options.attachment_paths.push(path.clone());
            }
            "--note-id" => {
                let id = args.next().ok_or(ParseError)?;
                if !crate::domain::models::chat::valid_id(id)
                    || options
                        .note_ids
                        .iter()
                        .any(|selected| selected.eq_ignore_ascii_case(id))
                {
                    return Err(ParseError);
                }
                options.note_ids.push(id.to_ascii_lowercase());
            }
            "--remote-control" | "--remote" => {
                if options.remote_control {
                    return Err(ParseError);
                }
                options.remote_control = true;
            }
            "--provider" => {
                if options.provider.is_some() {
                    return Err(ParseError);
                }
                options.provider =
                    Some(Provider::parse(args.next().ok_or(ParseError)?).ok_or(ParseError)?);
            }
            "--model" => {
                if options.model.is_some() {
                    return Err(ParseError);
                }
                let model = args.next().ok_or(ParseError)?;
                if model.trim().is_empty() || model.contains(['\r', '\n']) {
                    return Err(ParseError);
                }
                options.model = Some(model.clone());
            }
            "--conversation" | "--resume" | "-r" => {
                if options.continue_latest || options.conversation.is_some() {
                    return Err(ParseError);
                }
                let id = args.next().ok_or(ParseError)?;
                if !crate::domain::models::chat::valid_id(id) {
                    return Err(ParseError);
                }
                options.conversation = Some(id.to_ascii_lowercase());
            }
            _ => return Err(ParseError),
        }
    }
    if options.format == OutputFormat::Json && options.prompt.is_none() {
        return Err(ParseError);
    }
    let headless_json_agent =
        options.prompt.is_some() && options.format == OutputFormat::Json;
    if (execution_mode_given || options.web)
        && options.prompt.is_some()
        && !(headless_json_agent && options.execution_mode == ExecutionMode::Full)
    {
        // Text print mode intentionally has no local tool executor. Only headless
        // JSON mode with explicit --dangerously-skip-permissions runs tools.
        return Err(ParseError);
    }
    if options
        .provider
        .is_some_and(|provider| provider != Provider::OpenRouter)
        && (!options.note_ids.is_empty()
            || !options.attachment_paths.is_empty()
            || execution_mode_given
            || options.web)
    {
        return Err(ParseError);
    }
    if (options.remote_control && options.prompt.is_some())
        || options.provider.is_some() != options.model.is_some()
        || options
            .provider
            .is_some_and(|provider| provider != Provider::OpenRouter)
            && (options.prompt.is_none()
                || options.continue_latest
                || options.conversation.is_some())
    {
        return Err(ParseError);
    }
    Ok(Command::Chat(options))
}

fn parse_provider(values: &[String]) -> Result<Command, ParseError> {
    match values {
        [action, id] if action == "set" => Ok(Command::Provider(ProviderCommand::Set(
            Provider::parse(id).ok_or(ParseError)?,
        ))),
        [action, id] if action == "remove" => Ok(Command::Provider(ProviderCommand::Remove(
            Provider::parse(id).ok_or(ParseError)?,
        ))),
        [action] if action == "list" => Ok(Command::Provider(ProviderCommand::List)),
        _ => Err(ParseError),
    }
}

#[cfg(test)]
mod execution_policy_tests {
    use super::*;

    fn parsed(values: &[&str]) -> Result<Command, ParseError> {
        parse(values.iter().map(OsString::from))
    }

    #[test]
    fn private_voice_worker_accepts_only_pinned_names_and_no_extra_arguments() {
        assert!(matches!(
            parsed(&["__voice-worker", "ggml-small-q5_1.bin"]),
            Ok(Command::VoiceWorker(_))
        ));
        for args in [
            vec!["__voice-worker"],
            vec!["__voice-worker", "/tmp/arbitrary-model"],
            vec!["__voice-worker", "ggml-small-q5_1.bin", "extra"],
        ] {
            assert!(parsed(&args).is_err());
        }
    }

    #[test]
    fn execution_authority_is_an_explicit_exclusive_launch_choice() {
        for (args, expected) in [
            (vec![], ExecutionMode::Supervised),
            (vec!["--permissions", "read-only"], ExecutionMode::ReadOnly),
            (vec!["--permissions", "ask"], ExecutionMode::Supervised),
            (vec!["--permissions", "project"], ExecutionMode::Project),
            (vec!["--dangerously-skip-permissions"], ExecutionMode::Full),
        ] {
            let Command::Chat(options) = parsed(&args).unwrap() else {
                panic!("Execution policy belongs to the Cortex chat session");
            };
            assert_eq!(options.execution_mode, expected);
        }
        for args in [
            vec![
                "--dangerously-skip-permissions",
                "--permissions",
                "read-only",
            ],
            vec!["--permissions", "ask", "--dangerously-skip-permissions"],
            vec![
                "--dangerously-skip-permissions",
                "--dangerously-skip-permissions",
            ],
            vec!["--permissions", "project", "--permissions", "ask"],
            vec!["--permissions"],
            vec!["--permissions", "full"],
            vec!["-p", "sample", "--permissions", "read-only"],
            vec!["-p", "sample", "--permissions", "project"],
            vec!["-p", "sample", "--dangerously-skip-permissions"],
        ] {
            assert!(parsed(&args).is_err());
        }
    }

    #[test]
    fn resume_subcommand_opens_picker_or_validates_an_owned_chat_id() {
        let Command::Chat(options) = parsed(&["resume"]).unwrap() else {
            panic!("resume is a chat workflow");
        };
        assert!(options.resume_selector);
        assert!(options.conversation.is_none());

        let id = "10000000-0000-4000-8000-000000000001";
        let Command::Chat(options) = parsed(&["resume", id]).unwrap() else {
            panic!("resume with an ID is a chat workflow");
        };
        assert!(!options.resume_selector);
        assert_eq!(options.conversation.as_deref(), Some(id));
        assert!(parsed(&["resume", "not-a-uuid"]).is_err());
        assert!(parsed(&["resume", id, "extra"]).is_err());

        let Command::Chat(options) = parsed(&["--resume", id]).unwrap() else {
            panic!("the existing resume option remains supported");
        };
        assert_eq!(options.conversation.as_deref(), Some(id));
    }

    #[test]
    fn openrouter_uses_cortex_interactive_options_and_keeps_print_without_tools() {
        let base = ["--provider", "openrouter", "--model", "org/model"];
        assert!(parsed(&base).is_ok());
        let mut supervised = base.to_vec();
        supervised.extend(["--permissions", "ask", "--web", "--attach", "a.txt"]);
        assert!(parsed(&supervised).is_ok());
        let mut print = base.to_vec();
        print.extend(["-p", "hello"]);
        assert!(parsed(&print).is_ok());
        print.extend(["--permissions", "ask"]);
        assert!(parsed(&print).is_err());
    }

    #[test]
    fn provider_print_compatibility_does_not_inherit_local_execution_authority() {
        let args = ["-p", "sample", "--provider", "openai", "--model", "sample"];
        assert!(parsed(&args).is_ok());
        let mut with_policy = args.to_vec();
        with_policy.push("--dangerously-skip-permissions");
        assert!(parsed(&with_policy).is_err());
        let error = parsed(&["--permissions", "private-unrecognized-value"])
            .err()
            .unwrap();
        assert!(!error.message().contains("private-unrecognized-value"));
    }

    #[test]
    fn headless_json_runner_requires_print_and_explicit_full_authority() {
        let ok = parsed(&[
            "--print",
            "summarize workspace",
            "--dangerously-skip-permissions",
            "--format",
            "json",
        ])
        .unwrap();
        let Command::Chat(options) = ok else {
            panic!("expected chat command");
        };
        assert_eq!(options.format, OutputFormat::Json);
        assert_eq!(options.execution_mode, ExecutionMode::Full);
        assert!(parsed(&["--format", "json"]).is_err());
        assert!(parsed(&["-p", "hi", "--format", "yaml"]).is_err());
        assert!(parsed(&["-p", "hi", "--permissions", "ask", "--format", "json"]).is_err());
        assert!(
            parsed(&[
                "-p",
                "hi",
                "--provider",
                "openai",
                "--model",
                "m",
                "--dangerously-skip-permissions",
                "--format",
                "json",
            ])
            .is_err()
        );
    }
}
