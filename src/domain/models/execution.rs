//! Session authority comes from the invoking user, never from model output.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ExecutionMode {
    ReadOnly,
    #[default]
    Supervised,
    Project,
    Full,
}

impl ExecutionMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::Supervised => "supervised",
            Self::Project => "project",
            Self::Full => "full access",
        }
    }

    pub fn env_mode(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::Supervised => "ask",
            Self::Project => "project",
            Self::Full => "full",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation {
    Read,
    FileChange,
    Command,
    Delegate,
}

/// Facts established by local path resolution and the execution adapter.
/// This type deliberately cannot be deserialized from a tool request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExecutionFacts {
    pub operation: Operation,
    pub within_project: bool,
    pub destructive: bool,
    /// True only when the platform actually enforces the command's filesystem
    /// boundary. A working directory or executable allowlist is insufficient.
    pub command_confined: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecutionDecision {
    Allow { notice: Option<ExecutionNotice> },
    Ask { notice: Option<ExecutionNotice> },
    Deny(DenyReason),
}

/// Why the CLI refused a tool request before it ran. The model receives this
/// text, so it can tell a refused request from a missing file (Cortex 1.6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DenyReason {
    ReadOnlyMode,
    ProtectedPath,
}

impl DenyReason {
    pub fn message(self) -> &'static str {
        match self {
            Self::ReadOnlyMode => {
                "Not executed: this session uses the read-only permission mode, which allows only reading files inside the project folder. Nothing ran, so this result gives no information about the files."
            }
            Self::ProtectedPath => {
                "Not executed: the security policy blocks this request because it names a protected path (keys, credentials or Cortex settings). Only full access allows it. Nothing ran, so this result gives no information about the files."
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecutionNotice {
    DestructiveOperation,
    OutsideProject,
    UnconfinedCommand,
    FullAccessOperation,
    DelegatedWork,
    SensitivePath,
    PackageOrNetworkCommand,
    UntrustedTaint,
    CompoundAssessment,
}

impl ExecutionNotice {
    pub fn message(self) -> &'static str {
        match self {
            Self::DestructiveOperation => "This operation removes existing content.",
            Self::OutsideProject => "This operation targets a path outside the project.",
            Self::UnconfinedCommand => {
                "This command runs as your OS account and can affect resources outside the project."
            }
            Self::FullAccessOperation => {
                "Full access: this operation will run without asking for confirmation."
            }
            Self::DelegatedWork => {
                "This starts a child agent; its local operations retain this session's permission policy."
            }
            Self::SensitivePath => "This operation targets a sensitive credential or system path.",
            Self::PackageOrNetworkCommand => {
                "This command installs packages or accesses the network."
            }
            Self::CompoundAssessment => {
                "Command models require review, disagree, or could not assess this exact operation. Existing permissions still apply."
            }
            Self::UntrustedTaint => {
                "Untrusted external content was read in this session; explicit approval is required."
            }
        }
    }
}

/// How much an action can harm the computer or the data, as the approval card
/// shows it (Cortex 1.7). The level comes from the same policy notice that
/// made the action ask for approval.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RiskLevel {
    Low,
    Medium,
    High,
}

impl RiskLevel {
    pub fn label(self) -> &'static str {
        match self {
            Self::Low => "Low",
            Self::Medium => "Medium",
            Self::High => "High",
        }
    }
}

impl ExecutionNotice {
    pub fn risk(self) -> RiskLevel {
        match self {
            Self::DestructiveOperation
            | Self::SensitivePath
            | Self::PackageOrNetworkCommand
            | Self::UntrustedTaint => RiskLevel::High,
            Self::CompoundAssessment
            | Self::OutsideProject
            | Self::UnconfinedCommand
            | Self::DelegatedWork
            | Self::FullAccessOperation => RiskLevel::Medium,
        }
    }
}

impl ExecutionDecision {
    /// The risk level and its short explanation for the approval card.
    pub fn risk(self) -> (RiskLevel, &'static str) {
        let notice = match self {
            Self::Allow { notice } | Self::Ask { notice } => notice,
            Self::Deny(_) => None,
        };
        match notice {
            Some(notice) => (notice.risk(), notice.message()),
            None => (
                RiskLevel::Low,
                "It stays inside the project folder and removes no content.",
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approval_risk_follows_the_policy_notice() {
        use ExecutionNotice::*;
        for (notice, level) in [
            (DestructiveOperation, RiskLevel::High),
            (SensitivePath, RiskLevel::High),
            (PackageOrNetworkCommand, RiskLevel::High),
            (UntrustedTaint, RiskLevel::High),
            (OutsideProject, RiskLevel::Medium),
            (UnconfinedCommand, RiskLevel::Medium),
            (DelegatedWork, RiskLevel::Medium),
            (FullAccessOperation, RiskLevel::Medium),
        ] {
            let decision = ExecutionDecision::Ask {
                notice: Some(notice),
            };
            assert_eq!(decision.risk(), (level, notice.message()), "{notice:?}");
        }
        assert_eq!(
            ExecutionDecision::Ask { notice: None }.risk(),
            (
                RiskLevel::Low,
                "It stays inside the project folder and removes no content."
            )
        );
        assert_eq!(RiskLevel::High.label(), "High");
    }
}
