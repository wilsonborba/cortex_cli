//! Provider keys are unavailable without a supported Android secure store.

use zeroize::Zeroizing;

use crate::domain::models::provider::Provider;

#[derive(Clone, Copy, Debug)]
pub struct ProviderKeyError;

impl std::fmt::Display for ProviderKeyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Persistent provider keys are unavailable in this Android build")
    }
}

impl std::error::Error for ProviderKeyError {}

pub fn read(_provider: Provider) -> Result<Option<Zeroizing<String>>, ProviderKeyError> {
    Err(ProviderKeyError)
}

pub fn write(_provider: Provider, _key: &str) -> Result<(), ProviderKeyError> {
    Err(ProviderKeyError)
}

pub fn delete(_provider: Provider) -> Result<(), ProviderKeyError> {
    Err(ProviderKeyError)
}

pub fn configured(_provider: Provider) -> Result<bool, ProviderKeyError> {
    Err(ProviderKeyError)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_key_operations_fail_closed_without_android_secure_storage() {
        let provider = Provider::OpenAi;
        assert!(read(provider).is_err());
        assert!(write(provider, "secret").is_err());
        assert!(delete(provider).is_err());
        assert!(configured(provider).is_err());
    }
}
