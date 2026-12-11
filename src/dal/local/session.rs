//! Native credential store. Never falls back to a file or environment variable.
//! Session reads are cached in memory per process to avoid repeated OS Keychain lookups.

use std::sync::{Mutex, OnceLock};

use zeroize::Zeroizing;

use crate::domain::{
    models::native_auth::{AuthFailure, Session},
    services::auth::SessionStore,
};

fn session_cache() -> &'static Mutex<Option<Option<Session>>> {
    static CACHE: OnceLock<Mutex<Option<Option<Session>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

trait SessionBackend {
    fn read_raw(&self) -> Result<Option<String>, AuthFailure>;
    fn write_raw(&self, value: &str) -> Result<(), AuthFailure>;
    fn delete_raw(&self) -> Result<(), AuthFailure>;
}

struct KeyringBackend;

impl KeyringBackend {
    fn entry() -> Result<keyring::Entry, AuthFailure> {
        keyring::Entry::new("com.asodya.cortex.cli", "asodya-session")
            .map_err(|_| AuthFailure::Keyring)
    }
}

impl SessionBackend for KeyringBackend {
    fn read_raw(&self) -> Result<Option<String>, AuthFailure> {
        match Self::entry()?.get_password() {
            Ok(value) => Ok(Some(value)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(_) => Err(AuthFailure::Keyring),
        }
    }

    fn write_raw(&self, value: &str) -> Result<(), AuthFailure> {
        let entry = Self::entry()?;
        // Delete any existing entry first so stale pre-v0.9.16 cdhash ACLs in
        // macOS login.keychain-db are replaced rather than preserved on update.
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => {}
            Err(_) => return Err(AuthFailure::Keyring),
        }
        entry.set_password(value).map_err(|_| AuthFailure::Keyring)
    }

    fn delete_raw(&self) -> Result<(), AuthFailure> {
        match Self::entry()?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(_) => Err(AuthFailure::Keyring),
        }
    }
}

fn clone_session(session: &Session) -> Session {
    Session {
        session_id: session.session_id.clone(),
        csrf_token: session.csrf_token.clone(),
    }
}

fn cached_read(
    cache: &Mutex<Option<Option<Session>>>,
    backend: &impl SessionBackend,
) -> Result<Option<Session>, AuthFailure> {
    {
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = guard.as_ref() {
            return Ok(cached.as_ref().map(clone_session));
        }
    }
    let session = match backend.read_raw()? {
        Some(value) => Some(
            serde_json::from_str::<Session>(&Zeroizing::new(value))
                .map_err(|_| AuthFailure::Invalid)?,
        ),
        None => None,
    };
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some(session.as_ref().map(clone_session));
    Ok(session)
}

fn cached_write(
    cache: &Mutex<Option<Option<Session>>>,
    backend: &impl SessionBackend,
    session: &Session,
) -> Result<(), AuthFailure> {
    let value = Zeroizing::new(serde_json::to_string(session).map_err(|_| AuthFailure::Invalid)?);
    backend.write_raw(&value)?;
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some(Some(clone_session(session)));
    Ok(())
}

fn cached_delete(
    cache: &Mutex<Option<Option<Session>>>,
    backend: &impl SessionBackend,
) -> Result<(), AuthFailure> {
    backend.delete_raw()?;
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some(None);
    Ok(())
}

pub struct OsSessionStore;

impl SessionStore for OsSessionStore {
    fn read(&self) -> Result<Option<Session>, AuthFailure> {
        cached_read(session_cache(), &KeyringBackend)
    }

    fn write(&self, session: &Session) -> Result<(), AuthFailure> {
        cached_write(session_cache(), &KeyringBackend, session)
    }

    fn delete(&self) -> Result<(), AuthFailure> {
        cached_delete(session_cache(), &KeyringBackend)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    struct FakeBackend {
        stored: RefCell<Option<String>>,
        reads: Cell<usize>,
        ops: RefCell<Vec<&'static str>>,
    }

    impl Default for FakeBackend {
        fn default() -> Self {
            Self {
                stored: RefCell::new(None),
                reads: Cell::new(0),
                ops: RefCell::new(Vec::new()),
            }
        }
    }

    impl SessionBackend for FakeBackend {
        fn read_raw(&self) -> Result<Option<String>, AuthFailure> {
            self.reads.set(self.reads.get() + 1);
            self.ops.borrow_mut().push("read");
            Ok(self.stored.borrow().clone())
        }

        fn write_raw(&self, value: &str) -> Result<(), AuthFailure> {
            self.ops.borrow_mut().push("delete_before_set");
            self.ops.borrow_mut().push("set");
            *self.stored.borrow_mut() = Some(value.to_owned());
            Ok(())
        }

        fn delete_raw(&self) -> Result<(), AuthFailure> {
            self.ops.borrow_mut().push("delete");
            *self.stored.borrow_mut() = None;
            Ok(())
        }
    }

    #[test]
    fn session_reads_are_coalesced_per_process_and_write_replaces_stale_entry() {
        let cache = Mutex::new(None);
        let backend = FakeBackend::default();
        let sample = Session {
            session_id: "10000000-0000-4000-8000-000000000001".into(),
            csrf_token: "csrf-token-sample".into(),
        };

        assert!(cached_read(&cache, &backend).unwrap().is_none());
        assert!(cached_read(&cache, &backend).unwrap().is_none());
        assert_eq!(backend.reads.get(), 1);

        cached_write(&cache, &backend, &sample).unwrap();
        let cached = cached_read(&cache, &backend).unwrap().unwrap();
        assert_eq!(cached.session_id, sample.session_id);
        assert_eq!(cached.csrf_token, sample.csrf_token);
        assert_eq!(backend.reads.get(), 1);
        assert_eq!(
            *backend.ops.borrow(),
            vec!["read", "delete_before_set", "set"]
        );

        cached_delete(&cache, &backend).unwrap();
        assert!(cached_read(&cache, &backend).unwrap().is_none());
        assert_eq!(backend.reads.get(), 1);
    }
}
