//! Inline terminal interaction. Commands parse, handlers coordinate,
//! formatters render, and outputs define machine-facing responses.

mod attachments;
pub mod auth;
mod background;
pub mod brand;
pub mod chat;
pub mod choice;
pub mod commands;
mod connect;
pub mod formatters;
pub mod handlers;
mod highlight;
mod markdown;
pub mod picker;
pub mod providers;
pub mod slash;
pub mod terminal;
mod transcript;
mod update;
pub mod outputs {}

pub mod safety;
