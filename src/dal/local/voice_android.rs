//! Voice input is intentionally unavailable in the standalone Android build.
//! cpal's AAudio backend needs an Activity-provided JavaVM and Whisper's native
//! Android build has not been validated for Termux.

use std::{
    io::{self, Write},
    sync::{Arc, atomic::AtomicBool},
};
#[cfg(test)]
use zeroize::Zeroize;

#[cfg(test)]
pub(crate) fn clear_audio_samples(samples: &mut [f32]) {
    samples.zeroize();
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoiceFailure {
    Microphone,
    Model,
    Transcription,
    NoSpeech,
    Cancelled,
    Unavailable,
}

impl std::fmt::Display for VoiceFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Microphone => "No microphone is available.",
            Self::Model => "The local speech model is unavailable.",
            Self::Transcription => "Local speech transcription failed.",
            Self::NoSpeech => "No speech was detected.",
            Self::Cancelled => "Local speech transcription cancelled.",
            Self::Unavailable => "Voice input is not available in this Android/Termux build.",
        })
    }
}

/// Shared display contract; this adapter never supplies synthetic levels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RecordingLevels {
    pub peak: f32,
    pub rms: f32,
}

#[derive(Debug)]
pub struct Recorder;

impl Recorder {
    pub fn levels(&self) -> Option<RecordingLevels> {
        None
    }

    pub fn start() -> Result<Self, VoiceFailure> {
        Err(VoiceFailure::Unavailable)
    }

    pub fn stop(self) -> Result<Vec<f32>, VoiceFailure> {
        Err(VoiceFailure::Unavailable)
    }
}

pub fn transcribe(_samples: &[f32], _cancel: &Arc<AtomicBool>) -> Result<String, VoiceFailure> {
    Err(VoiceFailure::Unavailable)
}

pub fn remove_models(_output: &mut impl Write) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        VoiceFailure::Unavailable.to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_capability_is_explicitly_unavailable_on_android() {
        assert_eq!(Recorder::start().unwrap_err(), VoiceFailure::Unavailable);
        assert_eq!(Recorder.levels(), None);
        assert_eq!(
            transcribe(&[], &Arc::new(AtomicBool::new(false))).unwrap_err(),
            VoiceFailure::Unavailable
        );
        let mut output = Vec::new();
        let error = remove_models(&mut output).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert!(error.to_string().contains("Voice input is not available"));
        assert!(output.is_empty());
    }
}
