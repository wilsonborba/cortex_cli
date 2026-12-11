//! Provider API keys use separate OS keyring entries from the Asodya session.
//! Reads are cached per provider in memory to avoid repeated Keychain lookups.

use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
};

use zeroize::Zeroizing;

use crate::domain::models::provider::Provider;

const SERVICE: &str = "com.asodya.cortex.cli.providers";

fn provider_cache() -> &'static Mutex<HashMap<Provider, Option<Zeroizing<String>>>> {
    static CACHE: OnceLock<Mutex<HashMap<Provider, Option<Zeroizing<String>>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

trait ProviderKeyBackend {
    fn read_raw(&self, provider: Provider) -> Result<Option<Zeroizing<String>>, ProviderKeyError>;
    fn write_raw(&self, provider: Provider, key: &str) -> Result<(), ProviderKeyError>;
    fn delete_raw(&self, provider: Provider) -> Result<(), ProviderKeyError>;
}

struct KeyringProviderBackend;

impl KeyringProviderBackend {
    fn entry(provider: Provider) -> Result<keyring::Entry, ProviderKeyError> {
        keyring::Entry::new(SERVICE, provider.id()).map_err(|_| ProviderKeyError)
    }
}

impl ProviderKeyBackend for KeyringProviderBackend {
    fn read_raw(&self, provider: Provider) -> Result<Option<Zeroizing<String>>, ProviderKeyError> {
        match Self::entry(provider)?.get_password() {
            Ok(value) => Ok(Some(Zeroizing::new(value))),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(_) => Err(ProviderKeyError),
        }
    }

    fn write_raw(&self, provider: Provider, key: &str) -> Result<(), ProviderKeyError> {
        let entry = Self::entry(provider)?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => {}
            Err(_) => return Err(ProviderKeyError),
        }
        entry.set_password(key).map_err(|_| ProviderKeyError)
    }

    fn delete_raw(&self, provider: Provider) -> Result<(), ProviderKeyError> {
        match Self::entry(provider)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(_) => Err(ProviderKeyError),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ProviderKeyError;

impl std::fmt::Display for ProviderKeyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OS keyring operation failed")
    }
}

impl std::error::Error for ProviderKeyError {}

fn cached_read(
    cache: &Mutex<HashMap<Provider, Option<Zeroizing<String>>>>,
    backend: &impl ProviderKeyBackend,
    provider: Provider,
) -> Result<Option<Zeroizing<String>>, ProviderKeyError> {
    {
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = guard.get(&provider) {
            return Ok(cached.clone());
        }
    }
    let loaded = backend.read_raw(provider)?;
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    guard.insert(provider, loaded.clone());
    Ok(loaded)
}

fn cached_write(
    cache: &Mutex<HashMap<Provider, Option<Zeroizing<String>>>>,
    backend: &impl ProviderKeyBackend,
    provider: Provider,
    key: &str,
) -> Result<(), ProviderKeyError> {
    backend.write_raw(provider, key)?;
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    guard.insert(provider, Some(Zeroizing::new(key.to_owned())));
    Ok(())
}

fn cached_delete(
    cache: &Mutex<HashMap<Provider, Option<Zeroizing<String>>>>,
    backend: &impl ProviderKeyBackend,
    provider: Provider,
) -> Result<(), ProviderKeyError> {
    backend.delete_raw(provider)?;
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    guard.insert(provider, None);
    Ok(())
}

pub fn read(provider: Provider) -> Result<Option<Zeroizing<String>>, ProviderKeyError> {
    cached_read(provider_cache(), &KeyringProviderBackend, provider)
}

pub fn write(provider: Provider, key: &str) -> Result<(), ProviderKeyError> {
    cached_write(provider_cache(), &KeyringProviderBackend, provider, key)
}

pub fn delete(provider: Provider) -> Result<(), ProviderKeyError> {
    cached_delete(provider_cache(), &KeyringProviderBackend, provider)
}

pub fn configured(provider: Provider) -> Result<bool, ProviderKeyError> {
    Ok(read(provider)?.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    #[derive(Default)]
    struct FakeBackend {
        map: RefCell<HashMap<Provider, String>>,
        reads: Cell<usize>,
    }

    impl ProviderKeyBackend for FakeBackend {
        fn read_raw(
            &self,
            provider: Provider,
        ) -> Result<Option<Zeroizing<String>>, ProviderKeyError> {
            self.reads.set(self.reads.get() + 1);
            Ok(self.map.borrow().get(&provider).cloned().map(Zeroizing::new))
        }

        fn write_raw(&self, provider: Provider, key: &str) -> Result<(), ProviderKeyError> {
            self.map.borrow_mut().insert(provider, key.to_owned());
            Ok(())
        }

        fn delete_raw(&self, provider: Provider) -> Result<(), ProviderKeyError> {
            self.map.borrow_mut().remove(&provider);
            Ok(())
        }
    }

    #[test]
    fn provider_keys_use_a_service_separate_from_the_asodya_session() {
        assert_eq!(SERVICE, "com.asodya.cortex.cli.providers");
        assert_ne!(SERVICE, "com.asodya.cortex.cli");
    }

    #[test]
    fn provider_key_reads_are_coalesced_per_provider_in_memory() {
        let cache = Mutex::new(HashMap::new());
        let backend = FakeBackend::default();

        assert_eq!(
            cached_read(&cache, &backend, Provider::OpenRouter)
                .unwrap()
                .as_deref()
                .map(String::as_str),
            None
        );
        assert_eq!(
            cached_read(&cache, &backend, Provider::OpenRouter)
                .unwrap()
                .as_deref()
                .map(String::as_str),
            None
        );
        assert_eq!(backend.reads.get(), 1);

        cached_write(&cache, &backend, Provider::OpenRouter, "sk-test-value").unwrap();
        assert_eq!(
            cached_read(&cache, &backend, Provider::OpenRouter)
                .unwrap()
                .as_deref()
                .map(String::as_str),
            Some("sk-test-value")
        );
        assert_eq!(backend.reads.get(), 1);

        cached_delete(&cache, &backend, Provider::OpenRouter).unwrap();
        assert_eq!(
            cached_read(&cache, &backend, Provider::OpenRouter).unwrap(),
            None
        );
        assert_eq!(backend.reads.get(), 1);
    }
}
