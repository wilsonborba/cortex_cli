//! Coordinate terminal commands without business rules.

use std::io::{self, Write};

use super::{commands::Command, formatters};

pub fn execute(command: Command, output: &mut impl Write) -> io::Result<()> {
    match command {
        Command::VoiceWorker(model) => {
            #[cfg(not(target_os = "android"))]
            {
                crate::dal::local::voice::worker_entry(&model, &mut io::stdin().lock(), output)
            }
            #[cfg(target_os = "android")]
            {
                let _ = model;
                Err(io::Error::other(
                    "Local voice transcription is unavailable in Termux.",
                ))
            }
        }
        Command::InspectDirectory(path) => {
            let report =
                crate::domain::services::directory_inspection::inspect(std::path::Path::new(&path))
                    .map_err(|_| {
                        io::Error::other(
                            "The requested directory cannot be opened for metadata inspection.",
                        )
                    })?;
            serde_json::to_writer(&mut *output, &report).map_err(io::Error::other)?;
            writeln!(output)
        }
        Command::Help => output.write_all(formatters::help().as_bytes()),
        Command::Update => super::update::manual(output),
        Command::Version => writeln!(output, "{}", formatters::version()),
        Command::Login | Command::Logout => super::auth::execute(command, output),
        Command::Safety(action) => super::safety::execute(action, output),
        Command::Provider(action) => super::providers::manage(action, output),
        Command::Chat(options)
            if options.provider.is_some_and(|provider| {
                provider != crate::domain::models::provider::Provider::OpenRouter
            }) =>
        {
            super::providers::complete(options, output)
        }
        Command::RemoveVoiceModel => crate::dal::local::voice::remove_models(output),
        Command::Chat(options) => super::chat::execute(options, output),
    }
}
