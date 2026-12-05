//! One policy decision for local tools and bound child operations.

use crate::domain::models::execution::{
    ExecutionDecision, ExecutionFacts, ExecutionMode, ExecutionNotice, Operation,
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
    let path = |field: &str| -> std::io::Result<bool> {
        let raw = request.arguments[field].as_str().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "Invalid tool path")
        })?;
        in_project(raw)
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
        ToolName::RunCommand => (Operation::Command, path("cwd")?, false),
        ToolName::InvokeSubagent => (Operation::Delegate, true, false),
    };
    Ok(ExecutionFacts {
        operation,
        within_project,
        destructive,
        command_confined: false,
    })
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
                ExecutionDecision::Deny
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
                ExecutionDecision::Deny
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
                ExecutionDecision::Deny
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
            ExecutionDecision::Deny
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
    }
}
