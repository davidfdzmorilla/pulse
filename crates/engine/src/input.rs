//! Audio input capture for recording.
//!
//! The input callback pushes samples into a lock-free ring and, once per
//! callback, a [`Marker`] with the transport position at that moment, so the
//! UI can line recorded audio up with the beat it was played on.

use crate::engine::SharedState;
use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample, StreamConfig};
use rtrb::{Consumer, Producer, RingBuffer};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

/// Seconds of audio the ring can hold if the UI stalls.
const RING_SECONDS: usize = 30;

/// Transport position when the input frame `frame` was captured.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Marker {
    pub frame: u64,
    pub beat: f64,
    pub playing: bool,
}

/// Input that did not fit in the ring (nobody was taking it): `frames` from
/// input frame `frame` on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Gap {
    pub frame: u64,
    pub frames: u64,
}

/// Gaps that can wait to be told.
const GAPS: usize = 256;

/// Keeps the input stream open; capture stops when this is dropped.
pub struct AudioInput {
    _stream: cpal::Stream,
}

pub struct InputHandle {
    pub samples: Consumer<f32>,
    /// The same input for the engine to play back as it comes (monitoring); taken once.
    pub monitor: Option<MonitorInput>,
    /// The same input mixed to one channel, for playing with the voice; taken once.
    pub voice: Option<VoiceInput>,
    pub markers: Consumer<Marker>,
    /// What was lost of `samples`, each told before the input that follows it.
    pub gaps: Consumer<Gap>,
    pub channels: usize,
    pub sample_rate: f32,
    pub device_name: String,
    peak: Arc<AtomicU32>,
    /// Seconds from the sound reaching the input to its callback (f64 bits).
    latency: Arc<AtomicU64>,
}

impl InputHandle {
    /// Input peak since the last call.
    pub fn take_peak(&self) -> f32 {
        f32::from_bits(self.peak.swap(0, Ordering::Relaxed))
    }

    /// Seconds between a sound reaching the input and Pulse getting it.
    pub fn latency(&self) -> f64 {
        f64::from_bits(self.latency.load(Ordering::Relaxed))
    }
}

pub fn start_input(state: Arc<SharedState>) -> Result<(AudioInput, InputHandle), String> {
    start_input_with(state, &crate::audio::AudioSettings::default())
}

/// Opens the input the settings choose (at their sample rate if it supports it).
pub fn start_input_with(state: Arc<SharedState>, settings: &crate::audio::AudioSettings) -> Result<(AudioInput, InputHandle), String> {
    let device = crate::audio::find_device(settings.input.as_deref(), false).ok_or("No hay ningún dispositivo de entrada de audio")?;
    let device_name = device.description().map(|d| d.name().to_string()).unwrap_or_else(|_| "entrada".into());
    let (format, config) = crate::audio::stream_config(&device, &crate::audio::AudioSettings { buffer: None, ..settings.clone() }, false)?;
    let channels = config.channels as usize;
    let sample_rate = config.sample_rate as f32;

    let (sample_tx, samples) = RingBuffer::new(RING_SECONDS * sample_rate as usize * channels);
    let (marker_tx, markers) = RingBuffer::new(RING_SECONDS * 1000);
    let (gaps_tx, gaps) = RingBuffer::new(GAPS);
    let peak = Arc::new(AtomicU32::new(0));
    let latency = Arc::new(AtomicU64::new(0));
    // A second of input is plenty: the engine keeps only a block or two of it.
    let (monitor_tx, monitor_rx) = RingBuffer::new(sample_rate as usize * channels);
    let (voice_tx, voice_rx) = RingBuffer::new(sample_rate as usize);
    let capture = Capture {
        samples: sample_tx,
        monitor: monitor_tx,
        voice: voice_tx,
        markers: marker_tx,
        gaps: gaps_tx,
        lost: None,
        state,
        peak: peak.clone(),
        latency: latency.clone(),
        channels,
        frame: 0,
    };
    let stream = match format {
        SampleFormat::F32 => build::<f32>(&device, config, capture),
        SampleFormat::I16 => build::<i16>(&device, config, capture),
        SampleFormat::I32 => build::<i32>(&device, config, capture),
        SampleFormat::U16 => build::<u16>(&device, config, capture),
        other => return Err(format!("Formato de entrada no compatible: {other}")),
    }?;
    stream.play().map_err(|e| format!("No se puede abrir la entrada: {e}"))?;
    Ok((
        AudioInput { _stream: stream },
        InputHandle {
            samples,
            monitor: Some(MonitorInput::new(monitor_rx, channels, sample_rate)),
            voice: Some(VoiceInput { samples: voice_rx, sample_rate }),
            markers,
            gaps,
            channels,
            sample_rate,
            device_name,
            peak,
            latency,
        },
    ))
}

/// The channels of the audio input a track listens to and records: a pair, or
/// one (heard and recorded in the middle).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct InputChannels {
    /// The first one, from 0.
    pub first: u8,
    pub stereo: bool,
}

impl Default for InputChannels {
    /// The input's first two, as left and right.
    fn default() -> Self {
        Self { first: 0, stereo: true }
    }
}

impl InputChannels {
    /// Where left and right come from in an input of `channels` (one it
    /// doesn't have: its last).
    pub fn pair(self, channels: usize) -> (usize, usize) {
        let last = channels.max(1) - 1;
        let left = (self.first as usize).min(last);
        (left, if self.stereo { (left + 1).min(last) } else { left })
    }

    /// «1+2», «3».
    pub fn label(self) -> String {
        if self.stereo { format!("{}+{}", self.first as usize + 1, self.first as usize + 2) } else { (self.first as usize + 1).to_string() }
    }

    /// What an input of `channels` offers: its pairs, then each on its own.
    pub fn choices(channels: usize) -> Vec<InputChannels> {
        let channels = channels.clamp(1, 64);
        let pairs = (0..channels / 2).map(|k| InputChannels { first: (2 * k) as u8, stereo: true });
        pairs.chain((0..channels).map(|k| InputChannels { first: k as u8, stereo: false })).collect()
    }
}

/// Live input for monitoring: interleaved samples as the input callback delivers them.
pub struct MonitorInput {
    pub(crate) samples: Consumer<f32>,
    pub(crate) channels: usize,
    pub sample_rate: f32,
    /// Input frames taken from the ring (interleaved), not yet played
    /// (resampling reads between them); allocated here, off the audio thread.
    pub(crate) pending: Vec<f32>,
    /// Where the next output frame reads, in frames of `pending`.
    pub(crate) position: f64,
}

impl MonitorInput {
    pub(crate) fn new(samples: Consumer<f32>, channels: usize, sample_rate: f32) -> Self {
        Self { samples, channels, sample_rate, pending: Vec::with_capacity(8192 * channels.max(1)), position: 0.0 }
    }
}

/// The input as one channel, as it comes, for following a voice: a second
/// of it waits for whoever reads it (more is dropped).
pub struct VoiceInput {
    samples: Consumer<f32>,
    pub sample_rate: f32,
}

impl VoiceInput {
    /// Appends what came in since the last call to `out`.
    pub fn take_into(&mut self, out: &mut Vec<f32>) {
        let available = self.samples.slots();
        if let Ok(chunk) = self.samples.read_chunk(available) {
            let (a, b) = chunk.as_slices();
            out.extend_from_slice(a);
            out.extend_from_slice(b);
            chunk.commit_all();
        }
    }

    /// Drops what is waiting (from before it was listened to).
    pub fn skip(&mut self) {
        let available = self.samples.slots();
        if let Ok(chunk) = self.samples.read_chunk(available) {
            chunk.commit_all();
        }
    }

    /// Whether the input it came from is closed (nothing more will come).
    pub fn closed(&self) -> bool {
        self.samples.is_abandoned()
    }
}

/// An input with no device: whoever holds the producers feeds it samples and
/// markers by hand (tests).
pub fn detached_input(sample_rate: f32, channels: usize) -> (Producer<f32>, Producer<Marker>, InputHandle) {
    let (samples, markers, _, handle) = detached_input_with_voice(sample_rate, channels);
    (samples, markers, handle)
}

/// [`detached_input`], also with the producer of its voice input (one channel).
pub fn detached_input_with_voice(sample_rate: f32, channels: usize) -> (Producer<f32>, Producer<Marker>, Producer<f32>, InputHandle) {
    let (samples_tx, samples) = RingBuffer::new(RING_SECONDS * sample_rate as usize * channels);
    let (markers_tx, markers) = RingBuffer::new(RING_SECONDS * 1000);
    let (_, monitor) = RingBuffer::new(1);
    let (voice_tx, voice) = RingBuffer::new(RING_SECONDS * sample_rate as usize);
    let (_, gaps) = RingBuffer::new(1);
    let handle = InputHandle {
        samples,
        gaps,
        monitor: Some(MonitorInput::new(monitor, channels, sample_rate)),
        voice: Some(VoiceInput { samples: voice, sample_rate }),
        markers,
        channels,
        sample_rate,
        device_name: "Sin dispositivo".into(),
        peak: Arc::default(),
        latency: Arc::default(),
    };
    (samples_tx, markers_tx, voice_tx, handle)
}

/// An input with no device that goes through what a device's callback does:
/// each [`FedInput::push`] is a callback with that block (tests).
pub struct FedInput {
    capture: Capture,
}

impl FedInput {
    pub fn push(&mut self, block: &[f32]) {
        self.capture.push(block, 0.0);
    }
}

/// [`FedInput`] over `state`'s transport, holding `seconds` of input.
pub fn fed_input(state: Arc<SharedState>, sample_rate: f32, channels: usize, seconds: usize) -> (FedInput, InputHandle) {
    let (samples_tx, samples) = RingBuffer::new(seconds * sample_rate as usize * channels);
    let (markers_tx, markers) = RingBuffer::new(seconds * 1000);
    let (monitor_tx, monitor) = RingBuffer::new(1);
    let (voice_tx, voice) = RingBuffer::new(1);
    let (gaps_tx, gaps) = RingBuffer::new(GAPS);
    let peak = Arc::new(AtomicU32::new(0));
    let latency = Arc::new(AtomicU64::new(0));
    let capture = Capture { samples: samples_tx, monitor: monitor_tx, voice: voice_tx, markers: markers_tx, gaps: gaps_tx, lost: None, state, peak: peak.clone(), latency: latency.clone(), channels, frame: 0 };
    let handle = InputHandle {
        samples,
        monitor: Some(MonitorInput::new(monitor, channels, sample_rate)),
        voice: Some(VoiceInput { samples: voice, sample_rate }),
        markers,
        gaps,
        channels,
        sample_rate,
        device_name: "Sin dispositivo".into(),
        peak,
        latency,
    };
    (FedInput { capture }, handle)
}

struct Capture {
    samples: Producer<f32>,
    monitor: Producer<f32>,
    voice: Producer<f32>,
    markers: Producer<Marker>,
    gaps: Producer<Gap>,
    /// Input dropped since the last block that fit, not told yet.
    lost: Option<Gap>,
    state: Arc<SharedState>,
    peak: Arc<AtomicU32>,
    latency: Arc<AtomicU64>,
    channels: usize,
    frame: u64,
}

impl Capture {
    fn push<T>(&mut self, data: &[T], latency: f64)
    where
        T: SizedSample,
        f32: FromSample<T>,
    {
        let marker = Marker {
            frame: self.frame,
            beat: self.state.position(),
            playing: self.state.playing.load(Ordering::Relaxed),
        };
        let _ = self.markers.push(marker);
        let mut peak = 0f32;
        let channels = self.channels.max(1);
        // A block goes in whole or not at all (a full ring means the UI
        // stalled for RING_SECONDS), and what was dropped is told before the
        // input that follows it: it stays on its frames.
        let mut keep = self.samples.slots() >= data.len();
        if let (true, Some(gap)) = (keep, self.lost) {
            match self.gaps.push(gap) {
                Ok(()) => self.lost = None,
                Err(_) => keep = false,
            }
        }
        if !keep {
            let gap = self.lost.get_or_insert(Gap { frame: self.frame, frames: 0 });
            gap.frames += (data.len() / channels) as u64;
        }
        let (mut mixed, mut in_frame) = (0f32, 0);
        for &sample in data {
            let value = <f32 as FromSample<T>>::from_sample_(sample);
            peak = peak.max(value.abs());
            if keep {
                let _ = self.samples.push(value);
            }
            // Full when nothing monitors (the engine drains it otherwise).
            let _ = self.monitor.push(value);
            mixed += value;
            in_frame += 1;
            if in_frame == channels {
                // Full when the voice isn't followed.
                let _ = self.voice.push(mixed / channels as f32);
                (mixed, in_frame) = (0.0, 0);
            }
        }
        self.peak.fetch_max(peak.to_bits(), Ordering::Relaxed);
        self.latency.store(latency.to_bits(), Ordering::Relaxed);
        self.frame += (data.len() / self.channels.max(1)) as u64;
    }
}

fn build<T>(device: &cpal::Device, config: StreamConfig, mut capture: Capture) -> Result<cpal::Stream, String>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    device
        .build_input_stream(
            config,
            move |data: &[T], info: &cpal::InputCallbackInfo| {
                let time = info.timestamp();
                capture.push(data, time.callback.duration_since(time.capture).as_secs_f64())
            },
            |err| eprintln!("audio input error: {err}"),
            None,
        )
        .map_err(|e| format!("No se puede abrir la entrada: {e}"))
}
