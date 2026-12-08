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
            Self::UntrustedTaint => {
                "Untrusted external content was read in this session; explicit approval is required."
            }
        }
    }
}
