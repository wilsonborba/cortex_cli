//! Explicit, bounded project instructions. No repository-wide content upload.

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProjectInstructions {
    /// Root-relative source labels, outermost first.
    pub sources: Vec<String>,
    pub text: String,
    pub digest: String,
}
