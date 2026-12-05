//! Android/Termux has no supported secure store adapter in this CLI build.
//! Keep login available only for the current process and never persist tokens.

use crate::domain::{
    models::native_auth::{AuthFailure, Session},
    services::auth::SessionStore,
};

pub struct OsSessionStore;

impl SessionStore for OsSessionStore {
    fn read(&self) -> Result<Option<Session>, AuthFailure> {
        Ok(None)
    }

    fn write(&self, _session: &Session) -> Result<(), AuthFailure> {
        Err(AuthFailure::Keyring)
    }

    fn delete(&self) -> Result<(), AuthFailure> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{
        models::native_auth::FinishedLogin,
        services::auth::{AuthService, Gateway},
    };

    struct TestGateway;

    impl Gateway for TestGateway {
        fn finish(
            &self,
            _handoff: &crate::domain::models::native_auth::Handoff,
        ) -> Result<FinishedLogin, AuthFailure> {
            Ok(FinishedLogin {
                session: session(),
                city: None,
                country: None,
            })
        }

        fn cancel(
            &self,
            _handoff: &crate::domain::models::native_auth::Handoff,
        ) -> Result<(), AuthFailure> {
            Ok(())
        }

        fn logout(&self, _session: &Session) -> Result<(), AuthFailure> {
            Ok(())
        }
    }

    fn session() -> Session {
        Session {
            session_id: "session-id".into(),
            csrf_token: "csrf-token".into(),
        }
    }

    #[test]
    fn android_session_is_not_persisted_or_restored() {
        let store = OsSessionStore;
        assert!(matches!(store.read(), Ok(None)));
        assert_eq!(store.write(&session()), Err(AuthFailure::Keyring));
        assert!(store.read().unwrap().is_none());
        assert!(store.delete().is_ok());
    }

    #[test]
    fn login_can_continue_with_an_ephemeral_session_after_secure_write_fails() {
        let mut service = AuthService::new(TestGateway, OsSessionStore);
        service.start().unwrap();

        let result = service.finish().unwrap();

        assert!(!result.persisted);
        assert!(service.session.as_ref().is_some_and(Session::is_valid));
        assert!(matches!(service.store.read(), Ok(None)));
    }
}
