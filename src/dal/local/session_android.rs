//! Android Keystore encrypts the session under the Termux app UID.
use crate::domain::{
    models::native_auth::{AuthFailure, Session},
    services::auth::SessionStore,
};
use nix::fcntl::{Flock, FlockArg};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use zeroize::Zeroizing;

pub struct OsSessionStore;

fn directory() -> PathBuf {
    // Android resolves /data/data for the current user's app. Never put this in
    // shared storage, even if the user redirects HOME or XDG_DATA_HOME there.
    PathBuf::from("/data/data/com.termux/files/.cortex-session")
}

fn locked() -> io::Result<(PathBuf, Flock<File>)> {
    let dir = directory();
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(dir.join("lock"))?;
    let lock =
        Flock::lock(lock, FlockArg::LockExclusive).map_err(|(_, err)| io::Error::from(err))?;
    Ok((dir, lock))
}

fn transform(dir: &Path, mode: &str, value: &[u8]) -> io::Result<Zeroizing<Vec<u8>>> {
    // Android 14 requires a read-only DEX. The open descriptor can still be
    // written by its creator. Each process owns and removes its temporary file.
    let dex = dir.join(format!("bridge-{:016x}.dex", rand::random::<u64>()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o400)
        .open(&dex)?;
    let result = (|| {
        file.write_all(include_bytes!(concat!(env!("OUT_DIR"), "/classes.dex")))?;
        drop(file);
        let mut child = Command::new("/system/bin/app_process")
            .env("CLASSPATH", &dex)
            .env_remove("LD_PRELOAD")
            .env_remove("LD_LIBRARY_PATH")
            .args(["/system/bin", "com.asodya.cortex.cli.SessionCipher", mode])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let sent = child.stdin.take().unwrap().write_all(value);
        let result = child.wait_with_output()?;
        sent?;
        if !result.status.success() || result.stdout.is_empty() {
            return Err(io::Error::other("Android Keystore unavailable"));
        }
        Ok(Zeroizing::new(result.stdout))
    })();
    let _ = fs::remove_file(dex);
    result
}

impl SessionStore for OsSessionStore {
    fn read(&self) -> Result<Option<Session>, AuthFailure> {
        let (dir, _lock) = locked().map_err(|_| AuthFailure::Keyring)?;
        match fs::read(dir.join("session.v1")) {
            Ok(bytes) => {
                let plain = transform(&dir, "decrypt", &bytes).map_err(|_| AuthFailure::Keyring)?;
                serde_json::from_slice(&plain)
                    .map(Some)
                    .map_err(|_| AuthFailure::Invalid)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err(AuthFailure::Keyring),
        }
    }

    fn write(&self, session: &Session) -> Result<(), AuthFailure> {
        let (dir, _lock) = locked().map_err(|_| AuthFailure::Keyring)?;
        let plain = Zeroizing::new(serde_json::to_vec(session).map_err(|_| AuthFailure::Invalid)?);
        let encrypted = transform(&dir, "encrypt", &plain).map_err(|_| AuthFailure::Keyring)?;
        let temp = dir.join("session.tmp");
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&temp)
            .map_err(|_| AuthFailure::Keyring)?;
        file.write_all(&encrypted)
            .and_then(|_| file.sync_all())
            .and_then(|_| fs::rename(temp, dir.join("session.v1")))
            .map_err(|_| AuthFailure::Keyring)
    }

    fn delete(&self) -> Result<(), AuthFailure> {
        let (dir, _lock) = locked().map_err(|_| AuthFailure::Keyring)?;
        match fs::remove_file(dir.join("session.v1")) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(AuthFailure::Keyring),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires Android Keystore under the native Termux UID"]
    fn independent_processes_restore_authenticated_ciphertext() {
        let (dir, _lock) = locked().unwrap();
        let sample = b"synthetic-device-session";
        let mut bytes = transform(&dir, "encrypt", sample).unwrap();
        assert!(!bytes.windows(sample.len()).any(|part| part == sample));
        assert_eq!(&**transform(&dir, "decrypt", &bytes).unwrap(), sample);
        bytes[0] ^= 1;
        assert!(transform(&dir, "decrypt", &bytes).is_err());
    }
}
