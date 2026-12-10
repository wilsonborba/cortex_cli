use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

struct TestDir(PathBuf);
static FIXTURE_ID: AtomicU64 = AtomicU64::new(0);

impl TestDir {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "cortex-cli-package-release-{}-{nonce}-{}",
            std::process::id(),
            FIXTURE_ID.fetch_add(1, Ordering::Relaxed)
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
        other => panic!("unsupported packager fixture host: {other:?}"),
    }
}

fn real_mv() -> String {
    let output = Command::new("sh")
        .args(["-c", "command -v mv"])
        .output()
        .unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn run_with_manifest_move_failure(
    root: &Path,
    binary: &Path,
    output_dir: &Path,
    mv_path: &Path,
) -> Output {
    let path = format!(
        "{}:{}",
        mv_path.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    Command::new("bash")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/scripts/package-release.sh"
        ))
        .args(["--version", "1.2.3", "--target", host_target(), "--binary"])
        .arg(binary)
        .arg("--output-dir")
        .arg(output_dir)
        .env("PATH", path)
        .env("CORTEX_TEST_REAL_MV", real_mv())
        .current_dir(root)
        .output()
        .unwrap()
}

#[test]
fn failed_manifest_publish_removes_only_new_archive_and_preserves_existing_assets() {
    let root = TestDir::new();
    let output_dir = root.path().join("release-assets");
    fs::create_dir_all(&output_dir).unwrap();
    let old_manifest = b"0123456789abcdef  previous-asset.tar.gz\n";
    fs::write(output_dir.join("SHA256SUMS"), old_manifest).unwrap();
    let previous_asset = output_dir.join("previous-asset.tar.gz");
    fs::write(&previous_asset, b"preserve this published asset").unwrap();
    let previous_asset_contents = fs::read(&previous_asset).unwrap();

    let binary = root.path().join("cortex");
    make_executable(&binary, "#!/bin/sh\nprintf fixture\\n\n");
    let mv_path = root.path().join("bin");
    fs::create_dir_all(&mv_path).unwrap();
    let mv = mv_path.join("mv");
    make_executable(
        &mv,
        "#!/bin/sh\ncase \"$1\" in */SHA256SUMS) exit 73 ;; esac\nexec \"$CORTEX_TEST_REAL_MV\" \"$@\"\n",
    );

    let archive_name = format!("cortex-v1.2.3-{}.tar.gz", host_target());
    let result = run_with_manifest_move_failure(root.path(), &binary, &output_dir, &mv_path);

    assert!(!result.status.success(), "manifest publication must fail");
    assert!(
        !output_dir.join(archive_name).exists(),
        "new archive survived failed publication; stderr: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        fs::read(output_dir.join("SHA256SUMS")).unwrap(),
        old_manifest
    );
    assert_eq!(fs::read(previous_asset).unwrap(), previous_asset_contents);
    assert!(fs::read_dir(&output_dir).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".cortex-package.")
    }));
}

#[test]
fn package_archive_records_neutral_owner_metadata() {
    let root = TestDir::new();
    let output_dir = root.path().join("release-assets");
    let binary = root.path().join("cortex");
    make_executable(&binary, "#!/bin/sh\nprintf fixture\\n\n");

    let result = Command::new("bash")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/scripts/package-release.sh"
        ))
        .args(["--version", "1.2.3", "--target", host_target(), "--binary"])
        .arg(&binary)
        .arg("--output-dir")
        .arg(&output_dir)
        .current_dir(root.path())
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "packaging should succeed: {}",
        String::from_utf8_lossy(&result.stderr)
    );

    let archive = output_dir.join(format!("cortex-v1.2.3-{}.tar.gz", host_target()));
    let listing = Command::new("tar")
        .args(["-tvzf"])
        .arg(&archive)
        .output()
        .unwrap();
    assert!(
        listing.status.success(),
        "archive could not be read; packaging stderr: {}; tar stderr: {}",
        String::from_utf8_lossy(&result.stderr),
        String::from_utf8_lossy(&listing.stderr)
    );
    let listing = String::from_utf8(listing.stdout).unwrap();
    let member = listing
        .lines()
        .find(|line| line.ends_with(" cortex"))
        .expect("archive should contain the cortex executable");
    assert!(member.starts_with('-'), "member should be a regular file");
    let fields: Vec<_> = member.split_whitespace().collect();
    let neutral_owner = fields
        .windows(2)
        .any(|pair| pair == ["0", "0"] || pair == ["root", "root"])
        || fields
            .iter()
            .any(|field| *field == "0/0" || *field == "root/root");
    assert!(
        neutral_owner,
        "archive owner must use neutral metadata, not the source file identity"
    );
}

#[test]
fn android_packages_reject_desktop_binaries_before_writing_an_archive() {
    let root = TestDir::new();
    let binary = root.path().join("cortex");
    make_executable(&binary, "#!/bin/sh\necho desktop\n");
    for target in ["aarch64-linux-android", "x86_64-linux-android"] {
        let output_dir = root.path().join(target);
        let result = Command::new("bash")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/scripts/package-release.sh"
            ))
            .args(["--version", "1.2.3", "--target", target, "--binary"])
            .arg(&binary)
            .arg("--output-dir")
            .arg(&output_dir)
            .output()
            .unwrap();
        assert!(!result.status.success());
        assert!(!output_dir.exists());
    }
}

#[test]
fn macos_release_binaries_are_signed_before_packaging() {
    // An unsigned macOS binary is a new application to Keychain after each
    // update, so macOS asks for the keychain password again (Cortex 1.5).
    let workflow = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join(".github/workflows/release-artifacts.yml"),
    )
    .unwrap();
    let build = &workflow
        [workflow.find("\n  build:\n").unwrap()..workflow.find("\n  build-android:").unwrap()];
    let sign = build
        .find("run: scripts/sign-macos.sh target/release/cortex")
        .expect("the desktop build signs the macOS binary");
    let step = &build[build[..sign].rfind("- name:").unwrap()..sign];
    assert!(step.contains("if: runner.os == 'macOS'"));
    assert!(step.contains("secrets.MACOS_SIGNING_P12 "));
    assert!(sign < build.find("Check release binary version").unwrap());
    assert!(sign < build.find("scripts/package-release.sh").unwrap());
    let script =
        fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/sign-macos.sh"))
            .unwrap();
    assert!(script.contains("--identifier \"$IDENTIFIER\""));
    assert!(script.contains("*cdhash*"));
}
