//! Data access boundary. Domain services use adapters from this layer.
//!
//! Gateway, Cortex API and external provider transports belong in `remote`.
//! Keyring and local persistence adapters belong in `local`.

pub mod local {
    pub mod command_safety;
    #[cfg(not(target_os = "android"))]
    pub mod provider_key;
    #[cfg(target_os = "android")]
    #[path = "provider_key_android.rs"]
    pub mod provider_key;

    #[cfg(not(target_os = "android"))]
    pub mod session;
    #[cfg(target_os = "android")]
    #[path = "session_android.rs"]
    pub mod session;

    pub mod system_profile;

    #[cfg(not(target_os = "android"))]
    pub mod telemetry_consent;
    #[cfg(target_os = "android")]
    #[path = "telemetry_consent_android.rs"]
    pub mod telemetry_consent;

    #[cfg(not(target_os = "android"))]
    pub mod voice;
    #[cfg(target_os = "android")]
    #[path = "voice_android.rs"]
    pub mod voice;
}
pub mod remote {
    pub mod annotations;
    pub mod chat;
    pub mod gateway;
    pub mod login_context;
    pub mod provider;
    pub mod remote_sse;
    pub mod sse;
}
