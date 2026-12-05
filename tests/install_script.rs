use sha2::{Digest, Sha256};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
    time::{SystemTime, UNIX_EPOCH},
};

struct TestDir(PathBuf);

impl TestDir {
    fn new(label: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "cortex-cli-installer-{label}-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn make_executable(path: &Path, contents: &str) {
    fs::write(path, contents).unwrap();
    let mut permissions = fs::metadata(path).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions).unwrap();
}

fn host_target() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => "x86_64-unknown-linux-gnu",
        ("linux", "aarch64") => "aarch64-unknown-linux-gnu",
        ("macos", "x86_64") => "x86_64-apple-darwin",
        ("macos", "aarch64") => "aarch64-apple-darwin",
        other => panic!("unsupported installer fixture host: {other:?}"),
    }
}

fn make_archive(root: &Path, entry: EntryKind, extra_member: bool) -> PathBuf {
    let contents = root.join("archive-contents");
    fs::create_dir_all(&contents).unwrap();
    let executable = contents.join("cortex");
    match entry {
        EntryKind::Executable => {
            make_executable(&executable, "#!/bin/sh\nprintf 'Cortex 0.1.0\\n'\n")
        }
        EntryKind::NonExecutable => fs::write(&executable, b"not executable").unwrap(),
        EntryKind::Symlink => {
            let external = root.join("external-target");
            make_executable(&external, "#!/bin/sh\nprintf external\n");
            std::os::unix::fs::symlink(&external, &executable).unwrap();
        }
    }
    if extra_member {
        fs::write(contents.join("extra"), b"extra").unwrap();
    }
    let archive = root.join("release.tar.gz");
    let status = Command::new("tar")
        .args(["-czf"])
        .arg(&archive)
        .args(["-C"])
        .arg(&contents)
        .arg("cortex")
        .args(extra_member.then_some("extra"))
        .status()
        .unwrap();
    assert!(status.success());
    archive
}

#[derive(Clone, Copy)]
enum EntryKind {
    Executable,
    NonExecutable,
    Symlink,
}

fn manifest(root: &Path, archive: &Path, digest: Option<&str>, duplicate: bool) -> PathBuf {
    let bytes = fs::read(archive).unwrap();
    let actual = format!("{:x}", Sha256::digest(bytes));
    let digest = digest.unwrap_or(&actual);
    let name = format!("cortex-v0.1.0-{}.tar.gz", host_target());
    let line = format!("{digest}  {name}\n");
    let path = root.join("SHA256SUMS");
    fs::write(
        &path,
        if duplicate {
            format!("{line}{line}")
        } else {
            line
        },
    )
    .unwrap();
    path
}

fn installer_dir(root: &Path, fail_install: bool, fail_move: bool) -> PathBuf {
    let bin = root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let curl = bin.join("curl");
    fs::write(
        &curl,
        r##"#!/bin/sh
url=""
output=""
if [ -n "${CORTEX_FIXTURE_MARKER:-}" ]; then printf called >> "$CORTEX_FIXTURE_MARKER"; fi
while [ "$#" -gt 0 ]; do
  case "$1" in
    --output) shift; output="$1" ;;
    http*) url="$1" ;;
  esac
  shift
done
case "$url" in
  */SHA256SUMS) cp "$CORTEX_FIXTURE_CHECKSUMS" "$output" ;;
  *) cp "$CORTEX_FIXTURE_ARCHIVE" "$output" ;;
esac
"##,
    )
    .unwrap();
    let mut permissions = fs::metadata(&curl).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&curl, permissions).unwrap();
    if fail_install {
        let install = bin.join("install");
        fs::write(
            &install,
            "#!/bin/sh\nfor dest do :; done\nprintf partial > \"$dest\"\nexit 1\n",
        )
        .unwrap();
        let mut permissions = fs::metadata(&install).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&install, permissions).unwrap();
    }
    if fail_move {
        let mv = bin.join("mv");
        fs::write(&mv, "#!/bin/sh\nexit 1\n").unwrap();
        let mut permissions = fs::metadata(&mv).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&mv, permissions).unwrap();
    }
    bin
}

fn run_installer(
    root: &Path,
    archive: &Path,
    checksums: &Path,
    install_dir: &Path,
    fail_install: bool,
    fail_move: bool,
) -> Output {
    let bin = installer_dir(root, fail_install, fail_move);
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    Command::new("bash")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/install.sh"))
        .args(["--version", "0.1.0", "--install-dir"])
        .arg(install_dir)
        .env("PATH", path)
        .env("CORTEX_FIXTURE_ARCHIVE", archive)
        .env("CORTEX_FIXTURE_CHECKSUMS", checksums)
        .output()
        .unwrap()
}

fn assert_no_staging_files(path: &Path) {
    if !path.exists() {
        return;
    }
    assert!(
        fs::read_dir(path).unwrap().all(|entry| !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".cortex.new.")),
        "failed install must clean its owned staging executable"
    );
}

#[test]
fn installer_accepts_only_checksum_verified_executable_regular_archive() {
    let root = TestDir::new("regular");
    let archive = make_archive(root.path(), EntryKind::Executable, false);
    let checksums = manifest(root.path(), &archive, None, false);
    let install_dir = root.path().join("install");
    let result = run_installer(
        root.path(),
        &archive,
        &checksums,
        &install_dir,
        false,
        false,
    );
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let installed = install_dir.join("cortex");
    assert!(installed.is_file());
    assert!(fs::metadata(installed).unwrap().permissions().mode() & 0o111 != 0);
    assert_no_staging_files(&install_dir);
}

#[test]
fn installer_rejects_wrong_duplicate_and_extra_archive_checksums() {
    for (label, wrong_digest, duplicate, extra) in [
        ("wrong", true, false, false),
        ("duplicate", false, true, false),
        ("extra", false, false, true),
    ] {
        let root = TestDir::new(label);
        let archive = make_archive(root.path(), EntryKind::Executable, extra);
        let wrong = "0".repeat(64);
        let checksums = manifest(
            root.path(),
            &archive,
            wrong_digest.then_some(wrong.as_str()),
            duplicate,
        );
        let install_dir = root.path().join("install");
        let result = run_installer(
            root.path(),
            &archive,
            &checksums,
            &install_dir,
            false,
            false,
        );
        assert!(!result.status.success(), "fixture {label} must be rejected");
        assert!(!install_dir.join("cortex").exists());
        assert_no_staging_files(&install_dir);
    }
}

#[test]
fn installer_rejects_symlink_and_non_executable_archive_members() {
    for (label, entry) in [
        ("symlink", EntryKind::Symlink),
        ("non-executable", EntryKind::NonExecutable),
    ] {
        let root = TestDir::new(label);
        let archive = make_archive(root.path(), entry, false);
        let checksums = manifest(root.path(), &archive, None, false);
        let install_dir = root.path().join("install");
        let result = run_installer(
            root.path(),
            &archive,
            &checksums,
            &install_dir,
            false,
            false,
        );
        assert!(!result.status.success(), "fixture {label} must be rejected");
        assert!(!install_dir.join("cortex").exists());
        assert_no_staging_files(&install_dir);
    }
}

#[test]
fn installer_failures_clean_unique_staging_and_preserve_previous_executable() {
    for (label, fail_install, fail_move) in
        [("install-fails", true, false), ("move-fails", false, true)]
    {
        let root = TestDir::new(label);
        let archive = make_archive(root.path(), EntryKind::Executable, false);
        let checksums = manifest(root.path(), &archive, None, false);
        let install_dir = root.path().join("install");
        fs::create_dir_all(&install_dir).unwrap();
        fs::write(install_dir.join("cortex"), b"previous executable").unwrap();
        let result = run_installer(
            root.path(),
            &archive,
            &checksums,
            &install_dir,
            fail_install,
            fail_move,
        );
        assert!(!result.status.success(), "fixture {label} must fail");
        assert_eq!(
            fs::read(install_dir.join("cortex")).unwrap(),
            b"previous executable"
        );
        assert_no_staging_files(&install_dir);
    }
}

#[test]
fn default_install_is_callable_from_the_callers_existing_path_without_profile_changes() {
    for (os, arch, target) in [
        ("Linux", "x86_64", "x86_64-unknown-linux-gnu"),
        ("Darwin", "arm64", "aarch64-apple-darwin"),
    ] {
        let root = TestDir::new("default-path");
        let home = root.path().join("home");
        let destination = home.join("bin");
        fs::create_dir_all(&home).unwrap();
        fs::write(home.join(".zshrc"), "# keep my shell configuration\n").unwrap();
        let archive = make_archive(root.path(), EntryKind::Executable, false);
        let checksums = manifest(root.path(), &archive, None, false);
        let digest = format!("{:x}", Sha256::digest(fs::read(&archive).unwrap()));
        fs::write(
            &checksums,
            format!("{digest}  cortex-v0.1.0-{target}.tar.gz\n"),
        )
        .unwrap();
        let bin = installer_dir(root.path(), false, false);
        make_executable(
            &bin.join("uname"),
            &format!(
                "#!/bin/sh\ncase \"$1\" in -s) echo {os};; -m) echo {arch};; -o) echo GNU/Linux;; esac\n"
            ),
        );
        let path = format!("{}:{}:/usr/bin:/bin", bin.display(), destination.display());
        // The caller runs a child installer, then resolves cortex without changing PATH.
        let result = Command::new("bash")
            .args([
                "--noprofile",
                "--norc",
                "-c",
                "bash \"$INSTALLER\" --version 0.1.0 && command -v cortex && cortex --version",
            ])
            .env(
                "INSTALLER",
                concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/install.sh"),
            )
            .env("HOME", &home)
            .env_remove("CORTEX_INSTALL_DIR")
            .env("PATH", path)
            .env("CORTEX_FIXTURE_ARCHIVE", &archive)
            .env("CORTEX_FIXTURE_CHECKSUMS", &checksums)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(
            String::from_utf8_lossy(&result.stdout)
                .contains(&format!("{}/cortex", destination.display()))
        );
        assert!(String::from_utf8_lossy(&result.stdout).ends_with("Cortex 0.1.0\n"));
        assert_eq!(
            fs::read_to_string(home.join(".zshrc")).unwrap(),
            "# keep my shell configuration\n"
        );
        assert_no_staging_files(&destination);
    }
}

#[test]
fn incompatible_runtime_and_wrong_version_preserve_existing_installation() {
    for contents in ["#!/bin/sh\nexit 126\n", "#!/bin/sh\necho 'Cortex 0.0.1'\n"] {
        let root = TestDir::new("wrong-runtime");
        let archive = make_archive(root.path(), EntryKind::Executable, false);
        make_executable(&root.path().join("archive-contents/cortex"), contents);
        assert!(
            Command::new("tar")
                .arg("-czf")
                .arg(&archive)
                .arg("-C")
                .arg(root.path().join("archive-contents"))
                .arg("cortex")
                .status()
                .unwrap()
                .success()
        );
        let checksums = manifest(root.path(), &archive, None, false);
        let destination = root.path().join("install");
        fs::create_dir_all(&destination).unwrap();
        fs::write(destination.join("cortex"), "previous").unwrap();
        let result = run_installer(
            root.path(),
            &archive,
            &checksums,
            &destination,
            false,
            false,
        );
        assert!(!result.status.success());
        assert_eq!(
            fs::read_to_string(destination.join("cortex")).unwrap(),
            "previous"
        );
        assert_no_staging_files(&destination);
    }
}

#[test]
fn native_termux_selects_android_assets_but_inherited_termux_vars_do_not_change_linux_abi() {
    for (runtime, expected) in [
        ("Android", "aarch64-linux-android"),
        ("GNU/Linux", "aarch64-unknown-linux-gnu"),
    ] {
        let root = TestDir::new("platform");
        let bin = installer_dir(root.path(), false, false);
        make_executable(
            &bin.join("uname"),
            &format!(
                "#!/bin/sh\ncase \"$1\" in -s) echo Linux;; -m) echo aarch64;; -o) echo {runtime};; esac\n"
            ),
        );
        let result = Command::new("bash")
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/install.sh"))
            .args(["--version", "0.1.0", "--dry-run"])
            .env("PREFIX", "/data/data/com.termux/files/usr")
            .env("TERMUX_VERSION", "fixture")
            .env(
                "PATH",
                format!(
                    "{}:/data/data/com.termux/files/usr/bin:/usr/local/bin:/usr/bin:/bin",
                    bin.display()
                ),
            )
            .env_remove("CORTEX_INSTALL_DIR")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let output = String::from_utf8_lossy(&result.stdout);
        assert!(output.contains(expected));
        if runtime == "Android" {
            assert!(output.contains("/data/data/com.termux/files/usr/bin/cortex"));
        }
    }
}

#[test]
fn missing_path_and_shadowing_fail_before_download_or_write() {
    for shadow in [false, true] {
        let root = TestDir::new("path-unavailable");
        let home = root.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let bin = installer_dir(root.path(), false, false);
        if shadow {
            make_executable(&bin.join("cortex"), "#!/bin/sh\necho previous\n");
        }
        let result = Command::new("bash")
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/install.sh"))
            .args(["--version", "0.1.0"])
            .env("HOME", &home)
            .env("CORTEX_FIXTURE_MARKER", root.path().join("curl-called"))
            .env_remove("CORTEX_INSTALL_DIR")
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .output()
            .unwrap();
        assert!(!result.status.success());
        assert!(
            !root.path().join("curl-called").exists(),
            "preflight must reject before download"
        );
        assert!(!home.join(".local/bin/cortex").exists());
        if shadow {
            assert_eq!(
                fs::read_to_string(bin.join("cortex")).unwrap(),
                "#!/bin/sh\necho previous\n"
            );
        }
    }
}

#[test]
fn destination_directory_is_not_reported_as_a_successful_installation() {
    let root = TestDir::new("directory-collision");
    let archive = make_archive(root.path(), EntryKind::Executable, false);
    let checksums = manifest(root.path(), &archive, None, false);
    let destination = root.path().join("install");
    fs::create_dir_all(destination.join("cortex")).unwrap();
    fs::write(destination.join("cortex/sentinel"), "keep").unwrap();
    let result = run_installer(
        root.path(),
        &archive,
        &checksums,
        &destination,
        false,
        false,
    );
    assert!(!result.status.success());
    assert_eq!(
        fs::read_to_string(destination.join("cortex/sentinel")).unwrap(),
        "keep"
    );
    assert_eq!(fs::read_dir(destination.join("cortex")).unwrap().count(), 1);
    assert_no_staging_files(&destination);
}

#[test]
fn termux_rejects_a_shadowing_desktop_command_before_installing() {
    let root = TestDir::new("termux-shadow");
    let bin = installer_dir(root.path(), false, false);
    make_executable(
        &bin.join("uname"),
        "#!/bin/sh\ncase \"$1\" in -s) echo Linux;; -m) echo aarch64;; -o) echo Android;; esac\n",
    );
    make_executable(&bin.join("cortex"), "#!/bin/sh\necho previous\n");
    let result = Command::new("bash")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/install.sh"))
        .args(["--version", "0.1.0", "--dry-run"])
        .env_remove("CORTEX_INSTALL_DIR")
        .env("PREFIX", "/data/data/com.termux/files/usr")
        .env(
            "PATH",
            format!(
                "{}:/data/data/com.termux/files/usr/bin:/usr/bin:/bin",
                bin.display()
            ),
        )
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("shadows"));
}
