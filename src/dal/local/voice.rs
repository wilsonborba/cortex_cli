//! Local microphone capture and offline whisper.cpp transcription.

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};
use zeroize::Zeroize;

const RATE: u32 = 16_000;
const SMALL_NAME: &str = "ggml-small-q5_1.bin";
const BASE_NAME: &str = "ggml-base-q5_1.bin";
const SMALL_SHA256: &str = "ae85e4a935d7a567bd102fe55afc16bb595bdb618e11b2fc7591bc08120411bb";
const BASE_SHA256: &str = "422f1ae452ade6f30a004d7e5c6a43195e4433bc370bf23fac9cc591f01a8898";
const MODEL_REVISION: &str = "87cd18b47b941d2f65d09981dad23bb7d0481c77";
const MAX_MODEL_BYTES: u64 = 512 * 1024 * 1024;
const MODEL_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const MODEL_IO_TIMEOUT: Duration = Duration::from_secs(5);
const MODEL_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) fn clear_audio_samples(samples: &mut [f32]) {
    samples.zeroize();
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoiceFailure {
    Microphone,
    Model,
    Transcription,
    NoSpeech,
    TooLong,
    TimedOut,
    Cancelled,
}

impl std::fmt::Display for VoiceFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Microphone => {
                "No microphone is available. Check microphone permission and the default input device."
            }
            Self::Model => "The local speech model could not be downloaded or verified.",
            Self::Transcription => "Local speech transcription failed.",
            Self::NoSpeech => "No speech was detected.",
            Self::TooLong => "Recording exceeds the local 15-minute transcription limit. Record a shorter message.",
            Self::TimedOut => "Local speech transcription timed out. Try a shorter recording.",
            Self::Cancelled => "Local speech transcription cancelled.",
        })
    }
}

trait CaptureProducer {
    fn stop(&mut self) -> Result<(), VoiceFailure>;
}

struct CpalProducer(Option<cpal::Stream>);

impl CaptureProducer for CpalProducer {
    fn stop(&mut self) -> Result<(), VoiceFailure> {
        let Some(stream) = self.0.take() else {
            return Ok(());
        };
        let paused = stream.pause();
        drop(stream);
        paused.map_err(|_| VoiceFailure::Microphone)
    }
}

#[derive(Clone, Copy, PartialEq)]
pub struct RecordingLevels {
    pub peak: f32,
    pub rms: f32,
}
fn pcm_levels(samples: &[f32]) -> Option<RecordingLevels> {
    let mut peak = 0.0_f32;
    let mut square = 0.0_f64;
    let mut count = 0_u64;
    for value in samples.iter().copied().filter(|value| value.is_finite()) {
        let value = value.clamp(-1.0, 1.0);
        peak = peak.max(value.abs());
        square += f64::from(value) * f64::from(value);
        count += 1;
    }
    (count > 0).then(|| RecordingLevels {
        peak,
        rms: (square / count as f64).sqrt() as f32,
    })
}

pub struct Recorder {
    last_levels: std::cell::Cell<Option<RecordingLevels>>,
    producer: Box<dyn CaptureProducer>,
    samples: Arc<Mutex<Vec<f32>>>,
    failed: Arc<AtomicBool>,
    source_rate: u32,
    channels: usize,
}

impl Recorder {
    /// Inspect only the latest100ms of captured PCM without copying or logging it.
    pub fn levels(&self) -> Option<RecordingLevels> {
        if self.failed.load(Ordering::Relaxed) {
            return None;
        }
        let samples = match self.samples.try_lock() {
            Ok(samples) => samples,
            Err(_) => return self.last_levels.get(),
        };
        let recent = (self.source_rate as usize).saturating_mul(self.channels) / 10;
        let levels = pcm_levels(&samples[samples.len().saturating_sub(recent.max(1))..]);
        if levels.is_some() {
            self.last_levels.set(levels);
        }
        levels.or(self.last_levels.get())
    }
    pub fn start() -> Result<Self, VoiceFailure> {
        let host = cpal::default_host();
        let device = host
            .default_input_device()
            .ok_or(VoiceFailure::Microphone)?;
        let supported = device
            .default_input_config()
            .map_err(|_| VoiceFailure::Microphone)?;
        let source_rate = supported.sample_rate().0;
        let channels = usize::from(supported.channels()).max(1);
        let config: cpal::StreamConfig = supported.clone().into();
        let samples = Arc::new(Mutex::new(Vec::new()));
        let failed = Arc::new(AtomicBool::new(false));
        let stream = match supported.sample_format() {
            cpal::SampleFormat::F32 => {
                build_stream::<f32>(&device, &config, &samples, &failed, |v| v)
            }
            cpal::SampleFormat::F64 => {
                build_stream::<f64>(&device, &config, &samples, &failed, |v| v as f32)
            }
            cpal::SampleFormat::I8 => {
                build_stream::<i8>(&device, &config, &samples, &failed, |v| v as f32 / 128.0)
            }
            cpal::SampleFormat::U8 => {
                build_stream::<u8>(&device, &config, &samples, &failed, |v| {
                    (v as f32 - 128.0) / 128.0
                })
            }
            cpal::SampleFormat::I16 => {
                build_stream::<i16>(&device, &config, &samples, &failed, |v| v as f32 / 32_768.0)
            }
            cpal::SampleFormat::I24 => {
                build_stream::<cpal::I24>(&device, &config, &samples, &failed, |value| {
                    cpal::Sample::to_sample::<f32>(value)
                })
            }
            cpal::SampleFormat::U16 => {
                build_stream::<u16>(&device, &config, &samples, &failed, |v| {
                    (v as f32 - 32_768.0) / 32_768.0
                })
            }
            cpal::SampleFormat::I32 => {
                build_stream::<i32>(&device, &config, &samples, &failed, |v| {
                    v as f32 / 2_147_483_648.0
                })
            }
            cpal::SampleFormat::U32 => {
                build_stream::<u32>(&device, &config, &samples, &failed, |v| {
                    (v as f64 - 2_147_483_648.0) as f32 / 2_147_483_648.0
                })
            }
            cpal::SampleFormat::I64 => {
                build_stream::<i64>(&device, &config, &samples, &failed, |v| {
                    (v as f64 / 9_223_372_036_854_775_808.0) as f32
                })
            }
            cpal::SampleFormat::U64 => {
                build_stream::<u64>(&device, &config, &samples, &failed, |v| {
                    ((v as f64 - 9_223_372_036_854_775_808.0) / 9_223_372_036_854_775_808.0) as f32
                })
            }
            _ => return Err(VoiceFailure::Microphone),
        }
        .map_err(|_| VoiceFailure::Microphone)?;
        if stream.play().is_err() {
            drop(stream);
            if let Ok(mut samples) = samples.lock() {
                clear_audio_samples(&mut samples);
            }
            return Err(VoiceFailure::Microphone);
        }
        Ok(Self {
            last_levels: std::cell::Cell::new(None),
            producer: Box::new(CpalProducer(Some(stream))),
            samples,
            failed,
            source_rate,
            channels,
        })
    }

    pub fn stop(mut self) -> Result<Vec<f32>, VoiceFailure> {
        self.producer.stop()?;
        if self.failed.load(Ordering::Relaxed) {
            return Err(VoiceFailure::Microphone);
        }
        let interleaved = self
            .samples
            .lock()
            .map_err(|_| VoiceFailure::Microphone)?
            .clone();
        let mut interleaved = interleaved;
        let mut mono = downmix(&interleaved, self.channels);
        clear_audio_samples(&mut interleaved);
        let mut samples = resample(&mono, self.source_rate, RATE);
        clear_audio_samples(&mut mono);
        if samples.len() < (RATE / 5) as usize {
            clear_audio_samples(&mut samples);
            return Err(VoiceFailure::NoSpeech);
        }
        Ok(samples)
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        // Stop and destroy the callback producer before clearing its shared buffer.
        let _ = self.producer.stop();
        let mut samples = self
            .samples
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        clear_audio_samples(&mut samples);
    }
}

fn build_stream<T: cpal::SizedSample + Copy + 'static>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    samples: &Arc<Mutex<Vec<f32>>>,
    failed: &Arc<AtomicBool>,
    convert: fn(T) -> f32,
) -> Result<cpal::Stream, cpal::BuildStreamError> {
    let samples = Arc::clone(samples);
    let failed_on_error = Arc::clone(failed);
    device.build_input_stream(
        config,
        move |input: &[T], _| {
            if let Ok(mut output) = samples.lock() {
                output.extend(input.iter().map(|sample| {
                    let value = convert(*sample);
                    if value.is_finite() { value } else { 0.0 }
                }));
            }
        },
        move |_| failed_on_error.store(true, Ordering::Relaxed),
        None,
    )
}

fn downmix(interleaved: &[f32], channels: usize) -> Vec<f32> {
    interleaved
        .chunks_exact(channels.max(1))
        .map(|frame| frame.iter().sum::<f32>() / frame.len() as f32)
        .collect()
}

fn resample(input: &[f32], source_rate: u32, target_rate: u32) -> Vec<f32> {
    if input.is_empty() || source_rate == 0 || target_rate == 0 {
        return Vec::new();
    }
    if source_rate == target_rate {
        return input.to_vec();
    }
    let output_len =
        ((input.len() as u64 * u64::from(target_rate)) / u64::from(source_rate)) as usize;
    (0..output_len)
        .map(|index| {
            let position = index as f64 * f64::from(source_rate) / f64::from(target_rate);
            let left = position.floor() as usize;
            let right = (left + 1).min(input.len() - 1);
            let fraction = (position - left as f64) as f32;
            input[left] + (input[right] - input[left]) * fraction
        })
        .collect()
}

fn cache_dir() -> Result<PathBuf, VoiceFailure> {
    #[cfg(target_os = "macos")]
    let path = std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join("Library/Caches/Cortex/voice"));
    #[cfg(target_os = "linux")]
    let path = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
        .map(|home| home.join("cortex/voice"));
    path.ok_or(VoiceFailure::Model)
}

fn model_file(name: &str) -> Result<PathBuf, VoiceFailure> {
    Ok(cache_dir()?.join(name))
}

fn cancellation_requested(cancel: &AtomicBool) -> Result<(), VoiceFailure> {
    if cancel.load(Ordering::Relaxed) {
        Err(VoiceFailure::Cancelled)
    } else {
        Ok(())
    }
}

struct OwnedPartFile {
    path: PathBuf,
    committed: bool,
}

impl Drop for OwnedPartFile {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn copy_model_bytes<R: Read, W: Write>(
    response: &mut R,
    file: &mut W,
    cancel: &AtomicBool,
    max_bytes: u64,
    timeout: Duration,
) -> Result<String, VoiceFailure> {
    let started = Instant::now();
    let mut digest = Sha256::new();
    let mut total = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        cancellation_requested(cancel)?;
        if started.elapsed() >= timeout {
            return Err(VoiceFailure::Model);
        }
        let read = response.read(&mut buffer).map_err(|_| {
            if cancel.load(Ordering::Relaxed) {
                VoiceFailure::Cancelled
            } else {
                VoiceFailure::Model
            }
        })?;
        if started.elapsed() >= timeout {
            return Err(VoiceFailure::Model);
        }
        if read == 0 {
            break;
        }
        total = total
            .checked_add(read as u64)
            .filter(|length| *length <= max_bytes)
            .ok_or(VoiceFailure::Model)?;
        file.write_all(&buffer[..read])
            .map_err(|_| VoiceFailure::Model)?;
        digest.update(&buffer[..read]);
    }
    cancellation_requested(cancel)?;
    Ok(format!("{:x}", digest.finalize()))
}

fn verify_model_with_cancel(
    path: &Path,
    expected: &str,
    cancel: &AtomicBool,
) -> Result<bool, VoiceFailure> {
    let Ok(mut file) = File::open(path) else {
        return Ok(false);
    };
    if file
        .metadata()
        .map(|metadata| metadata.len() > MAX_MODEL_BYTES)
        .unwrap_or(true)
    {
        return Ok(false);
    }
    let mut digest = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        cancellation_requested(cancel)?;
        match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => digest.update(&buffer[..read]),
            Err(_) => return Ok(false),
        }
    }
    Ok(format!("{:x}", digest.finalize()) == expected)
}

#[cfg(test)]
fn verify_model(path: &Path, expected: &str) -> bool {
    verify_model_with_cancel(path, expected, &AtomicBool::new(false)).unwrap_or(false)
}

fn download_model_file(
    url: &str,
    path: &Path,
    expected_digest: &str,
    cancel: &AtomicBool,
) -> Result<(), VoiceFailure> {
    cancellation_requested(cancel)?;
    let parent = path.parent().ok_or(VoiceFailure::Model)?;
    fs::create_dir_all(parent).map_err(|_| VoiceFailure::Model)?;
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| VoiceFailure::Model)?
        .as_nanos();
    let temporary = parent.join(format!(
        "{}.{}.{}.part",
        path.file_name()
            .and_then(|name| name.to_str())
            .ok_or(VoiceFailure::Model)?,
        std::process::id(),
        nonce
    ));
    (|| {
        let client = reqwest::blocking::Client::builder()
            .connect_timeout(MODEL_CONNECT_TIMEOUT)
            .timeout(MODEL_IO_TIMEOUT)
            .build()
            .map_err(|_| VoiceFailure::Model)?;
        let mut response = client
            .get(url)
            .send()
            .map_err(|_| {
                if cancel.load(Ordering::Relaxed) {
                    VoiceFailure::Cancelled
                } else {
                    VoiceFailure::Model
                }
            })?
            .error_for_status()
            .map_err(|_| {
                if cancel.load(Ordering::Relaxed) {
                    VoiceFailure::Cancelled
                } else {
                    VoiceFailure::Model
                }
            })?;
        cancellation_requested(cancel)?;
        if response
            .content_length()
            .is_some_and(|length| length > MAX_MODEL_BYTES)
        {
            return Err(VoiceFailure::Model);
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .map_err(|_| VoiceFailure::Model)?;
        let mut owned_part = OwnedPartFile {
            path: temporary.clone(),
            committed: false,
        };
        let digest = copy_model_bytes(
            &mut response,
            &mut file,
            cancel,
            MAX_MODEL_BYTES,
            MODEL_DOWNLOAD_TIMEOUT,
        )?;
        if digest != expected_digest {
            return Err(VoiceFailure::Model);
        }
        file.flush().map_err(|_| VoiceFailure::Model)?;
        drop(file);
        fs::rename(&temporary, path).map_err(|_| VoiceFailure::Model)?;
        owned_part.committed = true;
        Ok(())
    })()
}

fn ensure_model(use_small: bool, cancel: &AtomicBool) -> Result<PathBuf, VoiceFailure> {
    cancellation_requested(cancel)?;
    let (name, digest) = if use_small {
        (SMALL_NAME, SMALL_SHA256)
    } else {
        (BASE_NAME, BASE_SHA256)
    };
    let path = model_file(name)?;
    if verify_model_with_cancel(&path, digest, cancel)? {
        cancellation_requested(cancel)?;
        return Ok(path);
    }
    let url =
        format!("https://huggingface.co/ggerganov/whisper.cpp/resolve/{MODEL_REVISION}/{name}");
    download_model_file(&url, &path, digest, cancel)?;
    Ok(path)
}

pub fn transcribe(samples: &[f32], cancel: &Arc<AtomicBool>) -> Result<String, VoiceFailure> {
    let model = ensure_model(true, cancel)?;
    cancellation_requested(cancel)?;
    transcribe_with_model(samples, &model, cancel)
}

const MAX_ASR_SAMPLES: usize = RATE as usize * 60 * 15;
const MAX_ASR_TEXT_BYTES: usize = 256 * 1024;
const ASR_DEADLINE: Duration = Duration::from_secs(10 * 60);
const PCM_MAGIC: &[u8; 8] = b"CTXPCM01";

struct OwnedAsr(std::process::Child);
impl Drop for OwnedAsr {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn transcribe_with_model(
    samples: &[f32],
    model: &Path,
    cancel: &Arc<AtomicBool>,
) -> Result<String, VoiceFailure> {
    let executable = std::env::current_exe().map_err(|_| VoiceFailure::Transcription)?;
    transcribe_in_process(samples, model, cancel, &executable)
}

fn transcribe_in_process(
    samples: &[f32],
    model: &Path,
    cancel: &Arc<AtomicBool>,
    executable: &Path,
) -> Result<String, VoiceFailure> {
    use std::{
        process::{Command, Stdio},
        sync::mpsc,
        thread,
    };
    cancellation_requested(cancel)?;
    if samples.len() > MAX_ASR_SAMPLES {
        return Err(VoiceFailure::TooLong);
    }
    if samples.is_empty() || samples.iter().any(|v| !v.is_finite()) {
        return Err(VoiceFailure::Transcription);
    }
    let name = model
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|name| [SMALL_NAME, BASE_NAME].contains(name))
        .ok_or(VoiceFailure::Model)?;
    let mut child = OwnedAsr(
        Command::new(executable)
            .args(["__voice-worker", name])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| VoiceFailure::Transcription)?,
    );
    let mut input = child.0.stdin.take().ok_or(VoiceFailure::Transcription)?;
    let output = child.0.stdout.take().ok_or(VoiceFailure::Transcription)?;
    // Only private pipes carry PCM; Drop/cancellation closes the child and
    // unblocks both pipe threads even during model loading or language detection.
    let pcm = zeroize::Zeroizing::new(samples.to_vec());
    let write_cancel = cancel.clone();
    let writer = thread::spawn(move || {
        let result = (|| -> io::Result<()> {
            input.write_all(PCM_MAGIC)?;
            input.write_all(&(pcm.len() as u64).to_le_bytes())?;
            let mut bytes = zeroize::Zeroizing::new(Vec::with_capacity(16384));
            for chunk in pcm.chunks(4096) {
                if write_cancel.load(Ordering::Relaxed) {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                bytes.clear();
                for value in chunk {
                    bytes.extend_from_slice(&value.to_le_bytes());
                }
                input.write_all(&bytes)?;
                bytes.zeroize();
            }
            Ok(())
        })();
        drop(input);
        result
    });
    let (tx, rx) = mpsc::sync_channel(1);
    let reader = thread::spawn(move || {
        let mut bytes = zeroize::Zeroizing::new(Vec::new());
        let result = output
            .take((MAX_ASR_TEXT_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .ok()
            .filter(|_| bytes.len() <= MAX_ASR_TEXT_BYTES)
            .and_then(|_| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
        let _ = tx.send(result);
    });
    let started = Instant::now();
    let result = (|| {
        loop {
            cancellation_requested(cancel)?;
            if started.elapsed() > ASR_DEADLINE {
                return Err(VoiceFailure::TimedOut);
            }
            match child
                .0
                .try_wait()
                .map_err(|_| VoiceFailure::Transcription)?
            {
                None => thread::sleep(Duration::from_millis(20)),
                Some(status) => {
                    if !status.success() {
                        return Err(VoiceFailure::Transcription);
                    }
                    let value = rx
                        .recv_timeout(Duration::from_secs(1))
                        .ok()
                        .flatten()
                        .ok_or(VoiceFailure::Transcription)?;
                    cancellation_requested(cancel)?;
                    if value["schema_version"] != 1 {
                        return Err(VoiceFailure::Transcription);
                    }
                    return match value["status"].as_str() {
                        Some("done") => value["text"]
                            .as_str()
                            .filter(|s| !s.trim().is_empty())
                            .map(str::to_owned)
                            .ok_or(VoiceFailure::NoSpeech),
                        Some("no_speech") => Err(VoiceFailure::NoSpeech),
                        _ => Err(VoiceFailure::Transcription),
                    };
                }
            }
        }
    })();
    drop(child); // kill/reap our exact child before joining a blocked pipe writer
    let written = writer.join().is_ok_and(|outcome| outcome.is_ok());
    let _ = reader.join();
    if result.is_ok() && !written {
        Err(VoiceFailure::Transcription)
    } else {
        result
    }
}

fn read_worker_pcm(input: &mut impl Read) -> io::Result<zeroize::Zeroizing<Vec<f32>>> {
    let failure = || io::Error::other("Invalid local speech worker input.");
    let mut header = [0u8; 16];
    input.read_exact(&mut header).map_err(|_| failure())?;
    if &header[..8] != PCM_MAGIC {
        return Err(failure());
    }
    let count = usize::try_from(u64::from_le_bytes(
        header[8..].try_into().map_err(|_| failure())?,
    ))
    .map_err(|_| failure())?;
    if count == 0 || count > MAX_ASR_SAMPLES {
        return Err(failure());
    }
    let mut bytes = zeroize::Zeroizing::new(vec![0u8; count.checked_mul(4).ok_or_else(failure)?]);
    input.read_exact(&mut bytes).map_err(|_| failure())?;
    let mut samples = zeroize::Zeroizing::new(Vec::with_capacity(count));
    for chunk in bytes.chunks_exact(4) {
        let value = f32::from_le_bytes(chunk.try_into().map_err(|_| failure())?);
        if !value.is_finite() {
            return Err(failure());
        }
        samples.push(value);
    }
    bytes.zeroize();
    Ok(samples)
}

/// Internal local worker, separate from microphone capture and all chat/auth
/// paths. It only reads bounded PCM, verifies an existing pinned model and
/// writes a private result envelope. It cannot download or submit chat content.
pub fn worker_entry(model: &str, input: &mut impl Read, output: &mut impl Write) -> io::Result<()> {
    let parent = nix::unistd::getppid();
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(Duration::from_millis(100));
            if parent.as_raw() <= 1 || nix::unistd::getppid() != parent {
                std::process::exit(143);
            }
        }
    });
    let failure = || io::Error::other("Local speech worker input/model unavailable.");
    let mut samples = read_worker_pcm(input)?;
    let digest = match model {
        SMALL_NAME => SMALL_SHA256,
        BASE_NAME => BASE_SHA256,
        _ => return Err(failure()),
    };
    let path = model_file(model).map_err(|_| failure())?;
    if !verify_model_with_cancel(&path, digest, &AtomicBool::new(false)).map_err(|_| failure())? {
        return Err(failure());
    }
    let result = decode_with_model(&samples, &path);
    samples.zeroize();
    let mut result = match result {
        Ok(text) => {
            serde_json::to_vec(&serde_json::json!({"schema_version":1,"status":"done","text":text}))
        }
        Err(VoiceFailure::NoSpeech) => {
            serde_json::to_vec(&serde_json::json!({"schema_version":1,"status":"no_speech"}))
        }
        Err(_) => serde_json::to_vec(&serde_json::json!({"schema_version":1,"status":"failed"})),
    }
    .map_err(|_| failure())?;
    let written = output.write_all(&result);
    result.zeroize();
    written
}

fn decode_with_model(samples: &[f32], model: &Path) -> Result<String, VoiceFailure> {
    // Upstream's ordinary full API: cancellation is enforced by the owned
    // process boundary, including native stages that have no abort callback.
    whisper_rs::install_logging_hooks();
    let context = WhisperContext::new_with_params(
        model.to_str().ok_or(VoiceFailure::Model)?,
        WhisperContextParameters::default(),
    )
    .map_err(|_| VoiceFailure::Transcription)?;
    let mut state = context
        .create_state()
        .map_err(|_| VoiceFailure::Transcription)?;
    let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
    params.set_n_threads(
        std::thread::available_parallelism()
            .map_or(1, usize::from)
            .min(2) as i32,
    );
    params.set_language(Some("auto"));
    params.set_print_progress(false);
    params.set_print_realtime(false);
    params.set_print_special(false);
    params.set_print_timestamps(false);
    state
        .full(params, samples)
        .map_err(|_| VoiceFailure::Transcription)?;
    let mut text = String::new();
    for segment in state.as_iter() {
        if let Ok(part) = segment.to_str_lossy() {
            text.push_str(part.trim());
            text.push(' ');
        }
    }
    let text = text.trim().to_owned();
    if text.is_empty() {
        Err(VoiceFailure::NoSpeech)
    } else {
        Ok(text)
    }
}

pub fn remove_models(output: &mut impl Write) -> io::Result<()> {
    let dir = cache_dir().map_err(|_| io::Error::other("voice model cache is unavailable"))?;
    remove_model_files(&dir)?;
    writeln!(output, "Voice models removed.")
}

fn remove_model_files(dir: &Path) -> io::Result<()> {
    for name in [SMALL_NAME, BASE_NAME] {
        match fs::remove_file(dir.join(name)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Err(io::Error::other("could not remove the voice model")),
        }
    }
    match fs::read_dir(dir) {
        Ok(entries) => {
            for entry in entries {
                let entry =
                    entry.map_err(|_| io::Error::other("could not inspect voice model cache"))?;
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if (name.starts_with(SMALL_NAME) || name.starts_with(BASE_NAME))
                    && name.ends_with(".part")
                {
                    fs::remove_file(entry.path())
                        .map_err(|_| io::Error::other("could not remove the voice model"))?;
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return Err(io::Error::other("could not inspect voice model cache")),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        net::{TcpListener, TcpStream},
        sync::mpsc as std_mpsc,
        thread::JoinHandle,
    };

    struct ControlledProducer {
        stop_requested: Arc<AtomicBool>,
        stopped: Arc<AtomicBool>,
        worker: Arc<Mutex<Option<JoinHandle<()>>>>,
        fail_stop: bool,
    }

    type ControlledRecorderFixture = (
        Recorder,
        Arc<Mutex<Vec<f32>>>,
        Arc<AtomicBool>,
        Arc<AtomicBool>,
        Arc<Mutex<Option<JoinHandle<()>>>>,
    );

    impl CaptureProducer for ControlledProducer {
        fn stop(&mut self) -> Result<(), VoiceFailure> {
            self.stop_requested.store(true, Ordering::SeqCst);
            if let Some(worker) = self.worker.lock().unwrap().take() {
                worker.join().unwrap();
            }
            self.stopped.store(true, Ordering::SeqCst);
            if self.fail_stop {
                Err(VoiceFailure::Microphone)
            } else {
                Ok(())
            }
        }
    }

    fn controlled_recorder(fail_stop: bool) -> ControlledRecorderFixture {
        let samples = Arc::new(Mutex::new(vec![0.5]));
        let stop_requested = Arc::new(AtomicBool::new(false));
        let callback_stopped = Arc::new(AtomicBool::new(false));
        let worker = Arc::new(Mutex::new(None));
        let callback_samples = Arc::clone(&samples);
        let callback_stop = Arc::clone(&stop_requested);
        let callback_done = Arc::clone(&callback_stopped);
        let callback = std::thread::spawn(move || {
            while !callback_stop.load(Ordering::SeqCst) {
                callback_samples.lock().unwrap().push(0.25);
                std::thread::sleep(Duration::from_millis(1));
            }
            callback_done.store(true, Ordering::SeqCst);
        });
        *worker.lock().unwrap() = Some(callback);
        let recorder = Recorder {
            last_levels: std::cell::Cell::new(None),
            producer: Box::new(ControlledProducer {
                stop_requested: Arc::clone(&stop_requested),
                stopped: Arc::clone(&callback_stopped),
                worker: Arc::clone(&worker),
                fail_stop,
            }),
            samples: Arc::clone(&samples),
            failed: Arc::new(AtomicBool::new(false)),
            source_rate: RATE,
            channels: 1,
        };
        (recorder, samples, stop_requested, callback_stopped, worker)
    }

    fn stop_test_callback(stop_requested: &AtomicBool, worker: &Mutex<Option<JoinHandle<()>>>) {
        stop_requested.store(true, Ordering::SeqCst);
        if let Some(worker) = worker.lock().unwrap().take() {
            worker.join().unwrap();
        }
    }

    fn local_response_server(body: Vec<u8>) -> (String, JoinHandle<()>) {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let worker = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            serve_request(&mut stream);
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(header.as_bytes()).unwrap();
            stream.write_all(&body).unwrap();
            stream.flush().unwrap();
        });
        (format!("http://{address}/model"), worker)
    }

    fn slow_local_response_server(
        body: Vec<u8>,
    ) -> (
        String,
        std_mpsc::Receiver<()>,
        std_mpsc::Sender<()>,
        JoinHandle<()>,
    ) {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let (sent_tx, sent_rx) = std_mpsc::channel();
        let (release_tx, release_rx) = std_mpsc::channel();
        let worker = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            serve_request(&mut stream);
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(header.as_bytes()).unwrap();
            let split = 64 * 1024;
            stream.write_all(&body[..split]).unwrap();
            stream.flush().unwrap();
            let _ = sent_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
            let _ = stream.write_all(&body[split..]);
            let _ = stream.flush();
        });
        (
            format!("http://{address}/model"),
            sent_rx,
            release_tx,
            worker,
        )
    }

    fn serve_request(stream: &mut TcpStream) {
        let mut request = [0u8; 2048];
        let _ = stream.read(&mut request).unwrap();
    }

    fn unique_test_dir(name: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "cortex-cli-voice-{name}-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn recorder_drop_stops_the_callback_before_wiping_shared_samples() {
        let (recorder, samples, stop_requested, callback_stopped, worker) =
            controlled_recorder(false);
        drop(recorder);
        let stopped_before_cleanup = callback_stopped.load(Ordering::SeqCst);
        let wiped_before_cleanup = samples.lock().unwrap().iter().all(|sample| *sample == 0.0);
        stop_test_callback(&stop_requested, &worker);
        assert!(
            stopped_before_cleanup,
            "producer must be joined before wiping"
        );
        assert!(
            wiped_before_cleanup,
            "capture buffer must be zeroized on drop"
        );
    }

    #[test]
    fn recorder_stop_error_still_joins_callback_and_wipes_buffer() {
        let (recorder, samples, _, callback_stopped, _) = controlled_recorder(true);
        assert_eq!(recorder.stop().unwrap_err(), VoiceFailure::Microphone);
        assert!(callback_stopped.load(Ordering::SeqCst));
        assert!(samples.lock().unwrap().iter().all(|sample| *sample == 0.0));
    }

    #[test]
    fn local_http_fixture_downloads_verified_model_and_commits_only_final_file() {
        let body = b"synthetic whisper model".to_vec();
        let digest = format!("{:x}", Sha256::digest(&body));
        let (url, server) = local_response_server(body.clone());
        let dir = unique_test_dir("download-pass");
        let path = dir.join("model.bin");
        download_model_file(&url, &path, &digest, &AtomicBool::new(false)).unwrap();
        server.join().unwrap();
        assert_eq!(fs::read(&path).unwrap(), body);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn local_http_fixture_rejects_wrong_digest_and_cleans_its_exact_partial() {
        let (url, server) = local_response_server(b"synthetic model".to_vec());
        let dir = unique_test_dir("download-bad-digest");
        let path = dir.join("model.bin");
        assert_eq!(
            download_model_file(&url, &path, &"0".repeat(64), &AtomicBool::new(false)),
            Err(VoiceFailure::Model)
        );
        server.join().unwrap();
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn local_http_fixture_cancellation_removes_only_its_partial_model() {
        let body = vec![0x5a; 128 * 1024];
        let digest = format!("{:x}", Sha256::digest(&body));
        let (url, sent, release, server) = slow_local_response_server(body);
        let dir = unique_test_dir("download-cancel");
        let path = dir.join("model.bin");
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let worker_path = path.clone();
        let download = std::thread::spawn(move || {
            download_model_file(&url, &worker_path, &digest, &worker_cancel)
        });
        sent.recv_timeout(Duration::from_secs(2)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut partial_created = false;
        while Instant::now() < deadline {
            partial_created = fs::read_dir(&dir).unwrap().any(|entry| {
                entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".part")
            });
            if partial_created {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        cancel.store(true, Ordering::Relaxed);
        let _ = release.send(());
        assert_eq!(download.join().unwrap(), Err(VoiceFailure::Cancelled));
        server.join().unwrap();
        assert!(
            partial_created,
            "the HTTP fixture must exercise partial cleanup"
        );
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn model_copy_enforces_byte_and_elapsed_time_limits() {
        let mut output = Vec::new();
        assert_eq!(
            copy_model_bytes(
                &mut io::Cursor::new(b"12345"),
                &mut output,
                &AtomicBool::new(false),
                4,
                Duration::from_secs(1),
            ),
            Err(VoiceFailure::Model)
        );
        assert!(output.is_empty());

        struct SlowReader;
        impl Read for SlowReader {
            fn read(&mut self, target: &mut [u8]) -> io::Result<usize> {
                std::thread::sleep(Duration::from_millis(10));
                target[0] = 1;
                Ok(1)
            }
        }
        assert_eq!(
            copy_model_bytes(
                &mut SlowReader,
                &mut Vec::new(),
                &AtomicBool::new(false),
                4,
                Duration::from_millis(1),
            ),
            Err(VoiceFailure::Model)
        );
    }

    #[test]
    fn downmixes_stereo_audio_to_mono() {
        assert_eq!(downmix(&[1.0, -1.0, 0.5, 0.5], 2), vec![0.0, 0.5]);
    }

    #[test]
    fn resamples_mono_to_whisper_rate() {
        let output = resample(&[0.0, 1.0, 0.0, -1.0], 4, 8);
        assert_eq!(output.len(), 8);
        assert!((output[1] - 0.5).abs() < f32::EPSILON);
    }

    #[test]
    fn model_sha256_constants_are_full_length() {
        assert_eq!(SMALL_SHA256.len(), 64);
        assert_eq!(BASE_SHA256.len(), 64);
    }

    /// Manual offline inference check using an 18-second PCM crop of the JFK
    /// Library inaugural recording. The source recording is identified and
    /// marked public domain on the pinned Commons file record
    /// (https://commons.wikimedia.org/wiki/File:JFK_inaugural_address.ogg?oldid=1302604457);
    /// its listed source is the John F. Kennedy Presidential Library & Museum.
    /// The crop is kept outside the repository and is supplied only through
    /// CORTEX_ASR_PCM_F32LE.
    #[test]
    #[ignore = "manual CPU-only real-model gate; requires the pinned local model and public-domain fixture"]
    fn pinned_small_model_transcribes_public_domain_speech_fixture() {
        let fixture = std::env::var_os("CORTEX_ASR_PCM_F32LE")
            .expect("provide the reviewed 16 kHz mono f32le fixture path");
        let bytes = fs::read(fixture).expect("read ASR fixture");
        assert_eq!(
            format!("{:x}", Sha256::digest(&bytes)),
            "3998036b0be0cf9851bd372f3bd5cce22ea448a0832c1644c9ae0ab9365ad56e",
            "fixture bytes differ from the reviewed public-domain crop"
        );
        assert_eq!(bytes.len() % std::mem::size_of::<f32>(), 0);
        let samples: Vec<f32> = bytes
            .chunks_exact(std::mem::size_of::<f32>())
            .map(|chunk| f32::from_le_bytes(chunk.try_into().expect("f32 sample")))
            .collect();
        assert!(samples.iter().all(|sample| sample.is_finite()));

        let model = model_file(SMALL_NAME).expect("resolve the standard voice model cache");
        assert!(
            verify_model(&model, SMALL_SHA256),
            "the pinned model must already be cached; this offline gate will not download it"
        );

        let started = Instant::now();
        let text = transcribe(&samples, &Arc::new(AtomicBool::new(false)))
            .expect("production transcription path should return speech");
        eprintln!(
            "ASR elapsed_ms={} transcript={text}",
            started.elapsed().as_millis()
        );
        assert!(
            text.to_lowercase().contains("vice president johnson"),
            "unexpected transcript: {text}"
        );
    }

    #[test]
    fn streamed_hash_check_accepts_only_the_expected_sha256() {
        let path =
            std::env::temp_dir().join(format!("cortex-cli-model-test-{}", std::process::id()));
        fs::write(&path, b"voice model fixture").unwrap();
        assert!(verify_model(
            &path,
            "183a8f7be21382fc685b55b7a138c9caa8f404d94526a3ee1b92f4459ed60696"
        ));
        assert!(!verify_model(&path, SMALL_SHA256));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn remove_command_deletes_both_models_from_the_requested_cache() {
        let path =
            std::env::temp_dir().join(format!("cortex-cli-voice-test-{}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        for name in [SMALL_NAME, BASE_NAME] {
            fs::write(path.join(name), b"test model").unwrap();
        }
        fs::write(path.join(format!("{SMALL_NAME}.test.part")), b"partial").unwrap();
        remove_model_files(&path).unwrap();
        assert!(!path.join(SMALL_NAME).exists());
        assert!(!path.join(BASE_NAME).exists());
        assert!(!path.join(format!("{SMALL_NAME}.test.part")).exists());
        fs::remove_dir(path).unwrap();
    }
}

#[cfg(test)]
mod recording_level_tests {
    use super::*;
    #[test]
    fn measured_pcm_levels_distinguish_silence_signal_and_invalid_input() {
        assert_eq!(pcm_levels(&[0.0; 20]).unwrap().rms, 0.0);
        let levels = pcm_levels(&[-0.5, 0.5, f32::NAN]).unwrap();
        assert_eq!(levels.peak, 0.5);
        assert_eq!(levels.rms, 0.5);
        assert!(pcm_levels(&[]).is_none());
        assert!(pcm_levels(&[f32::NAN]).is_none());
    }
}

#[cfg(test)]
mod private_cpal_acceptance {
    use super::*;
    struct Stopped;
    impl CaptureProducer for Stopped {
        fn stop(&mut self) -> Result<(), VoiceFailure> {
            Ok(())
        }
    }
    #[test]
    fn meter_keeps_measured_level_during_lock_contention_and_decays_on_new_silence() {
        let samples = Arc::new(Mutex::new(vec![0.5; 1600]));
        let recorder = Recorder {
            last_levels: std::cell::Cell::new(None),
            producer: Box::new(Stopped),
            samples: samples.clone(),
            failed: Arc::new(AtomicBool::new(false)),
            source_rate: 16000,
            channels: 1,
        };
        let first = recorder.levels().unwrap();
        assert_eq!(first.rms, 0.5);
        let mut guard = samples.lock().unwrap();
        assert!(recorder.levels() == Some(first));
        guard.extend(vec![0.0; 1600]);
        drop(guard);
        assert_eq!(recorder.levels().unwrap().rms, 0.0);
        drop(recorder);
        assert!(samples.lock().unwrap().iter().all(|value| *value == 0.0));
    }
    #[test]
    #[ignore = "requires explicitly isolated virtual CPAL source, synthetic playback and approved existing Whisper model"]
    fn live_virtual_cpal_meter_stop_cancel_and_transcription() {
        let ready = std::env::var("CORTEX_VOICE_QA_READY").unwrap();
        let report = std::env::var("CORTEX_VOICE_QA_REPORT").unwrap();
        let recorder = Recorder::start().expect("private CPAL source");
        let observed = recorder.samples.clone();
        fs::write(ready, b"ready").unwrap();
        let start = Instant::now();
        let mut quiet_before = false;
        let mut signal = false;
        let mut quiet_after = false;
        let mut peak = 0.0_f32;
        let mut rms = 0.0_f32;
        while start.elapsed() < Duration::from_secs(7) {
            if let Some(level) = recorder.levels() {
                peak = peak.max(level.peak);
                rms = rms.max(level.rms);
                if !signal && level.rms < 0.003 {
                    quiet_before = true;
                }
                if level.peak > 0.05 && level.rms > 0.01 {
                    signal = true;
                }
                if signal && start.elapsed() > Duration::from_secs(4) && level.rms < 0.003 {
                    quiet_after = true;
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            quiet_before && signal && quiet_after,
            "virtual PCM must show silence, signal and decay"
        );
        fs::write(
            &report,
            b"{\"stage\":\"measured quiet, signal and decay; stopping capture\"}",
        )
        .unwrap();
        drop(recorder);
        fs::write(
            &report,
            b"{\"stage\":\"cancelled capture and zeroized; starting stop fixture\"}",
        )
        .unwrap();
        let count = observed.lock().unwrap().len();
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(observed.lock().unwrap().len(), count);
        assert!(observed.lock().unwrap().iter().all(|value| *value == 0.0));
        let next = Recorder::start().unwrap();
        std::thread::sleep(Duration::from_millis(2500));
        let mut samples = next.stop().unwrap();
        let second_count = samples.len();
        let levels = pcm_levels(&samples);
        eprintln!(
            "ASR fixture sample_count={} peak={} rms={}",
            second_count,
            levels.map_or(0., |x| x.peak),
            levels.map_or(0., |x| x.rms)
        );
        fs::write(
            &report,
            b"{\"stage\":\"stopped to PCM; submitting existing local Whisper\"}",
        )
        .unwrap();
        let result = transcribe_in_process(
            &samples,
            Path::new(&std::env::var("CORTEX_VOICE_QA_MODEL").unwrap()),
            &Arc::new(AtomicBool::new(false)),
            Path::new(&std::env::var("CORTEX_VOICE_QA_BINARY").unwrap()),
        );
        let transcription = match result {
            Ok(text) => {
                assert!(!text.trim().is_empty());
                text
            }
            Err(error) => panic!("transcription failed: {error}"),
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let timed = cancel.clone();
        let timer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(1));
            timed.store(true, Ordering::Relaxed);
        });
        let cancel_started = Instant::now();
        let cancelled = transcribe_in_process(
            &samples,
            Path::new(&std::env::var("CORTEX_VOICE_QA_MODEL").unwrap()),
            &cancel,
            Path::new(&std::env::var("CORTEX_VOICE_QA_BINARY").unwrap()),
        );
        timer.join().unwrap();
        assert_eq!(cancelled, Err(VoiceFailure::Cancelled));
        assert!(
            cancel_started.elapsed() < Duration::from_secs(2),
            "cancellation must finish promptly"
        );
        clear_audio_samples(&mut samples);
        fs::write(report,serde_json::to_vec_pretty(&serde_json::json!({"capture":"ordinary CPAL with isolated virtual source; synthetic speech only","quiet_before":quiet_before,"real_pcm_signal_detected":signal,"quiet_after":quiet_after,"peak":peak,"rms":rms,"cancel_stopped_capture_and_zeroized":true,"stop_produced_16khz_samples":second_count,"actual_whisper_submission":"completed_nonblank","transcribed_synthetic_text":transcription,"same_pcm_timed_cancellation":true,"cancel_total_ms_including_one_second_trigger":cancel_started.elapsed().as_millis(),"owned_asr_process_reaped":true,"raw_audio_logged":false,"native_mac_hardware_tested":false})).unwrap()).unwrap();
    }
}

#[cfg(test)]
mod process_boundary_tests {
    use super::*;
    #[test]
    fn binary_pcm_protocol_rejects_closed_truncated_nonfinite_and_oversized_input() {
        for input in [
            vec![],
            b"wrong input".to_vec(),
            [
                PCM_MAGIC.as_slice(),
                &((MAX_ASR_SAMPLES + 1) as u64).to_le_bytes(),
            ]
            .concat(),
            [
                PCM_MAGIC.as_slice(),
                &1u64.to_le_bytes(),
                &f32::NAN.to_le_bytes(),
            ]
            .concat(),
        ] {
            assert!(read_worker_pcm(&mut input.as_slice()).is_err());
        }
        let frame = [
            PCM_MAGIC.as_slice(),
            &2u64.to_le_bytes(),
            &0.1f32.to_le_bytes(),
            &(-0.2f32).to_le_bytes(),
        ]
        .concat();
        assert_eq!(
            read_worker_pcm(&mut frame.as_slice()).unwrap().as_slice(),
            &[0.1, -0.2]
        );
    }
    #[test]
    fn failed_spawn_and_cancelled_pipe_write_do_not_leave_a_worker_or_partial_text() {
        use std::os::unix::fs::PermissionsExt;
        let cancel = Arc::new(AtomicBool::new(false));
        let model = Path::new(SMALL_NAME);
        assert_eq!(
            transcribe_in_process(
                &[0.1; 160],
                model,
                &cancel,
                Path::new("/nonexistent/cortex-asr-worker")
            ),
            Err(VoiceFailure::Transcription)
        );
        let root = std::env::temp_dir().join(format!(
            "cortex-asr-process-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        let worker = root.join("worker");
        let pid_path = root.join("worker.pid");
        fs::write(
            &worker,
            "#!/bin/sh\nprintf '%s' \"$$\" > \"$0.pid\"\nexec sleep 10\n",
        )
        .unwrap();
        fs::set_permissions(&worker, fs::Permissions::from_mode(0o700)).unwrap();
        let trigger = cancel.clone();
        let timer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            trigger.store(true, Ordering::Relaxed);
        });
        let started = Instant::now();
        assert_eq!(
            transcribe_in_process(&vec![0.1; 16000 * 5], model, &cancel, &worker),
            Err(VoiceFailure::Cancelled)
        );
        timer.join().unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
        let pid = fs::read_to_string(&pid_path)
            .unwrap()
            .parse::<i32>()
            .unwrap();
        assert_eq!(
            nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None),
            Err(nix::errno::Errno::ESRCH)
        );
        cancel.store(false, Ordering::Relaxed);
        for script in [
            "#!/bin/sh\nexec 0<&-\nprintf '%s' '{\"schema_version\":1,\"status\":\"done\",\"text\":\"partial text must not be delivered\"}'\n",
            "#!/bin/sh\nexec 1>&-\nexit 0\n",
        ] {
            fs::write(&worker, script).unwrap();
            assert_eq!(
                transcribe_in_process(&vec![0.1; 16000 * 5], model, &cancel, &worker),
                Err(VoiceFailure::Transcription)
            );
        }
        fs::remove_dir_all(root).unwrap();
    }
}
