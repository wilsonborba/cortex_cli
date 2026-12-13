// Build the single-class Keystore bridge only for native Android packages.
use std::{env, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=src/dal/local/SessionCipher.java");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("android") {
        return;
    }
    println!("cargo:rerun-if-env-changed=ANDROID_HOME");
    let sdk =
        PathBuf::from(env::var_os("ANDROID_HOME").expect("Set ANDROID_HOME for Android builds"));
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let android = sdk.join("platforms/android-35/android.jar");
    let javac = Command::new("javac")
        .args(["--release", "8", "-cp"])
        .arg(&android)
        .arg("-d")
        .arg(&out)
        .arg("src/dal/local/SessionCipher.java")
        .status()
        .expect("run javac");
    assert!(javac.success(), "Could not compile Android Keystore bridge");
    let dex = Command::new(sdk.join("build-tools/35.0.0/d8"))
        .args(["--min-api", "26", "--lib"])
        .arg(android)
        .arg("--output")
        .arg(&out)
        .arg(out.join("com/asodya/cortex/cli/SessionCipher.class"))
        .status()
        .expect("run d8");
    assert!(dex.success(), "Could not build Android Keystore bridge");
}
