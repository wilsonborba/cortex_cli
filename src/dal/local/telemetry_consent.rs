//! Non-secret telemetry consent persistence stored under the user config directory.
//! Zero OS Keychain accesses happen during startup or normal CLI runs.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use crate::domain::{
    models::telemetry::TelemetryConsentRecord,
    services::telemetry::{ConsentStore, TelemetryError},
};

const CONSENT_FILE_NAME: &str = "telemetry-consent.json";

pub struct OsTelemetryConsentStore;

impl OsTelemetryConsentStore {
    fn consent_path() -> Option<PathBuf> {
        crate::core::settings::cortex_config_root().map(|root| root.join(CONSENT_FILE_NAME))
    }

    fn read_from_path(path: &Path) -> Result<Option<TelemetryConsentRecord>, TelemetryError> {
        match fs::read_to_string(path) {
            Ok(value) => serde_json::from_str(&value)
                .map(Some)
                .map_err(|_| TelemetryError),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err(TelemetryError),
        }
    }

    fn write_to_path(path: &Path, record: &TelemetryConsentRecord) -> Result<(), TelemetryError> {
        let parent = path.parent().ok_or(TelemetryError)?;
        fs::create_dir_all(parent).map_err(|_| TelemetryError)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
        let value = serde_json::to_string(record).map_err(|_| TelemetryError)?;
        let temp_name = format!(
            ".{CONSENT_FILE_NAME}.{}.{}.tmp",
            std::process::id(),
            rand::random::<u64>()
        );
        let temp_path = parent.join(temp_name);
        fs::write(&temp_path, value.as_bytes()).map_err(|_| TelemetryError)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&temp_path, fs::Permissions::from_mode(0o600)).map_err(|_| {
                let _ = fs::remove_file(&temp_path);
                TelemetryError
            })?;
        }
        fs::rename(&temp_path, path).map_err(|_| {
            let _ = fs::remove_file(&temp_path);
            TelemetryError
        })
    }
}

impl ConsentStore for OsTelemetryConsentStore {
    fn read(&self) -> Result<Option<TelemetryConsentRecord>, TelemetryError> {
        let path = Self::consent_path().ok_or(TelemetryError)?;
        Self::read_from_path(&path)
    }

    fn write(&self, record: &TelemetryConsentRecord) -> Result<(), TelemetryError> {
        let path = Self::consent_path().ok_or(TelemetryError)?;
        Self::write_to_path(&path, record)
    }
}

/// Removes any legacy Keychain telemetry consent item during explicit logout.
pub fn cleanup_legacy_keyring_entry() {
    if let Ok(entry) = keyring::Entry::new("com.asodya.cortex.cli", "asodya-telemetry-consent") {
        let _ = entry.delete_credential();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn telemetry_consent_persists_to_config_file_with_0600_and_no_keyring() {
        let dir = std::env::temp_dir().join(format!(
            "cortex-telemetry-consent-test-{}",
            rand::random::<u64>()
        ));
        let path = dir.join(CONSENT_FILE_NAME);
        assert_eq!(OsTelemetryConsentStore::read_from_path(&path).unwrap(), None);

        let record = TelemetryConsentRecord {
            session_fingerprint: "abc123fingerprint".into(),
            privacy_version: "2026-12".into(),
            accepted: true,
        };
        OsTelemetryConsentStore::write_to_path(&path, &record).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let loaded = OsTelemetryConsentStore::read_from_path(&path)
            .unwrap()
            .expect("consent record must roundtrip from disk");
        assert_eq!(loaded, record);

        fs::remove_dir_all(dir).unwrap();
    }
}
