//! Per-invocation metadata measurements. No file contents are opened, and
//! descendant directories are opened relative to held FDs with O_NOFOLLOW.
use nix::{
    dir::Dir,
    fcntl::{AtFlags, OFlag},
    sys::stat::{Mode, SFlag, fstat, fstatat},
};
use serde::Serialize;
use std::{
    collections::{BTreeMap, HashSet},
    io,
    os::fd::AsRawFd,
    path::Path,
    time::{Duration, Instant},
};

#[derive(Serialize)]
pub struct FileSize {
    pub path: String,
    pub bytes: u64,
}
#[derive(Serialize)]
pub struct Inspection {
    pub regular_files: u64,
    pub directories_excluding_root: u64,
    pub regular_file_bytes: u64,
    pub complete: bool,
    pub requested_path: String,
    pub resolved_path: String,
    pub root_symlink_resolved: bool,
    pub descendant_symlinks_followed: bool,
    pub symlinks: u64,
    pub other_entries: u64,
    pub byte_semantics: &'static str,
    pub largest_files: Vec<FileSize>,
    pub filename_extensions: BTreeMap<String, u64>,
    pub extension_files_not_grouped: u64,
    pub unreadable_or_changed_entries: u64,
    pub error_examples: Vec<String>,
    pub coverage_limits: Vec<&'static str>,
}
#[derive(Clone, Copy)]
struct Limits {
    entries: usize,
    depth: usize,
    duration: Duration,
}
struct Walk {
    report: Inspection,
    seen: HashSet<(u64, u64)>,
    visited: usize,
    start: Instant,
    limits: Limits,
}
fn bounded_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    if text.chars().count() > 512 {
        format!(
            "{}… [path shortened]",
            text.chars().take(512).collect::<String>()
        )
    } else {
        text.into_owned()
    }
}
fn flags() -> OFlag {
    OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC
}
impl Walk {
    fn error(&mut self, path: &Path, error: impl std::fmt::Display) {
        self.report.complete = false;
        self.report.unreadable_or_changed_entries += 1;
        if self.report.error_examples.len() < 10 {
            self.report
                .error_examples
                .push(format!("{}: {error}", bounded_path(path)));
        }
    }
    fn limit(&mut self, reason: &'static str) {
        self.report.complete = false;
        if !self.report.coverage_limits.contains(&reason) {
            self.report.coverage_limits.push(reason);
        }
    }
    fn directory(&mut self, mut dir: Dir, relative: &Path, depth: usize) {
        if depth > self.limits.depth {
            self.limit("maximum directory depth reached");
            return;
        }
        let fd = dir.as_raw_fd();
        let identity = match fstat(fd) {
            Ok(meta) => (meta.st_dev as u64, meta.st_ino as u64),
            Err(error) => {
                self.error(relative, error);
                return;
            }
        };
        if !self.seen.insert(identity) {
            self.limit("repeated directory identity was not traversed");
            return;
        }
        for entry in dir.iter() {
            if self.visited >= self.limits.entries {
                self.limit("maximum entry count reached");
                break;
            }
            if self.start.elapsed() >= self.limits.duration {
                self.limit("measurement time limit reached");
                break;
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    self.error(relative, error);
                    continue;
                }
            };
            let name = entry.file_name();
            if name.to_bytes() == b"." || name.to_bytes() == b".." {
                continue;
            }
            self.visited += 1;
            use std::os::unix::ffi::OsStrExt;
            let path = relative.join(std::ffi::OsStr::from_bytes(name.to_bytes()));
            let meta = match fstatat(Some(fd), name, AtFlags::AT_SYMLINK_NOFOLLOW) {
                Ok(meta) => meta,
                Err(error) => {
                    self.error(&path, error);
                    continue;
                }
            };
            let kind = SFlag::from_bits_truncate(meta.st_mode);
            if kind == SFlag::S_IFDIR {
                self.report.directories_excluding_root += 1;
                match Dir::openat(Some(fd), name, flags(), Mode::empty()) {
                    Ok(child) => self.directory(child, &path, depth + 1),
                    Err(error) => self.error(&path, error),
                }
            } else if kind == SFlag::S_IFLNK {
                self.report.symlinks += 1;
            } else if kind == SFlag::S_IFREG {
                self.report.regular_files += 1;
                let Ok(bytes) = u64::try_from(meta.st_size) else {
                    self.error(&path, "invalid file size");
                    continue;
                };
                match self.report.regular_file_bytes.checked_add(bytes) {
                    Some(total) => self.report.regular_file_bytes = total,
                    None => self.limit("file byte sum overflowed"),
                }
                self.report.largest_files.push(FileSize {
                    path: bounded_path(&path),
                    bytes,
                });
                self.report
                    .largest_files
                    .sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.path.cmp(&b.path)));
                self.report.largest_files.truncate(10);
                if path
                    .extension()
                    .is_some_and(|value| value.to_string_lossy().chars().count() > 64)
                {
                    self.limit("long extension names shortened in distribution");
                }
                let extension = path
                    .extension()
                    .map(|v| v.to_string_lossy().chars().take(64).collect::<String>())
                    .filter(|v| !v.is_empty())
                    .unwrap_or_else(|| "[no extension]".into());
                if self.report.filename_extensions.len() < 128
                    || self.report.filename_extensions.contains_key(&extension)
                {
                    *self
                        .report
                        .filename_extensions
                        .entry(extension)
                        .or_default() += 1;
                } else {
                    self.report.extension_files_not_grouped += 1;
                    self.limit("extension distribution group limit reached");
                }
            } else {
                self.report.other_entries += 1;
            }
        }
    }
}
pub fn inspect(path: &Path) -> io::Result<Inspection> {
    inspect_limited(
        path,
        Limits {
            entries: 100_000,
            depth: 128,
            duration: Duration::from_secs(5),
        },
    )
}
fn inspect_limited(path: &Path, limits: Limits) -> io::Result<Inspection> {
    let resolved = path.canonicalize()?;
    let dir = Dir::open(&resolved, flags(), Mode::empty()).map_err(io::Error::from)?;
    let root_symlink_resolved =
        std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink());
    let mut walk = Walk {
        report: Inspection {
            requested_path: bounded_path(path),
            resolved_path: bounded_path(&resolved),
            root_symlink_resolved,
            descendant_symlinks_followed: false,
            regular_files: 0,
            directories_excluding_root: 0,
            symlinks: 0,
            other_entries: 0,
            regular_file_bytes: 0,
            byte_semantics: "Sum of regular-file lengths by directory entry; hard links count per entry. Not allocated disk usage.",
            largest_files: vec![],
            filename_extensions: BTreeMap::new(),
            extension_files_not_grouped: 0,
            unreadable_or_changed_entries: 0,
            error_examples: vec![],
            complete: true,
            coverage_limits: vec![],
        },
        seen: HashSet::new(),
        visited: 0,
        start: Instant::now(),
        limits,
    };
    walk.directory(dir, Path::new("."), 0);
    Ok(walk.report)
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
        time::{SystemTime, UNIX_EPOCH},
    };
    #[test]
    fn arbitrary_symlink_root_counts_metadata_without_following_loops_or_reading_files() {
        let root = std::env::temp_dir().join(format!(
            "cortex-inspection-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(root.join("nested")).unwrap();
        fs::create_dir(root.join("blocked")).unwrap();
        fs::write(root.join("a.txt"), b"alpha\n").unwrap();
        fs::write(root.join("b.csv"), b"c,d\n1,2\n").unwrap();
        fs::write(root.join("nested/c.bin"), [1; 17]).unwrap();
        fs::write(root.join("blocked/hidden"), b"not counted").unwrap();
        fs::set_permissions(root.join("blocked"), fs::Permissions::from_mode(0)).unwrap();
        symlink(&root, root.join("nested/loop")).unwrap();
        let alias = root.with_extension("link");
        symlink(&root, &alias).unwrap();
        let report = inspect(&alias).unwrap();
        let denied = fs::read_dir(root.join("blocked")).is_err();
        assert_eq!(report.regular_files, if denied { 3 } else { 4 });
        assert_eq!(report.regular_file_bytes, if denied { 31 } else { 42 });
        assert_eq!(report.directories_excluding_root, 2);
        assert_eq!(report.symlinks, 1);
        assert!(report.root_symlink_resolved);
        assert!(!report.descendant_symlinks_followed);
        assert_eq!(report.complete, !denied);
        assert_eq!(report.largest_files[0].bytes, 17);
        let capped = inspect_limited(
            &alias,
            Limits {
                entries: 1,
                depth: 128,
                duration: Duration::from_secs(5),
            },
        )
        .unwrap();
        assert!(!capped.complete);
        assert!(
            capped
                .coverage_limits
                .contains(&"maximum entry count reached")
        );
        fs::set_permissions(root.join("blocked"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::remove_file(alias).unwrap();
        fs::remove_dir_all(root).unwrap();
    }
}
