//! The audio-thread side: transport, clip launching, arrangement playback,
//! device chains and mixing.
//!
//! The UI talks to the engine only through a lock-free command queue, and reads
//! back transport and clip state through atomics in [`SharedState`]. Nothing in
//! [`Engine::process`] allocates or locks; anything the engine replaces is
//! handed back to the UI thread as [`Garbage`] to be freed there.

use crate::effects::{EffectProcessor, ProcessContext, SWITCH_FADE};
use crate::model::{db_to_gain, AudioClip, AutomationLane, Fades, Device, Effect, Groove, InstrumentKind, MidiClip, MidiControl, Param, PluginId, WarpMode, MIDI_CONTROLS};
use crate::plugin::PluginProcessor;
use crate::sample::Sample;
use crate::instruments::{AcidBass, DrumMachine, FmSynth, SuperSaw};
use crate::keys::Keys;
use crate::kick::KickSynth;
use crate::sampler::{DrumRack, Sampler};
use crate::modsynth::ModSynth;
use crate::wavesynth::WaveSynth;
use crate::wavetable::Wavetable;
use crate::input::MonitorInput;
use crate::synth::{Click, PolySynth, HELD};
use rtrb::{Consumer, Producer};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

pub const MAX_TRACKS: usize = 64;
/// Scenes (rows of clip slots) in the Session. Projects saved with fewer
/// (8, before) open with the rest empty.
pub const NUM_SCENES: usize = 16;
/// The most return tracks a project can have (as in Live); the ones it
/// doesn't have stay silent.
pub const MAX_RETURNS: usize = 12;
/// Devices per chain; insertions beyond this are rejected so the chain never reallocates.
pub const MAX_CHAIN: usize = 16;
pub(crate) const MAX_BLOCK: usize = 1024;
/// Blocks are cut at every multiple of this many frames counted from the
/// engine's start: automation, instruments' control rates and every other
/// once-a-block thing happen at the same frames whatever size the audio device
/// (or an export) asks for, so what is exported is what is heard.
pub(crate) const SUB_BLOCK: u64 = 64;
pub(crate) const MAX_EVENTS: usize = 512;

/// `TrackStatus::queued` value meaning "stop at the next quantization boundary".
pub const QUEUED_STOP: i32 = -2;
/// Treats subnormal floats as zero on this thread (the audio callback's). The
/// tails of reverbs and filters decay into them, and on x86 every operation on
/// one is many times slower (ARM handles them at full speed).
#[inline]
pub(crate) fn flush_denormals() {
    #[cfg(target_arch = "x86_64")]
    unsafe {
        // MXCSR: flush to zero (bit 15) and denormals are zero (bit 6).
        let mut csr: u32 = 0;
        std::arch::asm!("stmxcsr [{}]", in(reg) &mut csr, options(nostack));
        if csr & 0x8040 != 0x8040 {
            csr |= 0x8040;
            std::arch::asm!("ldmxcsr [{}]", in(reg) &csr, options(nostack));
        }
    }
}

/// Parameters a clip's envelopes can hold at once on one track.
const MAX_HELD: usize = 16;

pub const NONE: i32 = -1;

/// A mixer channel: a track, a return track or the master.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Target {
    Track(usize),
    Return(usize),
    Master,
}

/// A device ready to run on the audio thread. Build it with [`ChainSlot::new`]
/// on the UI thread, since that allocates.
pub struct ChainSlot {
    processor: Box<EffectProcessor>,
    enabled: bool,
    /// How much of the effect is heard, 0 to 1: switching it on or off
    /// cross-fades over `SWITCH_FADE` seconds instead of jumping.
    wet: f32,
}


impl ChainSlot {
    pub fn new(device: &Device, sample_rate: f32) -> Self {
        Self {
            processor: Box::new(EffectProcessor::new(&device.effect, sample_rate)),
            enabled: device.enabled,
            wet: if device.enabled { 1.0 } else { 0.0 },
        }
    }

    /// A plugin effect, loaded with [`crate::plugin::instantiate`].
    pub fn plugin(device: &Device, plugin: PluginProcessor) -> Self {
        let id = match device.effect {
            Effect::Plugin(id) => id,
            _ => PluginId(0),
        };
        Self { processor: Box::new(EffectProcessor::Plugin(id, Some(Box::new(plugin)))), enabled: device.enabled, wet: if device.enabled { 1.0 } else { 0.0 } }
    }
}

/// Builds a ready-to-run chain from device descriptions (allocates; UI thread only).
pub fn build_chain(devices: &[Device], sample_rate: f32) -> Box<Vec<ChainSlot>> {
    let mut chain = Vec::with_capacity(MAX_CHAIN);
    chain.extend(devices.iter().take(MAX_CHAIN).map(|d| ChainSlot::new(d, sample_rate)));
    Box::new(chain)
}

/// A clip ready to play: MIDI notes, or an audio clip with its decoded file.
pub enum PlayClip {
    Midi(MidiClip),
    Audio(AudioClip, Arc<Sample>),
}

impl PlayClip {
    pub fn length(&self) -> f64 {
        match self {
            PlayClip::Midi(c) => c.length,
            PlayClip::Audio(c, _) => c.length,
        }
    }

    /// The clip's automation, in clip time (none while it is switched off).
    pub fn envelopes(&self) -> &[AutomationLane] {
        match self {
            PlayClip::Midi(c) if !c.muted => &c.envelopes,
            PlayClip::Audio(c, _) if !c.muted => &c.envelopes,
            _ => &[],
        }
    }
}

/// An arrangement clip ready to play; its content loops over `length` beats.
pub struct PlacedClip {
    pub start: f64,
    pub length: f64,
    pub clip: PlayClip,
    /// Audio clips that another one starts right where they end (before) or
    /// begins right where they start (after) cross-fade with it there, playing on
    /// into each other's side, instead of each fading to silence at the cut.
    pub joined: (bool, bool),
}

impl PlacedClip {
    pub fn new(start: f64, length: f64, clip: PlayClip) -> Self {
        Self { start, length, clip, joined: (false, false) }
    }

    fn end(&self) -> f64 {
        self.start + self.length
    }

    /// An audio clip that plays its content once (not looping), which can go on
    /// past its edges into the file.
    fn plays_once(&self) -> bool {
        matches!(&self.clip, PlayClip::Audio(c, _) if self.length <= c.length + 1e-9)
    }
}

/// Marks the audio clips of an arrangement that butt onto another one (pieces of
/// a split clip, or of takes), so they cross-fade there.
pub fn link_neighbours(clips: &mut [PlacedClip]) {
    for i in 0..clips.len() {
        let joined = if clips[i].plays_once() {
            let touches = |at: f64, edge: fn(&PlacedClip) -> f64| (0..clips.len()).any(|j| j != i && clips[j].plays_once() && (edge(&clips[j]) - at).abs() < 1e-6);
            (touches(clips[i].start, PlacedClip::end), touches(clips[i].end(), |c| c.start))
        } else {
            (false, false)
        };
        clips[i].joined = joined;
    }
}

/// A note played live (MIDI keyboard or computer keyboard). Velocity 0 is a note-off.
/// With a `controller`, it is a controller move instead: `velocity` holds its value.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LiveNote {
    pub pitch: u8,
    pub velocity: f32,
    pub controller: Option<Controller>,
}

impl LiveNote {
    pub fn note(pitch: u8, velocity: f32) -> Self {
        Self { pitch, velocity, controller: None }
    }

    /// A controller move; `pitch` is the key for polyphonic pressure.
    pub fn control(controller: Controller, pitch: u8, value: f32) -> Self {
        Self { pitch, velocity: value, controller: Some(controller) }
    }
}

/// MIDI controllers that instruments can follow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Controller {
    /// A continuous controller, 0..1.
    Cc(u8),
    /// -1..1.
    PitchBend,
    /// Channel pressure, 0..1.
    Pressure,
    /// Polyphonic pressure on one key, 0..1.
    PolyPressure,
}

impl From<MidiControl> for Controller {
    fn from(control: MidiControl) -> Self {
        match control {
            MidiControl::PitchBend => Controller::PitchBend,
            MidiControl::Pressure => Controller::Pressure,
            MidiControl::Cc(n) => Controller::Cc(n & 127),
        }
    }
}

impl Controller {
    /// The clip lane it records into, if it can be one (see [`MidiControl::recordable`]).
    pub fn lane(self) -> Option<MidiControl> {
        let control = match self {
            Controller::PitchBend => MidiControl::PitchBend,
            Controller::Pressure => MidiControl::Pressure,
            Controller::Cc(n) => MidiControl::Cc(n & 127),
            Controller::PolyPressure => return None,
        };
        control.recordable().then_some(control)
    }
}

/// A controller moved live while recording, in transport beats. Sent to the UI
/// as it comes, for the take's lanes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RecordedControl {
    pub track: usize,
    pub control: MidiControl,
    pub value: f32,
    pub beat: f64,
}

/// A note captured while recording, in transport beats. Sent to the UI on note-off.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RecordedNote {
    pub track: usize,
    pub pitch: u8,
    pub velocity: f32,
    pub start: f64,
    pub length: f64,
}

/// Level of the browser's preview (-6 dB).
const PREVIEW_GAIN: f32 = 0.5;

/// Things the audio thread no longer needs; the UI thread drops them.
/// The fields are only held so they are freed off the audio thread.
#[allow(dead_code)]
/// Room for commands waiting for the audio thread.
pub const COMMAND_QUEUE: usize = 4096;
/// Room for what the audio thread hands back: everything a full command queue
/// replaces, several times over.
pub const GARBAGE_QUEUE: usize = 4 * COMMAND_QUEUE;
/// The most one command hands back.
const GARBAGE_PER_COMMAND: usize = 2;

pub enum Garbage {
    Clip(Box<PlayClip>),
    Device(ChainSlot),
    Chain(Box<Vec<ChainSlot>>),
    Arrangement(Box<Vec<PlacedClip>>),
    Automation(Box<Vec<AutomationLane>>),
    Samples(Box<Vec<Arc<Sample>>>),
    /// One file (the browser's preview): no box to allocate on the audio thread.
    Sample(Arc<Sample>),
    Wavetables(Box<Vec<Arc<Wavetable>>>),
    Instrument(Box<PreparedInstrument>),
    Monitor(Box<MonitorInput>),
    /// A Convolution Reverb's response it no longer plays.
    Kernel(Arc<crate::convolution::ConvKernel>),
    /// The count-in's voice it no longer speaks with.
    Count(Arc<crate::count::SpokenCount>),
}

/// An instrument built off the audio thread, ready to replace a track's one.
pub struct PreparedInstrument {
    kind: InstrumentKind,
    built: Option<Instrument>,
}

pub enum Command {
    Play,
    Stop,
    /// Moves the playhead and the start marker that Stop returns to.
    SetPosition(f64),
    SetTempo(f64),
    SetMetronome(bool),
    /// Launch quantization in beats; 0 launches immediately.
    SetQuantize(f64),
    /// The song's time signatures.
    SetMeter(crate::meter::Meter),
    SetLoop {
        enabled: bool,
        start: f64,
        end: f64,
    },
    SetClip {
        track: usize,
        slot: usize,
        clip: Option<Box<PlayClip>>,
    },
    LaunchClip {
        track: usize,
        slot: usize,
    },
    StopTrack(usize),
    /// Puts the tracks in a new order: track `i` becomes the one that was at
    /// `order[i]`. Everything moves with them (clips playing, instruments, plugins).
    ReorderTracks([usize; MAX_TRACKS]),
    /// Which group track each track plays into (None: the master). A group
    /// mixes its tracks through its own chain and fader, like a bus.
    SetGroups([Option<u8>; MAX_TRACKS]),
    /// Each track's id (what sidechains name their source by; 0 for none).
    SetTrackIds([u32; MAX_TRACKS]),
    /// Each track also plays the sound of the track with that id (0: none),
    /// after that one's effects and before its fader, quiet when that one is
    /// muted: a rumble that follows its kick.
    SetAudioFrom([u32; MAX_TRACKS]),
    /// Which of its drum machine's sounds (a bit each, in `DRUM_VOICES` order)
    /// each track takes from the track it plays the sound of (0: its whole
    /// sound, see [`Command::SetAudioFrom`]). Those it takes go straight from
    /// the drum machine, before that track's effects, and that track no
    /// longer plays them: a sound on a track of its own. From a plugin
    /// instrument, the bits are its outputs (bit 1: the first after the main
    /// one), in stereo: a drum plugin's kick out on a track of its own.
    SetSoundsFrom([u16; MAX_TRACKS]),
    /// The track (by id; 0: none) the sidechain input of plugin `id` hears,
    /// wherever that plugin is (an effect with a sidechain bus).
    SetPluginSidechain { id: PluginId, source: u32 },
    /// A MIDI track's MIDI effects, in order (keys already filled in).
    SetMidiEffects { track: usize, devices: [Option<crate::model::MidiDevice>; crate::model::MAX_MIDI_EFFECTS] },
    LaunchScene(usize),
    StopAllClips,
    /// What a session clip does after playing a while (see [`crate::follow`]).
    SetFollow {
        track: usize,
        slot: usize,
        follow: crate::follow::Follow,
    },
    /// All of a track's follow actions at once (a project's sync).
    SetFollows {
        track: usize,
        follow: [crate::follow::Follow; NUM_SCENES],
    },
    /// What a scene does after playing a while: launches another scene.
    SetSceneFollow {
        scene: usize,
        follow: crate::follow::Follow,
    },
    /// Every scene's at once.
    SetSceneFollows([crate::follow::Follow; NUM_SCENES]),
    /// Returns every track from session clips to its arrangement.
    BackToArrangement,
    SetArrangement {
        track: usize,
        clips: Box<Vec<PlacedClip>>,
    },
    /// Use [`Command::set_instrument`]: it builds the instrument on the calling thread.
    SetInstrument {
        track: usize,
        instrument: Box<PreparedInstrument>,
    },
    /// The wavetables of a track's wavetable synth, by oscillator.
    SetWavetables {
        track: usize,
        tables: Box<Vec<Arc<Wavetable>>>,
    },
    /// The samples a track's sampler or drum rack plays, by slot (pad).
    SetSamples {
        track: usize,
        samples: Box<Vec<Arc<Sample>>>,
    },
    SetGain {
        target: Target,
        gain: f32,
    },
    SetPan {
        target: Target,
        pan: f32,
    },
    SetMute {
        target: Target,
        mute: bool,
    },
    SetSolo {
        track: usize,
        solo: bool,
    },
    SetSend {
        track: usize,
        send: usize,
        amount: f32,
    },
    /// All of a track's sends at once (a project's sync: one command, not one per return).
    SetSends {
        track: usize,
        sends: [f32; MAX_RETURNS],
    },
    InsertDevice {
        target: Target,
        index: usize,
        slot: ChainSlot,
    },
    RemoveDevice {
        target: Target,
        index: usize,
    },
    UpdateDevice {
        target: Target,
        index: usize,
        device: Device,
    },
    /// Replaces a whole chain; build it with [`build_chain`].
    ReplaceChain {
        target: Target,
        chain: Box<Vec<ChainSlot>>,
    },
    /// Replaces a channel's active automation lanes (the UI leaves out overridden ones).
    SetAutomation {
        target: Target,
        lanes: Box<Vec<AutomationLane>>,
    },
    /// Delays notes on the off-beats of `grid` beats (0.5 = eighths, 0.25 = sixteenths).
    SetSwing {
        amount: f32,
        grid: f64,
    },
    /// The project's scale: its pitch classes as bits (C first), 0 for none.
    /// The Tuners set to the project's scale tune to it.
    SetScale(u16),
    /// Whether the master output is clipped to ±1 (on for speakers; off when
    /// rendering to a file so peaks can be measured and normalized).
    SetOutputLimit(bool),
    /// Whether tracks wait for the slowest (see [`Engine::compensate`]): on
    /// unless turned off, to play live through an effect that comes out late
    /// without the rest waiting for it.
    SetCompensation(bool),
    /// Arming routes live notes to a track and makes it record.
    SetArm {
        track: usize,
        armed: bool,
    },
    /// Track that plays live notes when no track is armed (the selected one).
    SetInputTrack(Option<usize>),
    /// The audio input monitored tracks play (none: silence).
    SetMonitorInput(Option<Box<MonitorInput>>),
    /// Whether an audio track plays the audio input instead of its clips,
    /// and the channels of it that it plays.
    SetMonitor {
        track: usize,
        on: bool,
        input: crate::input::InputChannels,
    },
    /// Starts recording a new clip into an empty slot at the next quantization boundary.
    RecordClip {
        track: usize,
        slot: usize,
    },
    /// Ends a session recording; the slot keeps looping once the UI sends its clip.
    StopRecording(usize),
    /// Records armed tracks onto the arrangement while the transport runs.
    SetArrangementRecord(bool),
    /// Bars the metronome counts before a recording starts the transport (0: none),
    /// in the time signature where the song starts.
    SetCountIn(f64),
    /// The voice that says each beat's number during the count-in, on top of
    /// its clicks (none: only the clicks).
    SetSpokenCount(Option<Arc<crate::count::SpokenCount>>),
    /// Plays an audio file once over the output (the browser's preview), or stops
    /// the one playing.
    PreviewSample(Option<Arc<Sample>>),
    /// Plays an audio clip over the output, looping, at the project's tempo (the
    /// browser's preview of a loop): in time with the song while it plays, from
    /// its start while stopped. Stops any other preview; `None` stops it.
    PreviewClip(Option<Box<PlayClip>>),
    /// Audition a note on a track, e.g. while editing in the piano roll.
    PreviewNote {
        track: usize,
        pitch: u8,
        velocity: f32,
    },
}

/// A float published through an atomic.
#[derive(Default)]
struct AtomicF64(AtomicU64);

impl AtomicF64 {
    fn load(&self) -> f64 {
        f64::from_bits(self.0.load(Ordering::Relaxed))
    }

    fn store(&self, value: f64) {
        self.0.store(value.to_bits(), Ordering::Relaxed);
    }
}

/// Peak level since the UI last read it (f32 bits; non-negative floats order like u32).
#[derive(Default)]
pub struct Peak(AtomicU32);

impl Peak {
    fn publish(&self, peak: f32) {
        self.0.fetch_max(peak.to_bits(), Ordering::Relaxed);
    }

    pub fn take(&self) -> f32 {
        f32::from_bits(self.0.swap(0, Ordering::Relaxed))
    }
}

pub struct TrackStatus {
    pub playing: AtomicI32,
    pub queued: AtomicI32,
    /// Whether `queued` is a recording waiting to start rather than a launch.
    pub queued_record: AtomicBool,
    /// Slot being recorded into, or [`NONE`].
    pub recording: AtomicI32,
    record_start: AtomicF64,
    pub follows_arrangement: AtomicBool,
    clip_position: AtomicF64,
    launch_beat: AtomicF64,
    switch_beat: AtomicF64,
    pub peak: Peak,
}

impl TrackStatus {
    /// Playhead inside the playing session clip, in beats.
    pub fn clip_position(&self) -> f64 {
        self.clip_position.load()
    }

    /// Transport beat where the current session recording started.
    pub fn record_start(&self) -> f64 {
        self.record_start.load()
    }

    /// Transport beat where the playing session clip's beat 0 falls (it loops
    /// from there).
    pub fn launch_beat(&self) -> f64 {
        self.launch_beat.load()
    }

    /// Transport beat where the session clip last changed (launched or stopped).
    pub fn switch_beat(&self) -> f64 {
        self.switch_beat.load()
    }
}

/// Samples the analyzer keeps a channel: the last ones it heard (enough for
/// the same detail in the lows at 192 kHz as 4096 give at 48).
pub const ANALYZER_SAMPLES: usize = 16384;

/// The sound right after one device of one channel, for the UI to draw its
/// spectrum (an EQ Eight's). It listens to one device at a time.
pub struct Analyzer {
    /// What it listens to (see [`Analyzer::code`]), or -1.
    watch: AtomicI64,
    /// Left and right, f32 bits, as rings.
    samples: [Box<[AtomicU32]>; 2],
    /// Samples written in all.
    written: AtomicU64,
    /// What each device's meter shows (see `EffectProcessor::meter`), f32
    /// bits, [`METER_VALUES`] a device, every device of every channel.
    meters: Box<[AtomicU32]>,
}

/// Values a device's meter has (a multiband's bands).
pub const METER_VALUES: usize = 3;

impl Analyzer {
    fn new() -> Self {
        let ring = || (0..ANALYZER_SAMPLES).map(|_| AtomicU32::new(0)).collect();
        let meters = (0..(MAX_TRACKS + MAX_RETURNS + 1) * MAX_CHAIN * METER_VALUES).map(|_| AtomicU32::new(0)).collect();
        Self { watch: AtomicI64::new(-1), samples: [ring(), ring()], written: AtomicU64::new(0), meters }
    }

    /// What the meter of device `device` of `target` showed after the last
    /// block, dB (a compressor's gain reduction, a multiband's bands).
    pub fn meter(&self, target: Target, device: usize) -> [f32; METER_VALUES] {
        if device >= MAX_CHAIN {
            return [0.0; METER_VALUES];
        }
        let at = Self::code(target, device) as usize * METER_VALUES;
        std::array::from_fn(|i| f32::from_bits(self.meters[at + i].load(Ordering::Relaxed)))
    }

    fn set_meter(&self, target: Target, device: usize, values: [f32; METER_VALUES]) {
        let at = Self::code(target, device) as usize * METER_VALUES;
        for (i, v) in values.into_iter().enumerate() {
            self.meters[at + i].store(v.to_bits(), Ordering::Relaxed);
        }
    }

    fn code(target: Target, device: usize) -> i64 {
        let channel = match target {
            Target::Track(t) => t,
            Target::Return(r) => MAX_TRACKS + r,
            Target::Master => MAX_TRACKS + MAX_RETURNS,
        };
        (channel * MAX_CHAIN + device.min(MAX_CHAIN - 1)) as i64
    }

    /// Listens after device `device` of `target`, or to nothing.
    pub fn watch(&self, what: Option<(Target, usize)>) {
        let code = what.map_or(-1, |(target, device)| Self::code(target, device));
        if self.watch.swap(code, Ordering::Relaxed) != code {
            self.written.store(0, Ordering::Relaxed);
            for s in self.samples.iter().flat_map(|ring| ring.iter()) {
                s.store(0, Ordering::Relaxed);
            }
        }
    }

    /// What it listens to.
    pub fn watching(&self) -> Option<(Target, usize)> {
        let code = self.watch.load(Ordering::Relaxed);
        if code < 0 {
            return None;
        }
        let (channel, device) = (code as usize / MAX_CHAIN, code as usize % MAX_CHAIN);
        let target = match channel {
            c if c < MAX_TRACKS => Target::Track(c),
            c if c < MAX_TRACKS + MAX_RETURNS => Target::Return(c - MAX_TRACKS),
            _ => Target::Master,
        };
        Some((target, device))
    }

    /// The device of `target` it listens after, if it listens to that channel.
    fn device(&self, target: Target) -> Option<usize> {
        self.watching().filter(|(t, _)| *t == target).map(|(_, d)| d)
    }

    /// Takes what the channel sounds like after the device it listens to.
    pub fn push(&self, left: &[f32], right: &[f32]) {
        let start = self.written.load(Ordering::Relaxed);
        for (i, (l, r)) in left.iter().zip(right).enumerate() {
            let at = (start as usize + i) % ANALYZER_SAMPLES;
            self.samples[0][at].store(l.to_bits(), Ordering::Relaxed);
            self.samples[1][at].store(r.to_bits(), Ordering::Relaxed);
        }
        self.written.store(start + left.len().min(right.len()) as u64, Ordering::Release);
    }

    /// The last samples it heard into `left` and `right` (as many as fit, up
    /// to [`ANALYZER_SAMPLES`]), oldest first, and how many it has heard in all
    /// (the same as last time: nothing new).
    pub fn read(&self, left: &mut [f32], right: &mut [f32]) -> u64 {
        let written = self.written.load(Ordering::Acquire);
        for (ring, out) in self.samples.iter().zip([left, right]) {
            let n = out.len().min(ANALYZER_SAMPLES);
            for (i, o) in out[..n].iter_mut().enumerate() {
                let at = (written as usize + ANALYZER_SAMPLES - n + i) % ANALYZER_SAMPLES;
                *o = f32::from_bits(ring[at].load(Ordering::Relaxed));
            }
        }
        written
    }
}

/// State the audio thread publishes for the UI.
pub struct SharedState {
    pub playing: AtomicBool,
    pub arrangement_recording: AtomicBool,
    position: AtomicF64,
    /// Times the transport has gone back from the loop's end to its start.
    laps: AtomicU32,
    /// The tempo playing (automation included), BPM.
    tempo: AtomicF64,
    pub tracks: [TrackStatus; MAX_TRACKS],
    pub returns: [Peak; MAX_RETURNS],
    pub master: Peak,
    /// The song's short-term loudness on the master (LUFS, f32 bits; see
    /// [`SharedState::master_loudness`]).
    master_loudness: AtomicU32,
    /// Beats of count-in left before the transport starts (0: not counting in).
    count_in: AtomicF64,
    /// Seconds from rendering a sample to hearing it (the output device's latency).
    output_latency: AtomicF64,
    /// Seconds the song comes out later for the effects that sound late
    /// (see [`Engine::compensate`]).
    compensation: AtomicF64,
    /// How many times a channel's sound stopped being valid numbers (NaN or
    /// infinite) and was silenced, and the last one: see [`Fault`].
    pub faults: AtomicU32,
    last_fault: AtomicI32,
    pub analyzer: Analyzer,
    /// How hard the audio thread works (see [`crate::cpu`]).
    pub cpu: crate::cpu::Cpu,
}

/// Where a channel's sound stopped being valid numbers (see [`SharedState::faults`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    Track(usize),
    Return(usize),
    Master,
}

impl Fault {
    fn code(self) -> i32 {
        match self {
            Fault::Track(t) => t as i32,
            Fault::Return(r) => -2 - r as i32,
            Fault::Master => -1,
        }
    }

    fn from_code(code: i32) -> Self {
        match code {
            -1 => Fault::Master,
            c if c < -1 => Fault::Return((-2 - c) as usize),
            c => Fault::Track(c as usize),
        }
    }
}

impl SharedState {
    fn new() -> Self {
        Self {
            playing: AtomicBool::new(false),
            arrangement_recording: AtomicBool::new(false),
            position: AtomicF64::default(),
            laps: AtomicU32::new(0),
            tempo: AtomicF64::default(),
            tracks: std::array::from_fn(|_| TrackStatus {
                playing: AtomicI32::new(NONE),
                queued: AtomicI32::new(NONE),
                queued_record: AtomicBool::new(false),
                recording: AtomicI32::new(NONE),
                record_start: AtomicF64::default(),
                follows_arrangement: AtomicBool::new(true),
                clip_position: AtomicF64::default(),
                launch_beat: AtomicF64::default(),
                switch_beat: AtomicF64::default(),
                peak: Peak::default(),
            }),
            returns: Default::default(),
            master: Peak::default(),
            master_loudness: AtomicU32::new(f32::NEG_INFINITY.to_bits()),
            count_in: AtomicF64::default(),
            output_latency: AtomicF64::default(),
            compensation: AtomicF64::default(),
            faults: AtomicU32::new(0),
            last_fault: AtomicI32::new(0),
            analyzer: Analyzer::new(),
            cpu: Default::default(),
        }
    }

    /// The channel that went invalid last (see [`SharedState::faults`]).
    pub fn last_fault(&self) -> Fault {
        Fault::from_code(self.last_fault.load(Ordering::Relaxed))
    }

    fn fault(&self, at: Fault) {
        self.last_fault.store(at.code(), Ordering::Relaxed);
        self.faults.fetch_add(1, Ordering::Relaxed);
    }

    /// Beats of count-in left before recording starts (0: none).
    pub fn count_in(&self) -> f64 {
        self.count_in.load()
    }

    /// Seconds between the transport passing a moment of the song and
    /// hearing it: the output device's latency and the effects' that sound
    /// late (what recording makes up for).
    pub fn output_latency(&self) -> f64 {
        self.output_latency.load() + self.compensation.load()
    }

    /// Of that, the effects' (see [`Engine::compensate`]).
    pub fn compensation(&self) -> f64 {
        self.compensation.load()
    }

    pub fn set_output_latency(&self, seconds: f64) {
        self.output_latency.store(seconds);
    }

    /// The song's loudness on the master over the last 3 s (short-term,
    /// LUFS), or `None` in silence (under -70).
    pub fn master_loudness(&self) -> Option<f32> {
        Some(f32::from_bits(self.master_loudness.load(Ordering::Relaxed))).filter(|l| *l > -70.0)
    }

    /// Transport position in beats.
    pub fn position(&self) -> f64 {
        self.position.load()
    }

    /// How many times the transport has gone round the loop: whoever looks
    /// only now and then (a window not drawn) misses none.
    pub fn laps(&self) -> u32 {
        self.laps.load(Ordering::Relaxed)
    }

    /// The tempo playing now, with its automation (0 before the first block).
    pub fn tempo(&self) -> f64 {
        self.tempo.load()
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Queued {
    Nothing,
    Slot(usize),
    Record(usize),
    Stop,
}

impl Command {
    /// Sets a track's instrument. A new kind of instrument is built here, so the
    /// audio thread only swaps it in; the same kind just takes the new settings.
    pub fn set_instrument(track: usize, kind: InstrumentKind, sample_rate: f32) -> Command {
        Command::SetInstrument { track, instrument: Box::new(PreparedInstrument { kind, built: Some(Instrument::new(kind, sample_rate)) }) }
    }

    /// Changes the settings of the instrument already on a track (same kind).
    pub fn update_instrument(track: usize, kind: InstrumentKind) -> Command {
        Command::SetInstrument { track, instrument: Box::new(PreparedInstrument { kind, built: None }) }
    }

    /// Puts a loaded plugin instrument (see [`crate::plugin::instantiate`]) on a track.
    pub fn set_plugin(track: usize, id: PluginId, plugin: PluginProcessor) -> Command {
        let kind = InstrumentKind::Plugin(id);
        Command::SetInstrument { track, instrument: Box::new(PreparedInstrument { kind, built: Some(Instrument::Plugin(id, Some(Box::new(plugin)))) }) }
    }
}

enum Instrument {
    Synth(PolySynth),
    Drums(DrumMachine),
    SuperSaw(SuperSaw),
    Acid(AcidBass),
    Fm(FmSynth),
    Sampler(Sampler),
    Rack(DrumRack),
    Kick(KickSynth),
    /// The wavetable engine; true when it is the polychrome synth.
    Wavetable(Box<WaveSynth>, bool),
    Modular(Box<ModSynth>),
    Keys(Box<Keys>),
    /// A VST3 instrument; None (silent) until the app loads it.
    Plugin(PluginId, Option<Box<PluginProcessor>>),
}

impl Instrument {
    fn new(kind: InstrumentKind, sample_rate: f32) -> Self {
        match kind.upgraded() {
            InstrumentKind::Synth(p) => Self::Synth(PolySynth::new(p, sample_rate)),
            InstrumentKind::DrumMachine(p) => Self::Drums(DrumMachine::new(p, sample_rate)),
            InstrumentKind::SuperSaw(p) => Self::SuperSaw(SuperSaw::new(p, sample_rate)),
            InstrumentKind::Acid(p) => Self::Acid(AcidBass::new(p, sample_rate)),
            InstrumentKind::Fm(p) => Self::Fm(FmSynth::new(p, sample_rate)),
            InstrumentKind::Sampler(p) => Self::Sampler(Sampler::new(p, sample_rate)),
            InstrumentKind::DrumRack(p) => Self::Rack(DrumRack::new(p, sample_rate)),
            InstrumentKind::Kick(p) => Self::Kick(KickSynth::new(p, sample_rate)),
            InstrumentKind::Wavetable(p) => Self::Wavetable(Box::new(WaveSynth::new(p, sample_rate)), false),
            InstrumentKind::Polychrome(p) => Self::Wavetable(Box::new(WaveSynth::new(p, sample_rate)), true),
            InstrumentKind::Modular(p) => Self::Modular(Box::new(ModSynth::new(p, sample_rate))),
            InstrumentKind::Keys(p) => Self::Keys(Box::new(Keys::new(p, sample_rate))),
            InstrumentKind::Plugin(id) => Self::Plugin(id, None),
            InstrumentKind::Drums => unreachable!("upgraded above"),
        }
    }

    fn kind(&self) -> InstrumentKind {
        match self {
            Self::Synth(s) => InstrumentKind::Synth(s.params()),
            Self::Drums(d) => InstrumentKind::DrumMachine(d.params()),
            Self::SuperSaw(s) => InstrumentKind::SuperSaw(s.params()),
            Self::Acid(a) => InstrumentKind::Acid(a.params()),
            Self::Fm(f) => InstrumentKind::Fm(f.params()),
            Self::Sampler(s) => InstrumentKind::Sampler(s.params()),
            Self::Rack(r) => InstrumentKind::DrumRack(r.params()),
            Self::Kick(k) => InstrumentKind::Kick(k.params()),
            Self::Wavetable(w, false) => InstrumentKind::Wavetable(w.params()),
            Self::Wavetable(w, true) => InstrumentKind::Polychrome(w.params()),
            Self::Modular(m) => InstrumentKind::Modular(m.params()),
            Self::Keys(k) => InstrumentKind::Keys(k.params()),
            Self::Plugin(id, _) => InstrumentKind::Plugin(*id),
        }
    }

    /// Updates parameters in place, keeping sounding notes. False if `kind` is another instrument.
    fn update(&mut self, kind: InstrumentKind) -> bool {
        match (self, kind.upgraded()) {
            (Self::Synth(s), InstrumentKind::Synth(p)) => s.set_params(p),
            (Self::Drums(d), InstrumentKind::DrumMachine(p)) => d.set_params(p),
            (Self::SuperSaw(s), InstrumentKind::SuperSaw(p)) => s.set_params(p),
            (Self::Acid(a), InstrumentKind::Acid(p)) => a.set_params(p),
            (Self::Fm(f), InstrumentKind::Fm(p)) => f.set_params(p),
            (Self::Sampler(s), InstrumentKind::Sampler(p)) => s.set_params(p),
            (Self::Rack(r), InstrumentKind::DrumRack(p)) => r.set_params(p),
            (Self::Kick(k), InstrumentKind::Kick(p)) => k.set_params(p),
            (Self::Wavetable(w, false), InstrumentKind::Wavetable(p)) | (Self::Wavetable(w, true), InstrumentKind::Polychrome(p)) => w.set_params(p),
            (Self::Modular(m), InstrumentKind::Modular(p)) => m.set_params(p),
            (Self::Keys(k), InstrumentKind::Keys(p)) => k.set_params(p),
            (Self::Plugin(id, _), InstrumentKind::Plugin(other)) => return *id == other,
            _ => return false,
        }
        true
    }

    /// Instruments with tempo-synced settings follow the transport.
    /// How late it sounds (samples).
    fn latency(&self) -> usize {
        match self {
            Self::Kick(k) => k.latency(),
            Self::Plugin(_, Some(p)) => p.latency(),
            _ => 0,
        }
    }

    fn set_tempo(&mut self, tempo: f64) {
        match self {
            Self::Kick(k) => k.set_tempo(tempo),
            Self::Wavetable(w, _) => w.set_tempo(tempo),
            Self::Modular(m) => m.set_tempo(tempo),
            Self::Plugin(_, Some(p)) => p.set_tempo(tempo),
            _ => {}
        }
    }

    fn set_param(&mut self, index: usize, value: f32) {
        // A plugin's parameters are its own ids, normalized.
        if let Self::Plugin(_, plugin) = self {
            if let Some(p) = plugin {
                p.set_normalized(index as u32, value as f64);
            }
            return;
        }
        let mut kind = self.kind();
        kind.set(index, value);
        self.update(kind);
    }

    fn note_on(&mut self, samples: &[Arc<Sample>], pitch: u8, velocity: f32, gate_samples: u32) {
        match self {
            Self::Synth(s) => s.note_on(pitch, velocity, gate_samples),
            Self::Drums(d) => d.note_on(pitch, velocity),
            Self::SuperSaw(s) => s.note_on(pitch, velocity, gate_samples),
            Self::Acid(a) => a.note_on(pitch, velocity, gate_samples),
            Self::Fm(f) => f.note_on(pitch, velocity, gate_samples),
            Self::Sampler(s) => s.note_on(samples, pitch, velocity, gate_samples),
            Self::Rack(r) => r.note_on(samples, pitch, velocity),
            Self::Kick(k) => k.note_on(pitch, velocity),
            Self::Wavetable(w, _) => w.note_on(pitch, velocity, gate_samples),
            Self::Modular(m) => m.note_on(pitch, velocity, gate_samples),
            Self::Keys(k) => k.note_on(pitch, velocity, gate_samples),
            Self::Plugin(_, Some(p)) => p.note_on(pitch, velocity, gate_samples),
            Self::Plugin(_, None) => {}
        }
    }

    fn note_off(&mut self, pitch: u8) {
        match self {
            Self::Synth(s) => s.note_off(pitch),
            Self::Drums(_) => {}
            Self::SuperSaw(s) => s.note_off(pitch),
            Self::Acid(a) => a.note_off(pitch),
            Self::Fm(f) => f.note_off(pitch),
            Self::Sampler(s) => s.note_off(pitch),
            Self::Rack(_) | Self::Kick(_) => {}
            Self::Wavetable(w, _) => w.note_off(pitch),
            Self::Modular(m) => m.note_off(pitch),
            Self::Keys(k) => k.note_off(pitch),
            Self::Plugin(_, Some(p)) => p.note_off(pitch),
            Self::Plugin(_, None) => {}
        }
    }

    /// Bends the built-in pitched instruments by `ratio`. False for the ones that take
    /// pitch bend themselves (modular synth, plugins) or play drums.
    fn set_pitch(&mut self, ratio: f32) -> bool {
        match self {
            Self::Synth(s) => s.set_pitch(ratio),
            Self::SuperSaw(s) => s.set_pitch(ratio),
            Self::Acid(a) => a.set_pitch(ratio),
            Self::Fm(f) => f.set_pitch(ratio),
            Self::Sampler(s) => s.set_pitch(ratio),
            Self::Wavetable(w, _) => w.set_pitch(ratio),
            Self::Keys(k) => k.set_pitch(ratio),
            Self::Drums(_) | Self::Rack(_) | Self::Kick(_) | Self::Modular(_) | Self::Plugin(..) => return false,
        }
        true
    }

    /// Brightness (CC 74, 0..1, at rest 0.5) and pressure (0..1): they open the
    /// filter of the subtractive synths and the sampler, raise the FM index, and
    /// give the keys tone and a tremolo (the organ, drive).
    fn set_expression(&mut self, brightness: f32, pressure: f32) {
        let tone = (brightness - 0.5) * 2.0;
        let ratio = || 2f32.powf(tone * BRIGHT_OCTAVES + pressure * PRESSURE_OCTAVES);
        match self {
            Self::Synth(s) => s.set_brightness(ratio()),
            Self::SuperSaw(s) => s.set_brightness(ratio()),
            Self::Acid(a) => a.set_brightness(ratio()),
            Self::Wavetable(w, _) => w.set_brightness(ratio()),
            Self::Sampler(s) => s.set_brightness(ratio()),
            Self::Fm(f) => f.set_expression(tone, pressure),
            Self::Keys(k) => k.set_expression(tone, pressure),
            _ => {}
        }
    }

    /// The modular synth and plugins follow controllers; the drums, pitch
    /// bend (each hit takes the bend it starts with).
    fn control(&mut self, controller: Controller, pitch: u8, value: f32) {
        match self {
            Self::Modular(m) => m.control(controller, pitch, value),
            Self::Plugin(_, Some(p)) => p.control(controller, pitch, value),
            Self::Drums(d) if controller == Controller::PitchBend => d.set_bend(value),
            Self::Rack(r) if controller == Controller::PitchBend => r.set_bend(value),
            _ => {}
        }
    }

    fn all_notes_off(&mut self) {
        match self {
            Self::Synth(s) => s.all_notes_off(),
            Self::Drums(_) => {}
            Self::SuperSaw(s) => s.all_notes_off(),
            Self::Acid(a) => a.all_notes_off(),
            Self::Fm(f) => f.all_notes_off(),
            Self::Sampler(s) => s.all_notes_off(),
            Self::Rack(_) => {}
            Self::Kick(k) => k.all_notes_off(),
            Self::Wavetable(w, _) => w.all_notes_off(),
            Self::Modular(m) => m.all_notes_off(),
            Self::Keys(k) => k.all_notes_off(),
            Self::Plugin(_, Some(p)) => p.all_notes_off(),
            Self::Plugin(_, None) => {}
        }
    }

    /// Adds the instrument's output to `left`/`right`.
    fn render(&mut self, samples: &[Arc<Sample>], tables: &[Arc<Wavetable>], left: &mut [f32], right: &mut [f32]) {
        match self {
            Self::Synth(s) => {
                // Mono synth: render once and copy.
                s.render(left);
                right.copy_from_slice(left);
            }
            Self::Drums(d) => d.render(left, right),
            Self::SuperSaw(s) => s.render(left, right),
            Self::Acid(a) => a.render(left, right),
            Self::Fm(f) => f.render(left, right),
            Self::Sampler(s) => s.render(samples, left, right),
            Self::Rack(r) => r.render(samples, left, right),
            Self::Kick(k) => k.render(samples, left, right),
            Self::Wavetable(w, _) => w.render(samples, tables, left, right),
            Self::Modular(m) => m.render(samples, tables, left, right),
            Self::Keys(k) => k.render(left, right),
            Self::Plugin(_, Some(p)) => p.render(left, right),
            Self::Plugin(_, None) => {}
        }
    }
}

/// Where a launch at `start` waits for: the next step of the `quantize` grid
/// (beats), or for 4 and over the next line of that many bars (4: each bar, 8:
/// every other), following the song's time signatures.
/// Queues scene `slot` on every track (an empty slot stops its track),
/// switching at `due` (none: the next launch boundary).
fn queue_scene(tracks: &mut [Track], slot: usize, due: Option<f64>) {
    for t in tracks {
        t.queued = if t.slots[slot].is_some() { Queued::Slot(slot) } else { Queued::Stop };
        t.due = due;
    }
}

fn launch_boundary(meter: &crate::meter::Meter, quantize: f64, start: f64) -> f64 {
    if quantize <= 0.0 {
        return start;
    }
    if quantize < 4.0 - 1e-9 {
        // Small epsilon so a launch exactly on a boundary is not pushed a step later.
        return ((start - 1e-9) / quantize).ceil() * quantize;
    }
    let every = (quantize / 4.0).round().max(1.0) as i64;
    let (bar, _) = meter.bar_at(meter.next_bar(start - 1e-9));
    meter.bar_start(bar.div_euclid(every) * every + if bar.rem_euclid(every) == 0 { 0 } else { every })
}

/// MIDI controller number of the sustain pedal.
const SUSTAIN_PEDAL: u8 = 64;

/// A live note on track `index` ends at `beat`: if it was being recorded, it is sent
/// to the UI with its length.
fn capture_end(held: &mut [Option<(f64, f32)>; 128], recorded: &mut rtrb::Producer<RecordedNote>, index: usize, pitch: u8, beat: f64) {
    if let Some((start, velocity)) = held[pitch as usize].take() {
        let length = (beat - start).max(0.05);
        let _ = recorded.push(RecordedNote { track: index, pitch, velocity, start, length });
    }
}

/// Pitch bend range of the built-in instruments, in semitones.
const BEND_SEMITONES: f32 = 2.0;
/// The modulation wheel's vibrato: its rate, its depth at full wheel (semitones) and how
/// often its pitch is updated (frames, on the [`SUB_BLOCK`] grid).
const VIBRATO_HZ: f64 = 5.5;
const VIBRATO_SEMITONES: f32 = 0.5;
const VIBRATO_STEP: u64 = SUB_BLOCK;
/// Octaves the brightness controller (CC 74) moves the cutoff either way, and
/// that full pressure opens it.
const BRIGHT_OCTAVES: f32 = 3.0;
const PRESSURE_OCTAVES: f32 = 2.0;
/// How fast the expression controller (CC 11) moves the level: about 5 ms.
const EXPRESSION_GLIDE: f32 = 0.005;

/// What the controllers do to a track's built-in instrument: the pitch bend
/// bends it up to two semitones either way, the modulation wheel adds vibrato,
/// brightness (CC 74) and pressure open the filter of the subtractive synths
/// (and brighten FM, Keys and the sampler: see [`Instrument::set_expression`]),
/// and expression (CC 11) sets its level. (The modular synth and plugins take
/// the controllers themselves.) At rest, none changes the sound.
#[derive(Clone, Copy, Debug)]
struct Expression {
    /// -1..1.
    bend: f32,
    /// 0..1.
    wheel: f32,
    /// 0..1, at rest 0.5.
    brightness: f32,
    /// 0..1.
    pressure: f32,
    /// The level expression asks for, and the level now (gliding to it).
    level: f32,
    gain: f32,
    /// The pitch ratio set last, and whether a controller changed it since.
    ratio: f32,
    changed: bool,
}

impl Default for Expression {
    fn default() -> Self {
        Self { bend: 0.0, wheel: 0.0, brightness: 0.5, pressure: 0.0, level: 1.0, gain: 1.0, ratio: 1.0, changed: false }
    }
}

impl Expression {
    fn control(&mut self, instrument: &mut Instrument, controller: Controller, value: f32) {
        let (brightness, pressure) = (self.brightness, self.pressure);
        match controller {
            Controller::PitchBend => self.bend = value.clamp(-1.0, 1.0),
            Controller::Cc(1) => self.wheel = value.clamp(0.0, 1.0),
            Controller::Cc(11) => self.level = value.clamp(0.0, 1.0),
            Controller::Cc(74) => self.brightness = value.clamp(0.0, 1.0),
            Controller::Pressure => self.pressure = value.clamp(0.0, 1.0),
            // All notes off and reset controllers bring the wheels back.
            Controller::Cc(121) => *self = Expression { gain: self.gain, ratio: self.ratio, ..Default::default() },
            _ => return,
        }
        self.changed = true;
        if (self.brightness, self.pressure) != (brightness, pressure) {
            instrument.set_expression(self.brightness, self.pressure);
        }
    }

    /// The frequency ratio at frame `at` (counted as `Engine::rendered` is).
    fn ratio_at(&self, at: u64, sr: f32) -> f32 {
        let vibrato = if self.wheel > 0.0 {
            let phase = (at as f64 * VIBRATO_HZ / sr as f64).fract() as f32;
            (phase * std::f32::consts::TAU).sin() * self.wheel * VIBRATO_SEMITONES
        } else {
            0.0
        };
        2f32.powf((self.bend * BEND_SEMITONES + vibrato) / 12.0)
    }

    /// Renders `instrument` from frame `at`, bent and with vibrato, its pitch
    /// updated on the grid's frames (and when a controller moved), then at its level.
    #[allow(clippy::too_many_arguments)]
    fn render(&mut self, instrument: &mut Instrument, sr: f32, at: u64, samples: &[Arc<Sample>], tables: &[Arc<Wavetable>], left: &mut [f32], right: &mut [f32]) {
        if !instrument.set_pitch(1.0) {
            instrument.render(samples, tables, left, right);
            return;
        }
        let mut done = 0;
        while done < left.len() {
            let frame = at + done as u64;
            // With vibrato, a new pitch at each step of the grid; without, only when bent.
            let to_step = if self.wheel > 0.0 { (VIBRATO_STEP - frame % VIBRATO_STEP) as usize } else { left.len() - done };
            let n = to_step.min(left.len() - done);
            if self.changed || (self.wheel > 0.0 && frame % VIBRATO_STEP == 0) {
                self.ratio = self.ratio_at(frame, sr);
                self.changed = false;
            }
            instrument.set_pitch(self.ratio);
            instrument.render(samples, tables, &mut left[done..done + n], &mut right[done..done + n]);
            done += n;
        }
        if self.gain != 1.0 || self.level != 1.0 {
            let k = 1.0 - (-1.0 / (EXPRESSION_GLIDE * sr)).exp();
            // Level as heard: squared, as General MIDI's expression.
            let target = self.level * self.level;
            for (l, r) in left.iter_mut().zip(right.iter_mut()) {
                self.gain += (target - self.gain) * k;
                if (self.gain - target).abs() < 1e-6 {
                    self.gain = target;
                }
                *l *= self.gain;
                *r *= self.gain;
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Event {
    AllNotesOff,
    NoteOn { pitch: u8, velocity: f32, gate: u32 },
    NoteOff { pitch: u8 },
    Control { controller: Controller, pitch: u8, value: f32 },
}

/// (frame offset, sort rank, event). Pre-allocated; never grows on the audio thread.
pub(crate) type EventQueue = Vec<(usize, u8, Event)>;

pub(crate) fn push_event(events: &mut EventQueue, frame: usize, event: Event) {
    if events.len() < MAX_EVENTS {
        let rank = match event {
            Event::AllNotesOff => 0,
            Event::NoteOff { .. } | Event::Control { .. } => 1,
            Event::NoteOn { .. } => 2,
        };
        events.push((frame, rank, event));
    }
}

/// Maps beats inside the current segment of a block to frame offsets.
#[derive(Clone, Copy)]
struct Timing {
    segment_beat: f64,
    segment_frame: usize,
    /// First frame after the segment.
    segment_end: usize,
    beats_per_sample: f64,
    frames: usize,
    /// Swing grid (beats) and amount applied to MIDI notes.
    swing: (f64, f32),
    /// Where the transport jumps back (the loop's end), if it does from here:
    /// arrangement notes end there.
    loop_end: f64,
    /// The segment starts on a frame of the [`SUB_BLOCK`] grid: clips' controller
    /// lanes are read there (the same frames whatever the buffer size).
    grid: bool,
}

impl Timing {
    fn frame(&self, beat: f64) -> usize {
        let offset = ((beat - self.segment_beat) / self.beats_per_sample).max(0.0) as usize;
        (self.segment_frame + offset).min(self.frames - 1)
    }
}

/// Delay for a note starting at `start` (clip beats): notes exactly on the off-beats
/// of `grid` (its 2nd, 4th… steps) move later. At amount 1 the delay is a third of a
/// grid step, which turns straight eighths/sixteenths into a triplet shuffle.
pub fn swing_offset(start: f64, grid: f64, amount: f32) -> f64 {
    if amount <= 0.0 || grid <= 0.0 {
        return 0.0;
    }
    let step = start / grid;
    let nearest = step.round();
    if (step - nearest).abs() > 1e-6 || (nearest as i64).rem_euclid(2) == 0 {
        return 0.0;
    }
    grid * amount as f64 / 3.0
}

/// What tells apart the laps of copies of a clip on the Arrangement, so each
/// copy takes its own chances (and humanizing): one at the song's start takes
/// lap 0 as it always did, as do the Session's.
pub fn copy_salt(start: f64) -> i64 {
    if start == 0.0 {
        return 0;
    }
    ((start * 960.0).round() as i64).wrapping_mul(0x2545_f491_4f6c_dd1d)
}

/// Schedules note-ons of `clip` (looping, local time 0 at `origin`) that start in
/// `[from, to)`, with swing applied. Notes are cut short at `limit`. `salt` sets
/// apart its laps from another copy's (see `copy_salt`).
fn schedule_notes(
    clip: &MidiClip,
    origin: f64,
    salt: i64,
    from: f64,
    to: f64,
    limit: f64,
    timing: &Timing,
    events: &mut EventQueue,
) {
    // A clip a 1000th of a beat long (only from a file edited by hand) would
    // take a lap per thousandth: too short to play. One switched off is silent.
    if clip.length < 1e-3 || to <= from || clip.muted {
        return;
    }
    let local_from = from - origin;
    let local_to = to - origin;
    let first_lap = (local_from / clip.length).floor() as i64;
    let last_lap = (local_to / clip.length).floor() as i64;
    // The clip's own groove, or the project's swing.
    let (grid, amount) = timing.swing;
    let groove = clip.groove.unwrap_or(Groove { grid, swing: amount, ..Groove::default() });
    // Humanized notes (or a template's) may come a hair early: the next lap's first ones too.
    let last_lap = if groove.may_come_early() { last_lap + 1 } else { last_lap };
    for lap in first_lap..=last_lap {
        let lap_start = lap as f64 * clip.length;
        for (index, note) in clip.notes.iter().enumerate().filter(|(_, n)| n.start < clip.length) {
            // Some notes play only some of the times round.
            if !note.plays(index, lap.wrapping_add(salt)) {
                continue;
            }
            let (shift, velocity) = groove.apply(index, lap.wrapping_add(salt), note.start, note.velocity);
            // Never before the clip starts.
            let t = (lap_start + note.start + shift).max(0.0);
            if t < local_from || t >= local_to {
                continue;
            }
            let beat = origin + t;
            let length = note.length.min(limit - beat);
            if length <= 0.0 {
                continue;
            }
            let gate = (length / timing.beats_per_sample).max(1.0) as u32;
            push_event(
                events,
                timing.frame(beat),
                Event::NoteOn {
                    pitch: note.pitch,
                    velocity,
                    gate,
                },
            );
        }
    }
}

/// Seconds from beat `a` to beat `b` with the tempo `lane` plays (each stretch
/// between its points integrated, bends and all).
pub fn seconds_between(lane: &AutomationLane, a: f64, b: f64) -> f64 {
    if b < a {
        return -seconds_between(lane, b, a);
    }
    let per_beat = |beat: f64| 60.0 / (lane.value_at(beat).unwrap_or(120.0) as f64).clamp(20.0, 999.0);
    let mut total = 0.0;
    let mut from = a;
    let inner = lane.points.iter().map(|p| p.beat).filter(|&x| x > a && x < b);
    for to in inner.chain(std::iter::once(b)) {
        // Simpson's rule over 8 steps: within microseconds over a stretch.
        let steps = 8;
        let h = (to - from) / steps as f64;
        let mut sum = per_beat(from) + per_beat(to);
        for i in 1..steps {
            sum += per_beat(from + i as f64 * h) * if i % 2 == 1 { 4.0 } else { 2.0 };
        }
        total += sum * h / 3.0;
        from = to;
    }
    total
}

/// Length of the fades applied at clip edges and loop points, in seconds.
const EDGE_FADE: f64 = 0.003;
/// Length of the cross-fade between two audio clips that follow on, in seconds.
const CROSSFADE: f64 = 0.010;
/// Grain length of the Stretch warp mode, in seconds.
const GRAIN: f64 = 0.06;
/// Monitoring: input frames queued beyond a block that count as late, and how many
/// are kept when the rest is skipped.
const MONITOR_SLACK: usize = 1024;
const MONITOR_CUSHION: usize = 256;

/// Has `sample` analysed for what `clip` needs of it to play (the cycles of its
/// sound, for Stretch to line its grains up), once. Before the clip goes to the
/// audio thread, which only reads it.
pub fn prepare_audio(clip: &AudioClip, sample: &Sample) {
    if clip.aligned && matches!(clip.warp, WarpMode::Stretch | WarpMode::Beats) {
        sample.find_cycles();
    }
}

/// What an audio clip sounds like over its first `beats` (looping), at `tempo`,
/// as audio at `rate`: its warp, transposition and gain applied, as playback does
/// (consolidating a clip into a file of its own).
pub fn render_audio(clip: &AudioClip, sample: &Sample, beats: f64, tempo: f64, rate: f32) -> (Vec<f32>, Vec<f32>) {
    prepare_audio(clip, sample);
    let frames = (beats * 60.0 / tempo * rate as f64).round() as usize;
    let (mut left, mut right) = (vec![0.0; frames], vec![0.0; frames]);
    let beats_per_sample = tempo / 60.0 / rate as f64;
    render_audio_clip(clip, sample, 0.0, beats, (false, false), (0, frames), 0.0, beats_per_sample, tempo, None, &mut left, &mut right);
    (left, right)
}

/// What `clip` plays once over `beats` (as [`render_audio`]), with half a
/// cross-fade more of its file before and after it, untouched (no fades at its
/// edges): a piece of a split clip rendered into a file of its own (consolidated,
/// turned round) cross-fades with its neighbours as before. The clip that plays
/// it starts [`HANDLE_SECONDS`] into it.
pub fn render_audio_handles(clip: &AudioClip, sample: &Sample, beats: f64, tempo: f64, rate: f32) -> (Vec<f32>, Vec<f32>) {
    prepare_audio(clip, sample);
    let half = CROSSFADE * tempo / 60.0 / 2.0;
    let frames = ((beats + 2.0 * half) * 60.0 / tempo * rate as f64).round() as usize;
    let (mut left, mut right) = (vec![0.0; frames], vec![0.0; frames]);
    let beats_per_sample = tempo / 60.0 / rate as f64;
    render_audio_clip_edges(clip, sample, 0.0, beats, (true, true), true, f64::NEG_INFINITY, (0, frames), -half, beats_per_sample, tempo, None, &mut left, &mut right);
    (left, right)
}

/// How far into a file from [`render_audio_handles`] its clip starts, seconds.
pub const HANDLE_SECONDS: f64 = CROSSFADE / 2.0;

/// What an arrangement audio clip plays over `frames` frames from `beat`, at
/// `tempo`, as audio at `rate`: silent outside it, cross-fading where it is
/// joined (joining clips into one file).
pub fn render_placed(placed: &PlacedClip, beat: f64, frames: usize, tempo: f64, rate: f32) -> (Vec<f32>, Vec<f32>) {
    let (mut left, mut right) = (vec![0.0; frames], vec![0.0; frames]);
    if let PlayClip::Audio(clip, sample) = &placed.clip {
        prepare_audio(clip, sample);
        let beats_per_sample = tempo / 60.0 / rate as f64;
        render_audio_clip(clip, sample, placed.start, placed.end(), placed.joined, (0, frames), beat, beats_per_sample, tempo, None, &mut left, &mut right);
    }
    (left, right)
}

/// Adds an audio clip (looping, local time 0 at `origin`, silent from `limit`) to
/// `left`/`right` over frames `[from, to)`; `beat` is the transport position at `from`.
/// `joined` (start, end): the clip cross-fades with a neighbour there, playing on
/// half the cross-fade past that edge (only for clips that play once).
#[allow(clippy::too_many_arguments)]
fn render_audio_clip(
    clip: &AudioClip,
    sample: &Sample,
    origin: f64,
    limit: f64,
    joined: (bool, bool),
    frames: (usize, usize),
    beat: f64,
    beats_per_sample: f64,
    tempo: f64,
    tempo_lane: Option<&AutomationLane>,
    left: &mut [f32],
    right: &mut [f32],
) {
    render_audio_clip_edges(clip, sample, origin, limit, joined, false, f64::NEG_INFINITY, frames, beat, beats_per_sample, tempo, tempo_lane, left, right);
}

/// [`render_audio_clip`]; `raw`: past a joined edge, without the cross-fade
/// (see [`render_audio_handles`]). `entered`: the beat the playhead jumped to
/// while playing (the loop going round, a click on the ruler): a clip
/// already under way there fades in from it, as at an edge.
#[allow(clippy::too_many_arguments)]
fn render_audio_clip_edges(
    clip: &AudioClip,
    sample: &Sample,
    origin: f64,
    limit: f64,
    joined: (bool, bool),
    raw: bool,
    entered: f64,
    (from, to): (usize, usize),
    beat: f64,
    beats_per_sample: f64,
    tempo: f64,
    tempo_lane: Option<&AutomationLane>,
    left: &mut [f32],
    right: &mut [f32],
) {
    if sample.frames() == 0 || clip.length <= 0.0 || clip.muted {
        return;
    }
    // Warped, beats inside the clip map to file time through its warp markers (or
    // at its original tempo): the clip starts at this beat of the file's.
    let first_beat = clip.file_beat(clip.offset);
    let rate = sample.sample_rate as f64;
    let gain = db_to_gain(clip.gain_db);
    let fade = EDGE_FADE * tempo / 60.0;
    let crossing = joined.0 || joined.1;
    let half = CROSSFADE * tempo / 60.0 / 2.0;
    let lo = if joined.0 { origin - half } else { origin };
    let hi = if joined.1 { limit + half } else { limit };
    let pitch = 2f64.powf(clip.transpose as f64 / 12.0);
    let hop = GRAIN / 2.0;
    // Fading in is for starting in the middle of a sound. A clip whose file
    // starts where its sound does (a frozen track) plays its first hit
    // untouched from the file's start; the next laps of a loop fade in as always.
    let clean_start = clip.hard_start && clip.file_seconds(first_beat) <= 0.0;
    // A file that starts from silence needs no fade-in on any lap.
    let clean_laps = clean_start && clip.hard_laps;
    // Only while it still plays its whole file: cut shorter or started
    // further in, its end no longer runs into its start.
    let seamless = clip.seamless && clip.file_seconds(first_beat) <= 0.0 && (clip.file_seconds(first_beat + clip.length) - sample.duration() as f64).abs() < EDGE_FADE;
    // Unwarped, the file plays at its own speed: with the tempo automated, how
    // far into it is the time since the lap began (the tempo map's), then one
    // output sample's time per sample. (lap start beat, seconds there, frame)
    let mut unwarped: Option<(f64, f64, usize)> = None;
    let seconds_per_sample = beats_per_sample * 60.0 / tempo;
    // Frames of the file per sample out, at the file's own speed.
    let own_step = rate * seconds_per_sample;
    let read = |position: f64, step: f64| if clip.clean { sample.read_clean(position, step) } else { sample.read(position) };
    // Re-Pitch: where it read last, to know how fast it is going.
    let mut repitched: Option<f64> = None;
    // Stretch, aligned: the file's cycles, how many it is into them where the
    // lap starts, and where the last grains read from (lap, grain, seconds).
    let cycles = if clip.aligned { sample.cycles.get().filter(|c| c.len() >= 2) } else { None };
    let lap_cycle = cycles.map_or(0.0, |c| crate::sample::cycle_at(c, clip.file_seconds(first_beat) * rate));
    let mut grains = [(f64::NAN, 0.0, 0.0); 2];
    // With the tempo automated: the seconds into the lap at a 256th of a beat
    // and at the next (lap, 256th, seconds, seconds).
    let mut clock: Option<(f64, f64, f64, f64)> = None;

    for k in from..to {
        let b = beat + (k - from) as f64 * beats_per_sample;
        if b < lo || b >= hi {
            continue;
        }
        let mut envelope;
        let local;
        if crossing {
            // Plays once: past an edge it reads on into the file.
            local = b - origin;
            let fade_in = if joined.0 { (local + half) / (2.0 * half) } else if clean_start { 1.0 } else { local / fade };
            let fade_out = if joined.1 { (limit + half - b) / (2.0 * half) } else { (limit - b) / fade };
            envelope = if raw { 1.0 } else { (fade_in.clamp(0.0, 1.0) * fade_out.clamp(0.0, 1.0)) as f32 };
        } else {
            local = (b - origin).rem_euclid(clip.length);
            // A lap that runs into the next has no edge there, past the first.
            let turned = seamless && b - origin >= clip.length;
            let remaining = if seamless { limit - b } else { (clip.length - local).min(limit - b) };
            let fade_in = if turned || clean_laps || (clean_start && b - origin < clip.length) { 1.0 } else { (local / fade).min(1.0) };
            envelope = (fade_in * (remaining / fade).min(1.0)) as f32;
        }
        // Come upon in the middle: it fades in from where the playhead landed.
        if lo < entered - 1e-9 && b >= entered {
            envelope *= ((b - entered) / fade).min(1.0) as f32;
        }
        // Its own fades: at its edges as placed, or on every lap when it loops
        // on and on (the Session).
        if clip.fades != Fades::NONE {
            envelope *= if limit.is_finite() { clip.fades.fitted(limit - origin).gain(b - origin, limit - b) } else { clip.fades.fitted(clip.length).gain(local, clip.length - local) };
        }
        let (l, r) = match clip.warp {
            WarpMode::Off => {
                let seconds = match tempo_lane {
                    None => local * 60.0 / tempo,
                    Some(lane) => {
                        let lap = b - local;
                        match unwarped {
                            Some((at, seconds, frame)) if (at - lap).abs() < 1e-6 => seconds + (k - frame) as f64 * seconds_per_sample,
                            _ => {
                                let seconds = seconds_between(lane, lap, b);
                                unwarped = Some((lap, seconds, k));
                                seconds
                            }
                        }
                    }
                };
                read((clip.offset + seconds) * rate, own_step)
            }
            WarpMode::Repitch => {
                let position = clip.file_seconds(first_beat + local) * rate;
                let usual = own_step * tempo / clip.original_bpm.max(1.0);
                // From the sample before (warp markers change it along the file);
                // across a jump (the loop coming round), the usual.
                let step = repitched.map(|last| position - last).filter(|s| *s > 0.0 && *s < usual * 8.0 + 8.0).unwrap_or(usual);
                repitched = Some(position);
                read(position, step)
            }
            WarpMode::Beats if sample.onsets.get().is_some_and(|o| !o.is_empty()) => {
                let onsets = sample.onsets.get().map_or(&[][..], |o| o.as_slice());
                beats_read(clip, sample, onsets, first_beat, local, tempo, pitch, own_step * pitch)
            }
            WarpMode::Stretch | WarpMode::Beats if clip.aligned => {
                // As below, with the grains a real 30 ms apart whatever the tempo
                // does, each one starting on the cycle of the wave the one
                // before has reached (so they add up instead of cancelling), and
                // the first of a lap whole from its start (the clip's attack).
                let turn = if crossing { 0.0 } else { ((b - origin - local) / clip.length).round() };
                let lap = origin + turn * clip.length;
                // With the tempo moving, the seconds into the lap: a straight
                // line between one 256th of a beat and the next, so the block
                // it is asked in doesn't count (the lane's values are coarse:
                // read at the same beats, they come out the same).
                let seconds_at = |lane: &AutomationLane, cell: f64| seconds_between(lane, lap, lap + cell / 256.0);
                let t = match tempo_lane {
                    None => local * 60.0 / tempo,
                    Some(lane) => {
                        let cell = (local * 256.0).floor();
                        let (from, to) = match clock {
                            Some((at, of, from, to)) if at == lap && of == cell => (from, to),
                            _ => {
                                let (from, to) = (seconds_at(lane, cell), seconds_at(lane, cell + 1.0));
                                clock = Some((lap, cell, from, to));
                                (from, to)
                            }
                        };
                        from + (local * 256.0 - cell) * (to - from)
                    }
                };
                let newest = (t / hop).floor();
                let alone = newest == 0.0 && !(crossing && joined.0);
                let (mut l, mut r) = (0.0, 0.0);
                for grain in [newest, newest - 1.0] {
                    if alone && grain < 0.0 {
                        continue;
                    }
                    let since = t - grain * hop;
                    // One grain and the next never share a slot.
                    let slot = grain.rem_euclid(2.0) as usize;
                    if grains[slot].0 != turn || grains[slot].1 != grain {
                        // The clip's beat where the grain starts, and the tempo
                        // there: with it moving, the beat that many seconds in,
                        // along the same line.
                        let (at, tempo) = match tempo_lane {
                            None => (grain * hop * tempo / 60.0, tempo),
                            Some(lane) => {
                                let want = grain * hop;
                                let mut cell = ((local - since * tempo / 60.0) * 256.0).floor();
                                let (mut from, mut to) = (seconds_at(lane, cell), seconds_at(lane, cell + 1.0));
                                for _ in 0..256 {
                                    if want < from {
                                        cell -= 1.0;
                                        (from, to) = (seconds_at(lane, cell), from);
                                    } else if want >= to {
                                        cell += 1.0;
                                        (from, to) = (to, seconds_at(lane, cell + 1.0));
                                    } else {
                                        break;
                                    }
                                }
                                let at = (cell + (want - from) / (to - from).max(1e-12)) / 256.0;
                                (at, (lane.value_at(lap + at).unwrap_or(tempo as f32) as f64).clamp(20.0, 999.0))
                            }
                        };
                        let mut source = clip.file_seconds(first_beat + at);
                        // Lined up only while the tempo has held since the lap
                        // began: how far ahead the sound is can't be told otherwise.
                        if let Some(cycles) = cycles.filter(|_| (grain * hop * tempo / 60.0 - at).abs() < 1e-6) {
                            // Seconds of the file per second out, hereabouts.
                            let speed = (clip.file_seconds(first_beat + at + 1e-3) - source) * 1e3 * tempo / 60.0;
                            let cycle = crate::sample::cycle_at(cycles, source * rate);
                            // The cycles played since the lap began against the file's.
                            let ahead = (cycle - lap_cycle) * (pitch / speed.max(1e-6) - 1.0);
                            source = crate::sample::cycle_frame(cycles, cycle + ahead - ahead.round()) / rate;
                        }
                        grains[slot] = (turn, grain, source);
                    }
                    let window = if alone { 1.0 } else { (0.5 - 0.5 * (std::f64::consts::TAU * since / GRAIN).cos()) as f32 };
                    let (gl, gr) = read((grains[slot].2 + since * pitch) * rate, own_step * pitch);
                    l += gl * window;
                    r += gr * window;
                }
                (l, r)
            }
            WarpMode::Stretch | WarpMode::Beats => {
                // Two overlapping Hann-windowed grains read the file at its own speed
                // (times the transposition) from positions that follow the tempo.
                let t = local * 60.0 / tempo;
                let newest = (t / hop).floor();
                let (mut l, mut r) = (0.0, 0.0);
                for grain in [newest, newest - 1.0] {
                    let grain_start = grain * hop;
                    let phase = (t - grain_start) / GRAIN;
                    let window = (0.5 - 0.5 * (std::f64::consts::TAU * phase).cos()) as f32;
                    let source = clip.file_seconds(first_beat + grain_start * tempo / 60.0) + (t - grain_start) * pitch;
                    let (gl, gr) = read(source * rate, own_step * pitch);
                    l += gl * window;
                    r += gr * window;
                }
                (l, r)
            }
        };
        left[k] += l * gain * envelope;
        right[k] += r * gain * envelope;
    }
}

/// How long a Beats slice takes to fade out before the next hit's material, and
/// to fade under the next hit when that comes first (seconds).
const SLICE_FADE: f64 = 0.004;
const SLICE_CROSS: f64 = 0.002;

/// Beats warp mode, at clip time `local` (beats): the slice of the hit at or
/// before where the tempo has the file, played from its hit at the file's speed
/// (times `pitch`), fading out before the next hit's material; just after a hit,
/// the slice before it fades under it.
#[allow(clippy::too_many_arguments)]
fn beats_read(clip: &AudioClip, sample: &Sample, onsets: &[f64], first_beat: f64, local: f64, tempo: f64, pitch: f64, step: f64) -> (f32, f32) {
    let rate = sample.sample_rate as f64;
    let end = sample.duration();
    let at = clip.file_seconds(first_beat + local);
    let slice = |i: Option<usize>| -> (f32, f32, f64) {
        // Before the first hit, the file's start is one.
        let start = i.map_or(0.0, |i| onsets[i]);
        let next = i.map_or(onsets[0], |i| onsets.get(i + 1).copied().unwrap_or(end));
        let since = (local - (clip.file_beat(start) - first_beat)) * 60.0 / tempo;
        let source = start + since.max(0.0) * pitch;
        let fade = ((next - source) / SLICE_FADE).clamp(0.0, 1.0) as f32;
        let (l, r) = match fade > 0.0 {
            true if clip.clean => sample.read_clean(source * rate, step),
            true => sample.read(source * rate),
            false => (0.0, 0.0),
        };
        (l * fade, r * fade, since)
    };
    let index = onsets.partition_point(|&o| o <= at).checked_sub(1);
    let (mut l, mut r, since) = slice(index);
    if since < SLICE_CROSS {
        let before = match index {
            Some(0) if onsets[0] > 0.0 => Some(None),
            Some(i) if i > 0 => Some(Some(i - 1)),
            _ => None,
        };
        if let Some(before) = before {
            let (pl, pr, _) = slice(before);
            let under = (1.0 - since / SLICE_CROSS) as f32;
            l += pl * under;
            r += pr * under;
        }
    }
    (l, r)
}

struct Channel {
    chain: Vec<ChainSlot>,
    gain: f32,
    pan: f32,
    /// The fader and pan as set (automation and clip envelopes move `gain` and
    /// `pan` from these, block by block, and they come back when those stop).
    base_gain: f32,
    base_pan: f32,
    mute: bool,
    left: Vec<f32>,
    right: Vec<f32>,
    /// The sound before a device that is being switched on or off, to
    /// cross-fade with.
    dry: [Vec<f32>; 2],
    automation: Box<Vec<AutomationLane>>,
    /// Pan/fader gains reached at the end of the last block, ramped from to avoid
    /// zipper noise. None until the first block, which starts at its gains: a new
    /// channel has nothing sounding yet, and a ramp from silence would soften the
    /// first hit of every export.
    last_gains: Option<(f32, f32)>,
}

impl Channel {
    fn new() -> Self {
        Self {
            chain: Vec::with_capacity(MAX_CHAIN),
            gain: 1.0,
            pan: 0.0,
            base_gain: 1.0,
            base_pan: 0.0,
            mute: false,
            left: vec![0.0; MAX_BLOCK],
            right: vec![0.0; MAX_BLOCK],
            dry: [vec![0.0; MAX_BLOCK], vec![0.0; MAX_BLOCK]],
            automation: Box::default(),
            last_gains: None,
        }
    }

    /// Applies automation for the mixer and device parameters at `beat`.
    /// Returns values of parameters the channel does not own itself (sends, instrument).
    fn automate(&mut self, beat: f64, mut other: impl FnMut(Param, f32)) {
        self.gain = self.base_gain;
        self.pan = self.base_pan;
        for lane in self.automation.iter() {
            if let Some(value) = lane.value_at(beat) {
                Self::set(lane.param, value, &mut self.gain, &mut self.pan, &mut self.chain, &mut other);
            }
        }
    }

    /// Like [`Channel::automate`], with lanes from elsewhere (a clip's envelopes).
    fn automate_with(&mut self, lanes: &[AutomationLane], beat: f64, mut other: impl FnMut(Param, f32)) {
        for lane in lanes {
            if let Some(value) = lane.value_at(beat) {
                Self::set(lane.param, value, &mut self.gain, &mut self.pan, &mut self.chain, &mut other);
            }
        }
    }

    fn set(param: Param, value: f32, gain: &mut f32, pan: &mut f32, chain: &mut [ChainSlot], other: &mut impl FnMut(Param, f32)) {
        // Not a number (a broken lane, a plugin's controller): left as it was.
        if value.is_nan() {
            return;
        }
        match param {
            Param::Volume => *gain = value.max(0.0),
            Param::Pan => *pan = value.clamp(-1.0, 1.0),
            Param::Device { device, param } => {
                if let Some(slot) = chain.get_mut(device) {
                    slot.processor.set_param(param, value);
                }
            }
            param @ (Param::Send(_) | Param::Instrument(_) | Param::Tempo) => other(param, value),
        }
    }

    /// Mixes this channel into `left`/`right` with its pan and `gain`, ramping from
    /// the previous block's gains. Returns the output peak.
    fn mix_into(&mut self, n: usize, gain: f32, left: &mut [f32], right: &mut [f32]) -> f32 {
        let (gl, gr) = self.pan_gains(gain);
        let (l0, r0) = self.last_gains.unwrap_or((gl, gr));
        self.last_gains = Some((gl, gr));
        let step = 1.0 / n as f32;
        let mut peak = 0f32;
        for i in 0..n {
            let t = (i + 1) as f32 * step;
            let out_l = self.left[i] * (l0 + (gl - l0) * t);
            let out_r = self.right[i] * (r0 + (gr - r0) * t);
            peak = peak.max(out_l.abs()).max(out_r.abs());
            left[i] += out_l;
            right[i] += out_r;
        }
        peak
    }

    /// Runs the effects. One NaN or infinity (a plugin, a filter that blew up, a
    /// damaged file) would stay in reverbs and delays and reach everything after
    /// them for good, and so would a level no sound has (a filter running away
    /// to 1e12 stays finite): then the block is silenced and the effects' memory
    /// cleared. False if that happened.
    /// The analyzer listens after one of its devices if it listens to
    /// `target`, and takes what the devices' meters show.
    /// With `timing`, the time of each device goes to it.
    fn run_chain(&mut self, n: usize, ctx: &ProcessContext, target: Target, analyzer: &Analyzer, timing: Option<&crate::cpu::Cpu>) -> bool {
        let tap = analyzer.device(target);
        let (left, right) = (&mut self.left[..n], &mut self.right[..n]);
        let [dry_left, dry_right] = &mut self.dry;
        let step = 1.0 / (SWITCH_FADE * ctx.sample_rate).max(1.0);
        for (i, slot) in self.chain.iter_mut().enumerate() {
            let goal = if slot.enabled { 1.0 } else { 0.0 };
            // Just switched: it keeps running while it fades.
            let fading = slot.wet != goal;
            if fading {
                dry_left[..n].copy_from_slice(left);
                dry_right[..n].copy_from_slice(right);
            }
            if slot.enabled || fading {
                let started = timing.map(|_| std::time::Instant::now());
                slot.processor.process(left, right, ctx);
                if let Some(cpu) = timing {
                    cpu.add_device(target, i, crate::cpu::since(started));
                }
            }
            if fading {
                for k in 0..n {
                    slot.wet = if slot.enabled { (slot.wet + step).min(1.0) } else { (slot.wet - step).max(0.0) };
                    left[k] = dry_left[k] + (left[k] - dry_left[k]) * slot.wet;
                    right[k] = dry_right[k] + (right[k] - dry_right[k]) * slot.wet;
                }
                // Off: its tail (a reverb's, a delay's) is not heard when it
                // comes back on.
                if slot.wet == 0.0 {
                    slot.processor.reset();
                }
            }
            if let Some(meter) = slot.processor.meter() {
                analyzer.set_meter(target, i, if slot.enabled { meter } else { [0.0; METER_VALUES] });
            }
            if tap == Some(i) {
                analyzer.push(left, right);
            }
        }
        // `<` is false for NaN too.
        if left.iter().chain(right.iter()).all(|s| s.abs() < RUNAWAY) {
            return true;
        }
        left.fill(0.0);
        right.fill(0.0);
        for slot in &mut self.chain {
            slot.processor.reset();
        }
        false
    }

    /// Constant-power pan law, unity at center, combined with the fader gain.
    fn pan_gains(&self, gain: f32) -> (f32, f32) {
        let angle = (self.pan + 1.0) * std::f32::consts::FRAC_PI_4;
        let unity = std::f32::consts::SQRT_2;
        (angle.cos() * gain * unity, angle.sin() * gain * unity)
    }
}

/// A level (+60 dBFS) only a fault reaches.
const RUNAWAY: f32 = 1000.0;

struct Track {
    channel: Channel,
    slots: [Option<Box<PlayClip>>; NUM_SCENES],
    playing: Option<usize>,
    launch_beat: f64,
    /// Transport beat of the last change of session clip (a launch or a stop).
    switch_beat: f64,
    queued: Queued,
    /// Each slot's follow action.
    follow: [crate::follow::Follow; NUM_SCENES],
    /// When what is queued switches, if a follow action queued it (its own
    /// time, quantized); else the next launch boundary.
    due: Option<f64>,
    instrument: Instrument,
    /// What the sampler or drum rack plays.
    samples: Box<Vec<Arc<Sample>>>,
    /// What the wavetable synth's oscillators read.
    tables: Box<Vec<Arc<Wavetable>>>,
    solo: bool,
    sends: [f32; MAX_RETURNS],
    /// The sends as set (see `Channel::base_gain`).
    base_sends: [f32; MAX_RETURNS],
    /// Device and instrument parameters a clip's envelopes hold, with the value
    /// they had before: it comes back when the clip ends.
    envelope_held: [Option<(Param, f32)>; MAX_HELD],
    arrangement: Box<Vec<PlacedClip>>,
    /// The arrangement it played before an edit, fading out under the new one
    /// for `fade.0` more frames (of `fade.1`): no click where the sound changed.
    replaced: Option<Box<Vec<PlacedClip>>>,
    fade: (usize, usize),
    /// Where the playhead last jumped to while playing (see
    /// `render_audio_clip_edges`), and what it left behind, still fading
    /// out: from which beat, for how many frames more, of how many, from
    /// which frame of this block (see [`Step::Tail`]).
    entered: f64,
    left_behind: Option<(f64, usize, usize, usize)>,
    fade_left: Vec<f32>,
    fade_right: Vec<f32>,
    follows_arrangement: bool,
    buffer: Vec<f32>,
    buffer_right: Vec<f32>,
    /// Audio clip output for the current block, mixed after the instrument.
    audio_left: Vec<f32>,
    audio_right: Vec<f32>,
    events: EventQueue,
    /// This block's notes as its instrument gets them (after its MIDI
    /// effects), for the effects that play them (a Vocoder following MIDI),
    /// its own and other tracks'.
    notes: EventQueue,
    /// What its notes go through before the instrument.
    midi_fx: crate::midi_fx::MidiChain,
    /// Pitch bend and modulation wheel for the built-in instruments.
    expression: Expression,
    /// The value each controller was last given by a clip's lanes (NaN: none
    /// did since it was last at rest), by [`MidiControl::index`].
    controls_sent: [f32; MIDI_CONTROLS],
    armed: bool,
    /// Plays the audio input instead of its clips.
    monitor: bool,
    /// The channels of the input it plays.
    input: crate::input::InputChannels,
    /// Session slot being recorded into.
    recording: Option<usize>,
    record_start: f64,
    /// Live notes being captured: (start beat, velocity) per pitch.
    held: [Option<(f64, f32)>; 128],
    /// The sustain pedal is down; keys let go meanwhile wait in `sustained`.
    pedal: bool,
    sustained: [bool; 128],
    /// The track (by id; 0 for none) whose sound it plays too, after that
    /// one's effects and before its fader (see [`Command::SetAudioFrom`]).
    audio_from: u32,
    /// Which of that track's drum sounds it takes instead (see [`Command::SetSoundsFrom`]).
    sounds_from: u16,
    /// This block's sound on its way into its group (panned, at its fader),
    /// for the group to add up; first, the drum sounds it takes.
    out_left: Vec<f32>,
    out_right: Vec<f32>,
    /// What its sends take this block (after its fader, before panning, late
    /// as the returns need it), and the fader's gain on it.
    send_left: Vec<f32>,
    send_right: Vec<f32>,
    gain_now: f32,
    /// What the sequencer and automation asked of it this block, done (in
    /// that order) as it is processed, on whichever thread: see [`Step`].
    steps: [Step; MAX_STEPS],
    steps_len: usize,
    params: [(usize, f32); MAX_PARAMS],
    params_len: usize,
}

/// What plays on a track: a session clip (its slot, from when) or the arrangement.
#[derive(Clone, Copy)]
struct Playing {
    slot: Option<usize>,
    launch_beat: f64,
    arrangement: bool,
}

/// One thing the sequencer asks of a track in a block: its notes or its audio
/// clips over a stretch of it (as they play then), or stopping its notes.
#[derive(Clone, Copy)]
enum Step {
    Notes { from: f64, to: f64, timing: Timing, play: Playing },
    Audio { frames: (usize, usize), beat: f64, beats_per_sample: f64, tempo: f64, play: Playing, entered: f64 },
    /// What the arrangement's audio was playing at `beat` when the playhead
    /// left it, going on over `frames` as it fades out (`fade`: frames left
    /// of it at the first, of how many).
    Tail { frames: (usize, usize), beat: f64, beats_per_sample: f64, tempo: f64, fade: (usize, usize) },
    AllNotesOff { frame: usize },
}

/// Steps a track keeps for a block (more are done at once); a block has a few
/// per loop jump and launch.
const MAX_STEPS: usize = 16;
/// Instrument parameters automation sets in a block, kept likewise.
const MAX_PARAMS: usize = 32;

fn is_permutation(order: &[usize]) -> bool {
    let mut seen = [false; MAX_TRACKS];
    order.len() == MAX_TRACKS && order.iter().all(|&o| o < MAX_TRACKS && !std::mem::replace(&mut seen[o], true))
}

/// Sends the notes still held on a track to the UI, ending them at `end`.
fn flush_held(track: &mut Track, index: usize, end: f64, recorded: &mut Producer<RecordedNote>) {
    for (pitch, held) in track.held.iter_mut().enumerate() {
        if let Some((start, velocity)) = held.take() {
            let length = (end - start).max(0.05);
            let _ = recorded.push(RecordedNote { track: index, pitch: pitch as u8, velocity, start, length });
        }
    }
}

impl Track {
    fn new(sample_rate: f32) -> Self {
        Self {
            channel: Channel::new(),
            slots: Default::default(),
            playing: None,
            launch_beat: 0.0,
            switch_beat: 0.0,
            queued: Queued::Nothing,
            follow: [crate::follow::Follow::default(); NUM_SCENES],
            due: None,
            instrument: Instrument::new(InstrumentKind::Synth(Default::default()), sample_rate),
            samples: Box::default(),
            tables: Box::default(),
            solo: false,
            sends: [0.0; MAX_RETURNS],
            base_sends: [0.0; MAX_RETURNS],
            envelope_held: [None; MAX_HELD],
            arrangement: Box::default(),
            replaced: None,
            entered: f64::NEG_INFINITY,
            left_behind: None,
            fade: (0, 0),
            fade_left: vec![0.0; MAX_BLOCK],
            fade_right: vec![0.0; MAX_BLOCK],
            follows_arrangement: true,
            buffer: vec![0.0; MAX_BLOCK],
            buffer_right: vec![0.0; MAX_BLOCK],
            audio_left: vec![0.0; MAX_BLOCK],
            audio_right: vec![0.0; MAX_BLOCK],
            events: Vec::with_capacity(MAX_EVENTS),
            notes: Vec::with_capacity(MAX_EVENTS),
            midi_fx: crate::midi_fx::MidiChain::new(MAX_EVENTS),
            expression: Expression::default(),
            controls_sent: [f32::NAN; MIDI_CONTROLS],
            armed: false,
            monitor: false,
            input: Default::default(),
            recording: None,
            record_start: 0.0,
            held: [None; 128],
            pedal: false,
            sustained: [false; 128],
            audio_from: 0,
            sounds_from: 0,
            out_left: vec![0.0; MAX_BLOCK],
            out_right: vec![0.0; MAX_BLOCK],
            send_left: vec![0.0; MAX_BLOCK],
            send_right: vec![0.0; MAX_BLOCK],
            gain_now: 0.0,
            steps: [Step::AllNotesOff { frame: 0 }; MAX_STEPS],
            steps_len: 0,
            params: [(0, 0.0); MAX_PARAMS],
            params_len: 0,
        }
    }

    /// What plays on it now.
    fn now(&self) -> Playing {
        Playing { slot: self.playing, launch_beat: self.launch_beat, arrangement: self.follows_arrangement }
    }

    /// Keeps `step` for when the track is processed.
    fn step(&mut self, step: Step, tempo_lane: Option<&AutomationLane>) {
        if self.steps_len == MAX_STEPS {
            self.run_steps(tempo_lane);
        }
        self.steps[self.steps_len] = step;
        self.steps_len += 1;
    }

    /// Does the steps kept, in order.
    fn run_steps(&mut self, tempo_lane: Option<&AutomationLane>) {
        for k in 0..self.steps_len {
            match self.steps[k] {
                Step::Notes { from, to, timing, play } => self.collect_notes(play, from, to, &timing),
                Step::Audio { frames, beat, beats_per_sample, tempo, play, entered } => self.render_audio(play, frames, beat, beats_per_sample, tempo, tempo_lane, entered),
                Step::Tail { frames, beat, beats_per_sample, tempo, fade } => self.render_tail(frames, beat, beats_per_sample, tempo, tempo_lane, fade),
                Step::AllNotesOff { frame } => push_event(&mut self.events, frame, Event::AllNotesOff),
            }
        }
        self.steps_len = 0;
    }

    /// Sets an instrument parameter when the track is processed (setting one
    /// can take a while: the instrument works out what follows from it).
    fn set_param(params: &mut [(usize, f32); MAX_PARAMS], len: &mut usize, instrument: &mut Instrument, index: usize, value: f32) {
        if *len == MAX_PARAMS {
            Self::apply_params(params, len, instrument);
        }
        params[*len] = (index, value);
        *len += 1;
    }

    fn apply_params(params: &[(usize, f32); MAX_PARAMS], len: &mut usize, instrument: &mut Instrument) {
        for &(index, value) in &params[..*len] {
            instrument.set_param(index, value);
        }
        *len = 0;
    }

    /// Queues the note-ons that start in the beat range `[from, to)`, and the
    /// controllers the clips' lanes move.
    fn collect_notes(&mut self, play: Playing, from: f64, to: f64, timing: &Timing) {
        let mut present = [false; MIDI_CONTROLS];
        let sent = &mut self.controls_sent;
        if let Some(slot) = play.slot {
            if let Some(PlayClip::Midi(clip)) = self.slots[slot].as_deref() {
                schedule_notes(clip, play.launch_beat, 0, from, to, f64::INFINITY, timing, &mut self.events);
                schedule_controls(clip, play.launch_beat, f64::INFINITY, from, to, timing, &mut present, sent, &mut self.events);
            }
        } else if play.arrangement {
            for placed in self.arrangement.iter() {
                let PlayClip::Midi(clip) = &placed.clip else { continue };
                let (start, end) = (from.max(placed.start), to.min(placed.end()));
                if start < end {
                    // Cut at the loop's end, where the transport jumps back: they end by
                    // themselves, and notes played live go on sounding across it.
                    schedule_notes(clip, placed.start, copy_salt(placed.start), start, end, placed.end().min(timing.loop_end), timing, &mut self.events);
                    schedule_controls(clip, placed.start, placed.end(), from, to, timing, &mut present, sent, &mut self.events);
                }
            }
        }
        // On the grid: what no clip holds any more goes back to rest.
        if timing.grid && from == timing.segment_beat && to > from {
            for (index, sent) in self.controls_sent.iter_mut().enumerate() {
                if sent.is_nan() || present[index] {
                    continue;
                }
                *sent = f32::NAN;
                if let Some(value) = MidiControl::from_index(index).and_then(|c| c.rest().map(|v| (c, v))) {
                    push_event(&mut self.events, timing.frame(from), Event::Control { controller: value.0.into(), pitch: 0, value: value.1 });
                }
            }
        }
    }

    /// Renders the audio clips sounding during frames `[from, to)`, where `beat`
    /// is the transport position at `from`.
    fn render_audio(&mut self, play: Playing, (from, to): (usize, usize), beat: f64, beats_per_sample: f64, tempo: f64, tempo_lane: Option<&AutomationLane>, entered: f64) {
        if to <= from {
            return;
        }
        let (left, right) = (&mut self.audio_left, &mut self.audio_right);
        if let Some(slot) = play.slot {
            if let Some(PlayClip::Audio(clip, sample)) = self.slots[slot].as_deref() {
                let frames = (from, to);
                render_audio_clip(clip, sample, play.launch_beat, f64::INFINITY, (false, false), frames, beat, beats_per_sample, tempo, tempo_lane, left, right);
            }
        } else if play.arrangement {
            let end = beat + (to - from) as f64 * beats_per_sample;
            // Half a cross-fade either side, for clips playing on past their edges.
            let margin = CROSSFADE * tempo / 60.0;
            let sounding = |placed: &PlacedClip| placed.start - margin < end && placed.end() + margin > beat;
            for placed in self.arrangement.iter() {
                let PlayClip::Audio(clip, sample) = &placed.clip else { continue };
                if sounding(placed) {
                    let frames = (from, to);
                    render_audio_clip_edges(clip, sample, placed.start, placed.end(), placed.joined, false, entered, frames, beat, beats_per_sample, tempo, tempo_lane, left, right);
                }
            }
            // Just edited: what played before fades out as the new fades in.
            if let Some(old) = self.replaced.as_deref().filter(|_| self.fade.0 > 0) {
                let (fl, fr) = (&mut self.fade_left, &mut self.fade_right);
                fl[from..to].fill(0.0);
                fr[from..to].fill(0.0);
                for placed in old.iter() {
                    let PlayClip::Audio(clip, sample) = &placed.clip else { continue };
                    if sounding(placed) {
                        render_audio_clip(clip, sample, placed.start, placed.end(), placed.joined, (from, to), beat, beats_per_sample, tempo, tempo_lane, fl, fr);
                    }
                }
                let (remaining, total) = &mut self.fade;
                for k in from..to {
                    let g = *remaining as f32 / (*total).max(1) as f32;
                    left[k] = left[k] * (1.0 - g) + fl[k] * g;
                    right[k] = right[k] * (1.0 - g) + fr[k] * g;
                    *remaining = remaining.saturating_sub(1);
                }
            }
        }
    }

    /// See [`Step::Tail`].
    fn render_tail(&mut self, (from, to): (usize, usize), beat: f64, beats_per_sample: f64, tempo: f64, tempo_lane: Option<&AutomationLane>, (remaining, total): (usize, usize)) {
        if to <= from {
            return;
        }
        let (fl, fr) = (&mut self.fade_left, &mut self.fade_right);
        fl[from..to].fill(0.0);
        fr[from..to].fill(0.0);
        let end = beat + (to - from) as f64 * beats_per_sample;
        let margin = CROSSFADE * tempo / 60.0;
        for placed in self.arrangement.iter() {
            let PlayClip::Audio(clip, sample) = &placed.clip else { continue };
            if placed.start - margin < end && placed.end() + margin > beat {
                render_audio_clip(clip, sample, placed.start, placed.end(), placed.joined, (from, to), beat, beats_per_sample, tempo, tempo_lane, fl, fr);
            }
        }
        for k in from..to {
            let g = remaining.saturating_sub(k - from) as f32 / total.max(1) as f32;
            self.audio_left[k] += fl[k] * g;
            self.audio_right[k] += fr[k] * g;
        }
    }

    /// Its playing clip's follow action, if it is time to decide in
    /// `[start, end)`: what it chooses is queued, switching at its own time
    /// (quantized).
    fn follow_action(&mut self, start: f64, end: f64, meter: &crate::meter::Meter, quantize: f64, rng: &mut u64) {
        use crate::follow::{group, next_decision, resolve, FollowTarget};
        let Some(slot) = self.playing else { return };
        let follow = self.follow[slot];
        let Some(clip) = self.slots[slot].as_ref().filter(|_| follow.is_active()) else { return };
        let duration = follow.duration(clip.length(), meter, self.launch_beat);
        let Some(at) = next_decision(self.launch_beat, duration, start).filter(|&at| at < end) else { return };
        let kind = follow.choose(rng);
        let slots = &self.slots;
        let around = group(slot, NUM_SCENES, |s| slots[s].is_some());
        self.queued = match resolve(kind, slot, around, rng) {
            Some(FollowTarget::Launch(next)) => Queued::Slot(next),
            Some(FollowTarget::Stop) => Queued::Stop,
            None => return,
        };
        self.due = Some(launch_boundary(meter, quantize, at));
    }

    fn stop_session_clip(&mut self) {
        self.playing = None;
        self.queued = Queued::Nothing;
        self.instrument.all_notes_off();
        self.release_controls(0);
    }

    /// The controllers its clips moved go back to rest at `frame` (no bend
    /// left stuck when they stop).
    fn release_controls(&mut self, frame: usize) {
        for (index, sent) in self.controls_sent.iter_mut().enumerate() {
            if sent.is_nan() {
                continue;
            }
            *sent = f32::NAN;
            let Some(control) = MidiControl::from_index(index) else { continue };
            if let Some(value) = control.rest() {
                push_event(&mut self.events, frame, Event::Control { controller: control.into(), pitch: 0, value });
            }
        }
    }
}

/// Plays clip `clip`'s controller lanes over `[from, to)` (`origin`: its beat
/// 0, looping; `end`: where it stops), as events, keeping in `sent` what each
/// controller was given: on each lap's start, and on the grid frame (see
/// [`Timing::grid`]), where it marks in `present` the controllers it holds.
#[allow(clippy::too_many_arguments)]
fn schedule_controls(clip: &MidiClip, origin: f64, end: f64, from: f64, to: f64, timing: &Timing, present: &mut [bool; MIDI_CONTROLS], sent: &mut [f32; MIDI_CONTROLS], events: &mut EventQueue) {
    if clip.controls.is_empty() || clip.muted || clip.length < 1e-3 || to <= from {
        return;
    }
    let grid = timing.grid && from == timing.segment_beat;
    let (from, to) = (from.max(origin), to.min(end));
    if to <= from {
        return;
    }
    let grid = grid && from == timing.segment_beat;
    for lane in clip.controls.iter().filter(|l| !l.points.is_empty()) {
        present[lane.control.index()] = true;
    }
    let at = |beat: f64, local: f64, sent: &mut [f32; MIDI_CONTROLS], events: &mut EventQueue| {
        for lane in &clip.controls {
            let Some(value) = lane.value_at(local) else { continue };
            let value = value.clamp(lane.control.min(), 1.0);
            let index = lane.control.index();
            if sent[index].to_bits() != value.to_bits() {
                sent[index] = value;
                push_event(events, timing.frame(beat), Event::Control { controller: lane.control.into(), pitch: 0, value });
            }
        }
    };
    if grid {
        at(from, quantized(from - origin).rem_euclid(clip.length), sent, events);
    }
    // Each lap starts where its lanes do.
    let mut lap = (((from - origin) / clip.length).ceil() as i64).max(0);
    loop {
        let beat = origin + lap as f64 * clip.length;
        if beat >= to {
            break;
        }
        if !(grid && beat == from) {
            at(beat, 0.0, sent, events);
        }
        lap += 1;
    }
}

/// A beat rounded to a 2^-24th: the same lane values whatever blocks the
/// position was added up in.
fn quantized(beat: f64) -> f64 {
    const STEPS: f64 = (1u64 << 24) as f64;
    (beat * STEPS).round() / STEPS
}

pub struct Engine {
    commands: Consumer<Command>,
    /// New responses for Convolution Reverbs, from the handle's builder thread.
    kernels: Option<Consumer<crate::convolution::KernelDelivery>>,
    /// Convolution Reverbs with a response to start or to hand back (0: none, no need to look).
    kernels_busy: usize,
    live: Consumer<LiveNote>,
    recorded: Producer<RecordedNote>,
    /// Controllers moved while recording, for the takes' lanes (none: not kept).
    recorded_controls: Option<Producer<RecordedControl>>,
    garbage: Producer<Garbage>,
    shared: Arc<SharedState>,
    sample_rate: f32,
    tracks: Vec<Track>,
    returns: Vec<Channel>,
    master: Channel,
    playing: bool,
    position: f64,
    start_marker: f64,
    tempo: f64,
    /// Launches wait for this many beats' grid; 4 and over are whole bars (4: one, 8: two).
    quantize: f64,
    meter: crate::meter::Meter,
    /// Each scene's follow action, the scene that launched last (and when),
    /// and one queued, with when it switches if a follow action queued it.
    scene_follow: [crate::follow::Follow; NUM_SCENES],
    scene: Option<(usize, f64)>,
    scene_queued: Option<(usize, Option<f64>)>,
    /// The follow actions' draws (see [`crate::follow::random`]).
    follow_rng: u64,
    loop_enabled: bool,
    loop_start: f64,
    loop_end: f64,
    metronome: bool,
    count_in_bars: f64,
    /// Beats of the count-in under way (its bars, in the signature it starts in).
    count_in_beats: f64,
    /// Beats counted in so far, while counting in.
    counting: Option<f64>,
    click: Click,
    click_buffer: Vec<f32>,
    /// The count-in's voice, if it speaks, and what it is saying.
    spoken: Option<Arc<crate::count::SpokenCount>>,
    speaker: crate::count::Speaker,
    input_track: Option<usize>,
    arrangement_record: bool,
    /// See [`SharedState::laps`].
    laps: u32,
    limit_output: bool,
    /// The song's short-term loudness, as it comes out of the master.
    loudness: crate::dsp::LoudnessMeter,
    /// Frames rendered since the engine started, or the transport did (see [`SUB_BLOCK`]).
    rendered: u64,
    /// The transport started or jumped: automation applies at the next block.
    automate_now: bool,
    swing: (f64, f32),
    /// The project's scale, for the Tuners (see [`Command::SetScale`]).
    scale: u16,
    /// The file the browser is previewing, and where in it (frames of the file).
    preview: Option<(Arc<Sample>, f64)>,
    preview_buffer: Vec<f32>,
    /// The loop the browser is previewing in time (see [`Command::PreviewClip`]),
    /// and its own beat while the transport is stopped.
    preview_clip: Option<(Box<PlayClip>, f64)>,
    preview_left: Vec<f32>,
    preview_right: Vec<f32>,
    /// Where the in-tempo preview read before the loop jumped back, fading
    /// out for that many more frames under where it reads now.
    preview_tail: Option<(f64, usize)>,
    tail_left: Vec<f32>,
    tail_right: Vec<f32>,
    monitor_input: Option<Box<MonitorInput>>,
    /// The group each track plays into (see [`Command::SetGroups`]), and the
    /// order tracks are processed in: the deepest first, so a group has all its
    /// tracks before it runs its own chain.
    parents: [Option<u8>; MAX_TRACKS],
    order: [usize; MAX_TRACKS],
    /// Each track's id, and its sound after its effects (before its fader) in
    /// the last block it was processed: what sidechains listen to.
    ids: [u32; MAX_TRACKS],
    key_left: Vec<Vec<f32>>,
    key_right: Vec<Vec<f32>>,
    /// The same, over the last two cells of the grid (`SUB_BLOCK` frames
    /// each): what a track listening across a loop hears, a cell late.
    late_left: Vec<Vec<f32>>,
    late_right: Vec<Vec<f32>>,
    /// Each track muted this block, itself or by a group (what `audio_from` follows).
    mutes: [bool; MAX_TRACKS],
    /// Delay compensation (see [`Engine::compensate`]): whether it is on, how
    /// much later each track's sound goes on (to its group or the master) and
    /// its sends, each return's, and the metronome's (the whole song's).
    compensating: bool,
    track_delays: Vec<Compensator>,
    send_delays: Vec<Compensator>,
    return_delays: Vec<Compensator>,
    click_delay: Compensator,
    /// The song's delay now (samples).
    latency: usize,
    /// The threads that share each block's tracks with this one, if any (see
    /// [`Engine::set_threads`]).
    workers: Option<crate::workers::Workers>,
    /// Whether the next block is shared among them: only when blocks take long
    /// enough to be worth waking them (alone or shared, the same sound).
    sharing: bool,
    /// How long a block on one thread takes before the next is shared.
    share_above: std::time::Duration,
    /// What waits for what in a shared block (see [`Engine::plan_block`]).
    plan: Box<crate::workers::Plan>,
    /// How long each task has taken lately (ns, smoothed), so shared blocks
    /// start with the costliest: written by the task itself.
    task_cost: Box<[std::sync::atomic::AtomicU64; TASKS]>,
    /// Shared blocks so far (one in [`COST_EVERY`] notes its costs).
    shared_blocks: u32,
}

/// How often a shared block notes what its tasks cost (one block in this many).
const COST_EVERY: u32 = 8;

/// How long the tracks of a block take on one thread before blocks are
/// shared among the workers (see [`Engine::set_threads`]): a song this light
/// doesn't need them, and they sleep.
const SHARE_ABOVE: std::time::Duration = std::time::Duration::from_micros(100);

/// The most a track waits for another (samples): a third of a second at 48 kHz.
pub const MAX_COMPENSATION: usize = 1 << 14;

/// A delay line for compensation: its sound, `delay` samples later.
struct Compensator {
    lines: [Vec<f32>; 2],
    at: usize,
    delay: usize,
    /// Whether the lines hold sound (cleared when the delay changes).
    used: bool,
}

impl Compensator {
    fn new() -> Self {
        // Zeroed pages the system hands over as they are first written.
        Self { lines: [vec![0.0; MAX_COMPENSATION], vec![0.0; MAX_COMPENSATION]], at: 0, delay: 0, used: false }
    }

    /// Sets the delay; what it held goes (a jump either way would be heard
    /// as a click or a repeat).
    fn set(&mut self, delay: usize) {
        let delay = delay.min(MAX_COMPENSATION - 1);
        if delay != self.delay {
            self.delay = delay;
            if self.used {
                self.lines.iter_mut().for_each(|l| l.fill(0.0));
                self.used = false;
            }
        }
    }

    /// `left` and `right` (or only `left`), `delay` samples later.
    fn process(&mut self, left: &mut [f32], right: Option<&mut [f32]>) {
        if self.delay == 0 {
            return;
        }
        self.used = true;
        let mask = MAX_COMPENSATION - 1;
        let start = self.at;
        let run = |line: &mut Vec<f32>, buffer: &mut [f32]| {
            let mut at = start;
            for x in buffer.iter_mut() {
                line[at] = *x;
                *x = line[(at + MAX_COMPENSATION - self.delay) & mask];
                at = (at + 1) & mask;
            }
        };
        run(&mut self.lines[0], left);
        if let Some(right) = right {
            run(&mut self.lines[1], right);
        }
        self.at = (start + left.len()) & mask;
    }
}

/// Gives the sidechained effects of a chain their sources' sound (`key`: a
/// track's, by index).
fn feed_keys<'a>(chain: &mut [ChainSlot], ids: &[u32; MAX_TRACKS], n: usize, key: impl Fn(usize) -> (&'a [f32], &'a [f32])) {
    for slot in chain.iter_mut() {
        let Some(id) = slot.processor.sidechain() else { continue };
        if let Some(source) = ids.iter().position(|&x| x == id && id != 0) {
            let (left, right) = key(source);
            slot.processor.feed_key(&left[..n], &right[..n]);
        }
    }
}

/// What a source that can't be heard this block (gone, or across a loop)
/// gives the effects playing its notes: theirs stop.
const NO_NOTES: [(usize, u8, Event); 1] = [(0, 0, Event::AllNotesOff)];

/// Gives the effects of a chain that play notes (a Vocoder following MIDI)
/// this block's: `own`, the chain's track's (None: a return's or the
/// master's, which have none), or another track's (`notes`: by index, None
/// when it can't be heard this block). Sorted, on their frames.
fn feed_notes<'a>(chain: &mut [ChainSlot], ids: &[u32; MAX_TRACKS], own: Option<&'a EventQueue>, notes: impl Fn(usize) -> Option<&'a EventQueue>) {
    for slot in chain.iter_mut() {
        let Some(source) = slot.processor.follows_notes() else { continue };
        let heard = match source.and_then(|id| track_with(ids, id)) {
            Some(t) => notes(t),
            None if source.is_none() => own,
            None => None,
        };
        slot.processor.feed_notes(heard.map_or(&NO_NOTES[..], |n| n.as_slice()));
    }
}

/// Whether a chain holds a loaded plugin (VST3 or CLAP).
fn hosts_plugin(chain: &[ChainSlot]) -> bool {
    chain.iter().any(|slot| matches!(*slot.processor, EffectProcessor::Plugin(_, Some(_))))
}

// ----- One block, on several threads ---------------------------------------------------
//
// What each part of a block reads, and so what has to wait for what:
//
// - Before the tracks, on the audio thread: commands, automation, the
//   transport, launches and the monitored input; then this block's order,
//   solos and mutes. What the sequencer and automation ask of each track (its
//   notes, its audio clips, its instrument's settings) is kept as its steps.
// - Track t (`process_track`): its steps, its instrument, its effects, then
//   its fader. It also reads
//   - a group: its tracks' sound (`out_*`), so after all of them;
//   - a sidechain or `audio_from` source s (its sound after its effects,
//     `key_*`), and a drum split its source's drum sounds: after s if s comes
//     first in the order (this block's sound), else (a loop, see below) s
//     waits for t, so that it doesn't change while t reads it;
//   - its own delay lines (compensation): its own.
//   A source that can't come first (a loop: a track listening to its own
//   group, to itself, two tracks listening to each other) is heard a fixed
//   `SUB_BLOCK` (64 frames) late, out of its `late_*` copy of the last cell of
//   the grid, and still waits for t: late by the same frames whatever the
//   callbacks are. A drum split across a loop takes nothing.
//   Frozen tracks are tracks playing an audio clip: nothing apart.
// - Return r (`process_return`): the sends of the tracks sending to it, in
//   the order they were processed, and its sidechains' sources: after those.
// - After all of them, on the audio thread: the tracks outside groups and
//   then the returns into the master, in order; the previews, the master's
//   chain and the metronome.
//
// Every edge goes from earlier to later in `order` (returns last), so the
// order alone runs it right on one thread. Sums are always made by one task in
// that order (a group adds its tracks, a return its sends, the audio thread
// the master): the same samples however many threads share the work.

/// What a block's tasks share, read only.
struct Mix {
    n: usize,
    ctx: ProcessContext,
    any_solo: bool,
    soloed: [bool; MAX_TRACKS],
    silenced: [bool; MAX_TRACKS],
    mutes: [bool; MAX_TRACKS],
    ids: [u32; MAX_TRACKS],
    parents: [Option<u8>; MAX_TRACKS],
    order: [usize; MAX_TRACKS],
    apart: [u16; MAX_TRACKS],
    children: [u64; MAX_TRACKS],
    senders: [u64; MAX_RETURNS],
    /// Bit `j` of `late[i]`: track `i` hears track `j` a cell late (a loop).
    late: [u64; MAX_TRACKS],
    /// Frames rendered before this block (see `Engine::rendered`).
    rendered: u64,
    /// Whether each track's, instrument's and device's time is measured
    /// (see [`crate::cpu::Cpu::set_detail`]).
    timing: bool,
}

/// A block's tasks: what they share, and where what they process is (each
/// touched only as the graph above allows).
struct Job {
    mix: Mix,
    tracks: *mut Track,
    returns: *mut Channel,
    key_left: *mut Vec<f32>,
    key_right: *mut Vec<f32>,
    late_left: *mut Vec<f32>,
    late_right: *mut Vec<f32>,
    track_delays: *mut Compensator,
    send_delays: *mut Compensator,
    return_delays: *mut Compensator,
    shared: *const SharedState,
    /// The master's tempo lane, if it has one.
    tempo_lane: *const AutomationLane,
    /// Where tasks note their cost (null: this block they don't).
    task_cost: *const [std::sync::atomic::AtomicU64; TASKS],
}

/// Tasks of a block: each track, then each return.
const TASKS: usize = crate::workers::TASKS;

/// # Safety
/// `job` is a live [`Job`], and `task` runs as the graph above allows.
unsafe fn run_task(job: *const (), task: usize) {
    let job = unsafe { &*(job as *const Job) };
    let started = (!job.task_cost.is_null()).then(std::time::Instant::now);
    if task < MAX_TRACKS {
        unsafe { process_track(job, task) }
    } else {
        unsafe { process_return(job, task - MAX_TRACKS) }
    }
    if let Some(started) = started {
        // Only this task writes its slot, and only the audio thread reads it,
        // after the block: the order of the next blocks, never the sound.
        let slot = unsafe { &(*job.task_cost)[task] };
        let took = started.elapsed().as_nanos().min(u64::MAX as u128) as u64;
        let old = slot.load(std::sync::atomic::Ordering::Relaxed);
        slot.store((old * 3 + took) / 4, std::sync::atomic::Ordering::Relaxed);
    }
}

/// The track whose id is `id`, if any.
fn track_with(ids: &[u32; MAX_TRACKS], id: u32) -> Option<usize> {
    ids.iter().position(|&x| x == id && id != 0)
}

/// Track `index`'s part of the block: its instrument, effects and fader, into
/// its group's input (the audio thread adds the others into the master).
///
/// # Safety
/// Nothing else touches track `index` meanwhile, and the tracks it reads are
/// not being processed (see the graph above).
unsafe fn process_track(job: &Job, index: usize) {
    let mix = &job.mix;
    let (n, ctx) = (mix.n, &mix.ctx);
    let sr = ctx.sample_rate;
    let shared = unsafe { &*job.shared };
    let timing = mix.timing.then_some(&shared.cpu);
    let started = timing.map(|_| std::time::Instant::now());
    // Another track, done or not started (never `index`).
    let other = |t: usize| unsafe { &*job.tracks.add(t) };
    // Where this block sits in its cell of the grid (blocks never cross one),
    // and so where the last cell's same frames are in the late copies.
    let offset = (mix.rendered % SUB_BLOCK) as usize;
    let cell = (mix.rendered / SUB_BLOCK % 2) as usize;
    let last_cell = (1 - cell) * SUB_BLOCK as usize + offset;
    let late = mix.late[index];
    let key = |t: usize| unsafe {
        if late >> t & 1 == 1 {
            (&(&*job.late_left.add(t))[last_cell..], &(&*job.late_right.add(t))[last_cell..])
        } else {
            ((*job.key_left.add(t)).as_slice(), (*job.key_right.add(t)).as_slice())
        }
    };
    let track = unsafe { &mut *job.tracks.add(index) };
    // What automation and the sequencer asked of it.
    Track::apply_params(&track.params, &mut track.params_len, &mut track.instrument);
    track.run_steps(unsafe { job.tempo_lane.as_ref() });
    // A group: its tracks' sound, in the order they were processed.
    if mix.children[index] != 0 {
        for &child in mix.order.iter().filter(|&&c| mix.children[index] >> c & 1 == 1) {
            let child = other(child);
            for i in 0..n {
                track.audio_left[i] += child.out_left[i];
                track.audio_right[i] += child.out_right[i];
            }
        }
    }
    // The drum sounds it takes, or a plugin's outputs (its source came
    // earlier in the order): mono drums on both sides, outputs in stereo.
    let takes = track.sounds_from;
    if takes != 0 {
        let (taken, taken_right) = (&mut track.out_left[..n], &mut track.out_right[..n]);
        taken.fill(0.0);
        taken_right.fill(0.0);
        let source = track_with(&mix.ids, track.audio_from).filter(|&s| s != index && !mix.mutes[s] && late >> s & 1 == 0);
        match source.map(|s| &other(s).instrument) {
            Some(Instrument::Drums(drums)) => {
                for voice in (0..crate::model::DRUM_SOUNDS).filter(|&v| takes >> v & 1 == 1) {
                    for (out, x) in taken.iter_mut().zip(drums.sound(voice)) {
                        *out += x;
                    }
                }
                taken_right.copy_from_slice(taken);
            }
            Some(Instrument::Plugin(_, Some(plugin))) => {
                for bus in (1..16).filter(|&b| takes >> b & 1 == 1) {
                    let Some((l, r)) = plugin.output(bus) else { continue };
                    for ((out, x), (out_r, y)) in taken.iter_mut().zip(l).zip(taken_right.iter_mut().zip(r)) {
                        *out += x;
                        *out_r += y;
                    }
                }
            }
            _ => {}
        }
    }
    if let Instrument::Drums(drums) = &mut track.instrument {
        drums.begin(mix.apart[index]);
    }
    let (left, right) = (&mut track.buffer[..n], &mut track.buffer_right[..n]);
    left.fill(0.0);
    right.fill(0.0);
    track.events.sort_unstable_by_key(|&(frame, rank, _)| (frame, rank));
    if !track.midi_fx.is_empty() {
        let timing = crate::midi_fx::Timing { sample_rate: sr, tempo: ctx.tempo, beat: ctx.beat, beats_per_sample: ctx.beats_per_sample };
        track.midi_fx.process(&mut track.events, n, timing);
    }
    // What its effects playing notes hear: the notes as the instrument gets them.
    track.notes.clear();
    track.notes.extend(track.events.iter().filter(|(_, _, e)| !matches!(e, Event::Control { .. })).map(|&(frame, rank, e)| (frame.min(n - 1), rank, e)));
    track.instrument.set_tempo(ctx.tempo);
    if let Instrument::Plugin(_, Some(plugin)) = &mut track.instrument {
        plugin.set_transport(ctx.tempo, ctx.beat, ctx.beats_per_sample > 0.0, &ctx.meter);
        // What its other outputs play, for the tracks taking them.
        plugin.begin_block();
    }
    let instrument_started = timing.map(|_| std::time::Instant::now());
    let mut cursor = 0;
    for &(frame, _, event) in &track.events {
        let frame = frame.min(n - 1);
        if frame > cursor {
            track.expression.render(&mut track.instrument, sr, mix.rendered + cursor as u64, &track.samples, &track.tables, &mut left[cursor..frame], &mut right[cursor..frame]);
            cursor = frame;
        }
        match event {
            Event::AllNotesOff => track.instrument.all_notes_off(),
            Event::NoteOff { pitch } => track.instrument.note_off(pitch),
            Event::NoteOn { pitch, velocity, gate } => track.instrument.note_on(&track.samples, pitch, velocity, gate),
            Event::Control { controller, pitch, value } => {
                track.expression.control(&mut track.instrument, controller, value);
                track.instrument.control(controller, pitch, value);
            }
        }
    }
    track.expression.render(&mut track.instrument, sr, mix.rendered + cursor as u64, &track.samples, &track.tables, &mut left[cursor..], &mut right[cursor..]);
    track.events.clear();
    if let Some(cpu) = timing {
        cpu.add_instrument(index, crate::cpu::since(instrument_started));
    }

    let channel = &mut track.channel;
    for i in 0..n {
        channel.left[i] = left[i] + track.audio_left[i];
        channel.right[i] = right[i] + track.audio_right[i];
    }
    // The sound of the track it follows, unless that one is muted: the
    // drum sounds it takes, or all of it after its effects.
    let from = track.audio_from;
    if takes != 0 {
        for i in 0..n {
            channel.left[i] += track.out_left[i];
            channel.right[i] += track.out_right[i];
        }
    } else if let Some(source) = track_with(&mix.ids, from).filter(|&s| s != index) {
        if !mix.mutes[source] {
            let (key_left, key_right) = key(source);
            for i in 0..n {
                channel.left[i] += key_left[i];
                channel.right[i] += key_right[i];
            }
        }
    }
    feed_keys(&mut channel.chain, &mix.ids, n, key);
    // Another track's notes, if it came first (across a loop: none).
    let own = &track.notes;
    feed_notes(&mut channel.chain, &mix.ids, Some(own), |t| match t == index {
        true => Some(own),
        false => (late >> t & 1 == 0).then(|| unsafe { &(*job.tracks.add(t)).notes }),
    });
    let analyzer = &shared.analyzer;
    if !channel.run_chain(n, ctx, Target::Track(index), analyzer, timing) {
        shared.fault(Fault::Track(index));
    }
    // What sidechains listening to it hear: after its effects, before its fader.
    // And, kept a cell, what those listening across a loop hear.
    unsafe {
        (&mut *job.key_left.add(index))[..n].copy_from_slice(&channel.left[..n]);
        (&mut *job.key_right.add(index))[..n].copy_from_slice(&channel.right[..n]);
        let now = cell * SUB_BLOCK as usize + offset;
        (&mut *job.late_left.add(index))[now..now + n].copy_from_slice(&channel.left[..n]);
        (&mut *job.late_right.add(index))[now..now + n].copy_from_slice(&channel.right[..n]);
    }

    let audible = !channel.mute && !mix.silenced[index] && (!mix.any_solo || mix.soloed[index]);
    let gain = if audible { channel.gain } else { 0.0 };
    track.gain_now = gain;
    // Post-fader sends, taken before panning, late as the returns need.
    let sends = unsafe { &mut *job.send_delays.add(index) };
    if sends.delay > 0 || track.sends.iter().any(|&amount| amount > 0.0) {
        track.send_left[..n].copy_from_slice(&channel.left[..n]);
        track.send_right[..n].copy_from_slice(&channel.right[..n]);
        sends.process(&mut track.send_left[..n], Some(&mut track.send_right[..n]));
    }
    // Late as the slowest it meets.
    unsafe { &mut *job.track_delays.add(index) }.process(&mut channel.left[..n], Some(&mut channel.right[..n]));
    // Into its group (which comes later in the order).
    if let Some(group) = mix.parents[index] {
        // A group left out by a solo isn't heard, but sidechains
        // listening to it still hear its tracks (as they hear a
        // track's own sound, whatever the solo).
        let unheard_group = mix.any_solo && !mix.soloed[group as usize];
        let into_bus = if !audible && unheard_group && !channel.mute && !mix.silenced[index] { channel.gain } else { gain };
        track.out_left[..n].fill(0.0);
        track.out_right[..n].fill(0.0);
        let peak = channel.mix_into(n, into_bus, &mut track.out_left, &mut track.out_right);
        shared.tracks[index].peak.publish(if audible { peak } else { 0.0 });
    }
    if let Some(cpu) = timing {
        cpu.add_track(index, crate::cpu::since(started));
    }
}

/// Return `index`'s part of the block: its sends in, and its effects.
///
/// # Safety
/// As [`process_track`]: after every track it reads.
unsafe fn process_return(job: &Job, index: usize) {
    let mix = &job.mix;
    let n = mix.n;
    let shared = unsafe { &*job.shared };
    let ret = unsafe { &mut *job.returns.add(index) };
    let timing = mix.timing.then_some(&shared.cpu);
    let started = timing.map(|_| std::time::Instant::now());
    let senders = mix.senders[index];
    for &t in mix.order.iter().filter(|&&t| senders >> t & 1 == 1) {
        let track = unsafe { &*job.tracks.add(t) };
        let (amount, gain) = (track.sends[index], track.gain_now);
        for i in 0..n {
            ret.left[i] += track.send_left[i] * gain * amount;
            ret.right[i] += track.send_right[i] * gain * amount;
        }
    }
    let key = |t: usize| unsafe { ((*job.key_left.add(t)).as_slice(), (*job.key_right.add(t)).as_slice()) };
    feed_keys(&mut ret.chain, &mix.ids, n, key);
    feed_notes(&mut ret.chain, &mix.ids, None, |t| Some(unsafe { &(*job.tracks.add(t)).notes }));
    let analyzer = &shared.analyzer;
    if !ret.run_chain(n, &mix.ctx, Target::Return(index), analyzer, timing) {
        shared.fault(Fault::Return(index));
    }
    unsafe { &mut *job.return_delays.add(index) }.process(&mut ret.left[..n], Some(&mut ret.right[..n]));
    if let Some(cpu) = timing {
        cpu.add_return(index, crate::cpu::since(started));
    }
}

/// The order to process tracks in: every track before the group it plays
/// into, and, where it can be, a sidechain's source before the track that
/// listens to it (so it hears this block; across a loop, a cell late: see
/// `Mix::late`). `wants[i]` has bit `j`
/// set if track `i` listens to track `j`.
fn processing_order(parents: &[Option<u8>; MAX_TRACKS], wants: &[u64; MAX_TRACKS]) -> [usize; MAX_TRACKS] {
    let mut children = [0u64; MAX_TRACKS];
    for (i, p) in parents.iter().enumerate() {
        if let Some(p) = p {
            children[*p as usize] |= 1 << i;
        }
    }
    let ancestor = |a: usize, mut of: usize| {
        let mut steps = 0;
        while let Some(p) = parents[of] {
            if p as usize == a {
                return true;
            }
            of = p as usize;
            steps += 1;
            if steps > MAX_TRACKS {
                break;
            }
        }
        false
    };
    struct Walk {
        state: [u8; MAX_TRACKS],
        order: [usize; MAX_TRACKS],
        len: usize,
    }
    fn visit(i: usize, walk: &mut Walk, children: &[u64; MAX_TRACKS], wants: &[u64; MAX_TRACKS], ancestor: &dyn Fn(usize, usize) -> bool) {
        walk.state[i] = 1;
        // What it needs first: its tracks (always), then what it listens to
        // (unless that holds it: a group can't come before its own tracks).
        for (mask, required) in [(children[i], true), (wants[i], false)] {
            let mut bits = mask;
            while bits != 0 {
                let j = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                if walk.state[j] == 0 && (required || !ancestor(j, i)) {
                    visit(j, walk, children, wants, ancestor);
                }
            }
        }
        walk.state[i] = 2;
        walk.order[walk.len] = i;
        walk.len += 1;
    }
    let mut walk = Walk { state: [0; MAX_TRACKS], order: [0; MAX_TRACKS], len: 0 };
    for i in 0..MAX_TRACKS {
        if walk.state[i] == 0 {
            visit(i, &mut walk, &children, wants, &ancestor);
        }
    }
    walk.order
}

/// Whether each track sounds while some are soloed: soloed itself, inside a
/// soloed group, or a group holding a soloed track.
fn soloed(solo: &[bool; MAX_TRACKS], parents: &[Option<u8>; MAX_TRACKS], order: &[usize; MAX_TRACKS]) -> [bool; MAX_TRACKS] {
    let mut on = *solo;
    // Down: the shallowest first, so a group's solo reaches all its depths.
    for &i in order.iter().rev() {
        if let Some(p) = parents[i] {
            on[i] |= on[p as usize];
        }
    }
    // Up: a soloed track's groups play too (only them, not their other tracks).
    let mut up = [false; MAX_TRACKS];
    for &i in order.iter() {
        if solo[i] || up[i] {
            if let Some(p) = parents[i] {
                up[p as usize] = true;
            }
        }
    }
    std::array::from_fn(|i| on[i] || up[i])
}

impl Engine {
    pub fn new(
        sample_rate: f32,
        commands: Consumer<Command>,
        live: Consumer<LiveNote>,
        recorded: Producer<RecordedNote>,
        garbage: Producer<Garbage>,
    ) -> (Self, Arc<SharedState>) {
        let shared = Arc::new(SharedState::new());
        let engine = Self {
            commands,
            kernels: None,
            kernels_busy: 0,
            live,
            recorded,
            recorded_controls: None,
            garbage,
            shared: shared.clone(),
            sample_rate,
            tracks: (0..MAX_TRACKS).map(|_| Track::new(sample_rate)).collect(),
            returns: (0..MAX_RETURNS).map(|_| Channel::new()).collect(),
            master: Channel::new(),
            playing: false,
            position: 0.0,
            start_marker: 0.0,
            tempo: 120.0,
            quantize: 4.0,
            scene_follow: [crate::follow::Follow::default(); NUM_SCENES],
            scene: None,
            scene_queued: None,
            follow_rng: crate::follow::SEED,
            meter: Default::default(),
            loop_enabled: false,
            loop_start: 0.0,
            loop_end: 16.0,
            metronome: false,
            count_in_bars: 0.0,
            count_in_beats: 0.0,
            counting: None,
            click: Click::new(sample_rate),
            click_buffer: vec![0.0; MAX_BLOCK],
            spoken: None,
            speaker: Default::default(),
            preview: None,
            preview_buffer: vec![0.0; 2 * MAX_BLOCK],
            preview_clip: None,
            preview_left: vec![0.0; MAX_BLOCK],
            preview_right: vec![0.0; MAX_BLOCK],
            preview_tail: None,
            tail_left: vec![0.0; MAX_BLOCK],
            tail_right: vec![0.0; MAX_BLOCK],
            monitor_input: None,
            input_track: None,
            arrangement_record: false,
            laps: 0,
            limit_output: true,
            loudness: crate::dsp::LoudnessMeter::new(sample_rate),
            rendered: 0,
            automate_now: true,
            swing: (0.25, 0.0),
            scale: 0,
            parents: [None; MAX_TRACKS],
            order: std::array::from_fn(|i| i),
            ids: [0; MAX_TRACKS],
            key_left: (0..MAX_TRACKS).map(|_| vec![0.0; MAX_BLOCK]).collect(),
            key_right: (0..MAX_TRACKS).map(|_| vec![0.0; MAX_BLOCK]).collect(),
            late_left: (0..MAX_TRACKS).map(|_| vec![0.0; 2 * SUB_BLOCK as usize]).collect(),
            late_right: (0..MAX_TRACKS).map(|_| vec![0.0; 2 * SUB_BLOCK as usize]).collect(),
            mutes: [false; MAX_TRACKS],
            compensating: true,
            track_delays: (0..MAX_TRACKS).map(|_| Compensator::new()).collect(),
            send_delays: (0..MAX_TRACKS).map(|_| Compensator::new()).collect(),
            return_delays: (0..MAX_RETURNS).map(|_| Compensator::new()).collect(),
            click_delay: Compensator::new(),
            latency: 0,
            workers: None,
            sharing: false,
            share_above: SHARE_ABOVE,
            plan: Box::new(crate::workers::Plan::new()),
            task_cost: Box::new(std::array::from_fn(|_| std::sync::atomic::AtomicU64::new(0))),
            shared_blocks: 0,
        };
        (engine, shared)
    }

    /// Where the new responses of its Convolution Reverbs come from.
    pub(crate) fn set_kernel_queue(&mut self, queue: Consumer<crate::convolution::KernelDelivery>) {
        self.kernels = Some(queue);
    }

    /// Shares every block among the threads, however light (tests).
    #[cfg(test)]
    pub(crate) fn share_always(&mut self) {
        self.share_above = std::time::Duration::ZERO;
    }

    /// Where the controllers moved while recording go (see [`RecordedControl`]).
    pub fn set_control_queue(&mut self, queue: Producer<RecordedControl>) {
        self.recorded_controls = Some(queue);
    }

    /// Gives the Convolution Reverbs the responses built for them, and hands
    /// back to the UI thread those they are done with.
    fn take_kernels(&mut self) {
        // Only once the commands before them are in (a response follows its settings).
        if self.commands.is_empty() {
            while self.garbage.slots() >= GARBAGE_PER_COMMAND {
                let Some(delivery) = self.kernels.as_mut().and_then(|q| q.pop().ok()) else { break };
                let crate::convolution::KernelDelivery { target, index, kernel } = delivery;
                let slot = self.channel(target).and_then(|c| c.chain.get_mut(index));
                let unused = match slot.map(|s| &mut *s.processor) {
                    Some(EffectProcessor::Convolution(fx)) => fx.offer(kernel),
                    _ => Some(kernel),
                };
                if let Some(unused) = unused {
                    self.discard(Garbage::Kernel(unused));
                }
                self.kernels_busy += 1;
            }
        }
        if self.kernels_busy == 0 {
            return;
        }
        let mut busy = 0;
        let channels = self.tracks.iter_mut().map(|t| &mut t.channel).chain(self.returns.iter_mut()).chain(std::iter::once(&mut self.master));
        for channel in channels {
            for slot in channel.chain.iter_mut() {
                if let EffectProcessor::Convolution(fx) = &mut *slot.processor {
                    if self.garbage.slots() > 0 {
                        if let Some(done) = fx.collect() {
                            let _ = self.garbage.push(Garbage::Kernel(done));
                        }
                    }
                    busy += fx.busy() as usize;
                }
            }
        }
        self.kernels_busy = busy;
    }

    /// Monitored tracks play this block of the audio input instead of their clips,
    /// resampled to the output's rate if the input runs at another.
    /// The track (index) whose sound `track` plays (see [`Command::SetAudioFrom`]).
    fn source_of(&self, track: &Track) -> Option<usize> {
        let from = track.audio_from;
        self.ids.iter().position(|&x| x == from && from != 0)
    }

    fn monitor(&mut self, n: usize) {
        let Some(input) = self.monitor_input.as_mut() else { return };
        let channels = input.channels.max(1);
        let ratio = (input.sample_rate / self.sample_rate) as f64;
        let wanted = (n as f64 * ratio).ceil() as usize;
        let queued = input.samples.slots() / channels + input.pending.len() / channels;
        // Input that piled up while nothing listened (or the devices drifted apart)
        // would be heard late: keep only a small cushion against callback jitter.
        if queued > wanted + MONITOR_SLACK {
            let mut skip = queued - wanted - MONITOR_CUSHION;
            let from_pending = skip.min(input.pending.len() / channels);
            input.pending.drain(..from_pending * channels);
            skip -= from_pending;
            if let Ok(chunk) = input.samples.read_chunk(skip * channels) {
                chunk.commit_all();
            }
        }
        if !self.tracks.iter().any(|t| t.monitor) {
            return;
        }
        // Frames this block reads: up to the one after its last position.
        let needed = (input.position + n as f64 * ratio).floor() as usize + 2;
        let room = (input.pending.capacity() - input.pending.len()) / channels;
        let missing = needed.saturating_sub(input.pending.len() / channels).min(room);
        let take = missing.min(input.samples.slots() / channels);
        if let Ok(chunk) = input.samples.read_chunk(take * channels) {
            let (a, b) = chunk.as_slices();
            input.pending.extend_from_slice(a);
            input.pending.extend_from_slice(b);
            chunk.commit_all();
        }
        let pending = &input.pending;
        let frames = pending.len() / channels;
        let position = input.position;
        let tempo_lane = self.master.automation.iter().find(|l| l.param == Param::Tempo && !l.points.is_empty());
        for track in self.tracks.iter_mut().filter(|t| t.monitor) {
            // What its clips play is done first (and replaced).
            track.run_steps(tempo_lane);
            let (from_left, from_right) = track.input.pair(channels);
            let (left, right) = (&mut track.audio_left[..n], &mut track.audio_right[..n]);
            left.fill(0.0);
            right.fill(0.0);
            for i in 0..n {
                let x = position + i as f64 * ratio;
                let j = x as usize;
                if j >= frames {
                    break;
                }
                let next = (j + 1).min(frames - 1);
                let t = (x - j as f64) as f32;
                let (l0, l1) = (pending[j * channels + from_left], pending[next * channels + from_left]);
                let (r0, r1) = (pending[j * channels + from_right], pending[next * channels + from_right]);
                left[i] = l0 + (l1 - l0) * t;
                right[i] = r0 + (r1 - r0) * t;
            }
        }
        let advanced = input.position + n as f64 * ratio;
        let used = (advanced.floor() as usize).min(frames);
        input.pending.drain(..used * channels);
        input.position = if used < advanced.floor() as usize { 0.0 } else { advanced - used as f64 };
    }

    pub fn shared(&self) -> &SharedState {
        &self.shared
    }

    /// Hands something back to the UI thread so it is freed there.
    fn discard(&mut self, garbage: Garbage) {
        // Commands wait while the queue is nearly full (see `process`), so this
        // only frees here if the UI thread stopped collecting for a long while.
        let _ = self.garbage.push(garbage);
    }

    fn channel(&mut self, target: Target) -> Option<&mut Channel> {
        match target {
            Target::Track(i) => self.tracks.get_mut(i).map(|t| &mut t.channel),
            Target::Return(i) => self.returns.get_mut(i),
            Target::Master => Some(&mut self.master),
        }
    }

    fn start_transport(&mut self) {
        // A count-in in progress starts it when it ends.
        if !self.playing && self.counting.is_none() {
            self.playing = true;
            self.position = self.start_marker;
            // The once-a-block things (automation, control rates) on a grid
            // from here, as in an export, wherever the audio device was.
            self.rendered = 0;
            // Whatever plays at random plays the same every time from here,
            // and as exported.
            self.follow_rng = crate::follow::SEED;
            for track in &mut self.tracks {
                match &mut track.instrument {
                    Instrument::SuperSaw(s) => s.reseed(),
                    Instrument::Drums(d) => d.reseed(),
                    Instrument::Kick(k) => k.reseed(),
                    Instrument::Wavetable(w, _) => w.reseed(),
                    Instrument::Modular(m) => m.reseed(),
                    _ => {}
                }
            }
        }
    }

    /// Starts the transport for a recording: after the count-in, if there is one.
    fn start_recording_transport(&mut self) {
        if self.playing || self.counting.is_some() {
            return;
        }
        self.count_in_beats = self.count_in_bars * self.meter.sig_at(self.start_marker).bar();
        if self.count_in_beats > 0.0 {
            self.counting = Some(0.0);
        } else {
            self.start_transport();
        }
    }

    /// The count-in's clicks in a block of `n` frames; the transport starts right
    /// after it (`process` ends the block where the count-in does).
    fn count_in(&mut self, n: usize, beats_per_sample: f64) {
        let Some(done) = self.counting else { return };
        let end = done + n as f64 * beats_per_sample;
        // Counted in the signature where the song will start.
        let sig = self.meter.sig_at(self.start_marker);
        let beat = ((done - 1e-9) / sig.count()).ceil() * sig.count();
        if beat < end && beat < self.count_in_beats - 1e-9 {
            let frame = ((beat - done) / beats_per_sample).round() as usize;
            let downbeat = ((beat / sig.bar()) - (beat / sig.bar()).round()).abs() < 1e-6;
            self.click.trigger(downbeat, frame.min(n - 1));
            // The beat's number in its bar, said from the beat on.
            let bar = (beat / sig.bar() + 1e-6).floor() * sig.bar();
            let number = ((beat - bar) / sig.count()).round() as usize + 1;
            self.speaker.say(number, frame.min(n - 1));
        }
        if end >= self.count_in_beats - 1e-9 {
            self.counting = None;
            self.start_transport();
        } else {
            self.counting = Some(end);
        }
    }

    fn handle(&mut self, command: Command) {
        match command {
            Command::Play => self.start_transport(),
            Command::Stop => {
                if self.playing {
                    self.jumped(self.position, None, 0);
                }
                let end = self.position;
                for (index, track) in self.tracks.iter_mut().enumerate() {
                    flush_held(track, index, end, &mut self.recorded);
                    track.recording = None;
                    track.stop_session_clip();
                }
                self.scene = None;
                self.scene_queued = None;
                self.arrangement_record = false;
                self.playing = false;
                if self.counting.take().is_some() {
                    self.speaker.stop();
                }
                self.position = self.start_marker;
            }
            Command::SetPosition(beat) => {
                if self.playing {
                    self.jumped(self.position, Some(beat.max(0.0)), 0);
                }
                self.start_marker = beat.max(0.0);
                self.position = self.start_marker;
                for track in &mut self.tracks {
                    push_event(&mut track.events, 0, Event::AllNotesOff);
                }
            }
            // NaN would stop the transport for good (clamp keeps it): ignored.
            Command::SetTempo(bpm) if bpm.is_finite() => self.tempo = bpm.clamp(20.0, 999.0),
            Command::SetTempo(_) => {}
            Command::SetMetronome(on) => self.metronome = on,
            Command::SetQuantize(beats) => self.quantize = beats.max(0.0),
            Command::SetMeter(meter) => self.meter = meter,
            Command::SetLoop { enabled, start, end } => {
                self.loop_enabled = enabled && end > start;
                self.loop_start = start.max(0.0);
                self.loop_end = end;
            }
            Command::SetClip { track, slot, clip } => {
                let Some(t) = self.tracks.get_mut(track) else { return };
                if slot >= NUM_SCENES {
                    return;
                }
                let removed = clip.is_none();
                // A clip comes without a follow action (one follows it, see `SetFollow`).
                t.follow[slot] = crate::follow::Follow::default();
                let old = std::mem::replace(&mut t.slots[slot], clip);
                if removed && t.playing == Some(slot) {
                    t.playing = None;
                    t.instrument.all_notes_off();
                }
                if removed && t.queued == Queued::Slot(slot) {
                    t.queued = Queued::Nothing;
                }
                if let Some(old) = old {
                    self.discard(Garbage::Clip(old));
                }
            }
            Command::LaunchClip { track, slot } => {
                let Some(t) = self.tracks.get_mut(track) else { return };
                if slot >= NUM_SCENES {
                    return;
                }
                // Launching an empty slot acts as that track's stop button.
                t.due = None;
                t.queued = if t.slots[slot].is_some() {
                    Queued::Slot(slot)
                } else {
                    Queued::Stop
                };
                if t.queued != Queued::Stop {
                    self.start_transport();
                }
            }
            Command::StopTrack(track) => {
                if let Some(t) = self.tracks.get_mut(track) {
                    t.queued = Queued::Stop;
                    t.due = None;
                }
            }
            Command::SetFollow { track, slot, follow } => {
                if let Some(f) = self.tracks.get_mut(track).and_then(|t| t.follow.get_mut(slot)) {
                    *f = follow;
                }
            }
            Command::SetFollows { track, follow } => {
                if let Some(t) = self.tracks.get_mut(track) {
                    t.follow = follow;
                }
            }
            Command::SetSceneFollows(follow) => self.scene_follow = follow,
            Command::SetSceneFollow { scene, follow } => {
                if let Some(f) = self.scene_follow.get_mut(scene) {
                    *f = follow;
                }
            }
            Command::ReorderTracks(order) => {
                if !is_permutation(&order[..]) {
                    return;
                }
                // Follow each cycle of the permutation with swaps: nothing allocates.
                let mut done = [false; MAX_TRACKS];
                for start in 0..MAX_TRACKS {
                    let mut i = start;
                    while !done[i] {
                        done[i] = true;
                        let from = order[i];
                        if done[from] {
                            break;
                        }
                        self.tracks.swap(i, from);
                        i = from;
                    }
                }
                self.input_track = self.input_track.and_then(|t| order.iter().position(|&o| o == t));
                // The groups follow their tracks.
                let mut moved_to = [0usize; MAX_TRACKS];
                for (new, &old) in order.iter().enumerate() {
                    moved_to[old] = new;
                }
                let old = self.parents;
                self.parents = std::array::from_fn(|i| old[order[i]].map(|p| moved_to[p as usize] as u8));
                let ids = self.ids;
                self.ids = std::array::from_fn(|i| ids[order[i]]);
            }
            Command::SetGroups(parents) => {
                // Only groups that come before their tracks, so nothing loops.
                let valid = parents.iter().enumerate().all(|(i, p)| p.is_none_or(|p| (p as usize) < i));
                if valid {
                    self.parents = parents;
                }
            }
            Command::SetTrackIds(ids) => self.ids = ids,
            Command::SetAudioFrom(sources) => {
                for (track, source) in self.tracks.iter_mut().zip(sources) {
                    track.audio_from = source;
                }
            }
            Command::SetSoundsFrom(sounds) => {
                for (track, sounds) in self.tracks.iter_mut().zip(sounds) {
                    track.sounds_from = sounds;
                }
            }
            Command::SetPluginSidechain { id, source } => {
                let chains = self.tracks.iter_mut().map(|t| &mut t.channel).chain(self.returns.iter_mut()).chain([&mut self.master]);
                for slot in chains.flat_map(|c| c.chain.iter_mut()) {
                    if let EffectProcessor::Plugin(plugin, Some(p)) = &mut *slot.processor {
                        if *plugin == id {
                            p.sidechain = (source != 0).then_some(source);
                        }
                    }
                }
            }
            Command::SetMidiEffects { track, devices } => {
                if let Some(t) = self.tracks.get_mut(track) {
                    t.midi_fx.set(devices);
                }
            }
            Command::LaunchScene(slot) => {
                if slot >= NUM_SCENES {
                    return;
                }
                queue_scene(&mut self.tracks, slot, None);
                self.scene_queued = Some((slot, None));
                self.start_transport();
            }
            Command::StopAllClips => {
                for t in &mut self.tracks {
                    t.queued = Queued::Stop;
                    t.due = None;
                }
                self.scene = None;
                self.scene_queued = None;
            }
            Command::BackToArrangement => {
                self.scene = None;
                self.scene_queued = None;
                for t in &mut self.tracks {
                    if t.playing.is_some() {
                        t.switch_beat = self.position;
                    }
                    t.stop_session_clip();
                    t.follows_arrangement = true;
                }
            }
            Command::SetArrangement { track, mut clips } => {
                let fade = (EDGE_FADE * 1.5 * self.sample_rate as f64) as usize;
                let playing = self.playing;
                let Some(t) = self.tracks.get_mut(track) else { return };
                std::mem::swap(&mut t.arrangement, &mut clips);
                if t.playing.is_none() {
                    // Edits under the playhead must not leave hanging notes.
                    t.instrument.all_notes_off();
                }
                // Audio that was sounding fades out instead of stopping dead.
                let audio = clips.iter().any(|c| matches!(c.clip, PlayClip::Audio(..)));
                if playing && t.playing.is_none() && t.follows_arrangement && audio {
                    t.fade = (fade, fade);
                    if let Some(older) = t.replaced.replace(clips) {
                        self.discard(Garbage::Arrangement(older));
                    }
                } else {
                    self.discard(Garbage::Arrangement(clips));
                }
            }
            Command::SetInstrument { track, mut instrument } => {
                self.forget_held(track, |p| matches!(p, Param::Instrument(_)));
                let Some(t) = self.tracks.get_mut(track) else { return };
                // A new instance is taken whenever one was built for a reason: a
                // plugin's (the UI's handle controls that one, not the running
                // one) or another layout of the same synth (an effect added inside
                // a Wavetable). Otherwise sounding voices are kept and only the
                // parameters change.
                let rebuilt = match &instrument.built {
                    Some(Instrument::Plugin(..)) => true,
                    Some(_) => t.instrument.kind().needs_rebuild(&instrument.kind),
                    None => false,
                };
                if rebuilt || !t.instrument.update(instrument.kind) {
                    let built = match instrument.built.take() {
                        Some(built) => built,
                        // Only reached if a caller skipped `set_instrument`.
                        None => Instrument::new(instrument.kind, self.sample_rate),
                    };
                    // The old instrument leaves in the box, to be freed off this thread.
                    instrument.built = Some(std::mem::replace(&mut t.instrument, built));
                }
                self.discard(Garbage::Instrument(instrument));
            }
            Command::SetWavetables { track, mut tables } => {
                let Some(t) = self.tracks.get_mut(track) else { return };
                std::mem::swap(&mut t.tables, &mut tables);
                self.discard(Garbage::Wavetables(tables));
            }
            Command::SetSamples { track, mut samples } => {
                let Some(t) = self.tracks.get_mut(track) else { return };
                std::mem::swap(&mut t.samples, &mut samples);
                self.discard(Garbage::Samples(samples));
            }
            Command::SetGain { target, gain } => {
                if let Some(c) = self.channel(target) {
                    c.gain = gain.max(0.0);
                    c.base_gain = c.gain;
                }
            }
            Command::SetPan { target, pan } => {
                if let Some(c) = self.channel(target) {
                    c.pan = pan.clamp(-1.0, 1.0);
                    c.base_pan = c.pan;
                }
            }
            Command::SetMute { target, mute } => {
                if let Some(c) = self.channel(target) {
                    c.mute = mute;
                }
            }
            Command::SetSolo { track, solo } => {
                if let Some(t) = self.tracks.get_mut(track) {
                    t.solo = solo;
                }
            }
            Command::SetSend { track, send, amount } => {
                if let Some(t) = self.tracks.get_mut(track) {
                    if let (Some(s), Some(base)) = (t.sends.get(send).copied(), t.base_sends.get_mut(send)) {
                        let _ = s;
                        *base = amount.clamp(0.0, 1.0);
                        t.sends[send] = *base;
                    }
                }
            }
            Command::SetSends { track, sends } => {
                if let Some(t) = self.tracks.get_mut(track) {
                    for (base, amount) in t.base_sends.iter_mut().zip(sends) {
                        *base = amount.clamp(0.0, 1.0);
                    }
                    t.sends = t.base_sends;
                }
            }
            Command::InsertDevice { target, index, slot } => {
                let rejected = match self.channel(target) {
                    Some(c) if c.chain.len() < c.chain.capacity() => {
                        let index = index.min(c.chain.len());
                        c.chain.insert(index, slot);
                        None
                    }
                    _ => Some(slot),
                };
                if let Some(slot) = rejected {
                    self.discard(Garbage::Device(slot));
                }
            }
            Command::RemoveDevice { target, index } => {
                let removed = self
                    .channel(target)
                    .filter(|c| index < c.chain.len())
                    .map(|c| c.chain.remove(index));
                if let Some(slot) = removed {
                    self.discard(Garbage::Device(slot));
                }
            }
            Command::UpdateDevice { target, index, device } => {
                // New settings: what a clip's envelope comes back to.
                if let Target::Track(t) = target {
                    self.forget_held(t, |p| matches!(p, Param::Device { device, .. } if device == index));
                }
                if let Some(slot) = self.channel(target).and_then(|c| c.chain.get_mut(index)) {
                    slot.enabled = device.enabled;
                    slot.processor.set_params(&device.effect);
                }
            }
            Command::ReplaceChain { target, mut chain } => {
                if let Target::Track(t) = target {
                    self.forget_held(t, |p| matches!(p, Param::Device { .. }));
                }
                let Some(c) = self.channel(target) else { return };
                std::mem::swap(&mut c.chain, &mut chain);
                self.discard(Garbage::Chain(chain));
            }
            Command::SetAutomation { target, mut lanes } => {
                let Some(c) = self.channel(target) else { return };
                std::mem::swap(&mut c.automation, &mut lanes);
                self.discard(Garbage::Automation(lanes));
            }
            Command::SetOutputLimit(on) => self.limit_output = on,
            Command::SetCompensation(on) => self.compensating = on,
            Command::SetSwing { amount, grid } => self.swing = (grid.max(1.0 / 64.0), amount.clamp(0.0, 1.0)),
            Command::SetScale(bits) => self.scale = bits & 0xFFF,
            Command::SetArm { track, armed } => {
                let end = self.position;
                if let Some(t) = self.tracks.get_mut(track) {
                    t.armed = armed;
                    if !armed && t.recording.is_none() {
                        flush_held(t, track, end, &mut self.recorded);
                    }
                }
            }
            Command::SetInputTrack(track) => self.input_track = track,
            Command::SetMonitorInput(mut input) => {
                std::mem::swap(&mut self.monitor_input, &mut input);
                if let Some(old) = input {
                    self.discard(Garbage::Monitor(old));
                }
            }
            Command::SetMonitor { track, on, input } => {
                if let Some(t) = self.tracks.get_mut(track) {
                    t.monitor = on;
                    t.input = input;
                }
            }
            Command::RecordClip { track, slot } => {
                if let Some(t) = self.tracks.get_mut(track) {
                    if slot < NUM_SCENES && t.slots[slot].is_none() {
                        t.queued = Queued::Record(slot);
                        self.start_recording_transport();
                    }
                }
            }
            Command::StopRecording(track) => {
                let end = self.position;
                if let Some(t) = self.tracks.get_mut(track) {
                    if let Some(slot) = t.recording.take() {
                        flush_held(t, track, end, &mut self.recorded);
                        // Keep looping from where the take began once its clip arrives.
                        t.playing = Some(slot);
                        t.launch_beat = t.record_start;
                    }
                }
            }
            Command::SetArrangementRecord(on) => {
                if !on {
                    let end = self.position;
                    for (index, t) in self.tracks.iter_mut().enumerate() {
                        if t.recording.is_none() {
                            flush_held(t, index, end, &mut self.recorded);
                        }
                    }
                }
                self.arrangement_record = on;
                if on {
                    self.start_recording_transport();
                }
            }
            Command::SetCountIn(bars) => self.count_in_bars = bars.max(0.0),
            Command::SetSpokenCount(count) => {
                self.speaker = Default::default();
                if let Some(old) = std::mem::replace(&mut self.spoken, count) {
                    self.discard(Garbage::Count(old));
                }
            }
            Command::PreviewSample(sample) => {
                self.stop_previews();
                self.preview = sample.map(|s| (s, 0.0));
            }
            Command::PreviewClip(clip) => {
                self.stop_previews();
                self.preview_clip = clip.map(|c| (c, 0.0));
            }
            Command::PreviewNote {
                track,
                pitch,
                velocity,
            } => {
                let gate = (0.3 * self.sample_rate) as u32;
                if let Some(t) = self.tracks.get_mut(track) {
                    push_event(&mut t.events, 0, Event::NoteOn { pitch, velocity, gate });
                }
            }
        }
    }

    /// Plays a live note on the armed tracks (or the input track if none is armed)
    /// and captures it on tracks that are recording.
    fn handle_live(&mut self, note: LiveNote) {
        let any_armed = self.tracks.iter().any(|t| t.armed);
        let input = self.input_track;
        let beat = self.position;
        let arrangement_record = self.playing && self.arrangement_record;
        let pitch = note.pitch.min(127);
        for (index, track) in self.tracks.iter_mut().enumerate() {
            let routed = if any_armed { track.armed } else { input == Some(index) };
            if !routed {
                continue;
            }
            if let Some(controller) = note.controller {
                // The sustain pedal: keys let go while it is down sound on until it
                // comes up, and are recorded that long.
                if controller == Controller::Cc(SUSTAIN_PEDAL) {
                    let down = note.velocity >= 0.5;
                    if track.pedal && !down {
                        for held in 0..128u8 {
                            if std::mem::take(&mut track.sustained[held as usize]) {
                                push_event(&mut track.events, 0, Event::NoteOff { pitch: held });
                                capture_end(&mut track.held, &mut self.recorded, index, held, beat);
                            }
                        }
                    }
                    track.pedal = down;
                }
                push_event(&mut track.events, 0, Event::Control { controller, pitch, value: note.velocity });
                // Into the take's lanes, as notes are.
                let capturing = self.playing && (track.recording.is_some() || (arrangement_record && track.armed));
                if let (true, Some(control), Some(queue)) = (capturing, controller.lane(), self.recorded_controls.as_mut()) {
                    let _ = queue.push(RecordedControl { track: index, control, value: note.velocity.clamp(control.min(), 1.0), beat });
                }
                continue;
            }
            if note.velocity > 0.0 {
                // A key still sounding from the pedal, struck again: that note ends here.
                if std::mem::take(&mut track.sustained[pitch as usize]) {
                    push_event(&mut track.events, 0, Event::NoteOff { pitch });
                    capture_end(&mut track.held, &mut self.recorded, index, pitch, beat);
                }
                push_event(&mut track.events, 0, Event::NoteOn { pitch, velocity: note.velocity, gate: HELD });
                let capturing = self.playing && (track.recording.is_some() || (arrangement_record && track.armed));
                if capturing {
                    track.held[pitch as usize] = Some((beat, note.velocity));
                }
            } else if track.pedal {
                track.sustained[pitch as usize] = true;
            } else {
                push_event(&mut track.events, 0, Event::NoteOff { pitch });
                capture_end(&mut track.held, &mut self.recorded, index, pitch, beat);
            }
        }
    }

    /// Renders interleaved frames into `out`.
    pub fn process(&mut self, out: &mut [f32], channels: usize) {
        let started = std::time::Instant::now();
        flush_denormals();
        for t in &mut self.tracks {
            t.events.clear();
        }
        let (position, playing) = (self.position, self.playing);
        // Only while what they replace can go back to the UI thread to be
        // freed: the rest wait for the next callback (freeing here could take
        // milliseconds with a big session).
        while self.garbage.slots() >= GARBAGE_PER_COMMAND {
            let Ok(command) = self.commands.pop() else { break };
            self.handle(command);
        }
        if self.position != position || self.playing != playing {
            self.automate_now = true;
        }
        // Arrangements done fading out go back to be freed off this thread.
        for i in 0..self.tracks.len() {
            if self.tracks[i].fade.0 == 0 && self.garbage.slots() > 0 {
                if let Some(old) = self.tracks[i].replaced.take() {
                    self.discard(Garbage::Arrangement(old));
                }
            }
        }
        self.take_kernels();
        while let Ok(note) = self.live.pop() {
            self.handle_live(note);
        }
        self.compensate();

        let frames = out.len() / channels;
        let mut done = 0;
        while done < frames {
            let to_boundary = (SUB_BLOCK - self.rendered % SUB_BLOCK) as usize;
            let mut n = (frames - done).min(MAX_BLOCK).min(to_boundary);
            // A count-in ends a block where it ends, so the transport starts on time.
            if let Some(counted) = self.counting {
                let bps = self.tempo / 60.0 / self.sample_rate as f64;
                let left = ((self.count_in_beats - counted) / bps).ceil() as usize;
                n = n.min(left.max(1));
            }
            self.render_block(n);
            self.rendered += n as u64;
            let (left, right) = (&self.master.left, &self.master.right);
            for i in 0..n {
                let frame = &mut out[(done + i) * channels..(done + i + 1) * channels];
                match channels {
                    1 => frame[0] = 0.5 * (left[i] + right[i]),
                    _ => {
                        frame[0] = left[i];
                        frame[1] = right[i];
                        frame[2..].fill(0.0);
                    }
                }
            }
            done += n;
        }
        self.publish();
        if frames > 0 {
            self.shared.cpu.record(started.elapsed(), std::time::Duration::from_secs_f64(frames as f64 / self.sample_rate as f64));
        }
    }

    /// Delay compensation. An effect that sounds late (a limiter looking
    /// ahead, a plugin, the Tuner) would put its track behind the rest: every
    /// track's sound waits for the slowest of those it meets where they meet
    /// (in its group, or at the master), and its sends wait for the slowest
    /// track's, so each return gets them all together. The song comes out
    /// that much later, and the metronome with it.
    fn compensate(&mut self) {
        let chain = |c: &Channel| c.chain.iter().filter(|s| s.enabled).map(|s| s.processor.latency()).sum::<usize>();
        // What reaches each track (its instrument's, or its group's tracks'),
        // and how late it comes out of its effects: a group's tracks first.
        let order = processing_order(&self.parents, &[0; MAX_TRACKS]);
        let (mut input, mut out) = ([0usize; MAX_TRACKS], [0usize; MAX_TRACKS]);
        for &i in &order {
            input[i] = input[i].max(self.tracks[i].instrument.latency());
            // Taking a plugin's outputs: as late as that plugin sounds.
            if self.tracks[i].sounds_from != 0 {
                if let Some(source) = self.source_of(&self.tracks[i]).filter(|&s| s != i) {
                    input[i] = input[i].max(self.tracks[source].instrument.latency());
                }
            }
            out[i] = input[i] + chain(&self.tracks[i].channel);
            if let Some(group) = self.parents[i] {
                input[group as usize] = input[group as usize].max(out[i]);
            }
        }
        let slowest = (0..MAX_TRACKS).filter(|&i| self.parents[i].is_none()).map(|i| out[i]).max().unwrap_or(0);
        let slowest_return = self.returns.iter().map(chain).max().unwrap_or(0);
        let on = self.compensating;
        let wait = |until: usize, at: usize| if on { until.saturating_sub(at) } else { 0 };
        for i in 0..MAX_TRACKS {
            let until = match self.parents[i] {
                Some(group) => input[group as usize],
                None => slowest + slowest_return,
            };
            self.track_delays[i].set(wait(until, out[i]));
            self.send_delays[i].set(wait(slowest, out[i]));
        }
        for (delay, ret) in self.return_delays.iter_mut().zip(&self.returns) {
            delay.set(wait(slowest_return, chain(ret)));
        }
        self.latency = if on { slowest + slowest_return + chain(&self.master) } else { 0 };
        self.click_delay.set(self.latency);
        self.shared.compensation.store(self.latency as f64 / self.sample_rate as f64);
    }

    /// Shares each block's tracks and returns among `threads` threads: the one
    /// calling [`Engine::process`] and `threads - 1` workers started now (1:
    /// all on that one, as an export does), whenever blocks take long enough
    /// to need them. The sound is the same, sample for sample. Call it off the
    /// audio thread, before the engine goes there.
    ///
    /// For an engine no sound card calls (an export, a test): the workers
    /// run as any thread does. See [`Engine::set_device_threads`].
    pub fn set_threads(&mut self, threads: usize) {
        self.set_threads_with(threads, None);
    }

    /// [`Engine::set_threads`], with something each worker runs as it starts.
    pub fn set_threads_with(&mut self, threads: usize, init: Option<crate::workers::WorkerInit>) {
        self.start_workers(threads, init, false);
    }

    /// [`Engine::set_threads_with`] for the engine a sound card's thread
    /// calls: the workers run at that thread's priority.
    pub fn set_device_threads(&mut self, threads: usize, init: Option<crate::workers::WorkerInit>) {
        self.start_workers(threads, init, true);
    }

    fn start_workers(&mut self, threads: usize, init: Option<crate::workers::WorkerInit>, urgent: bool) {
        self.workers = (threads > 1).then(|| crate::workers::Workers::new(threads, init, urgent)).filter(|w| w.threads() > 1);
    }

    /// Threads each block is shared among.
    pub fn threads(&self) -> usize {
        self.workers.as_ref().map_or(1, |w| w.threads())
    }

    /// Tracks and returns the other threads have processed so far.
    pub fn helped(&self) -> u64 {
        self.workers.as_ref().map_or(0, |w| w.helped())
    }

    /// What this block's tasks wait for (see the graph above `Mix`): a track
    /// for its group's tracks and for what it listens to, or what listens to
    /// it for it (across a loop it hears it a cell late); a return for its
    /// senders and its sidechains' sources. Tracks and returns with plugins
    /// stay on the audio thread: a plugin may expect every call from one thread.
    fn plan_block(&mut self, wants: &[u64; MAX_TRACKS], children: &[u64; MAX_TRACKS], senders: &[u64; MAX_RETURNS]) {
        use crate::workers::Mask;
        let plan = &mut *self.plan;
        let mut at = [0usize; MAX_TRACKS];
        for (k, &t) in self.order.iter().enumerate() {
            at[t] = k;
            plan.queue[k] = t as u8;
        }
        for r in 0..MAX_RETURNS {
            plan.queue[MAX_TRACKS + r] = (MAX_TRACKS + r) as u8;
        }
        plan.deps = [0; TASKS];
        plan.pinned = 0;
        for i in 0..MAX_TRACKS {
            plan.deps[i] |= children[i] as Mask;
            let mut bits = wants[i] & !(1 << i);
            while bits != 0 {
                let j = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                if at[j] < at[i] {
                    plan.deps[i] |= 1 << j;
                } else {
                    plan.deps[j] |= 1 << i;
                }
            }
            let track = &self.tracks[i];
            if matches!(track.instrument, Instrument::Plugin(_, Some(_))) || hosts_plugin(&track.channel.chain) {
                plan.pinned |= 1 << i;
            }
        }
        for (r, ret) in self.returns.iter().enumerate() {
            let mut deps = senders[r] as Mask;
            for id in ret.chain.iter().filter_map(|slot| slot.processor.sidechain()) {
                if let Some(source) = track_with(&self.ids, id) {
                    deps |= 1 << source;
                }
            }
            plan.deps[MAX_TRACKS + r] = deps;
            if hosts_plugin(&ret.chain) {
                plan.pinned |= 1 << (MAX_TRACKS + r);
            }
        }
        // The costliest tracks first, each after those it waits for: a long
        // one started late would end the block alone. Any order sounds the
        // same (each task waits for what it reads); untimed, the song's order.
        let cost = |t: usize| self.task_cost[t].load(std::sync::atomic::Ordering::Relaxed);
        let mut by_cost = self.order;
        by_cost.sort_unstable_by_key(|&t| (std::cmp::Reverse(cost(t)), at[t]));
        let (mut placed, mut taken): (Mask, u64) = (0, 0);
        for k in 0..MAX_TRACKS {
            let ready = (0..MAX_TRACKS).find(|&p| taken >> p & 1 == 0 && plan.deps[by_cost[p]] & !placed == 0);
            // Something is always ready (the song's order is valid); if not, the next one.
            let p = ready.unwrap_or_else(|| (0..MAX_TRACKS).find(|&p| taken >> p & 1 == 0).unwrap_or(k));
            taken |= 1 << p;
            placed |= 1 << by_cost[p];
            plan.queue[k] = by_cost[p] as u8;
        }
    }

    /// How late the song comes out of the effects (samples): see [`Engine::compensate`].
    pub fn latency(&self) -> usize {
        self.latency
    }

    /// Ends the browser's previews, the file and the loop.
    fn stop_previews(&mut self) {
        if let Some((old, _)) = self.preview.take() {
            self.discard(Garbage::Sample(old));
        }
        if let Some((old, _)) = self.preview_clip.take() {
            self.discard(Garbage::Clip(old));
        }
    }

    fn render_block(&mut self, n: usize) {
        // On the sub-block's frame (the same frames whatever the callbacks
        // are), or at once when the transport has just started or moved. Before
        // the tempo is read: the whole sub-block plays at the tempo automated
        // there, however the callbacks cut it.
        let playing = self.playing;
        if playing && (self.rendered % SUB_BLOCK == 0 || self.automate_now) {
            self.automate_now = false;
            self.apply_automation();
        }
        let beats_per_sample = self.tempo / 60.0 / self.sample_rate as f64;
        let ctx = ProcessContext {
            sample_rate: self.sample_rate,
            tempo: self.tempo,
            beat: self.position,
            beats_per_sample: if self.playing { beats_per_sample } else { 0.0 },
            scale: self.scale,
            meter: self.meter,
        };
        for track in &mut self.tracks {
            track.audio_left[..n].fill(0.0);
            track.audio_right[..n].fill(0.0);
        }
        // A transport the count-in starts at the end of this block plays from the next.
        self.count_in(n, beats_per_sample);
        if playing {
            self.sequence(n, beats_per_sample);
        }
        self.tails(n, beats_per_sample);
        self.monitor(n);

        for channel in self.returns.iter_mut().chain([&mut self.master]) {
            channel.left[..n].fill(0.0);
            channel.right[..n].fill(0.0);
        }

        // Which tracks each listens to (sidechains), to process those first.
        let mut wants = [0u64; MAX_TRACKS];
        for (i, track) in self.tracks.iter().enumerate() {
            for id in track.channel.chain.iter().filter_map(|slot| slot.processor.sidechain()).chain(Some(track.audio_from)) {
                if let Some(source) = self.ids.iter().position(|&x| x == id && id != 0) {
                    wants[i] |= 1 << source;
                }
            }
        }
        self.order = processing_order(&self.parents, &wants);
        // What can't come first (loops): heard a cell late.
        let mut at = [0usize; MAX_TRACKS];
        for (k, &t) in self.order.iter().enumerate() {
            at[t] = k;
        }
        let late: [u64; MAX_TRACKS] = std::array::from_fn(|i| {
            let mut bits = wants[i];
            let mut late = 0;
            while bits != 0 {
                let j = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                if at[j] >= at[i] {
                    late |= 1 << j;
                }
            }
            late
        });
        let any_solo = self.tracks.iter().any(|t| t.solo);
        let solo: [bool; MAX_TRACKS] = std::array::from_fn(|i| self.tracks[i].solo);
        let soloed = soloed(&solo, &self.parents, &self.order);
        // A track in a muted group (at any depth) is silent, its sends too: muting
        // a bus silences all of it.
        let silenced: [bool; MAX_TRACKS] = std::array::from_fn(|i| {
            let mut parent = self.parents[i];
            let mut depth = 0;
            while let Some(group) = parent.filter(|_| depth < MAX_TRACKS) {
                if self.tracks[group as usize].channel.mute {
                    return true;
                }
                parent = self.parents[group as usize];
                depth += 1;
            }
            false
        });
        for (mute, track) in self.mutes.iter_mut().zip(&self.tracks) {
            *mute = track.channel.mute;
        }
        for (i, mute) in self.mutes.iter_mut().enumerate() {
            *mute |= silenced[i];
        }
        // The drum sounds other tracks take, out of each drum machine's output.
        let mut apart = [0u16; MAX_TRACKS];
        for (i, track) in self.tracks.iter().enumerate() {
            if let Some(source) = self.source_of(track).filter(|&s| s != i && track.sounds_from != 0) {
                apart[source] |= track.sounds_from;
            }
        }
        // Each group's tracks, and the tracks sending to each return.
        let mut children = [0u64; MAX_TRACKS];
        for (i, p) in self.parents.iter().enumerate() {
            if let Some(p) = p {
                children[*p as usize] |= 1 << i;
            }
        }
        let senders: [u64; MAX_RETURNS] = std::array::from_fn(|r| {
            self.tracks.iter().enumerate().filter(|(_, t)| t.sends[r] > 0.0).fold(0, |bits, (i, _)| bits | 1 << i)
        });
        let sharing = self.workers.is_some() && self.sharing;
        if sharing {
            self.plan_block(&wants, &children, &senders);
        }
        let note_costs = sharing && self.shared_blocks.is_multiple_of(COST_EVERY);
        if sharing {
            self.shared_blocks = self.shared_blocks.wrapping_add(1);
        }
        let job_timing = self.shared.cpu.detail();
        let job = Job {
            mix: Mix { n, ctx, any_solo, soloed, silenced, mutes: self.mutes, ids: self.ids, parents: self.parents, order: self.order, apart, children, senders, late, rendered: self.rendered, timing: job_timing },
            tracks: self.tracks.as_mut_ptr(),
            returns: self.returns.as_mut_ptr(),
            key_left: self.key_left.as_mut_ptr(),
            key_right: self.key_right.as_mut_ptr(),
            late_left: self.late_left.as_mut_ptr(),
            late_right: self.late_right.as_mut_ptr(),
            track_delays: self.track_delays.as_mut_ptr(),
            send_delays: self.send_delays.as_mut_ptr(),
            return_delays: self.return_delays.as_mut_ptr(),
            shared: &*self.shared,
            tempo_lane: self.master.automation.iter().find(|l| l.param == Param::Tempo && !l.points.is_empty()).map_or(std::ptr::null(), |l| l as *const _),
            task_cost: if note_costs { &*self.task_cost } else { std::ptr::null() },
        };
        let at = &job as *const Job as *const ();
        let started = self.workers.as_ref().map(|_| std::time::Instant::now());
        match self.workers.as_ref().filter(|_| sharing) {
            // SAFETY: the plan orders every task with those it reads or that read it.
            Some(workers) => unsafe { workers.run(&self.plan, at, run_task) },
            // One after the other, in a valid order: exactly what the workers do.
            None => {
                for task in job.mix.order.into_iter().chain(MAX_TRACKS..TASKS) {
                    unsafe { run_task(at, task) };
                }
            }
        }
        // Shared from when a block alone takes long, until one shared would
        // have taken under half that alone (as if all threads had worked all along).
        if let (Some(started), Some(workers)) = (started, &self.workers) {
            let took = started.elapsed();
            self.sharing = if sharing { took * workers.threads() as u32 > self.share_above / 2 } else { took > self.share_above };
        }

        // Into the master, in the order they were processed.
        for &index in &self.order {
            if self.parents[index].is_none() {
                let track = &mut self.tracks[index];
                let peak = track.channel.mix_into(n, track.gain_now, &mut self.master.left, &mut self.master.right);
                self.shared.tracks[index].peak.publish(peak);
            }
        }
        for (index, ret) in self.returns.iter_mut().enumerate() {
            let gain = if ret.mute { 0.0 } else { ret.gain };
            let peak = ret.mix_into(n, gain, &mut self.master.left, &mut self.master.right);
            self.shared.returns[index].publish(peak);
        }

        // The browser's preview, at the file's own speed, after the master's
        // settings (it is a preview, not part of the song).
        let preview = &mut self.preview_buffer[..2 * n];
        preview.fill(0.0);
        let mut finished = false;
        if let Some((sample, position)) = &mut self.preview {
            let step = sample.sample_rate as f64 / self.sample_rate as f64;
            for i in 0..n {
                let (l, r) = sample.read(*position);
                preview[2 * i] = l * PREVIEW_GAIN;
                preview[2 * i + 1] = r * PREVIEW_GAIN;
                *position += step;
            }
            finished = *position >= sample.frames() as f64;
        }
        if finished {
            if let Some((old, _)) = self.preview.take() {
                self.discard(Garbage::Sample(old));
            }
        }
        if let Some((clip, own)) = &mut self.preview_clip {
            if let PlayClip::Audio(audio, sample) = clip.as_ref() {
                let (left, right) = (&mut self.preview_left[..n], &mut self.preview_right[..n]);
                left.fill(0.0);
                right.fill(0.0);
                let per_sample = self.tempo / 60.0 / self.sample_rate as f64;
                // In time with the song (its bars are the loop's), or on its own.
                if self.playing {
                    // Where the transport loops back, so does the preview, on the
                    // same frame, cross-fading from where it was (no click).
                    let fade = (EDGE_FADE * self.sample_rate as f64) as usize;
                    let (mut frame, mut beat) = (0, ctx.beat);
                    while frame < n {
                        let remaining = n - frame;
                        let wraps = self.loop_enabled && beat < self.loop_end && beat + remaining as f64 * per_sample > self.loop_end;
                        let frames = if wraps { (((self.loop_end - beat) / per_sample).ceil() as usize).clamp(1, remaining) } else { remaining };
                        let span = (frame, frame + frames);
                        render_audio_clip(audio, sample, 0.0, f64::INFINITY, (false, false), span, beat, per_sample, self.tempo, None, left, right);
                        if let Some((old, left_over)) = &mut self.preview_tail {
                            let m = (*left_over).min(frames);
                            let (tl, tr) = (&mut self.tail_left[..n], &mut self.tail_right[..n]);
                            tl[frame..frame + m].fill(0.0);
                            tr[frame..frame + m].fill(0.0);
                            render_audio_clip(audio, sample, 0.0, f64::INFINITY, (false, false), (frame, frame + m), *old, per_sample, self.tempo, None, tl, tr);
                            for i in frame..frame + m {
                                let g = (*left_over - (i - frame)) as f32 / fade.max(1) as f32;
                                left[i] = left[i] * (1.0 - g) + tl[i] * g;
                                right[i] = right[i] * (1.0 - g) + tr[i] * g;
                            }
                            *old += m as f64 * per_sample;
                            *left_over -= m;
                            if *left_over == 0 {
                                self.preview_tail = None;
                            }
                        }
                        beat += frames as f64 * per_sample;
                        frame += frames;
                        if wraps {
                            self.preview_tail = Some((beat, fade));
                            beat = self.loop_start;
                        }
                    }
                } else {
                    self.preview_tail = None;
                    render_audio_clip(audio, sample, 0.0, f64::INFINITY, (false, false), (0, n), *own, per_sample, self.tempo, None, left, right);
                }
                *own += n as f64 * per_sample;
                let preview = &mut self.preview_buffer[..2 * n];
                for i in 0..n {
                    preview[2 * i] += left[i] * PREVIEW_GAIN;
                    preview[2 * i + 1] += right[i] * PREVIEW_GAIN;
                }
            }
        }

        let master = &mut self.master;
        let keys = (&self.key_left, &self.key_right);
        feed_keys(&mut master.chain, &self.ids, n, |t| (keys.0[t].as_slice(), keys.1[t].as_slice()));
        let tracks = &self.tracks;
        feed_notes(&mut master.chain, &self.ids, None, |t| Some(&tracks[t].notes));
        let analyzer = &self.shared.analyzer;
        let timing = job_timing.then_some(&self.shared.cpu);
        let started = timing.map(|_| std::time::Instant::now());
        if !master.run_chain(n, &ctx, Target::Master, analyzer, timing) {
            self.shared.fault(Fault::Master);
        }
        if let Some(cpu) = timing {
            cpu.add_master(crate::cpu::since(started));
        }
        let (gl, gr) = master.pan_gains(master.gain);
        let (l0, r0) = master.last_gains.unwrap_or((gl, gr));
        master.last_gains = Some((gl, gr));
        let click = &mut self.click_buffer[..n];
        click.fill(0.0);
        self.click.render(click);
        if let Some(count) = &self.spoken {
            self.speaker.render(count, click);
        }
        // With the song, as late as it comes out.
        self.click_delay.process(click, None);
        let preview = &self.preview_buffer;
        let mut peak = 0f32;
        for i in 0..n {
            let t = (i + 1) as f32 / n as f32;
            let (song_l, song_r) = (master.left[i] * (l0 + (gl - l0) * t), master.right[i] * (r0 + (gr - r0) * t));
            // The song's loudness, without the click or the browser's preview.
            if let Some(lufs) = self.loudness.push(song_l, song_r) {
                self.shared.master_loudness.store(lufs.to_bits(), Ordering::Relaxed);
            }
            let l = song_l + click[i] + preview[2 * i];
            let r = song_r + click[i] + preview[2 * i + 1];
            peak = peak.max(l.abs()).max(r.abs());
            // Safety limit only; the meter shows the real level.
            let (l, r) = if self.limit_output { (l.clamp(-1.0, 1.0), r.clamp(-1.0, 1.0)) } else { (l, r) };
            master.left[i] = l;
            master.right[i] = r;
        }
        self.shared.master.publish(peak);
    }

    /// Sets automated parameters to their values at the current position.
    fn apply_automation(&mut self) {
        let beat = self.position;
        for track in &mut self.tracks {
            let Track { channel, sends, base_sends, envelope_held: held, instrument, slots, playing, launch_beat, follows_arrangement, arrangement, params, params_len, .. } = track;
            // The sounding clip's envelopes, in its own time (looping with it), win
            // over the track's automation.
            let clip = if *follows_arrangement {
                arrangement.iter().find(|c| beat >= c.start && beat < c.end()).map(|c| (&c.clip, beat - c.start))
            } else {
                playing.and_then(|p| slots[p].as_deref()).map(|c| (c, beat - *launch_beat))
            };
            let envelopes = clip.and_then(|(clip, since)| {
                let length = clip.length();
                (length > 0.0 && !clip.envelopes().is_empty()).then(|| (clip.envelopes(), since.rem_euclid(length)))
            });
            // What the envelopes take over, as it was before them.
            let mut touched = [false; MAX_HELD];
            for lane in envelopes.iter().flat_map(|(lanes, at)| lanes.iter().filter(move |l| l.value_at(*at).is_some())) {
                let before = match lane.param {
                    Param::Device { device, param } => channel.chain.get(device).filter(|s| !matches!(*s.processor, EffectProcessor::Plugin(..))).map(|s| s.processor.effect().get(param)),
                    Param::Instrument(i) if !matches!(instrument, Instrument::Plugin(..)) => Some(instrument.kind().get(i)),
                    _ => None,
                };
                let Some(before) = before else { continue };
                let slot = held.iter().position(|h| h.is_some_and(|(p, _)| p == lane.param)).or_else(|| {
                    let free = held.iter().position(|h| h.is_none())?;
                    held[free] = Some((lane.param, before));
                    Some(free)
                });
                if let Some(slot) = slot {
                    touched[slot] = true;
                }
            }
            *sends = *base_sends;
            let mut other = |param: Param, value: f32| match param {
                Param::Send(i) => {
                    if let Some(send) = sends.get_mut(i) {
                        *send = value.clamp(0.0, 1.0);
                    }
                }
                Param::Instrument(i) => Track::set_param(params, params_len, instrument, i, value),
                _ => {}
            };
            channel.automate(beat, &mut other);
            if let Some((lanes, at)) = envelopes {
                channel.automate_with(lanes, at, &mut other);
            }
            // Clip over: what its envelopes held comes back.
            for (slot, touched) in held.iter_mut().zip(touched) {
                if let (Some((param, value)), false) = (*slot, touched) {
                    Channel::set(param, value, &mut channel.gain, &mut channel.pan, &mut channel.chain, &mut other);
                    *slot = None;
                }
            }
        }
        for channel in self.returns.iter_mut() {
            channel.automate(beat, |_, _| {});
        }
        // The master's lanes can hold the tempo.
        let tempo = &mut self.tempo;
        self.master.automate(beat, |param, value| {
            if param == Param::Tempo && value.is_finite() {
                *tempo = (value as f64).clamp(20.0, 999.0);
            }
        });
    }

    /// Lets go of held parameters of `track` matching `which` (their settings
    /// changed: the new ones are what an envelope comes back to).
    fn forget_held(&mut self, track: usize, which: impl Fn(Param) -> bool) {
        if let Some(t) = self.tracks.get_mut(track) {
            for slot in &mut t.envelope_held {
                if slot.is_some_and(|(p, _)| which(p)) {
                    *slot = None;
                }
            }
        }
    }

    /// The playhead leaves `from` while playing, for `to` (nowhere: it stops),
    /// at `frame` of the block: the arrangement's audio that was sounding
    /// fades out from there instead of stopping dead, and what it lands in
    /// the middle of fades in.
    fn jumped(&mut self, from: f64, to: Option<f64>, frame: usize) {
        let fade = (EDGE_FADE * self.sample_rate as f64) as usize;
        for track in &mut self.tracks {
            if let Some(to) = to {
                track.entered = to;
            }
            let audio = track.arrangement.iter().any(|c| matches!(c.clip, PlayClip::Audio(..)));
            if audio && track.follows_arrangement && track.playing.is_none() {
                track.left_behind = Some((from, fade, fade, frame));
            }
        }
    }

    /// Has each track play on what the playhead left behind (see
    /// [`Engine::jumped`]) over this block of `n` frames.
    fn tails(&mut self, n: usize, beats_per_sample: f64) {
        let tempo = self.tempo;
        let tempo_lane = self.master.automation.iter().find(|l| l.param == Param::Tempo && !l.points.is_empty());
        for track in &mut self.tracks {
            let Some((beat, remaining, total, first)) = track.left_behind else { continue };
            let frames = remaining.min(n.saturating_sub(first));
            track.step(Step::Tail { frames: (first, first + frames), beat, beats_per_sample, tempo, fade: (remaining, total) }, tempo_lane);
            track.left_behind = (remaining > frames).then_some((beat + frames as f64 * beats_per_sample, remaining - frames, total, 0));
        }
    }

    /// Advances the transport over `n` frames, wrapping at the loop end.
    fn sequence(&mut self, n: usize, beats_per_sample: f64) {
        let mut frame = 0;
        while frame < n {
            let remaining = n - frame;
            let start = self.position;
            let wraps = self.loop_enabled
                && start < self.loop_end
                && start + remaining as f64 * beats_per_sample > self.loop_end;
            let (frames, end) = if wraps {
                let frames = (((self.loop_end - start) / beats_per_sample).ceil() as usize).clamp(1, remaining);
                (frames, self.loop_end)
            } else {
                (remaining, start + remaining as f64 * beats_per_sample)
            };
            let timing = Timing {
                segment_beat: start,
                segment_frame: frame,
                segment_end: frame + frames,
                beats_per_sample,
                frames: n,
                swing: self.swing,
                loop_end: if self.loop_enabled && start < self.loop_end { self.loop_end } else { f64::INFINITY },
                grid: frame == 0 && self.rendered % SUB_BLOCK == 0,
            };
            self.sequence_segment(start, end, &timing);
            frame += frames;
            self.position = end;

            if wraps {
                let length = self.loop_end - self.loop_start;
                self.jumped(self.loop_end, Some(self.loop_start), frame);
                self.position = self.loop_start;
                self.laps = self.laps.wrapping_add(1);
                // Arrangement notes were cut at the loop's end; notes held on a
                // keyboard keep sounding.
                for track in &mut self.tracks {
                    // Session clips keep their phase across the jump.
                    track.launch_beat -= length;
                    if let Some(due) = &mut track.due {
                        *due -= length;
                    }
                }
                if let Some((_, launch)) = &mut self.scene {
                    *launch -= length;
                }
                if let Some((_, Some(due))) = &mut self.scene_queued {
                    *due -= length;
                }
            }
        }
    }

    /// Applies quantized launches and schedules the notes in `[start, end)`.
    fn sequence_segment(&mut self, start: f64, end: f64, timing: &Timing) {
        let boundary = launch_boundary(&self.meter, self.quantize, start);
        self.scene_follows(start, end, boundary);

        let segment = (timing.segment_frame, timing.segment_end);
        let bps = timing.beats_per_sample;
        let tempo = self.tempo;
        let tempo_lane = self.master.automation.iter().find(|l| l.param == Param::Tempo && !l.points.is_empty());
        // Done as each track is processed (see `Track::run_steps`), as it plays now.
        let notes = |from: f64, to: f64, play: Playing| Step::Notes { from, to, timing: *timing, play };
        let audio = |frames: (usize, usize), beat: f64, play: Playing, entered: f64| Step::Audio { frames, beat, beats_per_sample: bps, tempo, play, entered };
        let (meter, quantize) = (&self.meter, self.quantize);
        for (index, track) in self.tracks.iter_mut().enumerate() {
            if track.queued == Queued::Nothing {
                track.follow_action(start, end, meter, quantize, &mut self.follow_rng);
            }
            let boundary = track.due.unwrap_or(boundary);
            if track.queued == Queued::Nothing || boundary >= end {
                let play = track.now();
                track.step(notes(start, end, play), tempo_lane);
                track.step(audio(segment, start, play, track.entered), tempo_lane);
                continue;
            }
            let play = track.now();
            track.step(notes(start, boundary, play), tempo_lane);
            let switch = (segment.0 + ((boundary - start) / bps).ceil() as usize).clamp(segment.0, segment.1);
            track.step(audio((segment.0, switch), start, play, track.entered), tempo_lane);
            // Any switch on a track ends the take it was recording.
            if track.recording.take().is_some() {
                flush_held(track, index, boundary, &mut self.recorded);
            }
            track.switch_beat = boundary;
            match track.queued {
                Queued::Nothing => {}
                Queued::Stop => track.playing = None,
                Queued::Slot(slot) => {
                    track.playing = Some(slot);
                    track.launch_beat = boundary;
                }
                Queued::Record(slot) => {
                    track.playing = None;
                    track.recording = Some(slot);
                    track.record_start = boundary;
                }
            }
            // Session activity on a track overrides its arrangement until "Back to Arrangement".
            track.follows_arrangement = false;
            track.queued = Queued::Nothing;
            track.due = None;
            track.step(Step::AllNotesOff { frame: timing.frame(boundary) }, tempo_lane);
            let play = track.now();
            track.step(notes(boundary, end, play), tempo_lane);
            let switch_beat = start + (switch - segment.0) as f64 * bps;
            track.step(audio((switch, segment.1), switch_beat, play, track.entered), tempo_lane);
        }

        if self.metronome {
            let click = &mut self.click;
            self.meter.counts(start, end, |beat, downbeat| click.trigger(downbeat, timing.frame(beat)));
        }
    }

    /// The scene that launched, once it does; and its follow action, if it is
    /// time: the tracks queue the scene it goes to, switching at its own
    /// time (quantized).
    fn scene_follows(&mut self, start: f64, end: f64, boundary: f64) {
        use crate::follow::{next_decision, resolve, FollowTarget};
        if let Some((scene, due)) = self.scene_queued {
            let at = due.unwrap_or(boundary);
            if at < end {
                self.scene = Some((scene, at));
                self.scene_queued = None;
            }
        }
        let Some((scene, launch)) = self.scene.filter(|_| self.scene_queued.is_none()) else { return };
        let follow = self.scene_follow[scene];
        if !follow.is_active() {
            return;
        }
        let longest = self.tracks.iter().filter_map(|t| t.slots[scene].as_ref()).map(|c| c.length()).fold(0.0, f64::max);
        let duration = follow.duration(longest, &self.meter, launch);
        let Some(at) = next_decision(launch, duration, start).filter(|&at| at < end) else { return };
        let kind = follow.choose(&mut self.follow_rng);
        // The scenes up to the last with a clip.
        let used = (0..NUM_SCENES).rev().find(|&s| self.tracks.iter().any(|t| t.slots[s].is_some())).map_or(0, |s| s + 1);
        let due = launch_boundary(&self.meter, self.quantize, at);
        match resolve(kind, scene, 0..used, &mut self.follow_rng) {
            Some(FollowTarget::Launch(next)) => {
                queue_scene(&mut self.tracks, next, Some(due));
                self.scene_queued = Some((next, Some(due)));
            }
            Some(FollowTarget::Stop) => {
                for t in &mut self.tracks {
                    t.queued = Queued::Stop;
                    t.due = Some(due);
                }
                self.scene = None;
            }
            None => {}
        }
    }

    fn publish(&self) {
        let s = &self.shared;
        s.playing.store(self.playing, Ordering::Relaxed);
        s.arrangement_recording.store(self.arrangement_record, Ordering::Relaxed);
        s.count_in.store(self.counting.map_or(0.0, |done| (self.count_in_beats - done).max(0.0)));
        s.position.store(self.position);
        s.laps.store(self.laps, Ordering::Relaxed);
        s.tempo.store(self.tempo);
        for (track, status) in self.tracks.iter().zip(&s.tracks) {
            let queued = match track.queued {
                Queued::Nothing => NONE,
                Queued::Stop => QUEUED_STOP,
                Queued::Slot(slot) | Queued::Record(slot) => slot as i32,
            };
            status.queued_record.store(matches!(track.queued, Queued::Record(_)), Ordering::Relaxed);
            status.recording.store(track.recording.map_or(NONE, |r| r as i32), Ordering::Relaxed);
            status.record_start.store(track.record_start);
            status.playing.store(track.playing.map_or(NONE, |p| p as i32), Ordering::Relaxed);
            status.queued.store(queued, Ordering::Relaxed);
            status.follows_arrangement.store(track.follows_arrangement, Ordering::Relaxed);
            let clip_position = match track.playing.and_then(|p| track.slots[p].as_ref()) {
                Some(clip) if clip.length() > 0.0 => (self.position - track.launch_beat).rem_euclid(clip.length()),
                _ => 0.0,
            };
            status.clip_position.store(clip_position);
            status.launch_beat.store(track.launch_beat);
            status.switch_beat.store(track.switch_beat);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The audition phrase for presets at 120 BPM: drums hit every sound, the kick
    /// four times, the rest play a low note, a chord and a quick line. Returns the
    /// stereo sound.
    pub(crate) fn audition(kind: InstrumentKind) -> (Vec<f32>, Vec<f32>) {
        flush_denormals();
        let beat = (SR * 0.5) as usize;
        let mut notes: Vec<(usize, u8, f32, usize)> = Vec::new(); // (start, pitch, velocity, length)
        if kind.is_drums() {
            for (i, (pitch, _)) in crate::model::DRUM_VOICES.into_iter().enumerate() {
                notes.push((i * beat / 2, pitch, 0.9, beat / 4));
            }
        } else if matches!(kind, InstrumentKind::Kick(_)) {
            for i in 0..4 {
                notes.push((i * beat, 36, 1.0, beat / 2));
            }
        } else {
            notes.push((0, 36, 0.9, beat));
            for (i, pitch) in [48, 55, 60, 64].into_iter().enumerate() {
                notes.push((beat * 2 + i * 200, pitch, 0.75, beat * 2));
            }
            for (i, pitch) in [72, 74, 76, 79, 76, 74, 72, 67].into_iter().enumerate() {
                notes.push((beat * 5 + i * beat / 4, pitch, 0.6 + (i % 3) as f32 * 0.15, beat / 5));
            }
        }
        play(kind, &notes)
    }

    /// Four notes at once as hard as a key can be hit, held two beats.
    pub(crate) fn full_chord(kind: InstrumentKind) -> (Vec<f32>, Vec<f32>) {
        let beat = (SR * 0.5) as usize;
        play(kind, &[48, 55, 60, 64].map(|pitch| (0, pitch, 1.0, beat * 2)))
    }

    /// `kind` playing `notes` (start, pitch, velocity, length; in samples)
    /// and three beats more.
    fn play(kind: InstrumentKind, notes: &[(usize, u8, f32, usize)]) -> (Vec<f32>, Vec<f32>) {
        flush_denormals();
        let beat = (SR * 0.5) as usize;
        let total = notes.iter().map(|n| n.0 + n.3).max().unwrap_or(0) + beat * 3;
        // The built-in wavetables its oscillators ask for, as the app sends them.
        let table = |index: f32| Arc::new(crate::wavetable::builtin((index.max(0.0) as usize).min(crate::wavetable::BUILTIN.len() - 1)));
        let tables: Vec<Arc<crate::wavetable::Wavetable>> = match kind {
            InstrumentKind::Wavetable(p) | InstrumentKind::Polychrome(p) => p.osc.iter().map(|o| table(o.table as f32)).collect(),
            InstrumentKind::Modular(p) => p
                .modules
                .iter()
                .map(|g| table(g.table as f32))
                .chain(p.modulators.iter().map(|m| table(if m.kind == crate::model::ModulatorKind::LfoTable { m.index as f32 } else { 0.0 })))
                .collect(),
            _ => Vec::new(),
        };
        let mut instrument = Instrument::new(kind, SR);
        instrument.set_tempo(120.0);
        let (mut l, mut r) = (vec![0.0f32; total], vec![0.0f32; total]);
        let mut at = 0;
        for &(start, pitch, velocity, length) in notes {
            while at < start {
                let n = (start - at).min(256);
                instrument.render(&[], &tables, &mut l[at..at + n], &mut r[at..at + n]);
                at += n;
            }
            instrument.note_on(&[], pitch, velocity, length as u32);
        }
        while at < total {
            let n = (total - at).min(256);
            instrument.render(&[], &tables, &mut l[at..at + n], &mut r[at..at + n]);
            at += n;
        }
        (l, r)
    }

    /// Peak and loudness (RMS) of a sound, in dBFS.
    pub(crate) fn peak_and_rms(l: &[f32], r: &[f32]) -> (f32, f32) {
        let peak = l.iter().chain(r).fold(0.0f32, |m, s| m.max(s.abs()));
        let rms = (l.iter().chain(r).map(|s| s * s).sum::<f32>() / (2 * l.len().max(1)) as f32).sqrt();
        (20.0 * peak.max(1e-9).log10(), 20.0 * rms.max(1e-9).log10())
    }

    /// Highest peak a factory preset may reach in the audition phrase, in dBFS.
    const PRESET_PEAK_DB: f32 = 0.0;
    /// Loudness a factory preset keeps to in the audition, in dBFS RMS: none so
    /// quiet it seems broken next to the rest, none blasting.
    const PRESET_RMS_DB: (f32, f32) = (-30.0, -9.0);
    /// The same for drums and kicks, whose long booms are loud by nature.
    const PRESET_RMS_DB_DRUMS: (f32, f32) = (-30.0, -5.0);

    /// Highest peak a factory preset may reach on a full chord, in dBFS:
    /// some room over full scale, which the track's fader or the master's
    /// limiter takes, but no more.
    const PRESET_CHORD_PEAK_DB: f32 = 1.5;

    /// No factory preset overloads when four keys are hit at once as hard
    /// as they go, «Init» (the instrument as it comes) included. (Drums and
    /// kicks don't play chords.)
    #[test]
    fn no_factory_preset_overloads_on_a_full_chord() {
        let presets: Vec<(String, InstrumentKind)> = InstrumentKind::catalog()
            .into_iter()
            .flat_map(|kind| kind.factory_presets().into_iter().map(move |(name, p)| (format!("{} · {name}", kind.label()), p)))
            .filter(|(_, p)| !p.is_drums() && !matches!(p, InstrumentKind::Kick(_)))
            .collect();
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
        let problems: Vec<String> = std::thread::scope(|scope| {
            let presets = &presets;
            let handles: Vec<_> = (0..threads)
                .map(|t| {
                    scope.spawn(move || {
                        let mut problems = Vec::new();
                        for (name, preset) in presets.iter().skip(t).step_by(threads) {
                            let (l, r) = full_chord(*preset);
                            let (peak, _) = peak_and_rms(&l, &r);
                            if peak > PRESET_CHORD_PEAK_DB {
                                problems.push(format!("{name}: peak {peak:.1} dB"));
                            }
                        }
                        problems
                    })
                })
                .collect();
            handles.into_iter().flat_map(|h| h.join().unwrap()).collect()
        });
        assert!(problems.is_empty(), "factory presets too loud on a chord:\n{}", problems.join("\n"));
    }

    /// Every factory preset of every instrument sounds, stays finite, leaves headroom
    /// and sits at a loudness close to the others. («Init» is the instrument as it
    /// comes, and only has to sound.)
    #[test]
    fn every_factory_preset_sounds_and_leaves_headroom() {
        let presets: Vec<(String, InstrumentKind)> = InstrumentKind::catalog()
            .into_iter()
            .flat_map(|kind| kind.factory_presets().into_iter().map(move |(name, p)| (format!("{} · {name}", kind.label()), p)))
            .collect();
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
        let problems: Vec<String> = std::thread::scope(|scope| {
            // Dealt out in turn: the heavy instruments' presets come together.
            let presets = &presets;
            let handles: Vec<_> = (0..threads)
                .map(|t| {
                    scope.spawn(move || {
                        let mut problems = Vec::new();
                        for (name, preset) in presets.iter().skip(t).step_by(threads) {
                            let (l, r) = audition(*preset);
                            let (peak, rms) = peak_and_rms(&l, &r);
                            let init = name.ends_with(" · Init");
                            let (quiet, loud) = if preset.is_drums() || matches!(preset, InstrumentKind::Kick(_)) { PRESET_RMS_DB_DRUMS } else { PRESET_RMS_DB };
                            let outside: Vec<&str> = (0..preset.params().len())
                                .filter_map(|i| {
                                    let info = preset.param_info(i)?;
                                    let v = preset.get(i);
                                    (info.clamp(v) != v).then_some(info.name)
                                })
                                .collect();
                            if !outside.is_empty() {
                                problems.push(format!("{name}: outside its range: {}", outside.join(", ")));
                            } else if !l.iter().chain(&r).all(|s| s.is_finite()) {
                                problems.push(format!("{name}: not finite"));
                            } else if peak < -34.0 {
                                problems.push(format!("{name}: silent (peak {peak:.1} dB)"));
                            } else if !init && peak > PRESET_PEAK_DB {
                                problems.push(format!("{name}: peak {peak:.1} dB"));
                            } else if !init && !(quiet..=loud).contains(&rms) {
                                problems.push(format!("{name}: loudness {rms:.1} dB RMS"));
                            }
                        }
                        problems
                    })
                })
                .collect();
            handles.into_iter().flat_map(|h| h.join().unwrap()).collect()
        });
        assert!(problems.is_empty(), "factory presets out of bounds:\n{}", problems.join("\n"));
    }

    /// Writes the audition of every factory preset as WAV files, one folder an
    /// instrument, to listen to:
    /// `PULSE_DEMOS=dir cargo test --release -p engine preset_demos -- --ignored --nocapture`
    /// (prints each preset's peak and loudness too). `PULSE_ONLY=Acid` keeps the
    /// instruments whose name has that text.
    #[test]
    #[ignore]
    fn preset_demos() {
        let Ok(dir) = std::env::var("PULSE_DEMOS") else { return };
        let only = std::env::var("PULSE_ONLY").unwrap_or_default().to_lowercase();
        for kind in InstrumentKind::catalog().into_iter().filter(|k| k.label().to_lowercase().contains(&only)) {
            let folder = format!("{dir}/{}", kind.label());
            std::fs::create_dir_all(&folder).unwrap();
            for (name, preset) in kind.factory_presets() {
                let started = std::time::Instant::now();
                let (l, r) = audition(preset);
                let took = started.elapsed().as_secs_f32();
                let (peak, rms) = peak_and_rms(&l, &r);
                println!("{:18} {name:32} pico {peak:6.1} dB  rms {rms:6.1} dB  {took:.2} s", kind.label());
                let file: String = name.chars().map(|c| if c.is_alphanumeric() { c } else { '_' }).collect();
                crate::keys::tests::write_wav(&format!("{folder}/{file}.wav"), &l, &r);
            }
        }
    }
    use crate::model::{AudioClip, Device, Effect, InstrumentKind, MidiClip, Note, WarpMarker, WarpMode};
    use crate::model::AutomationLane;
    use rtrb::RingBuffer;

    const SR: f32 = 48_000.0;

    struct Harness {
        engine: Engine,
        commands: Producer<Command>,
        live: Producer<LiveNote>,
        recorded: Consumer<RecordedNote>,
        shared: Arc<SharedState>,
        _garbage: Consumer<Garbage>,
    }

    impl Harness {
        fn new() -> Self {
            let (commands, rx) = RingBuffer::new(64);
            let (live, live_rx) = RingBuffer::new(64);
            let (recorded_tx, recorded) = RingBuffer::new(64);
            // Never collected here: room for all a test replaces.
            let (gtx, grx) = RingBuffer::new(GARBAGE_QUEUE);
            let (engine, shared) = Engine::new(SR, rx, live_rx, recorded_tx, gtx);
            Self { engine, commands, live, recorded, shared, _garbage: grx }
        }

        fn send(&mut self, c: Command) {
            assert!(self.commands.push(c).is_ok());
        }

        fn play_note(&mut self, pitch: u8, velocity: f32) {
            assert!(self.live.push(LiveNote::note(pitch, velocity)).is_ok());
        }

        fn recorded(&mut self) -> Vec<RecordedNote> {
            std::iter::from_fn(|| self.recorded.pop().ok()).collect()
        }

        /// Renders `beats` worth of stereo audio at 120 BPM and returns it.
        fn run_beats(&mut self, beats: f64) -> Vec<f32> {
            let frames = (beats * 0.5 * SR as f64) as usize;
            let mut out = vec![0.0; frames * 2];
            for chunk in out.chunks_mut(512 * 2) {
                self.engine.process(chunk, 2);
            }
            out
        }

        fn playing(&self, track: usize) -> i32 {
            self.shared.tracks[track].playing.load(Ordering::Relaxed)
        }
    }

    /// A whole big session replaced at once (opening a project, undoing a
    /// delete): everything the audio thread lets go goes back to be freed off
    /// it, and if there is no room the commands wait for the next callback.
    #[test]
    fn replaced_sessions_are_never_freed_on_the_audio_thread() {
        let (mut engine, mut handle) = crate::audio::detached(SR);
        let mut out = vec![0f32; 256 * 2];
        let session = |handle: &mut crate::audio::EngineHandle| {
            for track in 0..MAX_TRACKS {
                for slot in 0..NUM_SCENES {
                    assert!(handle.send(Command::SetClip { track, slot, clip: Some(one_note_clip()) }));
                }
            }
        };
        session(&mut handle);
        engine.process(&mut out, 2);
        assert_eq!(handle.collect_garbage(), 0, "nothing replaced yet");
        // The same again twice, without the UI collecting in between.
        session(&mut handle);
        engine.process(&mut out, 2);
        session(&mut handle);
        engine.process(&mut out, 2);
        assert_eq!(handle.collect_garbage(), 2 * MAX_TRACKS * NUM_SCENES, "all of it handed back");

        // A queue nearly full: the commands wait, nothing is freed here.
        let (mut engine, mut handle) = crate::audio::detached(SR);
        session(&mut handle);
        engine.process(&mut out, 2);
        for _ in 0..GARBAGE_QUEUE / (MAX_TRACKS * NUM_SCENES) {
            session(&mut handle);
            engine.process(&mut out, 2);
        }
        session(&mut handle);
        engine.process(&mut out, 2);
        let collected = handle.collect_garbage();
        assert!(collected <= GARBAGE_QUEUE, "{collected}");
        // Collected, the rest goes through.
        engine.process(&mut out, 2);
        assert_eq!(collected + handle.collect_garbage(), (GARBAGE_QUEUE / (MAX_TRACKS * NUM_SCENES) + 1) * MAX_TRACKS * NUM_SCENES);
    }

    /// The same song rendered in callbacks of any size sounds the same, sample
    /// for sample: every instrument with each of its factory sounds (the
    /// Polychrome too, its glides, random and drift) and every effect, also
    /// the ones whose settings move.
    #[test]
    fn the_buffer_size_never_changes_the_sound() {
        use crate::model::{AutoFilterParams, Device, Effect, Groove};
        let busy = || {
            let mut clip = MidiClip::new("busy", 4.0, [0, 0, 0]);
            for (i, pitch) in [48u8, 55, 60, 64, 67, 72, 52, 59].iter().enumerate() {
                clip.notes.push(Note { start: i as f64 * 0.5, length: 0.4 + 0.1 * (i % 3) as f64, pitch: *pitch, velocity: 0.6 + 0.05 * i as f32, chance: 1.0 });
            }
            clip.groove = Some(Groove { grid: 0.25, swing: 0.3, accent: 0.2, humanize: 0.5, template: None });
            clip
        };
        let render = |kind: Option<InstrumentKind>, chain: Vec<Device>, sizes: &[usize]| {
            let (mut engine, mut handle) = crate::audio::detached(SR);
            if let Some(kind) = kind {
                assert!(handle.send(Command::set_instrument(0, kind, SR)));
            }
            assert!(handle.send(Command::SetWavetables { track: 0, tables: Box::new(vec![Arc::new(crate::wavetable::builtin(0)), Arc::new(crate::wavetable::builtin(3))]) }));
            assert!(handle.send(Command::SetArrangement { track: 0, clips: Box::new(vec![PlacedClip::new(0.0, 16.0, PlayClip::Midi(busy()))]) }));
            assert!(handle.send(Command::ReplaceChain { target: Target::Track(0), chain: build_chain(&chain, SR) }));
            assert!(handle.send(Command::SetOutputLimit(false)));
            assert!(handle.send(Command::Play));
            let total = 3 * 48_000;
            let mut out = Vec::with_capacity(2 * total);
            let mut k = 0;
            while out.len() < 2 * total {
                let n = sizes[k % sizes.len()];
                k += 1;
                let mut block = vec![0f32; 2 * n];
                engine.process(&mut block, 2);
                handle.collect_garbage();
                out.extend(block);
            }
            out.truncate(2 * total);
            out
        };
        let odd = [1usize, 63, 64, 500, 1024, 4096, 37];
        // Every factory sound: the modulation, sequences and effects they use.
        let mut cases: Vec<(String, Option<InstrumentKind>, Vec<Device>)> = Vec::new();
        for kind in InstrumentKind::catalog() {
            for (name, sound) in std::iter::once(("", kind)).chain(kind.factory_presets()) {
                cases.push((format!("{} {name}", kind.label()), Some(sound), vec![]));
            }
        }
        let filter = Device::new(Effect::AutoFilter(AutoFilterParams { steep: true, resonance: 0.9, drive_db: 6.0, lfo_amount: 2.0, lfo_beats: 0.5, ..Default::default() }));
        // Repeating from the start (on from the first frame).
        let repeat = Device::new(Effect::Transition(crate::model::TransitionParams { mode: crate::model::TransitionMode::Repeat, active: 1.0, grid_beats: 1.0 / 3.0, pitch: -2.0, gate: 0.6, ..Default::default() }));
        for effect in Effect::catalog().into_iter().map(Device::new).chain([filter, repeat]) {
            cases.push((effect.effect.label().to_string(), None, vec![effect]));
        }
        // Hundreds of renders: shared out among the cores.
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).min(8);
        let next = std::sync::atomic::AtomicUsize::new(0);
        let found = std::sync::Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            for _ in 0..threads {
                scope.spawn(|| {
                    while let Some((label, kind, chain)) = cases.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) {
                        if render(*kind, chain.clone(), &[1024]) != render(*kind, chain.clone(), &odd) {
                            found.lock().unwrap().push(label.clone());
                        }
                    }
                });
            }
        });
        let mut differ = found.into_inner().unwrap();
        differ.sort();
        assert!(differ.is_empty(), "depend on the buffer size: {differ:?}");
    }

    fn one_note_clip() -> Box<PlayClip> {
        let mut clip = MidiClip::new("test", 4.0, [0, 0, 0]);
        clip.notes.push(Note { start: 0.0, length: 1.0, pitch: 60, velocity: 1.0, chance: 1.0 });
        Box::new(PlayClip::Midi(clip))
    }

    /// An in-tempo preview with the transport looping (the loop ending in the
    /// middle of a block): it jumps back on the frame the transport does,
    /// cross-fading, without a click.
    #[test]
    fn the_preview_follows_the_loop_on_time() {
        let (mut engine, mut handle) = crate::audio::detached(SR);
        // A ramp: its value says where it reads. 4 beats at 120 = 2 s.
        let n = (2.0 * SR) as usize;
        let ramp: Vec<f32> = (0..n).map(|i| i as f32 / n as f32).collect();
        let sample = Arc::new(Sample::from_channels(ramp.clone(), ramp, SR));
        let mut clip = audio_clip(WarpMode::Repitch);
        clip.length = 4.0;
        let end = 1.0013;
        assert!(handle.send(Command::SetQuantize(0.0)));
        assert!(handle.send(Command::SetLoop { enabled: true, start: 0.0, end }));
        assert!(handle.send(Command::PreviewClip(Some(Box::new(PlayClip::Audio(clip, sample))))));
        assert!(handle.send(Command::Play));
        let mut out = vec![0f32; 64 * 2];
        let mut all = Vec::new();
        for _ in 0..(0.8 * SR / 64.0) as usize {
            engine.process(&mut out, 2);
            all.extend(out.chunks(2).map(|f| f[0] / PREVIEW_GAIN));
        }
        let wrap = (end * 60.0 / 120.0 * SR as f64).ceil() as usize;
        let fade = (EDGE_FADE * SR as f64) as usize;
        let steepest = all.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0f32, f32::max);
        assert!(steepest < 0.01, "no jump: {steepest}");
        assert!(all[wrap - 10] > 0.24, "before the wrap, the loop's end: {}", all[wrap - 10]);
        assert!(all[wrap + fade + 10] < 0.01, "after it, the start: {}", all[wrap + fade + 10]);
    }

    fn energy(samples: &[f32]) -> f32 {
        samples.iter().map(|s| s * s).sum()
    }

    #[test]
    fn launching_a_clip_starts_the_transport_and_plays_notes() {
        let mut h = Harness::new();
        h.send(Command::SetClip { track: 0, slot: 0, clip: Some(one_note_clip()) });
        h.send(Command::LaunchClip { track: 0, slot: 0 });
        let audio = h.run_beats(1.0);
        assert!(h.shared.playing.load(Ordering::Relaxed));
        assert_eq!(h.playing(0), 0);
        assert!(energy(&audio) > 1.0, "clip should be audible");
    }

    #[test]
    fn reordering_tracks_moves_what_they_play() {
        let mut h = Harness::new();
        h.send(Command::SetClip { track: 0, slot: 0, clip: Some(one_note_clip()) });
        h.send(Command::SetClip { track: 2, slot: 1, clip: Some(one_note_clip()) });
        h.send(Command::LaunchClip { track: 0, slot: 0 });
        h.send(Command::LaunchClip { track: 2, slot: 1 });
        h.send(Command::SetInputTrack(Some(2)));
        h.run_beats(1.0);
        // New order: 2, 0, 1, 3, 4…
        let mut order: [usize; MAX_TRACKS] = std::array::from_fn(|i| i);
        order[..3].copy_from_slice(&[2, 0, 1]);
        h.send(Command::ReorderTracks(order));
        h.run_beats(0.5);
        assert_eq!((h.playing(0), h.playing(1), h.playing(2)), (1, 0, NONE));
        assert_eq!(h.engine.input_track, Some(0));
        // Not a permutation: ignored.
        h.send(Command::ReorderTracks([0; MAX_TRACKS]));
        h.run_beats(0.5);
        assert_eq!((h.playing(0), h.playing(1)), (1, 0));
        // A long cycle and its inverse put everything back.
        let shift: [usize; MAX_TRACKS] = std::array::from_fn(|i| (i + 1) % MAX_TRACKS);
        let back: [usize; MAX_TRACKS] = std::array::from_fn(|i| (i + MAX_TRACKS - 1) % MAX_TRACKS);
        h.send(Command::ReorderTracks(shift));
        h.run_beats(0.25);
        assert_eq!((h.playing(0), h.playing(MAX_TRACKS - 1)), (0, 1));
        h.send(Command::ReorderTracks(back));
        h.run_beats(0.25);
        assert_eq!((h.playing(0), h.playing(1)), (1, 0));
    }

    /// How long the engine takes for 10 s of audio with one clip playing (the
    /// other tracks idle), to see what each possible track costs.
    #[test]
    #[ignore = "timing"]
    fn ten_seconds_of_audio() {
        let mut h = Harness::new();
        h.send(Command::SetClip { track: 0, slot: 0, clip: Some(one_note_clip()) });
        h.send(Command::LaunchClip { track: 0, slot: 0 });
        let started = std::time::Instant::now();
        h.run_beats(20.0);
        println!("{MAX_TRACKS} pistas: 10 s de audio en {:.1} ms", started.elapsed().as_secs_f64() * 1000.0);
    }

    #[test]
    fn launches_wait_for_the_next_bar() {
        let mut h = Harness::new();
        h.send(Command::SetClip { track: 0, slot: 0, clip: Some(one_note_clip()) });
        h.send(Command::SetClip { track: 0, slot: 1, clip: Some(one_note_clip()) });
        h.send(Command::LaunchClip { track: 0, slot: 0 });
        h.run_beats(1.0);
        h.send(Command::LaunchClip { track: 0, slot: 1 });
        h.run_beats(2.0); // now at beat 3: still in the first bar
        assert_eq!(h.playing(0), 0);
        assert_eq!(h.shared.tracks[0].queued.load(Ordering::Relaxed), 1);
        h.run_beats(1.5); // past beat 4
        assert_eq!(h.playing(0), 1);
        assert_eq!(h.shared.tracks[0].queued.load(Ordering::Relaxed), NONE);
    }

    #[test]
    fn launches_wait_for_the_bars_of_the_song_s_signature() {
        use crate::meter::{Meter, TimeSig};
        let waltz = Meter::new(TimeSig::new(3, 4));
        assert_eq!(launch_boundary(&waltz, 4.0, 1.0), 3.0, "one bar of 3/4");
        assert_eq!(launch_boundary(&waltz, 4.0, 3.0), 3.0, "on the line: now");
        assert_eq!(launch_boundary(&waltz, 8.0, 3.5), 6.0, "two bars: bars 0, 2, 4…");
        assert_eq!(launch_boundary(&waltz, 1.0, 1.2), 2.0, "fractions stay in beats");
        let mixed = Meter::default().with_change(1, TimeSig::new(7, 8));
        assert_eq!(launch_boundary(&mixed, 4.0, 4.5), 7.5);
        assert_eq!(launch_boundary(&Meter::default(), 4.0, 0.5), 4.0, "4/4 as always");

        let mut h = Harness::new();
        h.send(Command::SetMeter(waltz));
        h.send(Command::SetClip { track: 0, slot: 0, clip: Some(one_note_clip()) });
        h.send(Command::SetClip { track: 0, slot: 1, clip: Some(one_note_clip()) });
        h.send(Command::LaunchClip { track: 0, slot: 0 });
        h.run_beats(1.0);
        h.send(Command::LaunchClip { track: 0, slot: 1 });
        h.run_beats(1.5); // beat 2.5
        assert_eq!(h.playing(0), 0);
        h.run_beats(1.0); // past beat 3: the 3/4 bar
        assert_eq!(h.playing(0), 1);
    }

    #[test]
    fn the_metronome_accents_the_bars_of_the_signature() {
        use crate::meter::{Meter, TimeSig};
        let mut h = Harness::new();
        h.send(Command::SetMeter(Meter::new(TimeSig::new(6, 8))));
        h.send(Command::SetMetronome(true));
        h.send(Command::Play);
        let out = h.run_beats(6.0);
        // Zero crossings just after each count: the accent is higher (1600 Hz against 1000).
        let pitch = |beat: f64| {
            let frame = (beat * 0.5 * SR as f64) as usize + 8;
            let left: Vec<f32> = out[frame * 2..(frame + 480) * 2].iter().step_by(2).copied().collect();
            left.windows(2).filter(|w| (w[0] < 0.0) != (w[1] < 0.0)).count()
        };
        // 6/8: counts every 1.5 beats, a bar every 3.
        let (bar, second, next_bar) = (pitch(0.0), pitch(1.5), pitch(3.0));
        assert!(bar > second + 5 && next_bar > second + 5, "accents {bar} {next_bar}, count {second}");
        let silent = pitch(1.0);
        assert!(silent < 3, "nothing between counts: {silent}");
    }

    #[test]
    fn scene_launch_stops_tracks_with_empty_slots() {
        let mut h = Harness::new();
        h.send(Command::SetClip { track: 0, slot: 0, clip: Some(one_note_clip()) });
        h.send(Command::SetClip { track: 1, slot: 0, clip: Some(one_note_clip()) });
        h.send(Command::SetClip { track: 0, slot: 1, clip: Some(one_note_clip()) });
        h.send(Command::LaunchScene(0));
        h.run_beats(1.0);
        h.send(Command::LaunchScene(1));
        h.run_beats(4.0);
        assert_eq!(h.playing(0), 1);
        assert_eq!(h.playing(1), NONE);
    }

    /// A clip with one note at `at` (beats) of `pitch`, `length` beats long.
    fn note_at(length: f64, at: f64, pitch: u8) -> Box<PlayClip> {
        let mut clip = MidiClip::new("test", length, [0, 0, 0]);
        clip.notes.push(Note { start: at, length: 0.5, pitch, velocity: 1.0, chance: 1.0 });
        Box::new(PlayClip::Midi(clip))
    }

    fn silent_clip(length: f64) -> Box<PlayClip> {
        Box::new(PlayClip::Midi(MidiClip::new("silent", length, [0, 0, 0])))
    }

    fn follow(a: crate::follow::FollowKind, count: u16, unit: crate::follow::FollowUnit) -> crate::follow::Follow {
        crate::follow::Follow { a, count, unit, ..Default::default() }
    }

    /// Renders `frames` frames in blocks of `block`, the left channel.
    fn render_left(h: &mut Harness, frames: usize, block: usize) -> Vec<f32> {
        let mut out = vec![0.0; frames * 2];
        for chunk in out.chunks_mut(block * 2) {
            h.engine.process(chunk, 2);
        }
        out.chunks(2).map(|f| f[0]).collect()
    }

    /// A follow action after one loop launches the next clip of the group on
    /// the beat it is due, whatever the block size: the next clip's note
    /// sounds from that very frame.
    #[test]
    fn a_follow_action_launches_the_next_clip_exactly_on_time() {
        use crate::follow::{FollowKind, FollowUnit};
        for block in [64, 333, 512] {
            let mut h = Harness::new();
            h.send(Command::SetClip { track: 0, slot: 0, clip: Some(silent_clip(4.0)) });
            h.send(Command::SetClip { track: 0, slot: 1, clip: Some(note_at(4.0, 0.0, 72)) });
            h.send(Command::SetFollow { track: 0, slot: 0, follow: follow(FollowKind::Next, 1, FollowUnit::Loops) });
            h.send(Command::LaunchClip { track: 0, slot: 0 });
            let left = render_left(&mut h, (5.0 * 0.5 * SR as f64) as usize, block);
            assert_eq!(h.playing(0), 1, "block {block}");
            let first = left.iter().position(|s| s.abs() > 1e-4).expect("the next clip sounds");
            let due = (4.0 * 0.5 * SR as f64) as usize;
            assert!((due..due + 4).contains(&first), "block {block}: first sound at {first}, due at {due}");
            assert_eq!(h.shared.tracks[0].switch_beat(), 4.0);
        }
    }

    /// The time is counted from the launch; a launch quantization makes it
    /// wait for the next boundary, none goes at once.
    #[test]
    fn follow_actions_wait_for_the_launch_quantization() {
        use crate::follow::{FollowKind, FollowUnit};
        for (quantize, due) in [(4.0, 4.0), (0.0, 2.0), (1.0, 2.0)] {
            let mut h = Harness::new();
            h.send(Command::SetQuantize(quantize));
            h.send(Command::SetClip { track: 0, slot: 0, clip: Some(silent_clip(2.0)) });
            h.send(Command::SetClip { track: 0, slot: 1, clip: Some(silent_clip(2.0)) });
            h.send(Command::SetFollow { track: 0, slot: 0, follow: follow(FollowKind::Next, 1, FollowUnit::Loops) });
            h.send(Command::LaunchClip { track: 0, slot: 0 });
            h.run_beats(due - 0.1);
            assert_eq!(h.playing(0), 0, "quantize {quantize}: not yet");
            h.run_beats(0.2);
            assert_eq!(h.playing(0), 1, "quantize {quantize}: at {due}");
            assert_eq!(h.shared.tracks[0].switch_beat(), due);
        }
        // Two bars: bars of the song's signature.
        let mut h = Harness::new();
        h.send(Command::SetMeter(crate::meter::Meter::new(crate::meter::TimeSig::new(3, 4))));
        h.send(Command::SetClip { track: 0, slot: 0, clip: Some(silent_clip(1.0)) });
        h.send(Command::SetFollow { track: 0, slot: 0, follow: follow(FollowKind::Stop, 2, FollowUnit::Bars) });
        h.send(Command::LaunchClip { track: 0, slot: 0 });
        h.run_beats(5.9);
        assert_eq!(h.playing(0), 0);
        h.run_beats(0.2);
        assert_eq!(h.playing(0), NONE, "stopped after two bars of 3/4");
    }

    /// The group is the clips next to each other; Next goes round it, «the
    /// same» starts it again, and a launch by hand wins over what was due.
    #[test]
    fn follow_actions_go_round_their_group_and_give_way_to_launches() {
        use crate::follow::{FollowKind, FollowUnit};
        let mut h = Harness::new();
        h.send(Command::SetQuantize(1.0));
        for slot in [0, 1, 3] {
            h.send(Command::SetClip { track: 0, slot, clip: Some(silent_clip(1.0)) });
            h.send(Command::SetFollow { track: 0, slot, follow: follow(FollowKind::Next, 1, FollowUnit::Loops) });
        }
        h.send(Command::LaunchClip { track: 0, slot: 0 });
        h.run_beats(0.5);
        let mut seen = Vec::new();
        for _ in 0..4 {
            h.run_beats(1.0);
            seen.push(h.playing(0));
        }
        assert_eq!(seen, [1, 0, 1, 0], "slot 3 is not in the group of 0 and 1");
        // Alone in its group, Next starts it again: its launch moves on.
        h.send(Command::LaunchClip { track: 0, slot: 3 });
        h.run_beats(1.05);
        let launched = h.shared.tracks[0].launch_beat();
        h.run_beats(1.0);
        assert_eq!(h.playing(0), 3);
        assert_eq!(h.shared.tracks[0].launch_beat(), launched + 1.0);
        // Queued by hand: the follow action doesn't change it.
        h.send(Command::SetQuantize(4.0));
        h.send(Command::LaunchClip { track: 0, slot: 0 });
        h.run_beats(4.0);
        assert_eq!(h.playing(0), 0);
    }

    /// A and B by their chance, the same every time the transport starts (and
    /// in every export).
    #[test]
    fn follow_action_chances_are_kept_and_repeat() {
        use crate::follow::{Follow, FollowKind, FollowUnit};
        let run = || {
            let mut h = Harness::new();
            h.send(Command::SetQuantize(1.0));
            let either = Follow { a: FollowKind::Next, b: FollowKind::Previous, chance_a: 0.7, count: 1, unit: FollowUnit::Loops };
            for slot in 0..3 {
                h.send(Command::SetClip { track: 0, slot, clip: Some(silent_clip(1.0)) });
                h.send(Command::SetFollow { track: 0, slot, follow: either });
            }
            h.send(Command::LaunchClip { track: 0, slot: 0 });
            h.run_beats(0.5);
            let mut played = Vec::new();
            for _ in 0..300 {
                h.run_beats(1.0);
                played.push(h.playing(0));
            }
            played
        };
        let played = run();
        assert_eq!(played, run(), "the same draws every time");
        let forward = played.windows(2).filter(|w| w[1] == (w[0] + 1) % 3).count();
        let share = forward as f64 / (played.len() - 1) as f64;
        assert!((0.62..0.78).contains(&share), "Next {share:.2} of the time, for 0.7");
    }

    /// A scene's follow action launches the next scene on every track, at the
    /// bar; Stop all clips ends it.
    #[test]
    fn scene_follow_actions_launch_the_next_scene() {
        use crate::follow::{FollowKind, FollowUnit};
        let mut h = Harness::new();
        for track in 0..2 {
            for slot in 0..2 {
                h.send(Command::SetClip { track, slot, clip: Some(silent_clip(2.0)) });
            }
        }
        h.send(Command::SetSceneFollow { scene: 0, follow: follow(FollowKind::Next, 2, FollowUnit::Bars) });
        h.send(Command::SetSceneFollow { scene: 1, follow: follow(FollowKind::Next, 1, FollowUnit::Bars) });
        h.send(Command::LaunchScene(0));
        h.run_beats(7.9);
        assert_eq!((h.playing(0), h.playing(1)), (0, 0));
        h.run_beats(0.2);
        assert_eq!((h.playing(0), h.playing(1)), (1, 1), "two bars later, scene 2");
        assert_eq!(h.shared.tracks[1].switch_beat(), 8.0);
        h.run_beats(4.0);
        assert_eq!((h.playing(0), h.playing(1)), (0, 0), "and round to the first after one bar");
        h.send(Command::StopAllClips);
        h.run_beats(12.0);
        assert_eq!((h.playing(0), h.playing(1)), (NONE, NONE));
    }

    /// The transport looping keeps a follow action's time with the clip's phase.
    #[test]
    fn follow_actions_keep_time_across_the_loop() {
        use crate::follow::{FollowKind, FollowUnit};
        let mut h = Harness::new();
        h.send(Command::SetLoop { enabled: true, start: 0.0, end: 4.0 });
        h.send(Command::SetClip { track: 0, slot: 0, clip: Some(silent_clip(8.0)) });
        h.send(Command::SetClip { track: 0, slot: 1, clip: Some(silent_clip(8.0)) });
        h.send(Command::SetFollow { track: 0, slot: 0, follow: follow(FollowKind::Next, 1, FollowUnit::Loops) });
        h.send(Command::LaunchClip { track: 0, slot: 0 });
        h.run_beats(7.9);
        assert_eq!(h.playing(0), 0);
        h.run_beats(0.2);
        assert_eq!(h.playing(0), 1, "eight beats played, twice round the loop");
    }

    #[test]
    fn drums_and_clip_loop_keep_playing() {
        let mut h = Harness::new();
        h.send(Command::set_instrument(0, InstrumentKind::Drums, 48_000.0));
        let mut clip = MidiClip::new("beat", 1.0, [0, 0, 0]);
        clip.notes.push(Note { start: 0.0, length: 0.25, pitch: 36, velocity: 1.0, chance: 1.0 });
        h.send(Command::SetClip { track: 0, slot: 0, clip: Some(Box::new(PlayClip::Midi(clip))) });
        h.send(Command::LaunchClip { track: 0, slot: 0 });
        h.run_beats(8.0);
        let late = h.run_beats(1.0);
        assert!(energy(&late) > 1.0);
        assert!((0.0..1.0).contains(&h.shared.tracks[0].clip_position()));
    }

    #[test]
    fn stop_silences_and_returns_to_the_start_marker() {
        let mut h = Harness::new();
        h.send(Command::SetClip { track: 0, slot: 0, clip: Some(one_note_clip()) });
        h.send(Command::LaunchClip { track: 0, slot: 0 });
        h.run_beats(0.5);
        h.send(Command::Stop);
        h.run_beats(1.0); // let the release tail finish
        let tail = h.run_beats(0.5);
        assert!(!h.shared.playing.load(Ordering::Relaxed));
        assert_eq!(h.shared.position(), 0.0);
        assert!(energy(&tail) < 1e-6);
    }

    fn arrangement_with_note_at(beat: f64) -> Box<Vec<PlacedClip>> {
        let mut clip = MidiClip::new("arr", 4.0, [0, 0, 0]);
        clip.notes.push(Note { start: 0.0, length: 1.0, pitch: 60, velocity: 1.0, chance: 1.0 });
        Box::new(vec![PlacedClip::new(beat, 4.0, PlayClip::Midi(clip))])
    }

    /// One second of a 440 Hz sine at 48 kHz: two beats at 120 BPM.
    fn sine_sample() -> Arc<Sample> {
        let left: Vec<f32> = (0..48_000).map(|i| (i as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.5).collect();
        Arc::new(Sample::from_channels(left.clone(), left, 48_000.0))
    }

    fn audio_clip(warp: WarpMode) -> AudioClip {
        AudioClip { aligned: true, clean: true, hard_start: false, seamless: false, hard_laps: false, fades: Default::default(),
            envelopes: Vec::new(),
            name: "sine".into(),
            color: [0, 0, 0],
            sample: "sine.wav".into(),
            length: 2.0,
            offset: 0.0,
            warp,
            original_bpm: 120.0,
            warp_markers: Vec::new(),
            takes: Vec::new(),
            key: None,
            gain_db: 0.0,
            transpose: 0.0, muted: false,
        }
    }

    /// How loud `freq` is in `x` (a Hann-windowed bin), in dB.
    fn level_at(x: &[f32], freq: f64, rate: f64) -> f64 {
        let (mut re, mut im, mut all) = (0.0, 0.0, 0.0);
        for (i, s) in x.iter().enumerate() {
            let window = 0.5 - 0.5 * (std::f64::consts::TAU * i as f64 / x.len() as f64).cos();
            let phase = std::f64::consts::TAU * freq * i as f64 / rate;
            re += *s as f64 * window * phase.cos();
            im += *s as f64 * window * phase.sin();
            all += window;
        }
        20.0 * (2.0 * (re * re + im * im).sqrt() / all).max(1e-12).log10()
    }

    fn tone(freq: f64, rate: f64, seconds: f64) -> Sample {
        let wave: Vec<f32> = (0..(seconds * rate) as usize).map(|i| (i as f64 * freq * std::f64::consts::TAU / rate).sin() as f32).collect();
        Sample::from_channels(wave.clone(), wave, rate as f32)
    }

    /// A file at another sample rate than the session's: a clip made now keeps
    /// its top end and adds no images of it. One from before plays as it did
    /// (15 kHz a dB and a half down, an image 27 dB under a 10 kHz tone).
    #[test]
    fn a_file_at_another_rate_plays_clean() {
        let clip = |clean: bool| AudioClip { clean, length: 4.0, ..audio_clip(WarpMode::Off) };
        let heard = |clean: bool, freq: f64, file: f64, session: f64, at: f64| {
            let (left, _) = render_audio(&clip(clean), &tone(freq, file, 3.0), 4.0, 120.0, session as f32);
            level_at(&left[session as usize / 2..session as usize * 3 / 2], at, session)
        };
        // 44.1 kHz in a 48 kHz session: the tone, and its image (44.1 kHz less it,
        // folded back from 48 kHz: 3.9 kHz above it).
        for freq in [1_000.0, 10_000.0, 15_000.0, 18_000.0] {
            let (tone, image) = (heard(true, freq, 44_100.0, 48_000.0, freq), heard(true, freq, 44_100.0, 48_000.0, freq + 3_900.0));
            assert!(tone.abs() < 0.05, "{freq} Hz comes out at {tone} dB");
            assert!(image < -80.0, "{freq} Hz leaves an image at {image} dB");
        }
        assert!(heard(true, 20_000.0, 44_100.0, 48_000.0, 20_000.0).abs() < 0.1);
        // 96 kHz in a 48 kHz session: what is above 24 kHz doesn't fold down.
        assert!(heard(true, 30_000.0, 96_000.0, 48_000.0, 18_000.0) < -80.0);
        assert!(heard(true, 40_000.0, 96_000.0, 48_000.0, 8_000.0) < -80.0);
        assert!(heard(true, 20_000.0, 96_000.0, 48_000.0, 20_000.0).abs() < 0.1);
        // 48 kHz in a 44.1 kHz session.
        assert!(heard(true, 15_000.0, 48_000.0, 44_100.0, 15_000.0).abs() < 0.05);
        assert!(heard(true, 20_000.0, 48_000.0, 44_100.0, 20_000.0).abs() < 0.1);
        // Before: as it was.
        assert!((heard(false, 15_000.0, 44_100.0, 48_000.0, 15_000.0) + 1.65).abs() < 0.1);
        assert!((heard(false, 10_000.0, 44_100.0, 48_000.0, 13_900.0) + 26.9).abs() < 0.5);
        assert!(heard(false, 30_000.0, 96_000.0, 48_000.0, 18_000.0) > -1.0);
    }

    /// A clip that doesn't sit on the sample grid (at most tempos, a beat isn't
    /// a whole number of samples) keeps its top end; on the grid, it is the
    /// file sample for sample. Re-Pitch played faster doesn't fold its top down.
    #[test]
    fn a_clip_off_the_sample_grid_keeps_its_top_end() {
        let heard = |clean: bool, freq: f64, offset: f64| {
            let clip = AudioClip { clean, length: 4.0, offset: offset / 48_000.0, ..audio_clip(WarpMode::Off) };
            let (left, _) = render_audio(&clip, &tone(freq, 48_000.0, 3.0), 4.0, 120.0, 48_000.0);
            level_at(&left[24_000..72_000], freq, 48_000.0)
        };
        for freq in [10_000.0, 15_000.0, 20_000.0] {
            for offset in [0.25, 0.5, 0.9] {
                assert!(heard(true, freq, offset).abs() < 0.05, "{freq} Hz, {offset} of a sample off: {}", heard(true, freq, offset));
            }
        }
        assert!((heard(false, 20_000.0, 0.5) + 8.4).abs() < 0.2, "before: {}", heard(false, 20_000.0, 0.5));
        // On the grid: the file itself.
        let file = tone(1_234.0, 48_000.0, 3.0);
        let clip = AudioClip { aligned: true, clean: true, hard_start: true, seamless: false, hard_laps: false, length: 8.0, ..audio_clip(WarpMode::Off) };
        let (left, _) = render_audio(&clip, &file, 4.0, 120.0, 48_000.0);
        assert_eq!(left[..90_000], file.left[..90_000]);
        // Re-Pitch at twice its tempo: 15 kHz in the file would be 30 kHz, which a
        // clip from before folded down to 18 kHz at full level.
        let folded = |clean: bool| {
            let clip = AudioClip { clean, length: 16.0, ..audio_clip(WarpMode::Repitch) };
            let (left, _) = render_audio(&clip, &tone(15_000.0, 48_000.0, 6.0), 8.0, 240.0, 48_000.0);
            level_at(&left[24_000..72_000], 18_000.0, 48_000.0)
        };
        assert!(folded(true) < -80.0, "{}", folded(true));
        assert!(folded(false) > -1.0, "{}", folded(false));
    }

    /// The band-limited read at the file's ends, and in a file shorter than its
    /// kernel: silence outside, no reading out of bounds, a steady level kept.
    #[test]
    fn the_clean_read_is_safe_at_the_ends_of_a_file() {
        for frames in [0usize, 1, 5, 200] {
            let sample = Sample::from_channels(vec![0.5; frames], vec![-0.5; frames], 48_000.0);
            for step in [0.5, 1.0, 1.7, 9.0] {
                for k in -40..(frames as i32 * 4 + 40) {
                    let (l, r) = sample.read_clean(k as f64 / 4.0, step);
                    assert!(l.is_finite() && l.abs() <= 0.6 && (l + r).abs() < 1e-6, "{frames} frames, step {step}, at {k}: {l} {r}");
                }
            }
            assert_eq!(sample.read_clean(-0.25, 1.0), (0.0, 0.0));
            assert_eq!(sample.read_clean(frames as f64, 1.0), (0.0, 0.0));
            assert_eq!(sample.read_clean(f64::NAN, 1.0), (0.0, 0.0));
        }
        // Well inside a long file, a steady level stays as it is at any fraction and speed.
        let sample = Sample::from_channels(vec![0.5; 4_000], vec![0.5; 4_000], 48_000.0);
        for step in [0.5, 1.0, 1.7, 3.0] {
            for k in 0..16 {
                let (l, _) = sample.read_clean(2_000.0 + k as f64 / 16.0, step);
                assert!((l - 0.5).abs() < 1e-5, "step {step}: {l}");
            }
        }
    }

    /// The level of `x` over each 10 ms, lowest against highest, in dB.
    fn waver(x: &[f32]) -> f64 {
        let levels: Vec<f64> = x.chunks(480).map(|c| (c.iter().map(|v| (*v as f64).powi(2)).sum::<f64>() / c.len() as f64).sqrt()).collect();
        let (low, high) = levels.iter().fold((f64::MAX, 0.0f64), |(a, b), v| (a.min(*v), b.max(*v)));
        20.0 * (low / high).max(1e-12).log10()
    }

    /// Stretch away from the file's tempo: a held note stays level, and is the
    /// note of the file. A clip from before wavers, as it did (each grain
    /// starts where the tempo puts it, in or out of step with the one before).
    #[test]
    fn stretch_holds_a_note_level() {
        let file = tone(440.0, 48_000.0, 6.0);
        let mut clip = audio_clip(WarpMode::Stretch);
        clip.length = 8.0;
        for tempo in [121.0, 124.55, 140.0, 90.0, 60.0, 200.0] {
            let (left, _) = render_audio(&clip, &file, 4.0, tempo, 48_000.0);
            let middle = &left[9_600..left.len() - 9_600];
            assert!(waver(middle) > -0.5, "{tempo} BPM: {:.1} dB", waver(middle));
            // The file's own wave, in step with it from the clip's start.
            let off: f64 = middle.iter().zip(&file.left[9_600..]).map(|(a, b)| ((a - b) as f64).powi(2)).sum::<f64>() / middle.iter().map(|a| (*a as f64).powi(2)).sum::<f64>();
            assert!(10.0 * off.log10() < -60.0, "{tempo} BPM: {:.1} dB off the file", 10.0 * off.log10());
        }
        // Transposed too.
        let up = AudioClip { transpose: 3.0, ..clip.clone() };
        let (left, _) = render_audio(&up, &file, 4.0, 120.0, 48_000.0);
        assert!(waver(&left[9_600..left.len() - 9_600]) > -0.5);
        assert!(level_at(&left[24_000..72_000], 440.0 * 2f64.powf(0.25), 48_000.0) > -0.2);
        // At the file's tempo both are the file.
        let before = AudioClip { aligned: false, ..clip.clone() };
        let (now, then) = (render_audio(&clip, &file, 4.0, 120.0, 48_000.0).0, render_audio(&before, &file, 4.0, 120.0, 48_000.0).0);
        let apart = now[9_600..].iter().zip(&then[9_600..]).map(|(a, b)| (a - b).abs()).fold(0f32, f32::max);
        assert!(apart < 1e-4, "{apart}");
        let (left, _) = render_audio(&before, &file, 4.0, 124.55, 48_000.0);
        assert!(waver(&left[9_600..left.len() - 9_600]) < -6.0, "a clip from before: {:.1} dB", waver(&left[9_600..left.len() - 9_600]));
    }

    /// A chord (its notes share a longer cycle) and a note that glides stay
    /// clean in Stretch too.
    #[test]
    fn stretch_keeps_a_chord_and_a_glide_clean() {
        let notes = [220.0, 277.18, 329.63];
        let tau = std::f64::consts::TAU;
        let wave: Vec<f32> = (0..288_000).map(|i| notes.iter().map(|f| (i as f64 / 48_000.0 * f * tau).sin()).sum::<f64>() as f32 / 3.0).collect();
        let chord = Sample::from_channels(wave.clone(), wave, 48_000.0);
        let mut clip = audio_clip(WarpMode::Stretch);
        clip.length = 8.0;
        for (tempo, aligned, clean) in [(140.0, true, true), (90.0, true, true), (140.0, false, false)] {
            let (left, _) = render_audio(&AudioClip { aligned, ..clip.clone() }, &chord, 4.0, tempo, 48_000.0);
            let part = &left[24_000..72_000];
            // The three notes hold what the file has of them (a third each).
            let held = notes.iter().all(|f| (-1..=1).map(|d| level_at(part, f + d as f64, 48_000.0)).fold(f64::MIN, f64::max) > -9.54 - 1.0);
            assert_eq!(held, clean, "{tempo} BPM, aligned {aligned}");
        }
        let wave: Vec<f32> = (0..288_000).map(|i| { let t = i as f64 / 48_000.0; (tau * (200.0 * t + 200.0 * t * t / 12.0)).sin() as f32 }).collect();
        let glide = Sample::from_channels(wave.clone(), wave, 48_000.0);
        for tempo in [124.55, 90.0, 200.0] {
            let (left, _) = render_audio(&clip, &glide, 4.0, tempo, 48_000.0);
            assert!(waver(&left[9_600..left.len() - 9_600]) > -1.5, "{tempo} BPM: {:.1} dB", waver(&left[9_600..left.len() - 9_600]));
        }
    }

    /// A hit that starts from silence at the start of its file plays its attack
    /// whole, on every lap of a loop: the 3 ms fade-in at a clip's edge is for
    /// starting in the middle of a sound. A clip from before fades in as it did.
    #[test]
    fn a_hit_at_the_start_of_its_file_keeps_its_attack() {
        let hit: Vec<f32> = (0..96_000).map(|i| { let t = i as f64 / 48_000.0; ((t * 100.0 * std::f64::consts::TAU).sin() * (-t * 20.0).exp()) as f32 }).collect();
        let file = Sample::from_channels(hit.clone(), hit.clone(), 48_000.0);
        let power = |x: &[f32]| x[..144].iter().map(|v| (*v as f64).powi(2)).sum::<f64>();
        let attack = |hard: bool, lap: usize| {
            let clip = AudioClip { hard_start: hard, hard_laps: hard, length: 1.0, ..audio_clip(WarpMode::Off) };
            let (left, _) = render_audio(&clip, &file, 4.0, 120.0, 48_000.0);
            10.0 * (power(&left[lap * 24_000..]) / power(&hit)).log10()
        };
        for lap in [0, 2] {
            assert!(attack(true, lap).abs() < 0.01, "lap {lap}: {:.2} dB", attack(true, lap));
            assert!(attack(false, lap) < -3.0, "lap {lap}, a clip from before: {:.2} dB", attack(false, lap));
        }
        // Started further into its file it is in the middle of a sound: it fades in.
        let clip = AudioClip { hard_start: true, hard_laps: true, length: 1.0, offset: 0.01, ..audio_clip(WarpMode::Off) };
        let (left, _) = render_audio(&clip, &file, 4.0, 120.0, 48_000.0);
        assert!(left[0].abs() < 1e-6 && left[24_000].abs() < 1e-6);
        // Each lap still fades out at its end.
        let clip = AudioClip { hard_start: true, hard_laps: true, length: 1.0, ..audio_clip(WarpMode::Off) };
        let (left, _) = render_audio(&clip, &tone(1_000.0, 48_000.0, 3.0), 4.0, 120.0, 48_000.0);
        assert!(left[23_990..24_000].iter().all(|s| s.abs() < 0.1));
    }

    /// A Stretch clip that starts on a hit plays the hit whole: its first grain
    /// doesn't fade in. One from before fades in over a grain (30 ms).
    #[test]
    fn a_stretched_clip_starts_with_its_attack() {
        let hit: Vec<f32> = (0..96_000).map(|i| { let t = i as f64 / 48_000.0; ((t * 60.0 * std::f64::consts::TAU).cos() * (-t * 20.0).exp()) as f32 }).collect();
        let file = Sample::from_channels(hit.clone(), hit.clone(), 48_000.0);
        let power = |x: &[f32]| x[..144].iter().map(|v| (*v as f64).powi(2)).sum::<f64>();
        for (aligned, whole) in [(true, true), (false, false)] {
            for tempo in [140.0, 100.0, 87.3] {
                let clip = AudioClip { aligned, hard_start: true, seamless: false, hard_laps: false, length: 4.0, ..audio_clip(WarpMode::Stretch) };
                let (left, _) = render_audio(&clip, &file, 4.0, tempo, 48_000.0);
                let first = 10.0 * (power(&left) / power(&hit)).log10();
                assert_eq!(first.abs() < 0.1, whole, "{tempo} BPM, aligned {aligned}: {first:.1} dB");
                // And every lap of a loop does.
                let clip = AudioClip { length: 1.0, ..clip };
                let (left, _) = render_audio(&clip, &file, 4.0, tempo, 48_000.0);
                let lap = (2.0 * 60.0 / tempo * 48_000.0f64).round() as usize;
                let again = 10.0 * (power(&left[lap + 144..]) / power(&hit[144..])).log10();
                assert_eq!(again.abs() < 1.0, whole, "{tempo} BPM, aligned {aligned}, third lap: {again:.1} dB");
            }
        }
    }

    /// Stretch sounds the same whatever the size of the blocks it is asked
    /// for (the audio card's buffer), loop and all.
    #[test]
    fn stretch_does_not_depend_on_the_block_size() {
        let wave: Vec<f32> = (0..144_000).map(|i| { let t = i as f64 / 48_000.0; ((t * 196.0 * std::f64::consts::TAU).sin() * 0.6 + (t * 1234.0 * std::f64::consts::TAU).sin() * 0.3) as f32 }).collect();
        let file = Sample::from_channels(wave.clone(), wave, 48_000.0);
        let clip = AudioClip { length: 3.0, transpose: -2.0, ..audio_clip(WarpMode::Stretch) };
        prepare_audio(&clip, &file);
        let per_sample = 133.0 / 60.0 / 48_000.0;
        let render = |block: usize| {
            let (mut l, mut r) = (vec![0.0; 96_000], vec![0.0; 96_000]);
            let mut from = 0;
            while from < l.len() {
                let to = (from + block).min(l.len());
                render_audio_clip(&clip, &file, 0.0, f64::INFINITY, (false, false), (from, to), from as f64 * per_sample, per_sample, 133.0, None, &mut l, &mut r);
                from = to;
            }
            l
        };
        let whole = render(96_000);
        for block in [1, 37, 64, 1000] {
            let parts = render(block);
            let most = whole.iter().zip(&parts).map(|(a, b)| (a - b).abs()).fold(0f32, f32::max);
            assert!(most < 1e-4, "blocks of {block}: {most}");
        }
    }

    /// Stretch while the tempo automation ramps: the note stays in tune (the
    /// grains are 30 real ms apart, whatever the tempo does). A clip from
    /// before goes half a semitone sharp, as it did.
    #[test]
    fn stretch_stays_in_tune_while_the_tempo_ramps() {
        let file = Arc::new(tone(1_000.0, 48_000.0, 60.0));
        for (aligned, in_tune) in [(true, true), (false, false)] {
            let mut renderer = crate::offline::OfflineRenderer::new(48_000.0);
            let clip = AudioClip { aligned, length: 120.0, ..audio_clip(WarpMode::Stretch) };
            prepare_audio(&clip, &file);
            renderer.send(Command::SetTempo(120.0));
            renderer.send(Command::SetArrangement { track: 0, clips: Box::new(vec![PlacedClip::new(0.0, 120.0, PlayClip::Audio(clip, file.clone()))]) });
            let points = [(0.0, 120.0), (16.0, 120.0), (32.0, 140.0)].iter().map(|&(beat, value)| crate::model::AutomationPoint { beat, value, curve: 0.0 }).collect();
            renderer.send(Command::SetAutomation { target: Target::Master, lanes: Box::new(vec![AutomationLane { param: Param::Tempo, points }]) });
            renderer.send(Command::SetOutputLimit(false));
            renderer.send(Command::Play);
            let (mut l, mut r) = (Vec::new(), Vec::new());
            while renderer.state.position() < 20.0 {
                renderer.render(500, &mut l, &mut r);
            }
            let (mut l, mut r) = (Vec::new(), Vec::new());
            renderer.render(192_000, &mut l, &mut r);
            let cycles = l.windows(2).filter(|w| w[0] <= 0.0 && w[1] > 0.0).count() as f64 / 4.0;
            let cents = 1200.0 * (cycles / 1_000.0).log2();
            assert_eq!(cents.abs() < 10.0, in_tune, "aligned {aligned}: {cents:.0} cents");
        }
    }

    /// An unwarped clip (a recording) plays at its own speed while the tempo
    /// automation ramps: its pitch stays, and it doesn't jump.
    #[test]
    fn unwarped_clips_keep_their_speed_through_tempo_automation() {
        let freq = 1000.0;
        let tone: Vec<f32> = (0..60 * 48_000).map(|i| (i as f32 * freq * std::f32::consts::TAU / 48_000.0).sin() * 0.5).collect();
        let sample = Arc::new(Sample::from_channels(tone.clone(), tone, 48_000.0));
        let measure = |ramp: bool| {
            let mut renderer = crate::offline::OfflineRenderer::new(SR);
            let mut clip = audio_clip(WarpMode::Off);
            clip.length = 120.0;
            renderer.send(Command::SetTempo(120.0));
            renderer.send(Command::SetArrangement { track: 0, clips: Box::new(vec![PlacedClip::new(0.0, 120.0, PlayClip::Audio(clip, sample.clone()))]) });
            if ramp {
                let points = [(0.0, 120.0), (16.0, 120.0), (48.0, 140.0)].iter().map(|&(beat, value)| crate::model::AutomationPoint { beat, value, curve: 0.0 }).collect();
                renderer.send(Command::SetAutomation { target: Target::Master, lanes: Box::new(vec![AutomationLane { param: Param::Tempo, points }]) });
            }
            renderer.send(Command::SetOutputLimit(false));
            renderer.send(Command::Play);
            let (mut l, mut r) = (Vec::new(), Vec::new());
            while renderer.state.position() < 32.0 {
                renderer.render(500, &mut l, &mut r);
            }
            let (mut l, mut r) = (Vec::new(), Vec::new());
            renderer.render(24_000, &mut l, &mut r);
            let jump = l.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0f32, f32::max);
            (crossings(&l) as f32 * 2.0, jump)
        };
        let (steady, steady_jump) = measure(false);
        let (ramped, ramped_jump) = measure(true);
        assert!((steady - freq).abs() <= 4.0, "{steady}");
        assert!((ramped - freq).abs() <= 4.0, "during the ramp: {ramped} Hz");
        assert!(ramped_jump < steady_jump * 1.2, "{ramped_jump} vs {steady_jump}");
    }

    /// Seconds over automated tempo: a steady stretch, and a ramp's average.
    #[test]
    fn seconds_follow_the_tempo_lane() {
        let points = [(0.0, 120.0), (16.0, 120.0), (48.0, 140.0)].iter().map(|&(beat, value)| crate::model::AutomationPoint { beat, value, curve: 0.0 }).collect();
        let lane = AutomationLane { param: Param::Tempo, points };
        assert!((seconds_between(&lane, 0.0, 16.0) - 8.0).abs() < 1e-9);
        // 32 beats from 120 to 140 BPM: ∫ 60 / tempo = 60·32/20·ln(140/120).
        let exact = 60.0 * 32.0 / 20.0 * (140.0f64 / 120.0).ln();
        assert!((seconds_between(&lane, 16.0, 48.0) - exact).abs() < 1e-5, "{}", seconds_between(&lane, 16.0, 48.0));
        assert!((seconds_between(&lane, 48.0, 16.0) + exact).abs() < 1e-5);
        assert!((seconds_between(&lane, 48.0, 60.0) - 12.0 * 60.0 / 140.0).abs() < 1e-9);
    }

    /// Switching off an audio clip that is sounding (or any edit under the
    /// playhead) fades it out over a few milliseconds: no click.
    #[test]
    fn editing_a_sounding_audio_clip_does_not_click() {
        let mut h = Harness::new();
        let mut clip = audio_clip(WarpMode::Off);
        clip.length = 8.0;
        let sample = sine_sample();
        h.send(Command::SetArrangement { track: 0, clips: Box::new(vec![PlacedClip::new(0.0, 8.0, PlayClip::Audio(clip.clone(), sample.clone()))]) });
        h.send(Command::SetOutputLimit(false));
        h.send(Command::Play);
        let mut audio = h.run_beats(1.0);
        clip.muted = true;
        h.send(Command::SetArrangement { track: 0, clips: Box::new(vec![PlacedClip::new(0.0, 8.0, PlayClip::Audio(clip, sample))]) });
        audio.extend(h.run_beats(0.5));
        // A 440 Hz sine at 0.5 moves at most this much between samples (stereo, panned centre).
        let steepest = std::f32::consts::TAU * 440.0 / SR * 0.5 * 1.01;
        let jump = audio.chunks(2).map(|f| f[0]).collect::<Vec<_>>().windows(2).map(|w| (w[1] - w[0]).abs()).fold(0f32, f32::max);
        assert!(jump <= steepest, "{jump} > {steepest}");
        assert!(audio[audio.len() - 2000..].iter().all(|s| *s == 0.0), "and then it is silent");
        assert!(h.engine.tracks[0].replaced.is_none(), "what faded out was let go");
    }

    /// Counts upward zero crossings: a pitch estimate over a known duration.
    fn crossings(samples: &[f32]) -> usize {
        samples.windows(2).filter(|w| w[0] <= 0.0 && w[1] > 0.0).count()
    }

    fn left_channel(audio: &[f32]) -> Vec<f32> {
        audio.chunks(2).map(|f| f[0]).collect()
    }

    /// The master's short-term loudness, as the meter shows it: what a
    /// loudness meter reads of the last 3 s that came out, and nothing once
    /// it falls silent.
    #[test]
    fn the_master_publishes_its_loudness() {
        let mut h = Harness::new();
        assert_eq!(h.shared.master_loudness(), None);
        h.send(Command::SetInputTrack(Some(2)));
        h.play_note(48, 0.9);
        let out = h.run_beats(8.0);
        let mut meter = crate::dsp::LoudnessMeter::new(SR);
        let mut expected = None;
        for frame in out.chunks_exact(2) {
            if let Some(l) = meter.push(frame[0], frame[1]) {
                expected = Some(l);
            }
        }
        let (shown, expected) = (h.shared.master_loudness().unwrap(), expected.unwrap());
        println!("master: {shown:.2} LUFS (meter on the output: {expected:.2})");
        assert!((shown - expected).abs() < 0.2, "{shown} {expected}");
        h.play_note(48, 0.0);
        h.run_beats(10.0);
        assert_eq!(h.shared.master_loudness(), None, "silence");
    }

    #[test]
    fn live_notes_play_the_input_track_and_stop_on_note_off() {
        let mut h = Harness::new();
        h.send(Command::SetInputTrack(Some(2)));
        h.play_note(60, 0.9);
        h.run_beats(0.5);
        assert!(h.shared.tracks[2].peak.take() > 0.0, "the input track should sound");
        assert_eq!(h.shared.tracks[0].peak.take(), 0.0);
        h.play_note(60, 0.0);
        h.run_beats(1.0); // release tail
        h.shared.tracks[2].peak.take();
        h.run_beats(0.5);
        assert_eq!(h.shared.tracks[2].peak.take(), 0.0, "note-off should silence the held note");
    }

    /// A Vocoder following MIDI sings the notes of another track (muted:
    /// only its notes count), from its clip or played live, and is silent
    /// without them. Its own track's notes too.
    #[test]
    fn a_vocoder_following_midi_sings_another_tracks_notes() {
        use crate::model::VocoderParams;
        let held = |pitch: u8| {
            let mut clip = MidiClip::new("held", 8.0, [0, 0, 0]);
            clip.notes.push(Note { start: 0.0, length: 8.0, pitch, velocity: 0.8, chance: 1.0 });
            PlayClip::Midi(clip)
        };
        let vocoder = |sidechain| Device::new(Effect::Vocoder(VocoderParams { midi: true, sidechain, sibilance: 0.0, ..Default::default() }));
        let start = |source: Option<u32>| {
            let mut h = Harness::new();
            h.send(Command::SetTrackIds(std::array::from_fn(|t| t as u32 + 1)));
            // Track 0's own sound is the voice: a low note, held all along.
            h.send(Command::SetArrangement { track: 0, clips: Box::new(vec![PlacedClip::new(0.0, 8.0, held(36))]) });
            h.send(Command::SetMute { target: Target::Track(1), mute: true });
            h.send(Command::ReplaceChain { target: Target::Track(0), chain: build_chain(&[vocoder(source)], SR) });
            h
        };
        // From track 1's clip (processed first: it waits for it).
        let mut h = start(Some(2));
        h.send(Command::SetArrangement { track: 1, clips: Box::new(vec![PlacedClip::new(0.0, 8.0, held(69))]) });
        h.send(Command::Play);
        let out = left_channel(&h.run_beats(2.0));
        let hz = pitch_of(&out[SR as usize / 2..]);
        println!("notas de otra pista, de su clip: {hz:.1} Hz");
        assert!((hz / 440.0).log2().abs() * 1200.0 < 10.0, "{hz}");
        // Played live on track 1, then let go: silence.
        let mut h = start(Some(2));
        h.send(Command::SetInputTrack(Some(1)));
        h.send(Command::Play);
        h.run_beats(0.5);
        h.play_note(64, 0.9);
        let out = left_channel(&h.run_beats(2.0));
        let hz = pitch_of(&out[SR as usize / 4..]);
        println!("notas de otra pista, en vivo: {hz:.1} Hz");
        assert!((hz / 329.63).log2().abs() * 1200.0 < 10.0, "{hz}");
        h.play_note(64, 0.0);
        h.run_beats(0.5);
        assert!(h.run_beats(1.0).iter().all(|x| *x == 0.0), "no notes, no sound");
        // Its own track's notes (here, the voice's own: it sings them).
        let mut h = start(None);
        h.send(Command::Play);
        let out = left_channel(&h.run_beats(2.0));
        assert!(energy(&out) > 1.0);
        // Never a note: silence, its voice playing all along.
        let mut h = start(Some(2));
        h.send(Command::Play);
        assert!(h.run_beats(2.0).iter().all(|x| *x == 0.0));
    }

    #[test]
    fn live_controllers_reach_the_modular_synth() {
        use crate::model::{mslot, slot, ModTarget, ModularParams, Modulator, ModulatorKind};
        // CC 1 turns the oscillator down: all the way at 1.
        let mut p = ModularParams::default();
        let mut cc = Modulator::new(ModulatorKind::MidiCc);
        cc.index = 1;
        cc.set(mslot::DEPTH, 1.0);
        cc.targets[0] = ModTarget::new(ModularParams::module_param(1, slot::LEVEL), -1.0);
        p.modulators[0] = cc;
        let mut h = Harness::new();
        h.send(Command::set_instrument(2, InstrumentKind::Modular(p), SR));
        h.send(Command::SetInputTrack(Some(2)));
        h.play_note(60, 0.9);
        h.run_beats(0.5);
        assert!(h.shared.tracks[2].peak.take() > 0.0);
        assert!(h.live.push(LiveNote::control(Controller::Cc(1), 0, 1.0)).is_ok());
        h.run_beats(0.5);
        h.shared.tracks[2].peak.take();
        h.run_beats(0.5);
        assert!(h.shared.tracks[2].peak.take() < 1e-3, "CC 1 silenced it");
    }

    #[test]
    fn plugin_instruments_and_effects_play_in_the_engine() {
        use crate::model::{Device, Effect, PluginId};
        use crate::plugin::{instantiate, scan, tests::test_bundle};
        let found = scan(&test_bundle()).unwrap();
        let (synth, gain) = (&found[0], &found[1]);
        let (processor, _handle) = instantiate(&synth.path, &synth.cid, SR, None).unwrap();
        let mut h = Harness::new();
        h.send(Command::set_plugin(2, PluginId(7), processor));
        h.send(Command::SetInputTrack(Some(2)));
        h.play_note(69, 1.0);
        h.run_beats(0.5);
        let plain = h.shared.tracks[2].peak.take();
        assert!(plain > 0.2, "the plugin plays the live note: {plain}");

        // A plugin effect in the chain: gain 0.5×.
        let (effect, handle) = instantiate(&gain.path, &gain.cid, SR, None).unwrap();
        handle.set(0, 0.25);
        let device = Device::new(Effect::Plugin(PluginId(8)));
        h.send(Command::InsertDevice { target: Target::Track(2), index: 0, slot: ChainSlot::plugin(&device, effect) });
        h.run_beats(0.5);
        h.shared.tracks[2].peak.take();
        h.run_beats(0.5);
        let halved = h.shared.tracks[2].peak.take();
        assert!((halved / plain - 0.5).abs() < 0.02, "{halved} vs {plain}");
    }

    /// The fundamental of `x` (one channel), by autocorrelation between 200 and 1000 Hz.
    fn pitch_of(x: &[f32]) -> f32 {
        let (shortest, longest) = ((SR / 1000.0) as usize, (SR / 200.0) as usize);
        let n = x.len() - longest - 1;
        let correlation = |lag: usize| -> f32 { (0..n).map(|i| x[i] * x[i + lag]).sum() };
        let values: Vec<f32> = (shortest..=longest).map(correlation).collect();
        let max = values.iter().copied().fold(f32::MIN, f32::max);
        // The first peak near the highest: later ones are whole multiples of the period.
        let k = (1..values.len() - 1).find(|&k| values[k] >= 0.9 * max && values[k] >= values[k - 1] && values[k] >= values[k + 1]).unwrap_or(0);
        let best = shortest + k;
        // Parabolic interpolation around the peak.
        let (a, b, c) = (correlation(best - 1), correlation(best), correlation(best + 1));
        let offset = 0.5 * (a - c) / (a - 2.0 * b + c);
        SR / (best as f32 + offset)
    }

    #[test]
    fn pitch_bend_and_the_wheel_bend_and_vibrate_the_built_in_instruments() {
        use crate::model::{AcidParams, FmParams, SuperSawParams, SynthParams, WaveParams};
        let instruments = [
            ("Pulse Synth", InstrumentKind::Synth(SynthParams { cutoff: 8000.0, ..Default::default() })),
            ("Super Saw", InstrumentKind::SuperSaw(SuperSawParams { voices: 1.0, ..Default::default() })),
            ("Acid Bass", InstrumentKind::Acid(AcidParams { cutoff: 3000.0, env_mod: 0.0, resonance: 0.0, ..Default::default() })),
            ("FM Synth", InstrumentKind::Fm(FmParams { index: 0.0, feedback: 0.0, sustain: 1.0, ..Default::default() })),
            ("Wavetable", InstrumentKind::Wavetable(WaveParams::default())),
            ("Polychrome", InstrumentKind::Polychrome(WaveParams::polychrome())),
        ];
        for (name, kind) in instruments {
            let mut h = Harness::new();
            h.send(Command::set_instrument(2, kind, SR));
            let table = Arc::new(crate::wavetable::builtin(0));
            h.send(Command::SetWavetables { track: 2, tables: Box::new(vec![table.clone(), table]) });
            h.send(Command::SetInputTrack(Some(2)));
            h.play_note(69, 1.0);
            let left = |out: &[f32]| out.iter().step_by(2).copied().collect::<Vec<f32>>();
            let plain = pitch_of(&left(&h.run_beats(0.5))[4800..]);
            assert!((plain - 440.0).abs() < 4.0, "{name}: {plain} Hz");
            assert!(h.live.push(LiveNote::control(Controller::PitchBend, 0, 1.0)).is_ok());
            let bent = pitch_of(&left(&h.run_beats(0.5))[2400..]);
            assert!((bent - 493.9).abs() < 4.0, "{name}: bent up to B4, {bent} Hz");
            assert!(h.live.push(LiveNote::control(Controller::PitchBend, 0, -1.0)).is_ok());
            let down = pitch_of(&left(&h.run_beats(0.5))[2400..]);
            assert!((down - 392.0).abs() < 4.0, "{name}: bent down to G4, {down} Hz");
            // Back to the middle, then the wheel all the way: the pitch wavers ±half a semitone.
            assert!(h.live.push(LiveNote::control(Controller::PitchBend, 0, 0.0)).is_ok());
            assert!(h.live.push(LiveNote::control(Controller::Cc(1), 0, 1.0)).is_ok());
            let out = left(&h.run_beats(1.0));
            let pitches: Vec<f32> = out[4800..].chunks(1200).filter(|c| c.len() == 1200).map(pitch_of).collect();
            let (low, high) = pitches.iter().fold((f32::MAX, 0f32), |(lo, hi), &p| (lo.min(p), hi.max(p)));
            assert!(low < 440.0 * 0.985 && high > 440.0 * 1.015, "{name}: vibrato {low}..{high} Hz");
            assert!(high < 440.0 * 1.04 && low > 440.0 * 0.96, "{name}: not more than half a semitone: {low}..{high}");
        }
    }

    #[test]
    fn the_sampler_bends_too() {
        use crate::model::SamplerParams;
        // Five seconds of a C4 sine, played as A4.
        let c4 = 261.63f32;
        let sine: Vec<f32> = (0..240_000).map(|i| (i as f32 * c4 / SR * std::f32::consts::TAU).sin() * 0.5).collect();
        let mut h = Harness::new();
        h.send(Command::set_instrument(2, InstrumentKind::Sampler(SamplerParams::default()), SR));
        h.send(Command::SetSamples { track: 2, samples: Box::new(vec![Arc::new(Sample::from_channels(sine.clone(), sine, SR))]) });
        h.send(Command::SetInputTrack(Some(2)));
        h.play_note(69, 1.0);
        let left = |out: &[f32]| out.iter().step_by(2).copied().collect::<Vec<f32>>();
        let plain = pitch_of(&left(&h.run_beats(0.5))[4800..]);
        assert!((plain - 440.0).abs() < 4.0, "{plain}");
        assert!(h.live.push(LiveNote::control(Controller::PitchBend, 0, 1.0)).is_ok());
        let bent = pitch_of(&left(&h.run_beats(0.5))[2400..]);
        assert!((bent - 493.9).abs() < 4.0, "{bent}");
    }

    #[test]
    fn drums_ignore_pitch_bend() {
        let mut h = Harness::new();
        h.send(Command::set_instrument(2, InstrumentKind::DrumMachine(Default::default()), SR));
        h.send(Command::SetInputTrack(Some(2)));
        h.play_note(36, 1.0);
        let plain = h.run_beats(0.5);
        let mut h2 = Harness::new();
        h2.send(Command::set_instrument(2, InstrumentKind::DrumMachine(Default::default()), SR));
        h2.send(Command::SetInputTrack(Some(2)));
        assert!(h2.live.push(LiveNote::control(Controller::PitchBend, 0, 1.0)).is_ok());
        h2.play_note(36, 1.0);
        assert_eq!(h2.run_beats(0.5), plain);
    }

    /// Audio input as the input callback would deliver it, for monitoring.
    fn monitor_input(channels: usize) -> (Producer<f32>, Box<MonitorInput>) {
        let (tx, rx) = RingBuffer::new(SR as usize * channels);
        (tx, Box::new(MonitorInput::new(rx, channels, SR)))
    }

    #[test]
    fn monitored_tracks_play_the_audio_input_with_little_delay() {
        let mut h = Harness::new();
        let (mut input, monitor) = monitor_input(2);
        h.send(Command::SetMonitorInput(Some(monitor)));
        // Input that piled up before anything monitored is not heard late.
        for _ in 0..10_000 * 2 {
            input.push(0.9).unwrap();
        }
        h.run_beats(0.02);
        assert!(input.slots() > SR as usize * 2 - (MONITOR_CUSHION + 512) * 2, "stale input skipped");
        assert_eq!(energy(&h.run_beats(0.02)), 0.0, "nothing monitors yet");

        h.send(Command::SetMonitor { track: 0, on: true, input: Default::default() });
        let mut heard = Vec::new();
        for _ in 0..20 {
            for _ in 0..512 {
                input.push(0.25).unwrap();
                input.push(-0.25).unwrap();
            }
            heard.extend(h.run_beats(512.0 / (0.5 * SR as f64)));
        }
        // Once the fader has faded in, left and right come out as they went in.
        let last = &heard[heard.len() - 2..];
        assert!((last[0] - 0.25).abs() < 0.05 && (last[1] + 0.25).abs() < 0.05, "{last:?}");

        h.send(Command::SetMonitor { track: 0, on: false, input: Default::default() });
        h.run_beats(0.05);
        for _ in 0..512 * 2 {
            input.push(0.25).unwrap();
        }
        assert!(energy(&h.run_beats(0.05)) < 1e-6, "monitoring off: silent");
    }

    /// Each track monitors the channels of the input it chose: one of them
    /// (in the middle), or a pair further on. One the input doesn't have is
    /// its last.
    #[test]
    fn a_track_monitors_the_input_channels_it_chose() {
        use crate::input::InputChannels;
        let heard = |channels: usize, input: InputChannels| {
            let mut h = Harness::new();
            let (mut tx, monitor) = monitor_input(channels);
            h.send(Command::SetMonitorInput(Some(monitor)));
            h.send(Command::SetMonitor { track: 0, on: true, input });
            let mut out = Vec::new();
            for _ in 0..20 {
                for _ in 0..512 {
                    for c in 0..channels {
                        tx.push(0.1 * (c + 1) as f32).unwrap();
                    }
                }
                out.extend(h.run_beats(512.0 / (0.5 * SR as f64)));
            }
            (out[out.len() - 2], out[out.len() - 1])
        };
        let near = |(l, r): (f32, f32), left: f32, right: f32| (l - left).abs() < 0.02 && (r - right).abs() < 0.02;
        let stereo = heard(4, InputChannels::default());
        assert!(near(stereo, 0.1, 0.2), "the first two, as before: {stereo:?}");
        let second = heard(4, InputChannels { first: 1, stereo: false });
        assert!(near(second, 0.2, 0.2), "the second on its own, in the middle: {second:?}");
        let pair = heard(4, InputChannels { first: 2, stereo: true });
        assert!(near(pair, 0.3, 0.4), "{pair:?}");
        let missing = heard(2, InputChannels { first: 6, stereo: true });
        assert!(near(missing, 0.2, 0.2), "{missing:?}");
        assert_eq!(InputChannels::choices(4).iter().map(|c| c.label()).collect::<Vec<_>>(), ["1+2", "3+4", "1", "2", "3", "4"]);
    }

    #[test]
    fn monitoring_resamples_an_input_at_another_rate() {
        let mut h = Harness::new();
        let (tx, rx) = RingBuffer::new(SR as usize);
        let mut input = tx;
        h.send(Command::SetMonitorInput(Some(Box::new(MonitorInput::new(rx, 1, 44_100.0)))));
        h.send(Command::SetMonitor { track: 0, on: true, input: Default::default() });
        // A second of a 1 kHz tone from a 44.1 kHz microphone, as its callbacks deliver it.
        let mut heard = Vec::new();
        let mut k = 0usize;
        for _ in 0..(SR as usize / 512) {
            for _ in 0..470 {
                let _ = input.push((std::f64::consts::TAU * 1000.0 * k as f64 / 44_100.0).sin() as f32 * 0.5);
                k += 1;
            }
            heard.extend(h.run_beats(512.0 / (0.5 * SR as f64)).chunks(2).map(|f| f[0]));
        }
        // Past the fade-in, a 1 kHz tone at 48 kHz: 2000 zero crossings a second.
        let tail = &heard[heard.len() / 2..];
        let crossings = tail.windows(2).filter(|w| (w[0] < 0.0) != (w[1] < 0.0)).count() as f32;
        let seconds = tail.len() as f32 / SR;
        assert!((crossings / seconds - 2000.0).abs() < 40.0, "{} crossings a second", crossings / seconds);
        assert!(tail.iter().fold(0f32, |m, v| m.max(v.abs())) > 0.4, "the tone comes through");
        let gaps = tail.windows(4).filter(|w| w.iter().all(|v| v.abs() < 0.01)).count();
        assert_eq!(gaps, 0, "no dropouts");
    }

    /// With a voice, the count-in says each beat's number on its click; without
    /// a recording, or once the voice is taken away, nothing speaks.
    #[test]
    fn the_count_in_says_the_number_of_each_beat() {
        use crate::count::{SpokenCount, Tongue};
        let count = Arc::new(SpokenCount::new(Tongue::Spanish, 48_000.0));
        // What the voice adds to the clicks, a beat (24 000 frames) at a time.
        let said = |h: &mut Harness, spoken: Option<Arc<SpokenCount>>| -> Vec<f32> {
            h.send(Command::Stop);
            h.send(Command::SetSpokenCount(spoken));
            h.send(Command::RecordClip { track: 0, slot: 0 });
            h.run_beats(6.0).chunks(2).map(|f| f[0]).collect()
        };
        let mut h = Harness::new();
        h.send(Command::SetMeter(crate::meter::Meter::new(crate::meter::TimeSig::new(3, 4))));
        h.send(Command::SetCountIn(2.0));
        let clicks = said(&mut h, None);
        let voiced = said(&mut h, Some(count.clone()));
        // Two bars of 3/4: «uno, dos, tres» twice, each from its beat on.
        for (beat, number) in [1, 2, 3, 1, 2, 3].into_iter().enumerate() {
            let word = count.word(number);
            let from = beat * 24_000;
            let n = word.len().min(24_000);
            let off = (0..n).map(|i| (voiced[from + i] - clicks[from + i] - word[i]).abs()).fold(0f32, f32::max);
            assert!(off < 1e-5, "beat {beat} says {number}: {off}");
        }
        // Playing does not count in, so it says nothing.
        h.send(Command::Stop);
        h.send(Command::Play);
        let playing = h.run_beats(2.0);
        assert!(playing.iter().all(|s| *s == 0.0));
        // Stop in the middle of a word cuts it short.
        h.send(Command::Stop);
        h.send(Command::RecordClip { track: 0, slot: 0 });
        h.run_beats(0.2);
        h.send(Command::Stop);
        let after = h.run_beats(1.0);
        assert!(after[2 * 512..].iter().all(|s| s.abs() < 1e-3), "the word is gone in a few milliseconds");
        assert_eq!(said(&mut h, None), clicks, "and without the voice, the clicks alone");
    }

    #[test]
    fn recording_counts_in_before_the_transport_starts() {
        let mut h = Harness::new();
        h.send(Command::SetCountIn(1.0));
        h.send(Command::SetPosition(8.0));
        h.send(Command::SetArm { track: 0, armed: true });
        h.send(Command::SetArrangementRecord(true));
        h.send(Command::Play);
        // One bar at 120 BPM is two seconds: the clicks, and the transport still.
        let count = h.run_beats(3.9);
        assert!(!h.shared.playing.load(Ordering::Relaxed));
        assert_eq!(h.shared.position(), 8.0);
        assert!(h.shared.count_in() > 0.0 && h.shared.count_in() <= 0.2, "{}", h.shared.count_in());
        let clicks = count.chunks(2).map(|f| f[0]).collect::<Vec<_>>();
        let starts = (0..4).filter(|&b| energy(&clicks[b * 24_000..b * 24_000 + 2400]) > 0.5).count();
        assert_eq!(starts, 4, "a click on each beat");
        // Then it plays and records from where it was.
        h.run_beats(0.2);
        assert!(h.shared.playing.load(Ordering::Relaxed));
        assert_eq!(h.shared.count_in(), 0.0);
        let beat = h.shared.position();
        assert!(beat > 8.0 && beat < 8.2, "{beat}");

        // Play alone does not count in, and Stop cancels a count-in.
        h.send(Command::Stop);
        h.send(Command::SetArrangementRecord(false));
        h.send(Command::Play);
        h.run_beats(0.1);
        assert!(h.shared.playing.load(Ordering::Relaxed));
        h.send(Command::Stop);
        h.send(Command::RecordClip { track: 0, slot: 3 });
        h.run_beats(1.0);
        assert!(!h.shared.playing.load(Ordering::Relaxed), "a session take counts in too");
        h.send(Command::Stop);
        h.run_beats(4.0);
        assert!(!h.shared.playing.load(Ordering::Relaxed));
        assert_eq!(h.shared.count_in(), 0.0);
    }

    #[test]
    fn armed_tracks_take_live_input_over_the_input_track() {
        let mut h = Harness::new();
        h.send(Command::SetInputTrack(Some(0)));
        h.send(Command::SetArm { track: 1, armed: true });
        h.play_note(64, 1.0);
        h.run_beats(0.5);
        assert!(h.shared.tracks[1].peak.take() > 0.0);
        assert_eq!(h.shared.tracks[0].peak.take(), 0.0);
    }

    #[test]
    fn session_recording_starts_quantized_and_captures_notes() {
        let mut h = Harness::new();
        h.send(Command::SetArm { track: 0, armed: true });
        h.send(Command::SetClip { track: 1, slot: 0, clip: Some(one_note_clip()) });
        h.send(Command::LaunchClip { track: 1, slot: 0 });
        h.run_beats(1.0);
        h.send(Command::RecordClip { track: 0, slot: 0 });
        h.run_beats(1.0); // beat 2: still waiting for the bar
        assert!(h.shared.tracks[0].queued_record.load(Ordering::Relaxed));
        h.play_note(60, 1.0); // before the take starts: not captured
        h.run_beats(0.1);
        h.play_note(60, 0.0);
        h.run_beats(2.5); // past beat 4: recording
        assert_eq!(h.shared.tracks[0].recording.load(Ordering::Relaxed), 0);
        assert_eq!(h.shared.tracks[0].record_start(), 4.0);
        h.play_note(62, 0.8);
        h.run_beats(1.0);
        h.play_note(62, 0.0);
        h.run_beats(0.1);
        let notes = h.recorded();
        assert_eq!(notes.len(), 1, "only the note played during the take is recorded");
        assert_eq!(notes[0].pitch, 62);
        assert!(notes[0].start >= 4.0 && (notes[0].length - 1.0).abs() < 0.05);

        h.send(Command::StopRecording(0));
        h.run_beats(0.1);
        assert_eq!(h.shared.tracks[0].recording.load(Ordering::Relaxed), NONE);
        assert_eq!(h.playing(0), 0, "the recorded slot keeps playing");
    }

    #[test]
    fn arrangement_recording_captures_armed_tracks_and_flushes_on_stop() {
        let mut h = Harness::new();
        h.send(Command::SetArm { track: 3, armed: true });
        h.send(Command::SetArrangementRecord(true));
        h.send(Command::Play);
        h.run_beats(1.0);
        h.play_note(48, 0.7);
        h.run_beats(1.0);
        h.send(Command::Stop); // the held note is closed at the stop position
        h.run_beats(0.1);
        let notes = h.recorded();
        assert_eq!(notes.len(), 1);
        assert_eq!((notes[0].track, notes[0].pitch), (3, 48));
        assert!((notes[0].start - 1.0).abs() < 0.05 && (notes[0].length - 1.0).abs() < 0.05);
        assert!(!h.shared.arrangement_recording.load(Ordering::Relaxed));
    }

    #[test]
    fn the_sustain_pedal_holds_notes_and_records_them_that_long() {
        let mut h = Harness::new();
        h.send(Command::SetArm { track: 0, armed: true });
        h.send(Command::SetArrangementRecord(true));
        h.send(Command::Play);
        h.run_beats(1.0);
        let pedal = |h: &mut Harness, value: f32| assert!(h.live.push(LiveNote::control(Controller::Cc(64), 0, value)).is_ok());
        pedal(&mut h, 1.0);
        h.play_note(60, 0.8);
        h.run_beats(0.5);
        h.play_note(60, 0.0); // let go with the pedal down: still sounding
        h.play_note(64, 0.8);
        h.run_beats(0.5);
        h.play_note(64, 0.0);
        h.run_beats(1.0);
        assert!(h.recorded().is_empty(), "nothing ends while the pedal is down");
        let sounding = h.run_beats(0.2);
        assert!(sounding.iter().any(|s| s.abs() > 0.01), "the notes ring on");
        pedal(&mut h, 0.0);
        h.run_beats(0.1);
        let mut notes = h.recorded();
        notes.sort_by_key(|n| n.pitch);
        assert_eq!(notes.iter().map(|n| n.pitch).collect::<Vec<_>>(), [60, 64]);
        assert!((notes[0].start - 1.0).abs() < 0.05 && (notes[0].length - 2.2).abs() < 0.05, "{:?}", notes[0]);
        assert!((notes[1].length - 1.7).abs() < 0.05, "{:?}", notes[1]);

        // Struck again under the pedal: the first note ends at the second.
        pedal(&mut h, 1.0);
        h.play_note(67, 0.8);
        h.run_beats(0.2);
        h.play_note(67, 0.0);
        h.run_beats(0.3);
        h.play_note(67, 0.9);
        h.run_beats(0.1);
        let notes = h.recorded();
        assert_eq!(notes.len(), 1);
        assert!((notes[0].length - 0.5).abs() < 0.05, "{:?}", notes[0]);
        pedal(&mut h, 0.0);
        h.run_beats(0.1);
        assert!(h.recorded().is_empty(), "the key struck again is still held");
        h.play_note(67, 0.0);
        h.run_beats(0.1);
        assert_eq!(h.recorded().len(), 1);
    }

    #[test]
    fn automation_drives_mixer_and_device_parameters() {
        use crate::model::{AutomationPoint, Param};
        let mut h = Harness::new();
        // Volume fades from silence to full over the first bar; a send opens at beat 2.
        let lanes = vec![
            AutomationLane {
                param: Param::Volume,
                points: vec![AutomationPoint { beat: 0.0, value: 0.0, curve: 0.0 }, AutomationPoint { beat: 4.0, value: 1.0, curve: 0.0 }],
            },
            AutomationLane {
                param: Param::Send(0),
                points: vec![AutomationPoint { beat: 1.99, value: 0.0, curve: 0.0 }, AutomationPoint { beat: 2.0, value: 1.0, curve: 0.0 }],
            },
            AutomationLane {
                param: Param::Device { device: 0, param: 0 },
                points: vec![AutomationPoint { beat: 0.0, value: 100.0, curve: 0.0 }],
            },
        ];
        h.send(Command::InsertDevice {
            target: Target::Track(0),
            index: 0,
            slot: ChainSlot::new(&Device::new(Effect::AutoFilter(Default::default())), SR),
        });
        h.send(Command::SetAutomation { target: Target::Track(0), lanes: Box::new(lanes) });
        let mut clip = MidiClip::new("drone", 4.0, [0, 0, 0]);
        clip.notes.push(Note { start: 0.0, length: 4.0, pitch: 48, velocity: 1.0, chance: 1.0 });
        h.send(Command::SetClip { track: 0, slot: 0, clip: Some(Box::new(PlayClip::Midi(clip))) });
        h.send(Command::LaunchClip { track: 0, slot: 0 });

        let early = energy(&h.run_beats(0.25));
        h.run_beats(1.5);
        assert_eq!(h.shared.returns[0].take(), 0.0, "the send is still closed");
        let late = energy(&h.run_beats(0.5));
        assert!(late > early * 10.0, "the fade-in should raise the level ({early} -> {late})");
        h.run_beats(0.5);
        assert!(h.shared.returns[0].take() > 0.0, "the send opened at beat 2");
        assert_eq!(h.engine.tracks[0].channel.automation.len(), 3);
        let Effect::AutoFilter(p) = h.engine.tracks[0].channel.chain[0].processor.effect() else { panic!() };
        assert_eq!(p.cutoff, 100.0, "device parameters follow their lane");
    }

    /// It keeps both sides: a sound only in what differs between left and
    /// right (in antiphase) is there, not cancelled out.
    #[test]
    fn the_analyzer_keeps_left_and_right() {
        let analyzer = Analyzer::new();
        analyzer.watch(Some((Target::Track(0), 0)));
        let left: Vec<f32> = (0..1000).map(|i| (i as f32 * 0.1).sin() * 0.5).collect();
        let right: Vec<f32> = left.iter().map(|x| -x).collect();
        analyzer.push(&left, &right);
        let (mut l, mut r) = (vec![0.0; 1000], vec![0.0; 1000]);
        assert_eq!(analyzer.read(&mut l, &mut r), 1000);
        assert_eq!((l, r), (left, right));
    }

    /// The analyzer hears the sound right after the device it listens to, and
    /// nothing from other channels.
    #[test]
    fn the_analyzer_listens_after_one_device() {
        use crate::model::UtilityParams;
        let mut h = Harness::new();
        for (index, gain_db) in [(0, 0.0), (1, -20.0)] {
            let device = Device::new(Effect::Utility(UtilityParams { gain_db, ..Default::default() }));
            h.send(Command::InsertDevice { target: Target::Track(0), index, slot: ChainSlot::new(&device, SR) });
        }
        let mut clip = MidiClip::new("drone", 4.0, [0, 0, 0]);
        clip.notes.push(Note { start: 0.0, length: 4.0, pitch: 48, velocity: 1.0, chance: 1.0 });
        h.send(Command::SetClip { track: 0, slot: 0, clip: Some(Box::new(PlayClip::Midi(clip))) });
        h.send(Command::LaunchClip { track: 0, slot: 0 });
        let (mut heard, mut right) = (vec![0.0; 4096], vec![0.0; 4096]);
        let mut level = |h: &mut Harness, what| {
            h.shared.analyzer.watch(what);
            assert_eq!(h.shared.analyzer.watching(), what);
            h.run_beats(0.25);
            h.shared.analyzer.read(&mut heard, &mut right);
            energy(&heard)
        };
        h.run_beats(0.25);
        let before = level(&mut h, Some((Target::Track(0), 0)));
        let after = level(&mut h, Some((Target::Track(0), 1)));
        assert!(before > 0.0);
        assert!((after / before - 0.01).abs() < 0.002, "−20 dB later in the chain: {before} → {after}");
        assert_eq!(level(&mut h, Some((Target::Track(1), 0))), 0.0, "another track is silent");
        assert_eq!(level(&mut h, None), 0.0, "listening to nothing");
        for what in [Some((Target::Return(3), 2)), Some((Target::Master, 15))] {
            h.shared.analyzer.watch(what);
            assert_eq!(h.shared.analyzer.watching(), what);
        }
    }

    /// A compressor's meter reaches the UI: how much it reduces, after each
    /// block; a multiband's, each band; nothing once it's turned off.
    #[test]
    fn compressor_meters_reach_the_ui() {
        use crate::model::{GlueParams, MultibandParams, UtilityParams};
        let mut h = Harness::new();
        let devices = [
            Device::new(Effect::Utility(UtilityParams { gain_db: 12.0, ..Default::default() })),
            Device::new(Effect::Glue(GlueParams { threshold_db: -30.0, ..Default::default() })),
            Device::new(Effect::Multiband(MultibandParams::default())),
        ];
        for (index, device) in devices.iter().enumerate() {
            h.send(Command::InsertDevice { target: Target::Track(0), index, slot: ChainSlot::new(device, SR) });
        }
        let mut clip = MidiClip::new("drone", 4.0, [0, 0, 0]);
        clip.notes.push(Note { start: 0.0, length: 4.0, pitch: 48, velocity: 1.0, chance: 1.0 });
        h.send(Command::SetClip { track: 0, slot: 0, clip: Some(Box::new(PlayClip::Midi(clip))) });
        h.send(Command::LaunchClip { track: 0, slot: 0 });
        h.run_beats(1.0);
        let analyzer = &h.shared.analyzer;
        assert!(analyzer.meter(Target::Track(0), 1)[0] > 3.0, "{:?}", analyzer.meter(Target::Track(0), 1));
        assert!(analyzer.meter(Target::Track(0), 2).iter().any(|&b| b != 0.0));
        assert_eq!(analyzer.meter(Target::Track(0), 0), [0.0; METER_VALUES], "a Utility has no meter");
        assert_eq!(analyzer.meter(Target::Track(1), 1), [0.0; METER_VALUES], "another track's");
        h.send(Command::UpdateDevice { target: Target::Track(0), index: 1, device: Device { enabled: false, ..devices[1] } });
        h.run_beats(0.25);
        assert_eq!(h.shared.analyzer.meter(Target::Track(0), 1), [0.0; METER_VALUES], "off: nothing");
    }

    #[test]
    fn clip_envelopes_follow_the_clip_and_win_over_track_automation() {
        use crate::model::{AutomationPoint, Param};
        let ramp = |param| AutomationLane {
            param,
            points: vec![AutomationPoint { beat: 0.0, value: 0.0, curve: 0.0 }, AutomationPoint { beat: 2.0, value: 1.0, curve: 0.0 }],
        };
        let near = |a: f32, b: f32| (a - b).abs() < 0.05;
        // A session clip, 4 beats, its volume rising over its first 2; the track's
        // own automation says 0.25 throughout.
        let mut h = Harness::new();
        h.send(Command::SetAutomation {
            target: Target::Track(0),
            lanes: Box::new(vec![AutomationLane { param: Param::Volume, points: vec![AutomationPoint { beat: 0.0, value: 0.25, curve: 0.0 }] }]),
        });
        let mut clip = MidiClip::new("env", 4.0, [0, 0, 0]);
        clip.envelopes.push(ramp(Param::Volume));
        h.send(Command::SetClip { track: 0, slot: 0, clip: Some(Box::new(PlayClip::Midi(clip.clone()))) });
        h.send(Command::LaunchClip { track: 0, slot: 0 });
        h.run_beats(1.0);
        let gain = h.engine.tracks[0].channel.gain;
        assert!(near(gain, 0.5), "half way up its ramp, over the track's 0.25: {gain}");
        h.run_beats(2.0);
        assert!(near(h.engine.tracks[0].channel.gain, 1.0), "held after the last point");
        // The clip loops: its envelope starts again.
        h.run_beats(2.0);
        let gain = h.engine.tracks[0].channel.gain;
        assert!(near(gain, 0.5), "a loop later, the same place in the clip: {gain}");
        // Stopped: the track's automation again.
        h.send(Command::BackToArrangement);
        h.run_beats(0.25);
        assert!(near(h.engine.tracks[0].channel.gain, 0.25));

        // On the arrangement, from where the clip is placed.
        let mut h = Harness::new();
        let placed = PlacedClip::new(8.0, 8.0, PlayClip::Midi(clip));
        h.send(Command::SetArrangement { track: 0, clips: Box::new(vec![placed]) });
        h.send(Command::Play);
        h.run_beats(6.0);
        let before = h.engine.tracks[0].channel.gain;
        assert!(near(before, 1.0), "before the clip, untouched: {before}");
        h.run_beats(3.0);
        let gain = h.engine.tracks[0].channel.gain;
        assert!(near(gain, 0.5), "a beat into the clip: {gain}");
        h.run_beats(4.0);
        let gain = h.engine.tracks[0].channel.gain;
        assert!(near(gain, 0.5), "a beat into its second loop: {gain}");
    }

    #[test]
    fn swing_delays_only_off_beat_notes() {
        assert_eq!(swing_offset(0.0, 0.25, 1.0), 0.0);
        assert!((swing_offset(0.25, 0.25, 1.0) - 0.25 / 3.0).abs() < 1e-12);
        assert_eq!(swing_offset(0.5, 0.25, 1.0), 0.0);
        assert!((swing_offset(0.75, 0.25, 0.5) - 0.25 / 6.0).abs() < 1e-12);
        assert_eq!(swing_offset(0.3, 0.25, 1.0), 0.0, "notes off the grid are left alone");
        assert_eq!(swing_offset(0.25, 0.25, 0.0), 0.0);
    }

    #[test]
    fn swing_moves_the_off_beat_note_when_playing() {
        use crate::model::SynthParams;
        // Two short sine blips on the first two sixteenths; find when the second starts.
        let onset = |amount: f32| {
            let mut h = Harness::new();
            let params = SynthParams { waveform: crate::model::Waveform::Sine, attack: 0.0005, release: 0.002, ..Default::default() };
            h.send(Command::update_instrument(0, InstrumentKind::Synth(params)));
            h.send(Command::SetSwing { amount, grid: 0.25 });
            let mut clip = MidiClip::new("blips", 4.0, [0, 0, 0]);
            for start in [0.0, 0.25] {
                clip.notes.push(Note { start, length: 0.05, pitch: 72, velocity: 1.0, chance: 1.0 });
            }
            h.send(Command::SetClip { track: 0, slot: 0, clip: Some(Box::new(PlayClip::Midi(clip))) });
            h.send(Command::LaunchClip { track: 0, slot: 0 });
            let audio = left_channel(&h.run_beats(1.0));
            // Skip the first blip (0.05 beats = 1200 frames, plus its release).
            let from = 3000;
            from + audio[from..].iter().position(|s| s.abs() > 0.001).expect("second note")
        };
        let straight = onset(0.0);
        let swung = onset(1.0);
        // A sixteenth at 120 BPM is 6000 frames; full swing delays it by a third: 2000 frames.
        assert!((straight as i64 - 6000).abs() < 64, "straight onset at {straight}");
        assert!((swung as i64 - 8000).abs() < 64, "swung onset at {swung}");
    }

    /// A clip's own groove wins over the project's swing: it swings with none
    /// set, and plays straight (its groove at 0) with the project's at full.
    #[test]
    fn a_clips_groove_overrides_the_projects_swing() {
        use crate::model::{Groove, SynthParams};
        let onset = |project: f32, groove: Option<Groove>| {
            let mut h = Harness::new();
            let params = SynthParams { waveform: crate::model::Waveform::Sine, attack: 0.0005, release: 0.002, ..Default::default() };
            h.send(Command::update_instrument(0, InstrumentKind::Synth(params)));
            h.send(Command::SetSwing { amount: project, grid: 0.25 });
            let mut clip = MidiClip::new("blips", 4.0, [0, 0, 0]);
            for start in [0.0, 0.25] {
                clip.notes.push(Note { start, length: 0.05, pitch: 72, velocity: 1.0, chance: 1.0 });
            }
            clip.groove = groove;
            h.send(Command::SetClip { track: 0, slot: 0, clip: Some(Box::new(PlayClip::Midi(clip))) });
            h.send(Command::LaunchClip { track: 0, slot: 0 });
            let audio = left_channel(&h.run_beats(1.0));
            3000 + audio[3000..].iter().position(|s| s.abs() > 0.001).expect("second note")
        };
        let swing = Groove { grid: 0.25, swing: 1.0, ..Default::default() };
        assert!((onset(0.0, Some(swing)) as i64 - 8000).abs() < 64);
        assert!((onset(1.0, Some(Groove::default())) as i64 - 6000).abs() < 64);
        assert!((onset(1.0, None) as i64 - 8000).abs() < 64, "without one, the project's");
    }

    /// When a clip with envelopes ends, what they moved comes back: the fader,
    /// a send and a device's parameter (before, they stayed as the clip left
    /// them, and the next clip played 17 dB down).
    #[test]
    fn a_clips_envelopes_end_with_it() {
        use crate::model::{AutomationPoint, UtilityParams};
        let near = |a: f32, b: f32| (a - b).abs() < 1e-4;
        let mut h = Harness::new();
        let mut quiet = audio_clip(WarpMode::Off);
        let lane = |param, value| AutomationLane { param, points: vec![AutomationPoint { beat: 0.0, value, curve: 0.0 }] };
        quiet.envelopes = vec![
            lane(Param::Volume, 0.1),
            lane(Param::Send(0), 1.0),
            lane(Param::Device { device: 0, param: 0 }, -30.0),
        ];
        h.send(Command::ReplaceChain { target: Target::Track(0), chain: build_chain(&[Device::new(Effect::Utility(UtilityParams { gain_db: 0.0, ..Default::default() }))], SR) });
        h.send(Command::SetGain { target: Target::Track(0), gain: 0.8 });
        h.send(Command::SetSend { track: 0, send: 0, amount: 0.25 });
        let clips = vec![PlacedClip::new(0.0, 2.0, PlayClip::Audio(quiet, sine_sample())), PlacedClip::new(2.0, 2.0, PlayClip::Audio(audio_clip(WarpMode::Off), sine_sample()))];
        h.send(Command::SetArrangement { track: 0, clips: Box::new(clips) });
        h.send(Command::Play);
        h.run_beats(1.0);
        let t = &h.engine.tracks[0];
        assert!(near(t.channel.gain, 0.1) && near(t.sends[0], 1.0), "the envelopes rule inside the clip");
        h.run_beats(2.0);
        let t = &h.engine.tracks[0];
        assert!(near(t.channel.gain, 0.8), "the fader again: {}", t.channel.gain);
        assert!(near(t.sends[0], 0.25), "the send again: {}", t.sends[0]);
        assert!(near(t.channel.chain[0].processor.effect().get(0), 0.0), "the device again: {}", t.channel.chain[0].processor.effect().get(0));
    }

    /// A drum loop at 125 played at 150: in Beats every hit sounds once, where
    /// it should (Stretch's grains repeat some a few ms later, an echo).
    #[test]
    fn beats_mode_plays_each_hit_once() {
        let rate = 48_000.0;
        let sixteenth = 60.0 / 125.0 / 4.0;
        let frames = (64.0 * sixteenth * rate as f64) as usize;
        // A sharp click on every sixteenth, silent in between.
        let click: Vec<f32> = (0..frames)
            .map(|i| {
                let into = (i as f64 / rate as f64) % sixteenth;
                if into < 0.001 { (1.0 - into / 0.001) as f32 * 0.8 } else { 0.0 }
            })
            .collect();
        let sample = Sample::from_channels(click.clone(), click, rate);
        sample.onsets.set((0..64).map(|k| k as f64 * sixteenth).collect()).unwrap();
        let sample = Arc::new(sample);
        let hit_share = |warp: WarpMode| {
            let mut h = Harness::new();
            let clip = AudioClip { warp, original_bpm: 125.0, length: 16.0, gain_db: 0.0, ..audio_clip(warp) };
            h.send(Command::SetTempo(150.0));
            h.send(Command::SetClip { track: 0, slot: 0, clip: Some(Box::new(PlayClip::Audio(clip, sample.clone()))) });
            h.send(Command::LaunchClip { track: 0, slot: 0 });
            // At 150, a sixteenth every 0.1 s.
            let out: Vec<f32> = h.run_beats(12.0 * 120.0 / 150.0).chunks(2).map(|f| f[0]).collect();
            let at = |s: f64| (s * rate as f64) as usize;
            let mut worst = 1f32;
            for k in 2..20 {
                let t = k as f64 * 0.1;
                let energy = |a: usize, b: usize| out[a..b].iter().map(|x| x * x).sum::<f32>();
                let share = energy(at(t - 0.002), at(t + 0.003)) / energy(at(t - 0.002), at(t + 0.06)).max(1e-12);
                worst = worst.min(share);
            }
            worst
        };
        let (beats, stretch) = (hit_share(WarpMode::Beats), hit_share(WarpMode::Stretch));
        println!("energía de cada golpe en sus primeros 3 ms (el peor): Beats {beats:.3}, Stretch {stretch:.3}");
        assert!(beats > 0.95, "in Beats each hit is all in its first 3 ms: {beats}");
        assert!(stretch < beats, "Stretch smears some: {stretch}");
    }

    /// Muting a group silences what its tracks send to the returns too (before,
    /// a muted bus still fed the reverb).
    #[test]
    fn a_muted_group_silences_its_tracks_sends() {
        let level = |muted: bool| {
            let mut h = Harness::new();
            let mut parents = [None; MAX_TRACKS];
            // Track 1 in the group on track 0 (groups come before their tracks).
            parents[1] = Some(0);
            h.send(Command::SetGroups(parents));
            h.send(Command::SetSend { track: 1, send: 0, amount: 1.0 });
            h.send(Command::SetMute { target: Target::Track(0), mute: muted });
            h.send(Command::SetClip { track: 1, slot: 0, clip: Some(Box::new(PlayClip::Audio(audio_clip(WarpMode::Off), sine_sample()))) });
            h.send(Command::LaunchClip { track: 1, slot: 0 });
            energy(&h.run_beats(2.0))
        };
        assert!(level(false) > 100.0);
        assert_eq!(level(true), 0.0, "nothing of the group is heard");
    }

    /// A render starts at full level: the first hit of an export or a freeze is
    /// not faded in (it was 30 dB down for its first 5 ms).
    #[test]
    fn the_first_block_is_not_faded_in() {
        let mut h = Harness::new();
        h.send(Command::SetGain { target: Target::Track(0), gain: 0.5 });
        h.send(Command::SetClip { track: 0, slot: 0, clip: Some(Box::new(PlayClip::Audio(audio_clip(WarpMode::Off), sine_sample()))) });
        h.send(Command::LaunchClip { track: 0, slot: 0 });
        let mut first = vec![0.0; 512 * 2];
        h.engine.process(&mut first, 2);
        // After the clip's own 3 ms fade: what comes out over what goes in stays
        // the same through the block (a ramp from silence would make it grow).
        let input = |i: usize| (i as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.5;
        let ratios: Vec<f32> = (150..512).filter(|&i| input(i).abs() > 0.3).map(|i| first[2 * i] / input(i)).collect();
        let (low, high) = ratios.iter().fold((f32::MAX, 0f32), |(l, h), &r| (l.min(r), h.max(r)));
        assert!(high > 0.1 && (high - low) / high < 0.02, "{low} … {high}");
    }

    /// An effect added inside a Wavetable synth while it plays changes its layout:
    /// the app sends a rebuilt synth, and that is the one heard (before, the
    /// running one only took the parameters and ignored the new slot).
    #[test]
    fn an_effect_added_inside_a_synth_is_heard_at_once() {
        use crate::model::{UtilityParams, WaveParams};
        use crate::wavetable::builtin;
        let level = |with_fx: bool| -> f32 {
            let mut h = Harness::new();
            let base = InstrumentKind::Wavetable(WaveParams::default());
            h.send(Command::set_instrument(0, base, SR));
            h.send(Command::SetWavetables { track: 0, tables: Box::new(vec![Arc::new(builtin(0)), Arc::new(builtin(3))]) });
            let mut clip = MidiClip::new("A", 4.0, [0, 0, 0]);
            clip.notes.push(Note { start: 0.0, length: 4.0, pitch: 60, velocity: 1.0, chance: 1.0 });
            h.send(Command::SetClip { track: 0, slot: 0, clip: Some(Box::new(PlayClip::Midi(clip))) });
            h.send(Command::LaunchClip { track: 0, slot: 0 });
            h.run_beats(0.5);
            if with_fx {
                let mut p = WaveParams::default();
                p.fx[0] = Some(Device::new(Effect::Utility(UtilityParams { gain_db: -40.0, ..Default::default() })));
                let kind = InstrumentKind::Wavetable(p);
                assert!(base.needs_rebuild(&kind));
                h.send(Command::set_instrument(0, kind, SR));
            }
            energy(&h.run_beats(1.0))
        };
        let (plain, with) = (level(false), level(true));
        assert!(plain > 1.0, "{plain}");
        assert!(with < plain * 0.01, "the added −40 dB is heard: {with} vs {plain}");
    }

    /// One NaN in a track's audio (a damaged float WAV, a plugin that blew up),
    /// sent to a reverb: the track is silenced for that block and the rest plays
    /// on. Before, the reverb kept it and the master was NaN for good.
    #[test]
    fn an_invalid_sample_never_poisons_the_mix() {
        let mut h = Harness::new();
        let mut bad: Vec<f32> = (0..48_000).map(|i| (i as f32 * 0.05).sin() * 0.3).collect();
        bad[1000] = f32::NAN;
        let bad = Arc::new(Sample::from_channels(bad.clone(), bad, SR));
        h.send(Command::SetClip { track: 0, slot: 0, clip: Some(Box::new(PlayClip::Audio(audio_clip(WarpMode::Off), bad))) });
        h.send(Command::SetSend { track: 0, send: 0, amount: 0.5 });
        h.send(Command::ReplaceChain { target: Target::Return(0), chain: build_chain(&[Device::new(Effect::Reverb(Default::default()))], SR) });
        h.send(Command::SetClip { track: 1, slot: 0, clip: Some(Box::new(PlayClip::Audio(audio_clip(WarpMode::Off), sine_sample()))) });
        h.send(Command::LaunchClip { track: 0, slot: 0 });
        h.send(Command::LaunchClip { track: 1, slot: 0 });
        let audio = h.run_beats(8.0);
        assert!(audio.iter().all(|s| s.is_finite()), "the output stays valid");
        assert!(energy(&audio[audio.len() / 2..]) > 100.0, "the healthy track still sounds");
        assert!(h.shared.faults.load(Ordering::Relaxed) > 0);
        assert_eq!(h.shared.last_fault(), Fault::Track(0), "and the app is told which one");
    }

    /// A tempo that is not a number is ignored: the transport goes on.
    #[test]
    fn a_nan_tempo_is_ignored() {
        let mut h = Harness::new();
        h.send(Command::SetTempo(140.0));
        h.send(Command::Play);
        h.run_beats(1.0);
        h.send(Command::SetTempo(f64::NAN));
        h.send(Command::SetTempo(f64::INFINITY));
        h.run_beats(1.0);
        let position = h.shared.position();
        assert!(position.is_finite() && position > 1.5, "{position}");
    }

    /// A finite level no sound has (a filter that ran away) is a fault too:
    /// silenced, and the reverb after it keeps nothing of it.
    #[test]
    fn a_runaway_level_is_a_fault() {
        let mut h = Harness::new();
        let mut bad: Vec<f32> = (0..48_000).map(|i| (i as f32 * 0.05).sin() * 0.3).collect();
        bad[1000] = 1e12;
        let bad = Arc::new(Sample::from_channels(bad.clone(), bad, SR));
        h.send(Command::SetClip { track: 0, slot: 0, clip: Some(Box::new(PlayClip::Audio(audio_clip(WarpMode::Off), bad))) });
        h.send(Command::SetSend { track: 0, send: 0, amount: 0.5 });
        h.send(Command::ReplaceChain { target: Target::Return(0), chain: build_chain(&[Device::new(Effect::Reverb(Default::default()))], SR) });
        h.send(Command::SetOutputLimit(false));
        h.send(Command::LaunchClip { track: 0, slot: 0 });
        let audio = h.run_beats(8.0);
        assert!(audio.iter().all(|s| s.abs() < 2.0), "{}", audio.iter().fold(0f32, |m, s| m.max(s.abs())));
        assert_eq!(h.shared.last_fault(), Fault::Track(0));
    }

    #[test]
    fn audio_clips_play_in_every_warp_mode() {
        for warp in WarpMode::ALL {
            let mut h = Harness::new();
            h.send(Command::SetClip { track: 0, slot: 0, clip: Some(Box::new(PlayClip::Audio(audio_clip(warp), sine_sample()))) });
            h.send(Command::LaunchClip { track: 0, slot: 0 });
            let audio = h.run_beats(4.0);
            assert!(audio.iter().all(|s| s.is_finite()));
            assert!(energy(&audio) > 100.0, "{warp:?} should be audible");
        }
    }

    #[test]
    fn repitch_follows_tempo_and_stretch_keeps_pitch() {
        let pitch_at_double_tempo = |warp| {
            let mut h = Harness::new();
            h.send(Command::SetTempo(240.0));
            h.send(Command::SetClip { track: 0, slot: 0, clip: Some(Box::new(PlayClip::Audio(audio_clip(warp), sine_sample()))) });
            h.send(Command::LaunchClip { track: 0, slot: 0 });
            // At 240 BPM, run_beats(1.0) renders 0.5 s of audio; skip the first moments.
            h.run_beats(0.2);
            let audio = left_channel(&h.run_beats(1.0));
            crossings(&audio) as f64 / 0.5
        };
        let repitch = pitch_at_double_tempo(WarpMode::Repitch);
        let stretch = pitch_at_double_tempo(WarpMode::Stretch);
        assert!((repitch - 880.0).abs() < 20.0, "Re-Pitch at double tempo should sound an octave up, got {repitch} Hz");
        assert!((stretch - 440.0).abs() < 20.0, "Stretch should keep 440 Hz, got {stretch} Hz");
    }

    /// The browser's preview plays a file once, transport stopped, then is silent.
    #[test]
    fn a_previewed_file_plays_once() {
        let mut h = Harness::new();
        h.send(Command::PreviewSample(Some(sine_sample())));
        // The 1 s sine: 2 beats at 120 BPM.
        let during = left_channel(&h.run_beats(1.6));
        h.run_beats(0.6);
        let after = h.run_beats(1.0);
        assert!((crossings(&during) as f64 / 0.8 - 440.0).abs() < 10.0, "at its own pitch");
        assert!(energy(&during) > 100.0);
        assert!(energy(&after) < 1e-6, "once, not looping");
        // Stopped halfway.
        h.send(Command::PreviewSample(Some(sine_sample())));
        h.run_beats(0.5);
        h.send(Command::PreviewSample(None));
        assert!(energy(&h.run_beats(0.5)) < 1e-6);
    }

    /// A note at 50 % plays about half the laps, the same laps every time the
    /// song is played; at 100 % every lap, at 0 % never.
    #[test]
    fn a_notes_chance_decides_each_lap_the_same_every_time() {
        let laps = |chance: f32| -> Vec<bool> {
            let mut h = Harness::new();
            let mut clip = MidiClip::new("hat", 1.0, [0, 0, 0]);
            clip.notes.push(Note { chance, ..Note::new(0.0, 0.1, 60, 1.0) });
            h.send(Command::SetClip { track: 0, slot: 0, clip: Some(Box::new(PlayClip::Midi(clip))) });
            h.send(Command::LaunchClip { track: 0, slot: 0 });
            (0..64).map(|_| energy(&h.run_beats(1.0)) > 1e-3).collect()
        };
        let half = laps(0.5);
        let count = half.iter().filter(|&&p| p).count();
        assert!((20..=44).contains(&count), "about half: {count} of 64");
        assert_eq!(laps(0.5), half, "the same laps again");
        assert!(laps(1.0).iter().all(|&p| p));
        assert!(laps(0.0).iter().all(|&p| !p));
    }

    /// Two copies of a clip on the Arrangement take their chances each: the
    /// second plays other notes than the first (from the 2026-10b audit, where
    /// they were the same), and the same ones every time. The first, at the
    /// song's start, plays as a Session clip does.
    #[test]
    fn copies_of_a_clip_take_their_own_chances() {
        // Sixteen hats at 50 %, one per sixteenth of a four-beat clip.
        let mut clip = MidiClip::new("hats", 4.0, [0, 0, 0]);
        for k in 0..16 {
            clip.notes.push(Note { chance: 0.5, ..Note::new(k as f64 * 0.25, 0.1, 60, 1.0) });
        }
        let heard = |placed: Vec<PlacedClip>| -> Vec<bool> {
            let mut h = Harness::new();
            h.send(Command::SetArrangement { track: 0, clips: Box::new(placed) });
            h.send(Command::Play);
            (0..32).map(|_| energy(&h.run_beats(0.25)) > 1e-3).collect()
        };
        let copies = || vec![PlacedClip::new(0.0, 4.0, PlayClip::Midi(clip.clone())), PlacedClip::new(4.0, 4.0, PlayClip::Midi(clip.clone()))];
        let both = heard(copies());
        let (first, second) = both.split_at(16);
        let differ = first.iter().zip(second).filter(|(a, b)| a != b).count();
        assert!(differ >= 3, "{differ} of 16 sixteenths differ: {first:?} {second:?}");
        assert_eq!(heard(copies()), both, "the same every time");
        let session = {
            let mut h = Harness::new();
            h.send(Command::SetClip { track: 0, slot: 0, clip: Some(Box::new(PlayClip::Midi(clip.clone()))) });
            h.send(Command::LaunchClip { track: 0, slot: 0 });
            (0..16).map(|_| energy(&h.run_beats(0.25)) > 1e-3).collect::<Vec<_>>()
        };
        assert_eq!(first, &session[..], "the first copy plays as before");
    }

    /// A clip switched off stays where it is, silent, with its automation;
    /// switched on again it plays.
    #[test]
    fn a_switched_off_clip_is_silent() {
        let run = |muted: bool, audio: bool| {
            let mut h = Harness::new();
            let clip = if audio {
                PlayClip::Audio(AudioClip { muted, ..audio_clip(WarpMode::Repitch) }, sine_sample())
            } else {
                let mut midi = MidiClip::new("a", 1.0, [0, 0, 0]);
                midi.notes.push(Note::new(0.0, 0.5, 60, 1.0));
                midi.muted = muted;
                PlayClip::Midi(midi)
            };
            h.send(Command::SetClip { track: 0, slot: 0, clip: Some(Box::new(clip)) });
            h.send(Command::LaunchClip { track: 0, slot: 0 });
            energy(&h.run_beats(2.0))
        };
        for audio in [false, true] {
            assert!(run(false, audio) > 1.0, "audio {audio}: on, it sounds");
            assert!(run(true, audio) < 1e-9, "audio {audio}: off, silent");
        }
    }

    /// A previewed loop plays at the project's tempo and goes on looping, past
    /// the end of its file; another preview stops it.
    #[test]
    fn a_previewed_loop_follows_the_tempo_and_loops() {
        let mut h = Harness::new();
        // The 1 s sine as one beat at 60 BPM: at 120, twice as fast, an octave up.
        let clip = AudioClip { length: 1.0, original_bpm: 60.0, ..audio_clip(WarpMode::Repitch) };
        h.send(Command::PreviewClip(Some(Box::new(PlayClip::Audio(clip, sine_sample())))));
        h.run_beats(4.0);
        let later = left_channel(&h.run_beats(2.0));
        assert!((crossings(&later) as f64 - 880.0).abs() < 20.0, "{} Hz", crossings(&later));
        h.send(Command::PreviewSample(None));
        assert!(energy(&h.run_beats(0.5)) < 1e-6, "stopped");
    }

    /// While the song plays, the loop is in time with it: its start on the
    /// song's beats, not where the preview began.
    #[test]
    fn a_previewed_loop_is_in_time_with_the_song() {
        let mut h = Harness::new();
        // A click at the file's start, a beat (0.5 s at 120) long.
        let mut click = vec![0f32; 24_000];
        click[..48].fill(0.9);
        let sample = Arc::new(Sample::from_channels(click.clone(), click, 48_000.0));
        h.send(Command::SetPosition(0.25));
        h.send(Command::Play);
        h.run_beats(0.0);
        h.send(Command::PreviewClip(Some(Box::new(PlayClip::Audio(AudioClip { length: 1.0, ..audio_clip(WarpMode::Repitch) }, sample)))));
        let audio = left_channel(&h.run_beats(1.0));
        let first = audio.iter().position(|s| s.abs() > 0.1).unwrap();
        // The next beat is 0.75 beats away: 0.375 s.
        assert!((first as i64 - 18_000).abs() < 300, "first click at {first}");
    }

    /// Between warp markers the file plays at each stretch's own speed.
    #[test]
    fn warp_markers_set_the_speed_of_each_stretch() {
        // At 120 BPM a beat is 0.5 s: the first beat plays 0.8 s of the file (×1.6),
        // the second 0.2 s (×0.4).
        let mut clip = audio_clip(WarpMode::Repitch);
        clip.warp_markers = [(0.0, 0.0), (1.0, 0.8), (2.0, 1.0)].map(|(beat, seconds)| WarpMarker { beat, seconds }).to_vec();
        let mut h = Harness::new();
        h.send(Command::SetClip { track: 0, slot: 0, clip: Some(Box::new(PlayClip::Audio(clip.clone(), sine_sample()))) });
        h.send(Command::LaunchClip { track: 0, slot: 0 });
        h.run_beats(0.1);
        let first = crossings(&left_channel(&h.run_beats(0.8))) as f64 / 0.4;
        h.run_beats(0.2);
        let second = crossings(&left_channel(&h.run_beats(0.8))) as f64 / 0.4;
        assert!((first - 704.0).abs() < 20.0, "{first} Hz");
        assert!((second - 176.0).abs() < 20.0, "{second} Hz");

        // In Stretch the pitch stays and the file's point at 0.8 s lands on beat 1.
        let mut click: Vec<f32> = vec![0.0; 48_000];
        for (i, s) in click[38_400..39_400].iter_mut().enumerate() {
            *s = (i as f32 * 0.3).sin() * 0.8;
        }
        let sample = Arc::new(Sample::from_channels(click.clone(), click, 48_000.0));
        clip.warp = WarpMode::Stretch;
        let mut h = Harness::new();
        h.send(Command::SetClip { track: 0, slot: 0, clip: Some(Box::new(PlayClip::Audio(clip, sample))) });
        h.send(Command::LaunchClip { track: 0, slot: 0 });
        let audio = left_channel(&h.run_beats(2.0));
        let onset = audio.iter().position(|s| s.abs() > 0.05).expect("the click");
        assert!((onset as i64 - 24_000).abs() < 1_500, "on beat 1 (24000), got {onset}");
    }

    /// Two pieces that follow on cross-fade at the cut: no dip to silence there,
    /// as each one fading out on its own would leave.
    #[test]
    fn butting_audio_clips_cross_fade_without_a_gap() {
        let level = |v: f32| Arc::new(Sample::from_channels(vec![v; 96_000], vec![v; 96_000], 48_000.0));
        let (first, second) = (level(0.5), level(0.5));
        let mut clip = audio_clip(WarpMode::Off);
        clip.length = 1.0;
        let mut later = clip.clone();
        later.offset = 0.5;
        let mut clips = vec![
            PlacedClip::new(0.0, 1.0, PlayClip::Audio(clip.clone(), first.clone())),
            PlacedClip::new(1.0, 1.0, PlayClip::Audio(later.clone(), second.clone())),
            // Looping: no cross-fade (it repeats, there's nothing to play on into).
            PlacedClip::new(4.0, 2.0, PlayClip::Audio(clip.clone(), first.clone())),
        ];
        link_neighbours(&mut clips);
        assert_eq!(clips.iter().map(|c| c.joined).collect::<Vec<_>>(), vec![(false, true), (true, false), (false, false)]);

        let render = |joined: [(bool, bool); 2]| {
            let (mut l, mut r) = (vec![0.0; 48_000], vec![0.0; 48_000]);
            let per_sample = 2.0 / 48_000.0;
            render_audio_clip(&clip, &first, 0.0, 1.0, joined[0], (0, 48_000), 0.0, per_sample, 120.0, None, &mut l, &mut r);
            render_audio_clip(&later, &second, 1.0, 2.0, joined[1], (0, 48_000), 0.0, per_sample, 120.0, None, &mut l, &mut r);
            l
        };
        // Around the cut (beat 1 = frame 24000).
        let lowest = |audio: &[f32]| audio[23_500..24_500].iter().copied().fold(f32::INFINITY, f32::min);
        assert!(lowest(&render([(false, false); 2])) < 0.01, "each fading alone dips to silence");
        let crossed = render([(false, true), (true, false)]);
        assert!((lowest(&crossed) - 0.5).abs() < 1e-3, "{}", lowest(&crossed));
        assert!(crossed[23_500..24_500].iter().all(|s| (s - 0.5).abs() < 1e-3), "and never goes above either");
        // The outer edges still fade.
        assert!(crossed[0].abs() < 0.01 && crossed[47_999].abs() < 0.01);
    }

    #[test]
    fn arrangement_audio_clips_stop_at_their_end() {
        let mut h = Harness::new();
        let placed = PlacedClip::new(0.0, 1.0, PlayClip::Audio(audio_clip(WarpMode::Repitch), sine_sample()));
        h.send(Command::SetArrangement { track: 0, clips: Box::new(vec![placed]) });
        h.send(Command::Play);
        let during = h.run_beats(1.0);
        let after = h.run_beats(1.0);
        assert!(energy(&during) > 100.0);
        assert!(energy(&after) < 1e-6);
    }

    #[test]
    fn arrangement_clips_play_at_their_position() {
        let mut h = Harness::new();
        h.send(Command::SetArrangement { track: 0, clips: arrangement_with_note_at(4.0) });
        h.send(Command::Play);
        let before = h.run_beats(3.5);
        assert!(energy(&before) < 1e-6, "nothing should sound before the clip");
        let during = h.run_beats(1.5);
        assert!(energy(&during) > 1.0, "the arrangement clip should sound");
    }

    #[test]
    fn session_launch_overrides_arrangement_until_back_to_arrangement() {
        let mut h = Harness::new();
        h.send(Command::SetArrangement { track: 0, clips: arrangement_with_note_at(0.0) });
        h.send(Command::SetClip { track: 0, slot: 0, clip: Some(one_note_clip()) });
        h.send(Command::LaunchClip { track: 0, slot: 0 });
        h.run_beats(0.5);
        assert!(!h.shared.tracks[0].follows_arrangement.load(Ordering::Relaxed));
        h.send(Command::BackToArrangement);
        h.run_beats(0.1);
        assert!(h.shared.tracks[0].follows_arrangement.load(Ordering::Relaxed));
        assert_eq!(h.playing(0), NONE);
    }

    /// A note held on a keyboard goes on sounding when the loop jumps back.
    #[test]
    fn a_held_live_note_sounds_across_the_loop_jump() {
        let mut h = Harness::new();
        h.send(Command::SetInputTrack(Some(2)));
        h.send(Command::SetLoop { enabled: true, start: 0.0, end: 2.0 });
        h.send(Command::Play);
        h.play_note(60, 0.9);
        h.run_beats(1.5);
        h.shared.tracks[2].peak.take();
        // Across the jump (at beat 2) and well after it (past any release), still held.
        h.run_beats(1.5);
        h.shared.tracks[2].peak.take();
        h.run_beats(0.5);
        assert!(h.shared.tracks[2].peak.take() > 0.05, "the held note was cut at the loop");
        h.play_note(60, 0.0);
        h.run_beats(1.0);
        h.shared.tracks[2].peak.take();
        h.run_beats(0.5);
        assert_eq!(h.shared.tracks[2].peak.take(), 0.0, "and it stops on its note-off");
    }

    /// An arrangement note that goes past the loop's end stops there: nothing
    /// hangs on after the jump.
    #[test]
    fn arrangement_notes_end_at_the_loop_jump() {
        let mut h = Harness::new();
        let mut clip = MidiClip::new("long", 16.0, [0, 0, 0]);
        clip.notes.push(Note { start: 1.0, length: 8.0, pitch: 60, velocity: 1.0, chance: 1.0 });
        h.send(Command::SetArrangement { track: 0, clips: Box::new(vec![PlacedClip::new(0.0, 16.0, PlayClip::Midi(clip))]) });
        h.send(Command::SetLoop { enabled: true, start: 0.0, end: 2.0 });
        h.send(Command::Play);
        h.run_beats(1.5);
        assert!(h.shared.tracks[0].peak.take() > 0.05, "the note plays");
        // After the jump, before it starts again at beat 1 (release tail aside).
        h.run_beats(1.0);
        h.shared.tracks[0].peak.take();
        h.run_beats(0.3);
        assert_eq!(h.shared.tracks[0].peak.take(), 0.0, "the note hung on past the loop's end");
    }

    #[test]
    fn loop_wraps_the_playhead() {
        let mut h = Harness::new();
        h.send(Command::SetLoop { enabled: true, start: 4.0, end: 8.0 });
        h.send(Command::SetPosition(4.0));
        h.send(Command::Play);
        h.run_beats(5.0);
        let pos = h.shared.position();
        assert!((4.9..5.1).contains(&pos), "expected about beat 5 after wrapping, got {pos}");
    }

    #[test]
    fn solo_mutes_other_tracks_and_sends_reach_returns() {
        let mut h = Harness::new();
        h.send(Command::SetClip { track: 0, slot: 0, clip: Some(one_note_clip()) });
        h.send(Command::SetClip { track: 1, slot: 0, clip: Some(one_note_clip()) });
        h.send(Command::SetSolo { track: 1, solo: true });
        h.send(Command::SetSend { track: 1, send: 0, amount: 1.0 });
        h.send(Command::LaunchScene(0));
        h.run_beats(1.0);
        assert_eq!(h.shared.tracks[0].peak.take(), 0.0);
        assert!(h.shared.tracks[1].peak.take() > 0.0);
        assert!(h.shared.returns[0].take() > 0.0);
    }

    /// A clip's fades: silent at its edges, full in between, at half power
    /// halfway through each (equal-power curves); placed, at its edges as
    /// placed; looping on (the Session), on every lap.
    #[test]
    fn clip_fades_shape_its_edges() {
        use crate::model::Fades;
        let rate = 48_000.0;
        let sample = Sample::from_channels(vec![0.5; 48_000 * 8], vec![0.5; 48_000 * 8], rate);
        let mut clip = AudioClip { aligned: true, clean: true, hard_start: false, seamless: false, hard_laps: false, fades: Fades::new(1.0, 2.0), name: "c".into(), color: [0; 3], sample: String::new(), length: 8.0, offset: 0.0, warp: WarpMode::Off, original_bpm: 120.0, gain_db: 0.0, transpose: 0.0, envelopes: Vec::new(), warp_markers: Vec::new(), takes: Vec::new(), key: None, muted: false };
        // 120 BPM: a beat is 24 000 frames.
        let (left, _) = render_audio(&clip, &sample, 8.0, 120.0, rate);
        let at = |beat: f64| left[(beat * 24_000.0) as usize];
        assert!(at(0.0).abs() < 1e-3);
        assert!((at(0.5) - 0.5 * std::f32::consts::FRAC_1_SQRT_2).abs() < 0.01, "{}", at(0.5));
        assert!((at(3.0) - 0.5).abs() < 1e-3);
        assert!((at(7.0) - 0.5 * std::f32::consts::FRAC_1_SQRT_2).abs() < 0.01, "{}", at(7.0));
        assert!(at(7.999).abs() < 0.01);
        // Longer than the clip: fitted to it (the fade-in first, all of it).
        clip.fades = Fades::new(20.0, 20.0);
        let (left, _) = render_audio(&clip, &sample, 8.0, 120.0, rate);
        let at = |beat: f64| left[(beat * 24_000.0) as usize];
        assert!((at(4.0) - 0.5 * std::f32::consts::FRAC_1_SQRT_2).abs() < 0.01, "{}", at(4.0));
        assert!(at(7.99) > 0.49 && left.iter().all(|s| s.is_finite()));
        // Looping: each lap fades in again.
        clip.length = 2.0;
        clip.fades = Fades::new(0.5, 0.0);
        let (mut l, mut r) = (vec![0.0; 24_000 * 4], vec![0.0; 24_000 * 4]);
        render_audio_clip(&clip, &sample, 0.0, f64::INFINITY, (false, false), (0, 96_000), 0.0, 120.0 / 60.0 / 48_000.0, 120.0, None, &mut l, &mut r);
        assert!(l[48_000 + 10].abs() < 0.01, "the second lap starts silent again");
        assert!((l[48_000 + 30_000] - 0.5).abs() < 1e-3);
    }

    /// Every return can be sent to, up to the last; one sent nothing stays silent.
    #[test]
    fn the_last_return_is_heard_too() {
        let mut h = Harness::new();
        h.send(Command::SetClip { track: 0, slot: 0, clip: Some(one_note_clip()) });
        let mut sends = [0.0; MAX_RETURNS];
        sends[MAX_RETURNS - 1] = 1.0;
        h.send(Command::SetSends { track: 0, sends });
        h.send(Command::LaunchScene(0));
        h.run_beats(1.0);
        assert!(h.shared.returns[MAX_RETURNS - 1].take() > 0.0);
        assert_eq!(h.shared.returns[0].take(), 0.0);
    }

    /// Tracks 1 and 2 in group 0, track 3 outside.
    fn grouped() -> Harness {
        let mut h = Harness::new();
        for t in 1..=3 {
            h.send(Command::SetClip { track: t, slot: 0, clip: Some(one_note_clip()) });
        }
        let mut parents = [None; MAX_TRACKS];
        parents[1] = Some(0);
        parents[2] = Some(0);
        h.send(Command::SetGroups(parents));
        h.send(Command::LaunchScene(0));
        h
    }

    fn peaks(h: &Harness) -> Vec<f32> {
        (0..4).map(|t| h.shared.tracks[t].peak.take()).collect()
    }

    #[test]
    fn a_group_plays_its_tracks_through_its_fader() {
        let mut h = grouped();
        h.run_beats(0.5);
        let p = peaks(&h);
        assert!(p.iter().all(|&x| x > 0.0), "the group sounds with its tracks: {p:?}");
        // The group's fader down: its tracks go quiet in the master, the other doesn't.
        let mut alone = grouped();
        alone.send(Command::SetMute { target: Target::Track(3), mute: true });
        let with_group = energy(&alone.run_beats(0.5));
        let mut h = grouped();
        h.send(Command::SetMute { target: Target::Track(3), mute: true });
        h.send(Command::SetMute { target: Target::Track(0), mute: true });
        let without = energy(&h.run_beats(0.5));
        assert!(with_group > 1.0 && without < 1e-6, "{with_group} {without}");
    }

    #[test]
    fn soloing_inside_and_outside_a_group() {
        // A track inside: it and its group sound, not its sibling nor the rest.
        let mut h = grouped();
        h.send(Command::SetSolo { track: 1, solo: true });
        h.run_beats(0.5);
        let p = peaks(&h);
        assert!(p[0] > 0.0 && p[1] > 0.0 && p[2] == 0.0 && p[3] == 0.0, "{p:?}");
        // The group: all its tracks.
        let mut h = grouped();
        h.send(Command::SetSolo { track: 0, solo: true });
        h.run_beats(0.5);
        let p = peaks(&h);
        assert!(p[0] > 0.0 && p[1] > 0.0 && p[2] > 0.0 && p[3] == 0.0, "{p:?}");
    }

    #[test]
    fn groups_follow_their_tracks_when_reordered_and_nest() {
        assert_eq!(processing_order(&std::array::from_fn(|i| match i { 1 => Some(0), 2 => Some(1), _ => None }), &[0; MAX_TRACKS])[..3], [2, 1, 0]);
        let mut h = grouped();
        // Group and tracks moved to the end of the first four: 3, 0, 1, 2.
        let mut order: [usize; MAX_TRACKS] = std::array::from_fn(|i| i);
        order[..4].copy_from_slice(&[3, 0, 1, 2]);
        h.send(Command::ReorderTracks(order));
        h.run_beats(0.1);
        assert_eq!(&h.engine.parents[..4], &[None, None, Some(1), Some(1)]);
        // A group after its tracks is refused.
        let mut wrong = [None; MAX_TRACKS];
        wrong[0] = Some(3);
        h.send(Command::SetGroups(wrong));
        h.run_beats(0.1);
        assert_eq!(h.engine.parents[0], None);
    }

    /// Track 1 plays on, with a ducker; track 0 (muted, as a sidechain source
    /// needs not be heard) plays a note half a beat in. The level of track 1
    /// just after that note.
    fn sidechained(sidechain: Option<u32>) -> f32 {
        let mut h = Harness::new();
        let mut ids = [0u32; MAX_TRACKS];
        ids[0] = 7;
        ids[1] = 8;
        h.send(Command::SetTrackIds(ids));
        let mut held = MidiClip::new("pad", 4.0, [0, 0, 0]);
        held.notes.push(Note { start: 0.0, length: 4.0, pitch: 48, velocity: 1.0, chance: 1.0 });
        h.send(Command::SetClip { track: 1, slot: 0, clip: Some(Box::new(PlayClip::Midi(held))) });
        let mut hit = MidiClip::new("hit", 4.0, [0, 0, 0]);
        hit.notes.push(Note { start: 0.5, length: 0.25, pitch: 60, velocity: 1.0, chance: 1.0 });
        h.send(Command::SetClip { track: 0, slot: 0, clip: Some(Box::new(PlayClip::Midi(hit))) });
        h.send(Command::SetMute { target: Target::Track(0), mute: true });
        let params = crate::model::DuckerParams { depth: 1.0, release: 0.2, sidechain, ..Default::default() };
        let ducker = Device::new(Effect::Ducker(params));
        h.send(Command::InsertDevice { target: Target::Track(1), index: 0, slot: ChainSlot::new(&ducker, SR) });
        h.send(Command::LaunchScene(0));
        h.run_beats(0.52);
        energy(&h.run_beats(0.1))
    }

    #[test]
    fn a_sidechain_ducks_when_its_source_sounds() {
        let free = sidechained(None);
        let ducked = sidechained(Some(7));
        // A source that does not exist: nothing to listen to, so the tempo-synced
        // pump instead, which is back up half a beat in.
        let missing = sidechained(Some(99));
        assert!(ducked < free * 0.3, "ducked by the source: {ducked} vs {free}");
        assert!(missing > free * 0.9, "{missing} vs {free}");
    }

    /// Shared among threads, a track still hears its sidechain source's sound of
    /// this block, also when that source takes long (it waits for it): the
    /// same samples as on one thread.
    ///
    /// A heavy track of its own comes first, so the audio thread (which takes
    /// tasks in order) is busy with it while a worker takes the source: with
    /// only the source and the track that waits for it, the audio thread could
    /// take both before a worker woke (on Windows CI, every time).
    #[test]
    fn with_threads_a_sidechain_waits_for_its_source() {
        let run = |threads: usize| {
            let mut h = Harness::new();
            h.engine.set_threads(threads);
            // Shared however light.
            h.engine.share_above = std::time::Duration::ZERO;
            let mut ids = [0u32; MAX_TRACKS];
            ids[0] = 6;
            ids[1] = 7;
            ids[2] = 8;
            h.send(Command::SetTrackIds(ids));
            let held = |name: &str| {
                let mut clip = MidiClip::new(name, 4.0, [0, 0, 0]);
                clip.notes.push(Note { start: 0.0, length: 4.0, pitch: 48, velocity: 1.0, chance: 1.0 });
                clip
            };
            // Busy work for whoever takes track 0 first (the audio thread).
            h.send(Command::SetClip { track: 0, slot: 0, clip: Some(Box::new(PlayClip::Midi(held("busy")))) });
            for _ in 0..6 {
                let reverb = Device::new(Effect::Reverb(Default::default()));
                h.send(Command::InsertDevice { target: Target::Track(0), index: 0, slot: ChainSlot::new(&reverb, SR) });
            }
            h.send(Command::SetClip { track: 2, slot: 0, clip: Some(Box::new(PlayClip::Midi(held("pad")))) });
            let mut hits = MidiClip::new("hits", 4.0, [0, 0, 0]);
            for k in 0..8 {
                hits.notes.push(Note { start: k as f64 * 0.5, length: 0.1, pitch: 60, velocity: 1.0, chance: 1.0 });
            }
            h.send(Command::SetClip { track: 1, slot: 0, clip: Some(Box::new(PlayClip::Midi(hits))) });
            h.send(Command::SetMute { target: Target::Track(1), mute: true });
            // A slow source: whoever processes it takes a while.
            for _ in 0..6 {
                let reverb = Device::new(Effect::Reverb(Default::default()));
                h.send(Command::InsertDevice { target: Target::Track(1), index: 0, slot: ChainSlot::new(&reverb, SR) });
            }
            let params = crate::model::DuckerParams { depth: 1.0, release: 0.2, sidechain: Some(7), ..Default::default() };
            h.send(Command::InsertDevice { target: Target::Track(2), index: 0, slot: ChainSlot::new(&Device::new(Effect::Ducker(params)), SR) });
            h.send(Command::LaunchScene(0));
            let out = h.run_beats(4.0);
            (out, h.engine.helped())
        };
        let (one, _) = run(1);
        // A busy machine may keep the workers asleep through a whole run: it
        // is made again until they take part, for up to a minute (as the
        // stress test waits for them; on Windows CI they join in slowly). Every
        // run is checked, the ones they took part in or not.
        let started = std::time::Instant::now();
        let (mut helped, mut runs) = (0, 0);
        while helped == 0 && (runs == 0 || started.elapsed() < std::time::Duration::from_secs(60)) {
            let (four, by_workers) = run(4);
            assert!(one.iter().zip(&four).all(|(a, b)| a.to_bits() == b.to_bits()), "the sidechain heard something else");
            helped = by_workers;
            runs += 1;
        }
        assert!(helped > 0, "the other threads did nothing in {runs} runs ({:.0?})", started.elapsed());
        assert!(energy(&one) > 0.1);
    }

    /// Every instrument (the Polychrome too) with effects, a group,
    /// a send and sidechains, shared among threads in callbacks of any size,
    /// sounds as on one thread in callbacks of 1024: the same samples. The
    /// sidechains: a track listening to one outside its group, the group to
    /// one of its tracks, and two loops (a track listening to its own group,
    /// two tracks listening to each other), heard a cell (64 frames) late.
    #[test]
    fn neither_threads_nor_the_buffer_size_change_the_sound() {
        use crate::model::{AutoFilterParams, CompressorParams, DuckerParams, ReverbParams};
        let kinds: Vec<InstrumentKind> = InstrumentKind::catalog().to_vec();
        let render = |threads: usize, sizes: &[usize]| {
            let (mut engine, mut handle) = crate::audio::detached(SR);
            engine.set_threads(threads);
            engine.share_above = std::time::Duration::ZERO;
            assert!(handle.send(Command::SetTrackIds(std::array::from_fn(|t| t as u32 + 1))));
            let mut parents = [None; MAX_TRACKS];
            for (t, kind) in kinds.iter().enumerate() {
                assert!(handle.send(Command::set_instrument(t, *kind, SR)));
                assert!(handle.send(Command::SetSamples { track: t, samples: Box::new(vec![sine_sample(); 16]) }));
                assert!(handle.send(Command::SetWavetables { track: t, tables: Box::new(vec![Arc::new(crate::wavetable::builtin(0)), Arc::new(crate::wavetable::builtin(3))]) }));
                let mut clip = MidiClip::new("busy", 4.0, [0, 0, 0]);
                if matches!(kind, InstrumentKind::Acid(_)) {
                    // A low line with slides (overlapping notes), accents and rests.
                    for (start, length, pitch, velocity) in [(0.0, 0.3, 36u8, 0.95f32), (0.25, 0.4, 48, 0.7), (1.0, 0.1, 38, 0.6), (1.5, 0.3, 43, 1.0), (1.75, 0.5, 31, 0.9), (3.0, 0.2, 36, 0.7)] {
                        clip.notes.push(Note { start, length, pitch, velocity, chance: 1.0 });
                    }
                } else {
                    for (i, pitch) in [36u8, 48, 55, 38, 60, 42, 67, 72].iter().enumerate() {
                        clip.notes.push(Note { start: i as f64 * 0.5, length: 0.3 + 0.1 * (i % 3) as f64, pitch: *pitch, velocity: 0.7, chance: 1.0 });
                    }
                }
                assert!(handle.send(Command::SetArrangement { track: t, clips: Box::new(vec![PlacedClip::new(0.0, 16.0, PlayClip::Midi(clip))]) }));
                let filter = Device::new(Effect::AutoFilter(AutoFilterParams { lfo_amount: 2.0, lfo_beats: 0.5, ..Default::default() }));
                let mut chain = vec![filter, Device::new(Effect::Delay(Default::default()))];
                // Ids are index + 1; tracks 1 to 3 play into the group, track 0.
                let ducker = |id: u32| Device::new(Effect::Ducker(DuckerParams { depth: 0.8, sidechain: Some(id), ..Default::default() }));
                match t {
                    // The group listens to one of its tracks.
                    0 => chain.push(Device::new(Effect::Compressor(CompressorParams { threshold_db: -30.0, ratio: 8.0, attack_ms: 1.0, sidechain: Some(3), ..Default::default() }))),
                    // In the group, to its own group: a loop.
                    1 => chain.push(ducker(1)),
                    // In the group, to a track outside it.
                    3 => chain.push(ducker(6)),
                    // Two tracks listening to each other: a loop.
                    4 => chain.push(ducker(6)),
                    5 => chain.push(ducker(5)),
                    _ => {}
                }
                // A vocoder whose carrier is another track, and a voice shift (late: compensated).
                if t == 4 {
                    chain.push(Device::new(Effect::Vocoder(crate::model::VocoderParams { sidechain: Some(8), ..Default::default() })));
                }
                if t == 5 {
                    chain.push(Device::new(Effect::VoiceShift(crate::model::VoiceShiftParams { pitch: 5.0, formant: -2.0, ..Default::default() })));
                }
                // Transitions switched by a lane (late: compensated): repeats
                // falling in pitch through a filter, and a tape stopping.
                let transition = match t {
                    6 => Some(crate::model::TransitionParams { mode: crate::model::TransitionMode::Repeat, grid_beats: 1.0 / 6.0, pitch: -1.0, decay_db: 1.0, filter: Some(crate::model::FilterMode::LowPass), sweep: -0.2, ..Default::default() }),
                    8 => Some(crate::model::TransitionParams { mode: crate::model::TransitionMode::TapeStop, length_beats: 0.5, curve: 0.4, ..Default::default() }),
                    _ => None,
                };
                if let Some(p) = transition {
                    let device = chain.len();
                    chain.push(Device::new(Effect::Transition(p)));
                    let points = [(0.0, 0.0), (1.37, 0.0), (1.37, 1.0), (3.0, 1.0), (3.0, 0.0), (4.1, 0.0), (4.1, 1.0)];
                    let points = points.iter().map(|&(beat, value)| crate::model::AutomationPoint { beat, value, curve: 0.0 }).collect();
                    assert!(handle.send(Command::SetAutomation { target: Target::Track(t), lanes: Box::new(vec![AutomationLane { param: Param::Device { device, param: 0 }, points }]) }));
                }
                // Vocoders following MIDI: another track's notes (one after it
                // in the list, processed first), one across a loop (none heard),
                // and their own track's.
                let following = |sidechain| Device::new(Effect::Vocoder(crate::model::VocoderParams { midi: true, sidechain, carrier: crate::model::VocoderCarrier::SuperSaw, ..Default::default() }));
                match t {
                    2 => chain.push(following(Some(10))),
                    5 => chain.push(following(Some(5))),
                    7 => chain.push(following(None)),
                    _ => {}
                }
                assert!(handle.send(Command::ReplaceChain { target: Target::Track(t), chain: build_chain(&chain, SR) }));
                assert!(handle.send(Command::SetSend { track: t, send: 0, amount: 0.3 }));
                if (1..4).contains(&t) {
                    parents[t] = Some(0);
                }
            }
            assert!(handle.send(Command::SetGroups(parents)));
            let reverb = Device::new(Effect::Reverb(ReverbParams { mix: 1.0, ..Default::default() }));
            assert!(handle.send(Command::ReplaceChain { target: Target::Return(0), chain: build_chain(&[reverb], SR) }));
            assert!(handle.send(Command::SetOutputLimit(false)));
            assert!(handle.send(Command::Play));
            let total = 3 * 48_000;
            let mut out = Vec::with_capacity(2 * total);
            let mut k = 0;
            while out.len() < 2 * total {
                let n = sizes[k % sizes.len()];
                k += 1;
                let mut block = vec![0f32; 2 * n];
                engine.process(&mut block, 2);
                handle.collect_garbage();
                out.extend(block);
            }
            out.truncate(2 * total);
            (out, engine.helped())
        };
        let (one, _) = render(1, &[1024]);
        // A busy machine may keep the workers asleep through a whole render:
        // it is made again until they take part.
        let mut tries = 0;
        let (shared, helped) = loop {
            let made = render(4, &[1, 63, 64, 500, 1024, 4096, 37]);
            tries += 1;
            if made.1 > 0 || tries == 20 {
                break made;
            }
        };
        assert!(helped > 0, "the other threads did nothing");
        assert!(energy(&one) > 1.0);
        let first = one.iter().zip(&shared).position(|(a, b)| a.to_bits() != b.to_bits());
        assert_eq!(first, None, "differ from frame {:?}", first.map(|i| i / 2));
    }

    /// A low acid line with slides (overlapping notes), accents (velocity
    /// over 80 %), rests long enough for the voice to fall silent and
    /// retriggers: the same samples in blocks of 64, 256, 1024 and odd sizes.
    #[test]
    fn the_acid_line_does_not_depend_on_the_buffer_size() {
        let line = || {
            let mut clip = MidiClip::new("acid", 4.0, [0, 0, 0]);
            // (start, length, pitch, velocity): slides at 0.75 and 2.25, accents.
            for (start, length, pitch, velocity) in [(0.0, 0.2, 36u8, 0.7f32), (0.5, 0.3, 36, 0.95), (0.75, 0.4, 48, 0.7), (1.5, 0.1, 38, 0.6), (2.0, 0.3, 43, 1.0), (2.25, 0.5, 31, 0.9), (3.25, 0.2, 36, 0.7), (3.5, 0.25, 48, 0.85)] {
                clip.notes.push(Note { start, length, pitch, velocity, chance: 1.0 });
            }
            clip
        };
        let render = |params: crate::model::AcidParams, sizes: &[usize]| {
            let (mut engine, mut handle) = crate::audio::detached(SR);
            assert!(handle.send(Command::set_instrument(0, InstrumentKind::Acid(params), SR)));
            assert!(handle.send(Command::SetArrangement { track: 0, clips: Box::new(vec![PlacedClip::new(0.0, 16.0, PlayClip::Midi(line()))]) }));
            assert!(handle.send(Command::SetOutputLimit(false)));
            assert!(handle.send(Command::Play));
            let total = 4 * 48_000;
            let mut out = Vec::with_capacity(2 * total);
            let mut k = 0;
            while out.len() < 2 * total {
                let n = sizes[k % sizes.len()];
                k += 1;
                let mut block = vec![0f32; 2 * n];
                engine.process(&mut block, 2);
                handle.collect_garbage();
                out.extend(block);
            }
            out.truncate(2 * total);
            out
        };
        for (name, params) in crate::model::AcidParams::presets() {
            let reference = render(params, &[1024]);
            assert!(energy(&reference) > 0.1, "{name} is silent");
            for sizes in [&[64usize][..], &[256], &[1, 63, 500, 4096, 37]] {
                let other = render(params, sizes);
                let first = reference.iter().zip(&other).position(|(a, b)| a.to_bits() != b.to_bits());
                assert_eq!(first, None, "{name} in blocks of {sizes:?} differs from frame {:?}", first.map(|i| i / 2));
            }
        }
    }

    /// A pad in a group with a kick, ducked by its own group (a loop): it hears
    /// the group a cell (64 frames) late, so it ducks, the same in callbacks
    /// of any size and on any number of threads.
    #[test]
    fn a_track_listening_to_its_own_group_hears_it_a_fixed_cell_late() {
        use crate::model::DuckerParams;
        let render = |sidechain: Option<u32>, pad_plays: bool, threads: usize, sizes: &[usize]| {
            let (mut engine, mut handle) = crate::audio::detached(SR);
            engine.set_threads(threads);
            engine.share_above = std::time::Duration::ZERO;
            assert!(handle.send(Command::SetTrackIds(std::array::from_fn(|t| t as u32 + 1))));
            let mut pad = MidiClip::new("pad", 4.0, [0, 0, 0]);
            pad.notes.extend(pad_plays.then_some(Note { start: 0.0, length: 4.0, pitch: 48, velocity: 0.6, chance: 1.0 }));
            let mut kick = MidiClip::new("kick", 4.0, [0, 0, 0]);
            for k in 0..4 {
                kick.notes.push(Note { start: k as f64, length: 0.1, pitch: 36, velocity: 1.0, chance: 1.0 });
            }
            assert!(handle.send(Command::set_instrument(1, InstrumentKind::Kick(Default::default()), SR)));
            assert!(handle.send(Command::SetArrangement { track: 1, clips: Box::new(vec![PlacedClip::new(0.0, 16.0, PlayClip::Midi(kick))]) }));
            assert!(handle.send(Command::SetArrangement { track: 2, clips: Box::new(vec![PlacedClip::new(0.0, 16.0, PlayClip::Midi(pad))]) }));
            let ducker = Device::new(Effect::Ducker(DuckerParams { depth: 1.0, release: 0.3, sidechain, ..Default::default() }));
            // Without a sidechain, no ducker (it would pump to the beat).
            let chain = if sidechain.is_some() { vec![ducker] } else { vec![] };
            assert!(handle.send(Command::ReplaceChain { target: Target::Track(2), chain: build_chain(&chain, SR) }));
            let mut parents = [None; MAX_TRACKS];
            parents[1] = Some(0);
            parents[2] = Some(0);
            assert!(handle.send(Command::SetGroups(parents)));
            assert!(handle.send(Command::SetOutputLimit(false)));
            assert!(handle.send(Command::Play));
            let total = 2 * 48_000;
            let mut out = Vec::with_capacity(2 * total);
            let mut k = 0;
            while out.len() < 2 * total {
                let n = sizes[k % sizes.len()];
                k += 1;
                let mut block = vec![0f32; 2 * n];
                engine.process(&mut block, 2);
                handle.collect_garbage();
                out.extend(block);
            }
            out.truncate(2 * total);
            out
        };
        let reference = render(Some(1), true, 1, &[1024]);
        for (threads, sizes) in [(1, &[64usize][..]), (1, &[256]), (1, &[1, 63, 500, 37]), (4, &[1, 63, 64, 500, 1024, 37])] {
            let other = render(Some(1), true, threads, sizes);
            let first = reference.iter().zip(&other).position(|(a, b)| a.to_bits() != b.to_bits());
            assert_eq!(first, None, "{threads} threads, blocks of {sizes:?}: differ from frame {:?}", first.map(|i| i / 2));
        }
        // It does duck: the group's kick pushes the pad down.
        let kick = render(Some(1), false, 1, &[1024]);
        let pad = |out: &[f32]| energy(&out.iter().zip(&kick).map(|(a, b)| a - b).collect::<Vec<_>>());
        let (ducked, free) = (pad(&reference), pad(&render(None, true, 1, &[1024])));
        assert!(ducked < free * 0.8, "{ducked} vs {free}");
    }

    #[test]
    fn a_sidechained_compressor_listens_to_its_source() {
        let run = |sidechain: Option<u32>| {
            let mut h = Harness::new();
            let mut ids = [0u32; MAX_TRACKS];
            ids[0] = 7;
            h.send(Command::SetTrackIds(ids));
            // A soft pad that alone stays under the threshold; a loud note on track 0.
            let mut held = MidiClip::new("pad", 4.0, [0, 0, 0]);
            held.notes.push(Note { start: 0.0, length: 4.0, pitch: 48, velocity: 0.3, chance: 1.0 });
            h.send(Command::SetClip { track: 1, slot: 0, clip: Some(Box::new(PlayClip::Midi(held))) });
            h.send(Command::SetClip { track: 0, slot: 0, clip: Some(one_note_clip()) });
            h.send(Command::SetMute { target: Target::Track(0), mute: true });
            let params = crate::model::CompressorParams { threshold_db: -30.0, ratio: 20.0, attack_ms: 1.0, sidechain, ..Default::default() };
            let device = Device::new(Effect::Compressor(params));
            h.send(Command::InsertDevice { target: Target::Track(1), index: 0, slot: ChainSlot::new(&device, SR) });
            h.send(Command::LaunchScene(0));
            energy(&h.run_beats(0.9))
        };
        let (own, keyed) = (run(None), run(Some(7)));
        assert!(keyed < own * 0.5, "{keyed} vs {own}");
    }

    #[test]
    fn sidechain_sources_are_processed_first_and_follow_reordering() {
        // Track 0 listens to 3: 3 first.
        let mut wants = [0u64; MAX_TRACKS];
        wants[0] = 1 << 3;
        assert_eq!(&processing_order(&[None; MAX_TRACKS], &wants)[..2], &[3, 0]);
        // A bass inside group 1 listening to a kick outside it (track 4): kick,
        // bass, then the group.
        let mut parents = [None; MAX_TRACKS];
        parents[2] = Some(1);
        let mut wants = [0u64; MAX_TRACKS];
        wants[2] = 1 << 4;
        let order = processing_order(&parents, &wants);
        let at = |t: usize| order.iter().position(|&o| o == t).unwrap();
        assert!(at(4) < at(2) && at(2) < at(1), "{:?}", &order[..5]);
        // A track listening to its own group: the group still comes after it.
        let mut wants = [0u64; MAX_TRACKS];
        wants[2] = 1 << 1;
        let order = processing_order(&parents, &wants);
        let at = |t: usize| order.iter().position(|&o| o == t).unwrap();
        assert!(at(2) < at(1));
        // Each track once.
        let mut seen = order.to_vec();
        seen.sort_unstable();
        assert_eq!(seen, (0..MAX_TRACKS).collect::<Vec<_>>());
        let mut h = Harness::new();
        let mut ids = [0u32; MAX_TRACKS];
        ids[0] = 5;
        h.send(Command::SetTrackIds(ids));
        let mut order: [usize; MAX_TRACKS] = std::array::from_fn(|i| i);
        order[..2].copy_from_slice(&[1, 0]);
        h.send(Command::ReorderTracks(order));
        h.run_beats(0.05);
        assert_eq!(&h.engine.ids[..2], &[0, 5]);
    }

    #[test]
    fn the_masters_tempo_lane_sets_the_tempo() {
        // 120 BPM until beat 4, then 60.
        let mut h = Harness::new();
        let mut lane = AutomationLane::new(Param::Tempo);
        for (beat, value) in [(0.0, 120.0), (3.99, 120.0), (4.0, 60.0)] {
            lane.points.push(crate::model::AutomationPoint { beat, value, curve: 0.0 });
        }
        h.send(Command::SetAutomation { target: Target::Master, lanes: Box::new(vec![lane]) });
        h.send(Command::Play);
        // Two seconds at 120: four beats.
        let frames = (2.0 * SR) as usize;
        let mut out = vec![0.0; frames * 2];
        for chunk in out.chunks_mut(512 * 2) {
            h.engine.process(chunk, 2);
        }
        let at = h.shared.position();
        assert!((at - 4.0).abs() < 0.05, "{at}");
        // Two more seconds at 60: two beats more.
        for chunk in out.chunks_mut(512 * 2) {
            h.engine.process(chunk, 2);
        }
        let at = h.shared.position();
        assert!((at - 6.0).abs() < 0.05, "{at}");
    }

    /// Switching a device off or on cross-fades for 10 ms instead of jumping
    /// (a click), and a device switched off forgets its tail: a reverb turned
    /// off over a note doesn't play that note's tail when it comes back on.
    #[test]
    fn switching_a_device_fades_and_drops_its_tail() {
        use crate::model::UtilityParams;
        let peak = |audio: &[f32]| audio.iter().fold(0f32, |m, s| m.max(s.abs()));
        // A Utility 60 dB down, switched off over a held note: the sound
        // comes back up over the fade.
        let render = |device: Option<Device>| {
            let mut h = Harness::new();
            if let Some(device) = &device {
                h.send(Command::InsertDevice { target: Target::Master, index: 0, slot: ChainSlot::new(device, SR) });
            }
            h.send(Command::SetInputTrack(Some(2)));
            h.play_note(48, 0.9);
            let mut out = h.run_beats(1.0);
            if let Some(device) = device {
                h.send(Command::UpdateDevice { target: Target::Master, index: 0, device: Device { enabled: false, ..device } });
            }
            let at = out.len();
            out.extend(h.run_beats(0.25));
            (out, at)
        };
        let quiet = Device::new(Effect::Utility(UtilityParams { gain_db: -60.0, ..Default::default() }));
        let ((dry, at), (switched, _)) = (render(None), render(Some(quiet)));
        let fade = (SWITCH_FADE * SR) as usize * 2;
        assert!(peak(&dry[at..at + fade / 5]) > 0.01, "the note sounds");
        // A fifth of the way in: no more than a fifth of the sound (and the Utility's).
        for (a, b) in switched[at..at + fade / 5].iter().zip(&dry[at..]) {
            assert!(a.abs() <= b.abs() * 0.21 + 1e-6, "{a} {b}");
        }
        assert_ne!(switched[at + fade / 2..at + fade], dry[at + fade / 2..at + fade], "still fading");
        assert_eq!(switched[at + fade + 2..], dry[at + fade + 2..], "off: the sound as it came");

        // A long reverb switched off while a note rings, and on again in silence.
        let mut h = Harness::new();
        let reverb = Device::new(Effect::Reverb(crate::model::ReverbParams { size: 1.0, mix: 1.0, ..Default::default() }));
        h.send(Command::InsertDevice { target: Target::Master, index: 0, slot: ChainSlot::new(&reverb, SR) });
        h.send(Command::SetInputTrack(Some(2)));
        h.play_note(48, 0.9);
        h.run_beats(1.0);
        h.send(Command::UpdateDevice { target: Target::Master, index: 0, device: Device { enabled: false, ..reverb } });
        h.run_beats(0.25);
        h.play_note(48, 0.0);
        h.run_beats(8.0);
        assert_eq!(peak(&h.run_beats(0.25)), 0.0, "the note is over");
        h.send(Command::UpdateDevice { target: Target::Master, index: 0, device: reverb });
        assert_eq!(peak(&h.run_beats(1.0)), 0.0, "no tail from before");
    }

    #[test]
    fn device_chain_processes_and_can_be_edited() {
        let mut h = Harness::new();
        let device = Device::new(Effect::Reverb(Default::default()));
        h.send(Command::InsertDevice { target: Target::Master, index: 0, slot: ChainSlot::new(&device, SR) });
        let mut off = device;
        off.enabled = false;
        h.send(Command::UpdateDevice { target: Target::Master, index: 0, device: off });
        h.send(Command::SetClip { track: 0, slot: 0, clip: Some(one_note_clip()) });
        h.send(Command::LaunchClip { track: 0, slot: 0 });
        let audio = h.run_beats(1.0);
        assert!(audio.iter().all(|s| s.is_finite()));
        h.send(Command::RemoveDevice { target: Target::Master, index: 0 });
        h.run_beats(0.1);
        assert!(h.engine.master.chain.is_empty());
    }

    /// A drum sound on a track of its own (a track that takes it, see
    /// `SetSoundsFrom`): the kit sounds the same as before, but that sound now
    /// comes out of that track, before the drum track's effects. In every
    /// model, the classic one's open hat too (it shares the closed one's filter).
    #[test]
    fn a_drum_sound_can_play_on_a_track_of_its_own() {
        use crate::model::{drum_note, DrumModel, DrumParams};
        let pattern = |pitches: &[u8]| {
            let mut clip = MidiClip::new("drums", 4.0, [0, 0, 0]);
            for k in 0..16 {
                for &pitch in pitches.iter().filter(|&&p| k % 4 == 0 || p != drum_note::KICK) {
                    // Under the kit's clip, which a sound on its own doesn't share.
                    clip.notes.push(Note::new(k as f64 * 0.25, 0.1, pitch, 0.5));
                }
            }
            clip
        };
        for (model, sound, pitch) in [(DrumModel::Tr909, 0usize, drum_note::KICK), (DrumModel::Tr808, 3, drum_note::CLAP), (DrumModel::Classic, 0, drum_note::KICK), (DrumModel::Classic, 5, drum_note::OPEN_HAT)] {
            let all = [drum_note::KICK, drum_note::CLAP, drum_note::CLOSED_HAT, drum_note::OPEN_HAT];
            // `takes`: track 1 takes the sound; `mute`: which track is muted.
            let render = |pitches: &[u8], takes: bool, mute: Option<usize>| {
                let mut h = Harness::new();
                let params = DrumParams { model, ..Default::default() };
                h.send(Command::set_instrument(0, InstrumentKind::DrumMachine(params), SR));
                h.send(Command::SetArrangement { track: 0, clips: Box::new(vec![PlacedClip::new(0.0, 8.0, PlayClip::Midi(pattern(pitches)))]) });
                h.send(Command::SetTrackIds(std::array::from_fn(|t| t as u32 + 1)));
                if takes {
                    let mut from = [0; MAX_TRACKS];
                    from[1] = 1;
                    h.send(Command::SetAudioFrom(from));
                    let mut sounds = [0; MAX_TRACKS];
                    sounds[1] = 1 << sound;
                    h.send(Command::SetSoundsFrom(sounds));
                }
                if let Some(track) = mute {
                    h.send(Command::SetMute { target: Target::Track(track), mute: true });
                }
                h.send(Command::SetOutputLimit(false));
                h.send(Command::Play);
                h.run_beats(8.0)
            };
            let differ = |a: &[f32], b: &[f32]| a.iter().zip(b).map(|(x, y)| (x - y).abs()).fold(0.0, f32::max);
            let whole = render(&all, false, None);
            assert!(energy(&whole) > 1.0, "{model:?} plays");
            let label = format!("{model:?}, sound {sound}");
            assert!(differ(&render(&all, true, None), &whole) < 1e-4, "{label}: the same kit");
            let rest: Vec<u8> = all.iter().copied().filter(|&p| p != pitch).collect();
            assert!(differ(&render(&all, true, Some(1)), &render(&rest, false, None)) < 1e-4, "{label}: the drum track no longer plays it");
            let alone = render(&[pitch], false, None);
            assert!(energy(&alone) > 0.1, "{label} sounds");
            // Hats choke each other: the open hat alone rings longer than with closed ones.
            if sound != 5 {
                let taken = render(&all, true, None);
                let with_rest = render(&all, true, Some(1));
                let track_only: Vec<f32> = taken.iter().zip(&with_rest).map(|(a, b)| a - b).collect();
                assert!(differ(&track_only, &alone) < 1e-4, "{label}: the track plays it as the kit did");
            }
            // The drum track muted: its sounds on other tracks are quiet too.
            assert!(energy(&render(&all, true, Some(0))) < 1e-9, "{label}: muted with the drums");
        }
    }

    // ----- Delay compensation ----------------------------------------------------

    /// A click 0.1 s into a 1 s file, upside down if `sign` is negative.
    fn click_sample(sign: f32) -> Arc<Sample> {
        let mut left = vec![0f32; 48_000];
        left[4_800] = 0.2 * sign;
        Arc::new(Sample::from_channels(left.clone(), left, 48_000.0))
    }

    /// Track `track` plays the click (`gain_db` louder) from the song's start.
    fn click_track(h: &mut Harness, track: usize, sign: f32, gain_db: f32) {
        let clip = AudioClip { gain_db, ..audio_clip(WarpMode::Off) };
        h.send(Command::SetArrangement { track, clips: Box::new(vec![PlacedClip::new(0.0, 2.0, PlayClip::Audio(clip, click_sample(sign)))]) });
    }

    /// The limiter's lookahead: 2 ms and its true-peak detector's 5 samples.
    const LOOKAHEAD: usize = 96 + 5;

    /// A limiter that never limits these clicks: only its lookahead.
    fn lookahead() -> Device {
        Device::new(Effect::Limiter(crate::model::LimiterParams { ceiling_db: 0.0, ..Default::default() }))
    }

    fn chain(h: &mut Harness, target: Target, devices: &[Device]) {
        h.send(Command::ReplaceChain { target, chain: build_chain(devices, SR) });
    }

    /// The loudest the song gets in its first beat (where the clicks are),
    /// with compensation on or off.
    fn loudest(h: &mut Harness, compensating: bool) -> f32 {
        h.send(Command::SetCompensation(compensating));
        h.send(Command::SetOutputLimit(false));
        h.send(Command::Play);
        h.run_beats(1.0).iter().fold(0f32, |m, s| m.max(s.abs()))
    }

    /// A track through a limiter (2 ms late) and one without, playing the
    /// same click upside down: in time, they cancel. Without compensation,
    /// both clicks are heard, 2 ms apart.
    #[test]
    fn a_late_effect_keeps_its_track_in_time_with_the_rest() {
        for compensating in [true, false] {
            let mut h = Harness::new();
            click_track(&mut h, 0, 1.0, 0.0);
            chain(&mut h, Target::Track(0), &[lookahead()]);
            click_track(&mut h, 1, -1.0, 0.0);
            let loudest = loudest(&mut h, compensating);
            println!("{compensating}: {loudest}");
            if compensating {
                assert!(loudest < 1e-4, "{loudest}");
                assert_eq!(h.engine.latency(), LOOKAHEAD, "the song comes out that much later");
                assert!((h.shared.compensation() - LOOKAHEAD as f64 / SR as f64).abs() < 1e-9);
            } else {
                assert!((loudest - 0.2).abs() < 1e-3, "{loudest}");
                assert_eq!(h.engine.latency(), 0);
            }
        }
    }

    /// A Transition cutting a drone, switched by a lane drawn on 1/64-note
    /// lines (which the engine applies a sub-block later): the gap starts and
    /// ends on those lines, in time with the song (its latency made up for),
    /// and the drone comes back whole.
    #[test]
    fn a_transition_on_a_lane_cuts_on_the_beat() {
        use crate::model::{AutomationPoint, TransitionMode, TransitionParams};
        let render = |with: bool| {
            let mut h = Harness::new();
            h.send(Command::set_instrument(0, InstrumentKind::Synth(Default::default()), SR));
            let mut clip = MidiClip::new("drone", 4.0, [0, 0, 0]);
            clip.notes.push(Note { start: 0.0, length: 4.0, pitch: 57, velocity: 0.8, chance: 1.0 });
            h.send(Command::SetArrangement { track: 0, clips: Box::new(vec![PlacedClip::new(0.0, 4.0, PlayClip::Midi(clip))]) });
            if with {
                chain(&mut h, Target::Track(0), &[Device::new(Effect::Transition(TransitionParams { mode: TransitionMode::Cut, ..Default::default() }))]);
                let points = [(0.0, 0.0), (1.0625, 0.0), (1.0625, 1.0), (2.0625, 1.0), (2.0625, 0.0)];
                let points = points.iter().map(|&(beat, value)| AutomationPoint { beat, value, curve: 0.0 }).collect();
                h.send(Command::SetAutomation { target: Target::Track(0), lanes: Box::new(vec![AutomationLane { param: Param::Device { device: 0, param: 0 }, points }]) });
            }
            h.send(Command::SetOutputLimit(false));
            h.send(Command::Play);
            let out: Vec<f32> = h.run_beats(3.0).chunks(2).map(|f| f[0]).collect();
            (out, h.engine.latency())
        };
        let (dry, none) = render(false);
        let (cut, late) = render(true);
        assert_eq!((none, late), (0, crate::transition::LATENCY));
        // 1/64 notes at 120 BPM are 1500 frames.
        let (on, off) = (25_500 + late, 49_500 + late);
        let fade = (0.001 * SR) as usize;
        assert_eq!(&cut[late..on], &dry[..on - late], "the same until the line");
        assert!(cut[on + fade..off - fade].iter().all(|&s| s == 0.0), "silent between");
        assert!(dry[on + fade - late..off - fade - late].iter().any(|&s| s.abs() > 0.05));
        assert_eq!(&cut[off..], &dry[off - late..cut.len() - late], "whole from the line");
    }

    /// In a group: its tracks wait for each other inside it, and the group
    /// (late itself) for the rest of the song outside it.
    #[test]
    fn a_groups_tracks_and_the_group_are_in_time() {
        let mut h = Harness::new();
        let mut parents = [None; MAX_TRACKS];
        parents[1] = Some(0);
        parents[2] = Some(0);
        h.send(Command::SetGroups(parents));
        click_track(&mut h, 1, 1.0, 0.0);
        chain(&mut h, Target::Track(1), &[lookahead()]);
        click_track(&mut h, 2, 1.0, 0.0);
        chain(&mut h, Target::Track(0), &[lookahead(), lookahead()]);
        // Twice the click, upside down, out of the group.
        click_track(&mut h, 3, -1.0, 20.0 * 2f32.log10());
        let loudest = loudest(&mut h, true);
        assert!(loudest < 1e-3, "{loudest}");
        assert_eq!(h.engine.latency(), 3 * LOOKAHEAD);
    }

    /// Sends: a late track's and an on-time track's reach a return together,
    /// and what comes out of the return (late itself) reaches the master with
    /// the tracks. Tracks 0 (late) and 1 play the click and the click upside
    /// down, and both send it: they cancel straight out and in the return.
    /// Track 2 sends its click too, and track 3 plays it twice, upside down:
    /// they cancel only if the return's click comes out with track 2's.
    #[test]
    fn sends_reach_the_returns_in_time() {
        let mut h = Harness::new();
        click_track(&mut h, 0, 1.0, 0.0);
        chain(&mut h, Target::Track(0), &[lookahead()]);
        click_track(&mut h, 1, -1.0, 0.0);
        click_track(&mut h, 2, 1.0, 0.0);
        click_track(&mut h, 3, -1.0, 20.0 * 2f32.log10());
        for track in [0, 1, 2] {
            h.send(Command::SetSend { track, send: 0, amount: 1.0 });
        }
        chain(&mut h, Target::Return(0), &[lookahead()]);
        let loudest = loudest(&mut h, true);
        println!("{loudest}");
        assert!(loudest < 1e-3, "{loudest}");
        assert_eq!(h.engine.latency(), 2 * LOOKAHEAD);
    }

    /// The metronome comes out with the song, as late as it (the master's
    /// effects included).
    #[test]
    fn the_metronome_waits_for_the_song() {
        let mut h = Harness::new();
        chain(&mut h, Target::Master, &[lookahead()]);
        h.send(Command::SetMetronome(true));
        h.send(Command::SetOutputLimit(false));
        h.send(Command::Play);
        let audio = h.run_beats(0.5);
        let first = audio.chunks(2).position(|f| f[0].abs() > 1e-6).unwrap();
        assert_eq!(first, LOOKAHEAD, "the first click on the song's first beat, as it comes out");
        assert_eq!(h.engine.latency(), LOOKAHEAD);
    }

    /// A Convolution Reverb's new space, sent as any device update, is built on
    /// another thread and reaches the device; its old response goes back to be
    /// freed. A stale one (for a device that changed again, or left) doesn't play.
    #[test]
    fn a_convolution_reverb_gets_the_response_its_new_settings_need() {
        use crate::model::{ConvolutionParams, ReverbSpace};
        let (mut engine, mut handle) = crate::detached(SR);
        let hall = ConvolutionParams { mix: 1.0, ..Default::default() };
        assert!(handle.send(Command::ReplaceChain { target: Target::Return(1), chain: build_chain(&[Device::new(Effect::Convolution(hall))], SR) }));
        let playing = |engine: &Engine| match &*engine.returns[1].chain[0].processor {
            EffectProcessor::Convolution(fx) => fx.playing(),
            _ => panic!("not a convolution"),
        };
        let mut out = vec![0.0; 256 * 2];
        engine.process(&mut out, 2);
        assert_eq!(playing(&engine).space, ReverbSpace::Hall);
        // Two quick changes: only the last one counts.
        for space in [ReverbSpace::Plate, ReverbSpace::Spring] {
            let device = Device::new(Effect::Convolution(ConvolutionParams { space, ..hall }));
            assert!(handle.send(Command::UpdateDevice { target: Target::Return(1), index: 0, device }));
        }
        let started = std::time::Instant::now();
        let mut freed = 0;
        while playing(&engine).space != ReverbSpace::Spring || freed == 0 {
            assert!(started.elapsed().as_secs() < 600, "the new response never came");
            engine.process(&mut out, 2);
            freed += handle.collect_garbage();
            std::thread::sleep(std::time::Duration::from_micros(200));
        }
        assert_eq!(handle.building_reverbs(), 0);
        // Nothing more to do: the engine stops looking.
        for _ in 0..40 {
            engine.process(&mut out, 2);
        }
        assert_eq!(engine.kernels_busy, 0);
        // A response for a device that is gone is handed back.
        assert!(handle.send(Command::UpdateDevice { target: Target::Return(1), index: 0, device: Device::new(Effect::Convolution(ConvolutionParams { space: ReverbSpace::Room, ..hall })) }));
        assert!(handle.send(Command::ReplaceChain { target: Target::Return(1), chain: Box::default() }));
        let started = std::time::Instant::now();
        let mut back = 0;
        while back < 2 {
            assert!(started.elapsed().as_secs() < 600, "the stale response never came back");
            engine.process(&mut out, 2);
            back += handle.collect_garbage();
            std::thread::sleep(std::time::Duration::from_micros(200));
        }
    }
}
