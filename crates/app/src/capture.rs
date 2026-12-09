//! Buffers audio input and cuts recorded takes out of it. The window takes the
//! input in as it draws; while it doesn't (hidden, minimised), a thread does.

use engine::{start_input_with, AudioInput, InputHandle, Marker, SharedState};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

/// Input kept while nothing is being recorded, so a take can start slightly in the past.
const IDLE_SECONDS: usize = 4;

/// How far before the frame recording began a take's start is still looked
/// for, in input frames (the transport is read a callback or two apart).
const RECORD_SLACK: u64 = 8192;

/// How a recording that was going on when Pulse closed is named (see [`Safety`]).
pub const UNFINISHED: &str = "Grabación sin terminar";

/// How often the safety copy is brought up to date on the disk.
const SAFETY_FLUSH: Duration = Duration::from_secs(1);

/// How long the window may go without taking the input in before the watch
/// does it for it, and how often the watch looks.
const UNATTENDED: Duration = Duration::from_secs(1);
const WATCH_EVERY: Duration = Duration::from_millis(250);

/// While recording, the input also goes straight to a WAV file whose header is
/// brought up to date every second: if Pulse closes in the middle of a take,
/// what was played is there. Removed when the recording ends (its takes are
/// written as usual).
struct Safety {
    writer: hound::WavWriter<std::io::BufWriter<std::fs::File>>,
    path: PathBuf,
    flushed: Instant,
}

/// What [`InputCapture::append`] writes to.
struct Taken<'a> {
    buffer: &'a mut Vec<f32>,
    first_frame: &'a mut u64,
    gaps: &'a mut Vec<engine::Gap>,
    lost: &'a mut u64,
    recording: bool,
    channels: usize,
}

pub struct InputCapture {
    /// The stream (none for an input fed by hand).
    _input: Option<AudioInput>,
    taking: Arc<Mutex<Taking>>,
    device_name: String,
    sample_rate: f32,
    channels: usize,
    pub level: f32,
}

/// The input taken so far: shared with the watch (see [`InputCapture::open`]).
struct Taking {
    handle: InputHandle,
    /// Interleaved samples; `buffer[0]` is input frame `first_frame`.
    buffer: Vec<f32>,
    first_frame: u64,
    markers: Vec<Marker>,
    level: f32,
    safety: Option<Safety>,
    /// Whether everything is being kept (recording), and the input frame it
    /// began at: a take never starts in what was heard before that.
    recording: bool,
    record_from: u64,
    /// Input the ring dropped, not yet put where it belongs in `buffer`.
    gaps: Vec<engine::Gap>,
    /// Frames of it that fell in a recording, not told yet.
    lost: u64,
    /// When the window last took the input in.
    attended: Instant,
}

impl InputCapture {
    /// Opens the input, with a watch that takes it in while the window
    /// doesn't: hidden or minimised it is not drawn, and the input's ring
    /// holds only so much.
    pub fn open(state: Arc<SharedState>, settings: &engine::AudioSettings) -> Result<Self, String> {
        let (input, handle) = start_input_with(state, settings)?;
        let capture = Self::with_handle(Some(input), handle);
        let taking = Arc::downgrade(&capture.taking);
        let watch = std::thread::Builder::new().name("pulse-input".into()).spawn(move || watch(taking));
        if let Err(e) = watch {
            crate::logs::note(&format!("La entrada de audio se queda sin vigilante: {e}"));
        }
        Ok(capture)
    }

    pub fn with_handle(input: Option<AudioInput>, handle: InputHandle) -> Self {
        let (device_name, sample_rate, channels) = (handle.device_name.clone(), handle.sample_rate, handle.channels.max(1));
        Self { _input: input, taking: Arc::new(Mutex::new(Taking::new(handle))), device_name, sample_rate, channels, level: 0.0 }
    }

    fn taking(&self) -> MutexGuard<'_, Taking> {
        lock(&self.taking)
    }

    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    pub fn sample_rate(&self) -> f32 {
        self.sample_rate
    }

    /// How many channels the input has.
    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Seconds between a sound reaching the input and Pulse getting it.
    pub fn latency(&self) -> f64 {
        self.taking().handle.latency()
    }

    /// The input mixed to one channel, for following the voice (once; given
    /// back with [`InputCapture::give_back_voice`]).
    pub fn take_voice(&mut self) -> Option<engine::VoiceInput> {
        self.taking().handle.voice.take()
    }

    pub fn give_back_voice(&mut self, voice: engine::VoiceInput) {
        if !voice.closed() {
            self.taking().handle.voice = Some(voice);
        }
    }

    /// The input for the engine to monitor (once).
    pub fn take_monitor(&mut self) -> Option<engine::MonitorInput> {
        self.taking().handle.monitor.take()
    }

    /// Moves new input into the buffer. Unless `keep_all`, only the last few seconds are kept.
    pub fn pump(&mut self, keep_all: bool) {
        let mut taking = self.taking();
        taking.attended = Instant::now();
        taking.pump(keep_all);
        let level = taking.level;
        drop(taking);
        self.level = level;
    }

    /// What the watch does when the window has not taken the input in for
    /// `after`: takes it in as the window last asked.
    #[cfg(test)]
    fn attend(&self, after: Duration) {
        self.taking().attend(after);
    }

    /// Input frames lost while recording since the last call (see
    /// [`engine::Gap`]): silence in the take.
    pub fn take_lost(&mut self) -> u64 {
        std::mem::take(&mut self.taking().lost)
    }

    /// Starts copying the input to a file in `dir` (see [`Safety`]), with the
    /// seconds already buffered (a take can start slightly in the past).
    pub fn start_safety(&mut self, dir: &Path) -> Result<(), String> {
        self.taking().start_safety(dir)
    }

    /// The recording ended: its takes are written, the copy goes.
    pub fn finish_safety(&mut self) {
        self.taking().finish_safety()
    }

    /// The recording ended but a take could not be written: the copy stays
    /// (whole, readable) where it is, and is offered at the next start.
    pub fn keep_safety(&mut self) -> Option<PathBuf> {
        self.taking().keep_safety()
    }

    /// The safety copy being written, if recording.
    pub fn safety_path(&self) -> Option<PathBuf> {
        self.taking().safety.as_ref().map(|s| s.path.clone())
    }

    /// The safety copy is brought up to date with the next input, as when
    /// [`SAFETY_FLUSH`] has gone by (tests don't wait it out).
    #[cfg(test)]
    pub fn flush_safety_soon(&mut self) {
        if let Some(safety) = &mut self.taking().safety {
            safety.flushed = Instant::now().checked_sub(SAFETY_FLUSH).unwrap_or(safety.flushed);
        }
    }

    /// Input frame captured when the transport was at `beat`, from input frame
    /// `after` on (a loop plays the same beats again on each pass).
    pub fn frame_at_beat_after(&self, beat: f64, after: u64) -> Option<u64> {
        self.taking().frame_at_beat_after(beat, after)
    }

    /// Stereo copy of `frames` input frames from `start`, from the channels
    /// `input` chooses (one of them: the same on both sides); missing input
    /// is silence.
    pub fn extract(&self, start: u64, frames: usize, input: engine::InputChannels) -> (Vec<f32>, Vec<f32>) {
        self.taking().extract(start, frames, input)
    }
}

/// A watch that died holding it (a full disk, say) leaves it as it was.
fn lock(taking: &Mutex<Taking>) -> MutexGuard<'_, Taking> {
    taking.lock().unwrap_or_else(|e| e.into_inner())
}

/// Takes the input in while the window doesn't, until the input is closed.
fn watch(taking: Weak<Mutex<Taking>>) {
    loop {
        std::thread::sleep(WATCH_EVERY);
        let Some(taking) = taking.upgrade() else { return };
        lock(&taking).attend(UNATTENDED);
    }
}

impl Taking {
    fn new(handle: InputHandle) -> Self {
        Self {
            handle,
            buffer: Vec::new(),
            first_frame: 0,
            markers: Vec::new(),
            level: 0.0,
            safety: None,
            recording: false,
            record_from: 0,
            gaps: Vec::new(),
            lost: 0,
            attended: Instant::now(),
        }
    }

    /// See [`InputCapture::attend`].
    fn attend(&mut self, after: Duration) {
        if self.attended.elapsed() >= after {
            self.pump(self.recording);
        }
    }

    fn pump(&mut self, keep_all: bool) {
        if keep_all && !self.recording {
            let got = (self.buffer.len() / self.handle.channels.max(1)) as u64;
            self.record_from = (self.first_frame + got).saturating_sub(RECORD_SLACK);
        }
        self.recording = keep_all;
        while let Ok(marker) = self.handle.markers.pop() {
            self.markers.push(marker);
        }
        let available = self.handle.samples.slots();
        if let Ok(chunk) = self.handle.samples.read_chunk(available) {
            // After the input: a gap is told before what follows it.
            while let Ok(gap) = self.handle.gaps.pop() {
                self.gaps.push(gap);
            }
            let mut taken = Taken { buffer: &mut self.buffer, first_frame: &mut self.first_frame, gaps: &mut self.gaps, lost: &mut self.lost, recording: self.recording, channels: self.handle.channels.max(1) };
            let (a, b) = chunk.as_slices();
            Self::append(&mut taken, &mut self.safety, a);
            Self::append(&mut taken, &mut self.safety, b);
            chunk.commit_all();
        }
        self.level = self.handle.take_peak().max(self.level * 0.86);

        if !keep_all {
            let channels = self.handle.channels.max(1);
            let keep = IDLE_SECONDS * self.handle.sample_rate as usize;
            let frames = self.buffer.len() / channels;
            if frames > keep {
                let drop = frames - keep;
                self.buffer.drain(..drop * channels);
                self.first_frame += drop as u64;
            }
            let oldest = self.first_frame;
            self.markers.retain(|m| m.frame >= oldest);
        }
    }

    /// Appends input as it came out of the ring, with what was lost before
    /// it where it belongs: silence while recording (the take keeps its
    /// frames); otherwise what was there is dropped, older than it by far.
    fn append(taken: &mut Taken, safety: &mut Option<Safety>, part: &[f32]) {
        let channels = taken.channels as u64;
        let mut part = part;
        loop {
            let at = *taken.first_frame * channels + taken.buffer.len() as u64;
            let Some(&gap) = taken.gaps.first() else { break };
            let until = (gap.frame * channels).saturating_sub(at) as usize;
            if until > part.len() {
                break;
            }
            taken.buffer.extend_from_slice(&part[..until]);
            Self::keep_safely(safety, &[&part[..until]]);
            part = &part[until..];
            taken.gaps.remove(0);
            if taken.recording {
                let silence = vec![0.0; (gap.frames * channels) as usize];
                taken.buffer.extend_from_slice(&silence);
                Self::keep_safely(safety, &[&silence]);
                *taken.lost += gap.frames;
            } else {
                taken.buffer.clear();
                *taken.first_frame = gap.frame + gap.frames;
            }
        }
        taken.buffer.extend_from_slice(part);
        Self::keep_safely(safety, &[part]);
    }

    fn start_safety(&mut self, dir: &Path) -> Result<(), String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("No se pudo crear {}: {e}", dir.display()))?;
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        // Claimed: two takes started in the same second (two inputs, tests side
        // by side) never write the same file.
        let path = crate::library::claim(&dir.join(format!("{UNFINISHED} {stamp}.wav")));
        let spec = hound::WavSpec { channels: self.handle.channels.max(1) as u16, sample_rate: self.handle.sample_rate as u32, bits_per_sample: 32, sample_format: hound::SampleFormat::Float };
        let writer = hound::WavWriter::create(&path, spec).map_err(|e| format!("No se pudo crear {}: {e}", path.display()))?;
        self.safety = Some(Safety { writer, path, flushed: Instant::now() });
        let buffered = std::mem::take(&mut self.buffer);
        Self::keep_safely(&mut self.safety, &[&buffered]);
        self.buffer = buffered;
        Ok(())
    }

    fn finish_safety(&mut self) {
        if let Some(safety) = self.safety.take() {
            drop(safety.writer);
            let _ = std::fs::remove_file(&safety.path);
        }
    }

    fn keep_safety(&mut self) -> Option<PathBuf> {
        let safety = self.safety.take()?;
        if let Err(e) = safety.writer.finalize() {
            crate::logs::note(&format!("La copia de seguridad de la grabación ({}) no se cerró bien: {e}", safety.path.display()));
        }
        Some(safety.path)
    }

    /// Adds input to the safety copy, if recording (see [`Safety`]).
    fn keep_safely(slot: &mut Option<Safety>, parts: &[&[f32]]) {
        let Some(safety) = slot else { return };
        let mut written = parts.iter().flat_map(|p| p.iter()).try_for_each(|&s| safety.writer.write_sample(s));
        if written.is_ok() && safety.flushed.elapsed() >= SAFETY_FLUSH {
            written = safety.writer.flush();
            safety.flushed = Instant::now();
        }
        if let Err(e) = written {
            crate::logs::note(&format!("La copia de seguridad de la grabación ({}) se detuvo: {e}", safety.path.display()));
            *slot = None;
        }
    }

    fn frame_at_beat_after(&self, beat: f64, after: u64) -> Option<u64> {
        // Not in a pass over that beat from before recording (listening first,
        // or the loop already going round), unless that is all there is.
        frame_at_beat(&self.markers, beat, after.max(self.record_from)).or_else(|| frame_at_beat(&self.markers, beat, after))
    }

    fn extract(&self, start: u64, frames: usize, input: engine::InputChannels) -> (Vec<f32>, Vec<f32>) {
        let channels = self.handle.channels.max(1);
        let (from_left, from_right) = input.pair(channels);
        let (mut left, mut right) = (vec![0.0; frames], vec![0.0; frames]);
        for i in 0..frames {
            let Some(frame) = (start + i as u64).checked_sub(self.first_frame) else { continue };
            let at = frame as usize * channels;
            let Some(&l) = self.buffer.get(at + from_left) else { break };
            left[i] = l;
            right[i] = self.buffer.get(at + from_right).copied().unwrap_or(l);
        }
        (left, right)
    }
}

/// Input frame that was captured when the transport was at `beat`, the first
/// from frame `after` on: interpolated between the markers around it, or
/// extrapolated back from markers just past it (a take that starts exactly when
/// the transport does, or when the loop comes round).
pub fn frame_at_beat(markers: &[Marker], beat: f64, after: u64) -> Option<u64> {
    for pair in markers.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        if !(a.playing && b.playing && b.beat > a.beat && b.frame > a.frame && a.frame >= after) {
            continue;
        }
        if beat >= a.beat && beat <= b.beat {
            let t = (beat - a.beat) / (b.beat - a.beat);
            return Some(a.frame + (t * (b.frame - a.frame) as f64).round() as u64);
        }
        if beat < a.beat {
            let frames_per_beat = (b.frame - a.frame) as f64 / (b.beat - a.beat);
            let back = ((a.beat - beat) * frames_per_beat).round() as u64;
            // Only from close by: further back it is another pass's beat.
            if back <= NEAR_CALLBACKS * (b.frame - a.frame) {
                return Some(a.frame.saturating_sub(back));
            }
        }
    }
    None
}

/// How many input callbacks back a beat is still extrapolated to.
const NEAR_CALLBACKS: u64 = 16;

pub fn write_wav(path: &Path, left: &[f32], right: &[f32], sample_rate: f32) -> Result<(), String> {
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: sample_rate as u32,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut writer = hound::WavWriter::create(path, spec).map_err(|e| crate::i18n::fill(crate::i18n::tr("No se pudo crear {}: {}"), &[&path.display(), &e]))?;
    for (&l, &r) in left.iter().zip(right) {
        writer.write_sample(l).map_err(|e| e.to_string())?;
        writer.write_sample(r).map_err(|e| e.to_string())?;
    }
    writer.finalize().map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn marker(frame: u64, beat: f64) -> Marker {
        Marker { frame, beat, playing: true }
    }

    /// Pulse not attending to the input for longer than its ring holds (its
    /// window hidden, a dialog open): what did not fit is lost, and what comes
    /// after stays on the frames it was played on. It slid back by what was
    /// lost, for good: every take from then on came out early by that much.
    #[test]
    fn input_lost_while_nobody_took_it_does_not_move_what_comes_after() {
        let (_audio, _engine) = crate::app::Audio::detached();
        let state = _audio.state().unwrap();
        // Two seconds of ring at 1 kHz; each sample is its frame's number.
        let (mut input, handle) = engine::fed_input(state, 1000.0, 1, 2);
        let mut capture = InputCapture::with_handle(None, handle);
        let mut frame = 0u32;
        let mut feed = |blocks: usize| {
            for _ in 0..blocks {
                let block: Vec<f32> = (frame..frame + 100).map(|f| f as f32).collect();
                input.push(&block);
                frame += 100;
            }
        };
        feed(5);
        capture.pump(true);
        // Five seconds with nobody taking it: three do not fit.
        feed(50);
        capture.pump(true);
        feed(5);
        capture.pump(true);
        for at in [0u64, 400, 5600, 5999] {
            assert_eq!(capture.extract(at, 1, Default::default()).0[0], at as f32, "frame {at}");
        }
        // The hole is silence, and it is told.
        assert_eq!(capture.extract(4000, 1, Default::default()).0[0], 0.0);
        assert!(capture.take_lost() >= 2900);
        assert_eq!(capture.take_lost(), 0);
        // Not recording, nothing is missing from a take: only the last of it
        // is kept anyway, on its frames.
        capture.pump(false);
        feed(50);
        capture.pump(false);
        feed(5);
        capture.pump(false);
        assert_eq!(capture.take_lost(), 0);
        for at in [11_000u64, 11_499] {
            assert_eq!(capture.extract(at, 1, Default::default()).0[0], at as f32, "frame {at}");
        }
    }

    /// The window not drawn while recording (Pulse hidden or minimised) takes
    /// no input in: the watch does, so a take longer than the ring holds
    /// misses nothing. It lost all but the ring's seconds.
    #[test]
    fn a_take_made_with_the_window_hidden_is_whole() {
        let (_audio, _engine) = crate::app::Audio::detached();
        let state = _audio.state().unwrap();
        // Two seconds of ring at 1 kHz; each sample is its frame's number.
        let (mut input, handle) = engine::fed_input(state, 1000.0, 1, 2);
        let mut capture = InputCapture::with_handle(None, handle);
        capture.pump(true);
        // Six seconds with the window away, the watch looking in between.
        let mut frame = 0u32;
        for _ in 0..6 {
            for _ in 0..10 {
                let block: Vec<f32> = (frame..frame + 100).map(|f| f as f32).collect();
                input.push(&block);
                frame += 100;
            }
            capture.attend(Duration::ZERO);
        }
        capture.pump(true);
        assert_eq!(capture.take_lost(), 0);
        for at in [0u64, 1999, 2000, 4321, 5999] {
            assert_eq!(capture.extract(at, 1, Default::default()).0[0], at as f32, "frame {at}");
        }
        // The window there, the watch leaves it to it.
        input.push(&[7.0; 100]);
        capture.attend(Duration::from_secs(60));
        assert_eq!(capture.extract(6000, 1, Default::default()).0[0], 0.0);
        // Not recording, the watch keeps only the last of it, as the window does.
        capture.pump(false);
        for _ in 0..6 {
            for _ in 0..10 {
                input.push(&[1.0; 100]);
            }
            capture.attend(Duration::ZERO);
        }
        assert!(capture.taking().buffer.len() <= IDLE_SECONDS * 1000);
    }

    /// A take is cut from the channels its track chose: a pair, or one of
    /// them on both sides.
    #[test]
    fn a_take_comes_from_the_channels_chosen() {
        let (mut samples, _markers, handle) = engine::detached_input(48_000.0, 4);
        let mut capture = InputCapture::with_handle(None, handle);
        for frame in 0..100 {
            for channel in 0..4 {
                samples.push((frame * 10 + channel) as f32).unwrap();
            }
        }
        capture.pump(true);
        let at = |first: u8, stereo: bool| {
            let (left, right) = capture.extract(7, 1, engine::InputChannels { first, stereo });
            (left[0], right[0])
        };
        assert_eq!(at(0, true), (70.0, 71.0), "the first two, as before");
        assert_eq!(at(1, false), (71.0, 71.0), "the second, in the middle");
        assert_eq!(at(2, true), (72.0, 73.0));
        assert_eq!(at(9, true), (73.0, 73.0), "one it doesn't have: its last");
    }

    #[test]
    fn beats_map_to_input_frames() {
        // 512-frame callbacks at 48 kHz and 120 BPM: 0.02133 beats each.
        let markers: Vec<Marker> = (0..100).map(|i| marker(1000 + i * 512, 2.0 + i as f64 * 512.0 / 24_000.0)).collect();
        assert_eq!(frame_at_beat(&markers, 2.0, 0), Some(1000));
        // Half a beat later is 12 000 frames later.
        assert_eq!(frame_at_beat(&markers, 2.5, 0), Some(13_000));
        // Before the transport started: extrapolated backwards.
        assert_eq!(frame_at_beat(&markers, 1.99, 0), Some(760));
        // Beyond what has been captured.
        assert_eq!(frame_at_beat(&markers, 100.0, 0), None);
        // Long before: that beat was never heard in this pass.
        assert_eq!(frame_at_beat(&markers, 0.5, 0), None);
    }

    /// A beat heard twice (played, stopped and played again from the same
    /// place): each pass has its frame, and the one before `after` is not it.
    #[test]
    fn a_beat_heard_twice_is_found_in_the_pass_asked_for() {
        let pass = |from: u64| (0..50).map(move |i| marker(from + i * 512, 2.0 + i as f64 * 512.0 / 24_000.0));
        let mut markers: Vec<Marker> = pass(0).collect();
        markers.push(Marker { frame: 25_600, beat: 2.0, playing: false });
        markers.extend(pass(26_112));
        assert_eq!(frame_at_beat(&markers, 2.5, 0), Some(12_000));
        assert_eq!(frame_at_beat(&markers, 2.5, 20_000), Some(38_112));
        // The start of the second pass, looked for from a little before it ended
        // the first: not extrapolated back from the first pass's last markers.
        assert_eq!(frame_at_beat(&markers, 2.0, 24_000), Some(26_112));
    }

    #[test]
    fn stopped_transport_markers_are_ignored() {
        let mut markers = vec![Marker { frame: 0, beat: 0.0, playing: false }, Marker { frame: 512, beat: 0.0, playing: false }];
        markers.extend([marker(1024, 0.0), marker(1536, 512.0 / 24_000.0)]);
        assert_eq!(frame_at_beat(&markers, 0.0, 0), Some(1024));
    }

    #[test]
    fn written_takes_load_back() {
        let dir = std::env::temp_dir().join(format!("pulse-take-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("take.wav");
        let left: Vec<f32> = (0..4800).map(|i| (i as f32 * 0.01).sin() * 0.5).collect();
        let right: Vec<f32> = left.iter().map(|s| -s).collect();
        write_wav(&path, &left, &right, 48_000.0).unwrap();
        let sample = engine::Sample::load(&path).unwrap();
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(sample.frames(), 4800);
        assert!((sample.left[100] - left[100]).abs() < 1e-6);
        assert!((sample.right[100] - right[100]).abs() < 1e-6);
    }
}
