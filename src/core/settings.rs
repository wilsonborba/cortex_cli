//! Non-secret application metadata. Credentials never belong here.

pub const APP_NAME: &str = "Cortex";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

// Public app-context presentation key already shipped in the auth frontend.
// The gateway verifies the separate random handoff secret.
pub(crate) const APP_CONTEXT_KEY: &str = "mEt5jdm9aTbUYnjhQM_tY_CTQL-JvXe0u9VdKEM2KmY=";
pub const GATEWAY_URL: &str = "https://api.asodya.com";
pub const CORTEX_API_PATH: &str = "/apps/cortex/v1";
// Enable only after the owner notes API is released and the gateway forwards it.
pub const ANNOTATIONS_SOURCE_ENABLED: bool = true;
pub const LOGIN_URL: &str = "https://auth.asodya.com/login";

pub fn cortex_config_root() -> Option<std::path::PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(|home| std::path::PathBuf::from(home).join(".config"))
                .filter(|path| path.is_absolute())
        })
        .map(|path| path.join("cortex"))
}
