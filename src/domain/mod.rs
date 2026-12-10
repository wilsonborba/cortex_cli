//! Business data and services. No terminal or transport behavior belongs here.

pub mod models {
    pub mod annotations;
    pub mod chat;
    pub mod command_safety;
    pub mod execution;
    pub mod native_auth;
    pub mod provider;
    pub mod public_work;
    pub mod remote_control;
    pub mod telemetry;
    pub mod tools;
    pub mod workspace;
}
pub mod services {
    pub mod annotations;
    pub mod auth;
    pub mod chat;
    pub mod command_safety;
    pub mod command_safety_policy;
    pub mod directory_inspection;
    pub mod execution;
    pub mod remote_control;
    pub mod telemetry;
    pub mod tools;
    pub mod workspace;
}
