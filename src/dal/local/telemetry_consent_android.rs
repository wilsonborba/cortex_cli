//! Without persistent secure storage, telemetry consent cannot be retained.

use crate::domain::{
    models::telemetry::TelemetryConsentRecord,
    services::telemetry::{ConsentStore, TelemetryError},
};

pub struct OsTelemetryConsentStore;

impl ConsentStore for OsTelemetryConsentStore {
    fn read(&self) -> Result<Option<TelemetryConsentRecord>, TelemetryError> {
        Err(TelemetryError)
    }

    fn write(&self, _record: &TelemetryConsentRecord) -> Result<(), TelemetryError> {
        Err(TelemetryError)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consent_is_unavailable_when_it_cannot_be_saved_securely() {
        let store = OsTelemetryConsentStore;
        assert!(store.read().is_err());
        assert!(
            store
                .write(&TelemetryConsentRecord {
                    session_fingerprint: "fingerprint".into(),
                    privacy_version: "current".into(),
                    accepted: true,
                })
                .is_err()
        );
    }
}
