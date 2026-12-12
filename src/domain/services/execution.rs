//! One policy decision for local tools and bound child operations.

use crate::domain::models::execution::{
    DenyReason, ExecutionDecision, ExecutionFacts, ExecutionMode, ExecutionNotice, Operation,
};
use crate::domain::models::tools::{ToolName, ToolRequest};
use std::path::{Path, PathBuf};

/// Resolve scope locally. Model arguments cannot attest that a command is
/// confined or that a path belongs to the project. This is a policy input,
/// not a replacement for the executor's apply-time path/preimage checks.
pub fn facts_for_request(request: &ToolRequest, root: &Path) -> std::io::Result<ExecutionFacts> {
    let root = root.canonicalize()?;
    let in_project = |raw: &str| -> std::io::Result<bool> {
        let path = PathBuf::from(raw);
        let resolved = if path.is_absolute() {
            path
        } else {
            root.join(path)
        }
        .canonicalize()?;
        Ok(resolved.starts_with(&root))
    };
    let in_project_command = |raw: &str| -> std::io::Result<bool> {
        let path = crate::domain::services::tools::expand_home(raw);
        let resolved = if path.is_absolute() {
            path
        } else {
            root.join(path)
        }
        .canonicalize()?;
        Ok(resolved.starts_with(&root))
    };
    let path = |field: &str| -> std::io::Result<bool> {
        let raw = request.arguments[field].as_str().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "Invalid tool path")
        })?;
        in_project(raw)
    };
    let command_cwd = || -> std::io::Result<bool> {
        let raw = request.arguments["cwd"].as_str().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Invalid command directory",
            )
        })?;
        in_project_command(raw)
    };
    let (operation, within_project, destructive) = match request.name {
        ToolName::ViewFile => (Operation::Read, path("path")?, false),
        ToolName::GrepSearch => {
            let paths = request.arguments["paths"].as_array().ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "Invalid search paths")
            })?;
            let mut within = !paths.is_empty();
            for raw in paths {
                within &= in_project(raw.as_str().ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::InvalidInput, "Invalid search path")
                })?)?;
            }
            (Operation::Read, within, false)
        }
        ToolName::ReplaceFileContent => (
            Operation::FileChange,
            path("path")?,
            request.arguments["replace"].as_str() == Some(""),
        ),
        // Arbitrary programs can touch resources outside cwd. Until the
        // platform adapter enforces a boundary, every command is unconfined.
        ToolName::RunCommand => (Operation::Command, command_cwd()?, false),
        ToolName::InvokeSubagent => (Operation::Delegate, true, false),
        ToolName::ProcessStatus | ToolName::ProcessStop => (Operation::Read, true, false),
        // A decision runs nothing, so it is never an execution.
        ToolName::RequestDecision => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "A decision request is not an action",
            ));
        }
    };
    Ok(ExecutionFacts {
        operation,
        within_project,
        destructive,
        command_confined: false,
    })
}

pub fn is_sensitive_path(raw: &str, root: &Path) -> bool {
    let candidate = crate::domain::services::tools::expand_home(raw);
    let resolved = if candidate.is_absolute() {
        candidate
    } else {
        root.join(candidate)
    };
    let lower = resolved.to_string_lossy().to_ascii_lowercase();
    let sensitive_segments = [
        "/.ssh/",
        "/.gnupg/",
        "/.aws/",
        "/.kube/",
        "/.config/cortex",
        "/etc/shadow",
        "/etc/sudoers",
        "/etc/gshadow",
        "/.netrc",
        "/.npmrc",
        "/.pypirc",
        "/id_rsa",
        "/id_ed25519",
    ];
    if sensitive_segments
        .iter()
        .any(|s| lower.contains(s) || lower.ends_with(s.trim_end_matches('/')))
    {
        return true;
    }
    let file_name = resolved
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if file_name == ".env" || file_name.starts_with(".env.") {
        // Allow project-local .env.* only inside workspace, block external credential files.
        return !resolved.canonicalize().is_ok_and(|c| c.starts_with(root));
    }
    false
}

pub fn command_notice(argv: &[String]) -> Option<ExecutionNotice> {
    let bin = argv
        .first()
        .and_then(|s| Path::new(s).file_name())
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let second = argv.get(1).map(String::as_str).unwrap_or_default();
    let pkg = matches!(
        bin,
        "apt" | "apt-get" | "dnf" | "pacman" | "yum" | "zypper" | "brew" | "pip" | "pip3" | "pipx"
    ) || (matches!(bin, "cargo" | "npm" | "pnpm" | "yarn" | "gem" | "go")
        && matches!(second, "install" | "add"));
    let net = matches!(
        bin,
        "curl" | "wget" | "nc" | "ncat" | "ssh" | "scp" | "rsync"
    );
    (pkg || net).then_some(ExecutionNotice::PackageOrNetworkCommand)
}

pub fn os_grounding_summary() -> String {
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;
    let distro = std::fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix("PRETTY_NAME="))
                .map(|v| v.trim_matches('"').to_owned())
        })
        .unwrap_or_else(|| os.to_owned());
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "sh".to_owned());
    format!(
        "OS environment: {distro} ({os}/{arch}), shell {shell}. Verify unfamiliar tool flags with --help before running."
    )
}

pub fn decide_guarded(
    mode: ExecutionMode,
    facts: ExecutionFacts,
    request: &ToolRequest,
    root: &Path,
    session_tainted: bool,
) -> ExecutionDecision {
    let sensitive = match request.name {
        ToolName::ViewFile | ToolName::ReplaceFileContent => request.arguments["path"]
            .as_str()
            .is_some_and(|p| is_sensitive_path(p, root)),
        ToolName::GrepSearch => request.arguments["paths"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str())
            .any(|p| is_sensitive_path(p, root)),
        ToolName::RunCommand => request.arguments["argv"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str())
            .any(|arg| is_sensitive_path(arg, root)),
        ToolName::InvokeSubagent
        | ToolName::RequestDecision
        | ToolName::ProcessStatus
        | ToolName::ProcessStop => false,
    };
    if sensitive {
        return match mode {
            ExecutionMode::Full => ExecutionDecision::Allow {
                notice: Some(ExecutionNotice::SensitivePath),
            },
            ExecutionMode::ReadOnly | ExecutionMode::Supervised | ExecutionMode::Project => {
                ExecutionDecision::Deny(DenyReason::ProtectedPath)
            }
        };
    }
    let mut base = decide(mode, facts);
    if request.name == ToolName::RunCommand
        && let Some(argv) = request.arguments["argv"].as_array().map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect::<Vec<_>>()
        })
    {
        if let Some(pkg_notice) = command_notice(&argv) {
            base = match mode {
                ExecutionMode::Full => ExecutionDecision::Allow {
                    notice: Some(pkg_notice),
                },
                ExecutionMode::ReadOnly => ExecutionDecision::Deny(DenyReason::ReadOnlyMode),
                ExecutionMode::Supervised | ExecutionMode::Project => ExecutionDecision::Ask {
                    notice: Some(pkg_notice),
                },
            };
        }
        if session_tainted && mode != ExecutionMode::Full && mode != ExecutionMode::ReadOnly {
            base = ExecutionDecision::Ask {
                notice: Some(ExecutionNotice::UntrustedTaint),
            };
        }
    }
    base
}

pub fn decide(mode: ExecutionMode, facts: ExecutionFacts) -> ExecutionDecision {
    let notice = if facts.destructive {
        Some(ExecutionNotice::DestructiveOperation)
    } else if !facts.within_project {
        Some(ExecutionNotice::OutsideProject)
    } else if facts.operation == Operation::Command && !facts.command_confined {
        Some(ExecutionNotice::UnconfinedCommand)
    } else if facts.operation == Operation::Delegate {
        // Until an inherited child boundary is verified, delegation is not an
        // ordinary project file operation and cannot silently broaden scope.
        Some(ExecutionNotice::DelegatedWork)
    } else {
        None
    };

    match mode {
        ExecutionMode::ReadOnly => {
            if facts.operation == Operation::Read && facts.within_project && !facts.destructive {
                ExecutionDecision::Allow { notice: None }
            } else {
                ExecutionDecision::Deny(DenyReason::ReadOnlyMode)
            }
        }
        ExecutionMode::Supervised => {
            if facts.operation == Operation::Read && facts.within_project && !facts.destructive {
                ExecutionDecision::Allow { notice: None }
            } else {
                ExecutionDecision::Ask { notice }
            }
        }
        ExecutionMode::Project => {
            if notice.is_some() {
                ExecutionDecision::Ask { notice }
            } else {
                ExecutionDecision::Allow { notice: None }
            }
        }
        ExecutionMode::Full => ExecutionDecision::Allow {
            notice: notice.or_else(|| {
                (facts.operation != Operation::Read).then_some(ExecutionNotice::FullAccessOperation)
            }),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(operation: Operation) -> ExecutionFacts {
        ExecutionFacts {
            operation,
            within_project: true,
            destructive: false,
            command_confined: false,
        }
    }

    #[test]
    fn facts_follow_real_paths_and_never_infer_process_confinement() {
        use crate::domain::models::tools::ToolRequest;
        use serde_json::json;
        let root = std::env::temp_dir().join(format!("cortex-policy-{}", std::process::id()));
        std::fs::create_dir_all(root.join("project")).unwrap();
        std::fs::write(root.join("outside"), "outside fixture").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("outside"), root.join("project/escape")).unwrap();
        let command = ToolRequest::from_event(&json!({
            "call_id": "30000000-0000-4000-8000-000000000003",
            "name": "run_command",
            "arguments": {"cwd": ".", "argv": ["cargo", "test"]}
        }))
        .unwrap();
        let verified = facts_for_request(&command, &root.join("project")).unwrap();
        assert!(verified.within_project);
        assert!(!verified.command_confined);
        assert!(matches!(
            decide(ExecutionMode::Project, verified),
            ExecutionDecision::Ask { .. }
        ));
        #[cfg(unix)]
        {
            let read = ToolRequest::from_event(&json!({
                "call_id": "30000000-0000-4000-8000-000000000003",
                "name": "view_file", "arguments": {"path": "escape"}
            }))
            .unwrap();
            let verified = facts_for_request(&read, &root.join("project")).unwrap();
            assert!(!verified.within_project);
            assert_eq!(
                decide(ExecutionMode::ReadOnly, verified),
                ExecutionDecision::Deny(DenyReason::ReadOnlyMode)
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn default_and_read_only_cannot_silently_authorize_effects() {
        assert_eq!(ExecutionMode::default(), ExecutionMode::Supervised);
        for operation in [
            Operation::FileChange,
            Operation::Command,
            Operation::Delegate,
        ] {
            assert_eq!(
                decide(ExecutionMode::ReadOnly, facts(operation)),
                ExecutionDecision::Deny(DenyReason::ReadOnlyMode)
            );
            assert!(matches!(
                decide(ExecutionMode::Supervised, facts(operation)),
                ExecutionDecision::Ask { .. }
            ));
        }
        assert_eq!(
            decide(
                ExecutionMode::ReadOnly,
                ExecutionFacts {
                    within_project: false,
                    ..facts(Operation::Read)
                }
            ),
            ExecutionDecision::Deny(DenyReason::ReadOnlyMode)
        );
    }

    #[test]
    fn project_directory_alone_does_not_claim_command_isolation() {
        assert_eq!(
            decide(ExecutionMode::Project, facts(Operation::Command)),
            ExecutionDecision::Ask {
                notice: Some(ExecutionNotice::UnconfinedCommand)
            }
        );
        assert_eq!(
            decide(
                ExecutionMode::Project,
                ExecutionFacts {
                    command_confined: true,
                    ..facts(Operation::Command)
                }
            ),
            ExecutionDecision::Allow { notice: None }
        );
        assert_eq!(
            decide(ExecutionMode::Project, facts(Operation::FileChange)),
            ExecutionDecision::Allow { notice: None }
        );
        assert_eq!(
            decide(ExecutionMode::Project, facts(Operation::Delegate)),
            ExecutionDecision::Ask {
                notice: Some(ExecutionNotice::DelegatedWork)
            }
        );
        assert!(matches!(
            decide(
                ExecutionMode::Project,
                ExecutionFacts {
                    destructive: true,
                    ..facts(Operation::FileChange)
                }
            ),
            ExecutionDecision::Ask {
                notice: Some(ExecutionNotice::DestructiveOperation)
            }
        ));
    }

    #[test]
    fn explicit_full_mode_does_not_prompt_but_reports_effects_and_risks() {
        for operation in [
            Operation::Read,
            Operation::FileChange,
            Operation::Command,
            Operation::Delegate,
        ] {
            for within_project in [false, true] {
                for destructive in [false, true] {
                    let decision = decide(
                        ExecutionMode::Full,
                        ExecutionFacts {
                            within_project,
                            destructive,
                            ..facts(operation)
                        },
                    );
                    let ExecutionDecision::Allow { notice } = decision else {
                        panic!("Explicit full mode must not introduce approval prompts");
                    };
                    if operation != Operation::Read || !within_project || destructive {
                        assert!(notice.is_some());
                    }
                }
            }
        }
        let decision = decide(
            ExecutionMode::Project,
            ExecutionFacts {
                command_confined: true,
                ..facts(Operation::Command)
            },
        );
        assert_eq!(decision, ExecutionDecision::Allow { notice: None });
    }

    #[test]
    fn guardrails_block_sensitive_paths_and_escalate_tainted_or_package_commands() {
        let root = std::env::temp_dir().join(format!("cortex-guard-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let read_ssh = ToolRequest::from_event(&serde_json::json!({
            "call_id": "30000000-0000-4000-8000-000000000003",
            "name": "view_file",
            "arguments": {"path": "/home/user/.ssh/id_rsa"}
        }))
        .unwrap();
        assert_eq!(
            decide_guarded(
                ExecutionMode::Project,
                facts(Operation::Read),
                &read_ssh,
                &root,
                false,
            ),
            ExecutionDecision::Deny(DenyReason::ProtectedPath)
        );
        let install = ToolRequest::from_event(&serde_json::json!({
            "call_id": "30000000-0000-4000-8000-000000000003",
            "name": "run_command",
            "arguments": {"cwd": ".", "argv": ["pip", "install", "foo"]}
        }))
        .unwrap();
        assert_eq!(
            decide_guarded(
                ExecutionMode::Project,
                ExecutionFacts {
                    command_confined: true,
                    ..facts(Operation::Command)
                },
                &install,
                &root,
                false,
            ),
            ExecutionDecision::Ask {
                notice: Some(ExecutionNotice::PackageOrNetworkCommand),
            }
        );
        let cargo_test = ToolRequest::from_event(&serde_json::json!({
            "call_id": "30000000-0000-4000-8000-000000000003",
            "name": "run_command",
            "arguments": {"cwd": ".", "argv": ["cargo", "test"]}
        }))
        .unwrap();
        assert_eq!(
            decide_guarded(
                ExecutionMode::Project,
                ExecutionFacts {
                    command_confined: true,
                    ..facts(Operation::Command)
                },
                &cargo_test,
                &root,
                true,
            ),
            ExecutionDecision::Ask {
                notice: Some(ExecutionNotice::UntrustedTaint),
            }
        );
        assert!(os_grounding_summary().contains("OS environment:"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn supervised_external_command_prompts_with_outside_project_and_blocks_tilde_ssh() {
        use crate::domain::models::tools::ToolRequest;
        use serde_json::json;
        let root = std::env::temp_dir().join(format!("cortex-policy-ext-{}", std::process::id()));
        let proj = root.join("project");
        let outside = root.join("outside_tmp");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let ext_cmd = ToolRequest::from_event(&json!({
            "call_id": "30000000-0000-4000-8000-000000000003",
            "name": "run_command",
            "arguments": {"cwd": outside.to_string_lossy(), "argv": ["find", ".", "-size", "+100M"]}
        }))
        .unwrap();
        let facts = facts_for_request(&ext_cmd, &proj).unwrap();
        assert!(!facts.within_project);
        assert_eq!(
            decide_guarded(ExecutionMode::Supervised, facts, &ext_cmd, &proj, false),
            ExecutionDecision::Ask {
                notice: Some(ExecutionNotice::OutsideProject)
            }
        );

        let ssh_cmd = ToolRequest::from_event(&json!({
            "call_id": "30000000-0000-4000-8000-000000000004",
            "name": "run_command",
            "arguments": {"cwd": ".", "argv": ["cat", "~/.ssh/id_rsa"]}
        }))
        .unwrap();
        let ssh_facts = facts_for_request(&ssh_cmd, &proj).unwrap();
        assert_eq!(
            decide_guarded(ExecutionMode::Supervised, ssh_facts, &ssh_cmd, &proj, false),
            ExecutionDecision::Deny(DenyReason::ProtectedPath)
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
