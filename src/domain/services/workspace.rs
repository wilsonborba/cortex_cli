//! AGENTS.md loading follows the selected path, never a repository-wide scan.

use crate::domain::models::workspace::ProjectInstructions;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

pub const MAX_INSTRUCTION_BYTES: usize = 8 * 1024;

pub fn project_root(cwd: &Path) -> io::Result<PathBuf> {
    let cwd = cwd.canonicalize()?;
    Ok(cwd
        .ancestors()
        .find(|path| path.join(".git").exists())
        .unwrap_or(&cwd)
        .to_owned())
}

pub fn load_for(root: &Path, target: &Path) -> io::Result<ProjectInstructions> {
    let root = root.canonicalize()?;
    let target = target.canonicalize()?;
    if !target.starts_with(&root) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Instruction target is outside the project",
        ));
    }
    let directory = if target.is_dir() {
        target.as_path()
    } else {
        target.parent().unwrap_or(&root)
    };
    let mut directories = Vec::new();
    for directory in directory.ancestors() {
        directories.push(directory);
        if directory == root {
            break;
        }
    }
    directories.reverse();
    let mut document = ProjectInstructions::default();
    let mut sources = Vec::new();
    for directory in directories {
        let path = directory.join("AGENTS.md");
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "AGENTS.md must be a regular project file",
            ));
        }
        if !path.canonicalize()?.starts_with(&root) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Instruction source is outside the project",
            ));
        }
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits());
        }
        let file = options.open(&path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let opened = file.metadata()?;
            if metadata.dev() != opened.dev() || metadata.ino() != opened.ino() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Instruction source changed while opening",
                ));
            }
        }
        let mut bytes = Vec::new();
        file.take(MAX_INSTRUCTION_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        if !path.canonicalize()?.starts_with(&root) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Instruction source changed scope",
            ));
        }
        let content = String::from_utf8(bytes).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "AGENTS.md must contain UTF-8 text",
            )
        })?;
        if content.trim().is_empty() {
            continue;
        }
        let label = path
            .strip_prefix(&root)
            .unwrap()
            .to_str()
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Instruction path must contain UTF-8 text",
                )
            })?
            .replace('\\', "/");
        let scope = directory.strip_prefix(&root).unwrap();
        let scope = if scope.as_os_str().is_empty() {
            ".".to_owned()
        } else {
            scope.to_string_lossy().replace('\\', "/")
        };
        sources.push(serde_json::json!({"path":label,"scope":scope,"text":content}));
        let encoded = serde_json::json!({"schema":1,"sources":sources}).to_string();
        if encoded.len() > MAX_INSTRUCTION_BYTES {
            return Err(too_large());
        }
        document.sources.push(label);
        document.text = encoded;
    }
    if !document.sources.is_empty() {
        document.digest = format!("{:x}", Sha256::digest(document.text.as_bytes()));
    }
    Ok(document)
}

/// Merge only explicit target ancestries. Sibling directories are never scanned.
/// Shared ancestors appear once and the aggregate envelope retains the same cap.
pub fn load_for_targets(root: &Path, targets: &[PathBuf]) -> io::Result<ProjectInstructions> {
    let mut by_path = std::collections::BTreeMap::new();
    for target in targets {
        let document = load_for(root, target)?;
        if document.text.is_empty() {
            continue;
        }
        let envelope: serde_json::Value = serde_json::from_str(&document.text)
            .map_err(|_| io::Error::other("Instruction envelope could not be read"))?;
        for source in envelope["sources"].as_array().unwrap() {
            let path = source["path"].as_str().unwrap().to_owned();
            if let Some(previous) = by_path.insert(path, source.clone())
                && previous != *source
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Instruction source changed while collecting target rules",
                ));
            }
        }
    }
    if by_path.is_empty() {
        return Ok(ProjectInstructions::default());
    }
    let mut ordered = by_path.into_iter().collect::<Vec<_>>();
    ordered.sort_by(|(left, _), (right, _)| {
        left.matches('/')
            .count()
            .cmp(&right.matches('/').count())
            .then_with(|| left.cmp(right))
    });
    let sources = ordered.iter().map(|(path, _)| path.clone()).collect();
    let entries = ordered
        .into_iter()
        .map(|(_, source)| source)
        .collect::<Vec<_>>();
    let text = serde_json::json!({"schema":1,"sources":entries}).to_string();
    if text.len() > MAX_INSTRUCTION_BYTES {
        return Err(too_large());
    }
    Ok(ProjectInstructions {
        sources,
        digest: format!("{:x}", Sha256::digest(text.as_bytes())),
        text,
    })
}

fn too_large() -> io::Error {
    // Never silently truncate rules and claim that they were loaded.
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Applicable project instructions exceed the supported context size",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "cortex-instructions-{}-{nonce}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn scoped_order_excludes_siblings_and_secrets() {
        let fixture = Fixture::new();
        let root = &fixture.0;
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join("src/nested")).unwrap();
        fs::create_dir_all(root.join("other")).unwrap();
        fs::write(root.join("AGENTS.md"), "Root rules").unwrap();
        fs::write(root.join("src/AGENTS.md"), "Source rules").unwrap();
        fs::write(root.join("other/AGENTS.md"), "Sibling rules").unwrap();
        fs::write(root.join(".env"), "DO_NOT_SEND=secret").unwrap();
        assert_eq!(
            project_root(&root.join("src/nested")).unwrap(),
            root.canonicalize().unwrap()
        );
        let doc = load_for(root, &root.join("src/nested")).unwrap();
        assert_eq!(doc.sources, ["AGENTS.md", "src/AGENTS.md"]);
        assert!(doc.text.find("Root rules").unwrap() < doc.text.find("Source rules").unwrap());
        assert!(!doc.text.contains("Sibling rules"));
        assert!(!doc.text.contains("DO_NOT_SEND"));
        assert!(!doc.text.contains(root.to_str().unwrap()));
        assert_eq!(doc.digest.len(), 64);
    }

    #[test]
    fn oversized_rules_are_not_silently_truncated() {
        let fixture = Fixture::new();
        fs::write(
            fixture.0.join("AGENTS.md"),
            "x".repeat(MAX_INSTRUCTION_BYTES + 1),
        )
        .unwrap();
        assert_eq!(
            load_for(&fixture.0, &fixture.0).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn explicit_target_rules_share_ancestors_without_collecting_other_branches() {
        let fixture = Fixture::new();
        let root = &fixture.0;
        for directory in ["src/nested", "tests", "unrelated"] {
            fs::create_dir_all(root.join(directory)).unwrap();
        }
        for (path, content) in [
            ("AGENTS.md", "Root"),
            ("src/AGENTS.md", "Source"),
            ("src/nested/AGENTS.md", "Nested source"),
            ("tests/AGENTS.md", "Tests"),
            ("unrelated/AGENTS.md", "DO_NOT_COLLECT"),
        ] {
            fs::write(root.join(path), content).unwrap();
        }
        let targets = [
            root.join("tests"),
            root.join("src/nested"),
            root.join("src"),
        ];
        let document = load_for_targets(root, &targets).unwrap();
        assert_eq!(
            document.sources,
            [
                "AGENTS.md",
                "src/AGENTS.md",
                "tests/AGENTS.md",
                "src/nested/AGENTS.md"
            ]
        );
        assert!(!document.text.contains("DO_NOT_COLLECT"));
        let reversed =
            load_for_targets(root, &targets.into_iter().rev().collect::<Vec<_>>()).unwrap();
        assert_eq!(document, reversed);
    }

    #[test]
    fn aggregate_rules_cannot_bypass_the_cap_with_separate_targets() {
        let fixture = Fixture::new();
        for directory in ["a", "b"] {
            fs::create_dir(fixture.0.join(directory)).unwrap();
            fs::write(
                fixture.0.join(directory).join("AGENTS.md"),
                "x".repeat(4200),
            )
            .unwrap();
        }
        let targets = [fixture.0.join("a"), fixture.0.join("b")];
        assert!(load_for(&fixture.0, &targets[0]).is_ok());
        assert!(load_for(&fixture.0, &targets[1]).is_ok());
        assert_eq!(
            load_for_targets(&fixture.0, &targets).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_and_outside_targets_are_rejected() {
        let fixture = Fixture::new();
        fs::create_dir(fixture.0.join("project")).unwrap();
        fs::write(fixture.0.join("outside"), "Outside rules").unwrap();
        std::os::unix::fs::symlink(
            fixture.0.join("outside"),
            fixture.0.join("project/AGENTS.md"),
        )
        .unwrap();
        assert!(load_for(&fixture.0.join("project"), &fixture.0.join("project")).is_err());
        assert!(load_for(&fixture.0.join("project"), &fixture.0.join("outside")).is_err());
    }
}
