//! Harmony voices from a sung clip: each note of the voice (see `stems::tune`)
//! moved some notes of the scale up or down, onto an audio track of its own
//! under the voice's. The scale is the chord's under each note where the song
//! has chords (see `chord_track`), else the project's key, else the key the
//! voice itself sings in.

use crate::app::{ClipRef, PulseApp};
use crate::chord_track::{chord_at, chord_scale};
use crate::i18n::{fill, music, tr};
use engine::model::{ArrangementClip, AudioClip, Clip};
use engine::{Target, MAX_TRACKS};
use std::sync::Arc;
use stems::key::Key;
use stems::tune::{NoteEdit, SungNote};

/// The folder (in the project's media) the harmony files go to.
pub const HARMONIES: &str = "Armonizados";

/// How much quieter than the voice its harmony is placed (dB).
const UNDER: f32 = 3.0;

/// A harmony voice: where it sings from the melody.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Voice {
    ThirdUp,
    ThirdDown,
    FifthUp,
    SixthDown,
}

impl Voice {
    pub const ALL: [Voice; 4] = [Voice::ThirdUp, Voice::ThirdDown, Voice::FifthUp, Voice::SixthDown];

    /// Notes of the scale from the melody.
    pub fn steps(self) -> i32 {
        match self {
            Voice::ThirdUp => 2,
            Voice::ThirdDown => -2,
            Voice::FifthUp => 4,
            Voice::SixthDown => -5,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Voice::ThirdUp => tr("Tercera arriba"),
            Voice::ThirdDown => tr("Tercera abajo"),
            Voice::FifthUp => tr("Quinta arriba"),
            Voice::SixthDown => tr("Sexta abajo"),
        }
    }

    pub fn hint(self) -> &'static str {
        match self {
            Voice::ThirdUp => tr("La segunda voz de siempre, por encima de la melodía"),
            Voice::ThirdDown => tr("Una segunda voz por debajo de la melodía"),
            Voice::FifthUp => tr("Una voz alta y abierta: con una tercera, un coro de tres voces"),
            Voice::SixthDown => tr("Las notas de la tercera de arriba, una octava más grave"),
        }
    }
}

/// `pitch` moved `steps` notes of `scale` up (or down); a note off the scale
/// counts from its neighbour on the other side (as `Key::step`).
fn step(scale: &[bool; 12], pitch: i32, steps: i32) -> i32 {
    if !scale.contains(&true) {
        return pitch;
    }
    let on = |p: i32| scale[p.rem_euclid(12) as usize];
    let mut p = pitch;
    while !on(p) {
        p -= steps.signum();
    }
    for _ in 0..steps.abs() {
        p += steps.signum();
        while !on(p) {
            p += steps.signum();
        }
    }
    p
}

/// Where each of `notes` is taken for `voice`: the note it is heard nearest
/// to, moved in the scale `scale_at` its start (seconds of the file). The
/// clip plays the file `shift` semitones up (its transposition): the scale
/// is that of what is heard, and the file is moved by as much.
pub fn voice_edits(notes: &[SungNote], voice: Voice, shift: f32, scale_at: impl Fn(f64) -> [bool; 12]) -> Vec<NoteEdit> {
    notes
        .iter()
        .filter_map(|n| {
            let to = step(&scale_at(n.start), (n.pitch + shift).round() as i32, voice.steps());
            let target = to as f32 - shift;
            ((0..=127).contains(&to) && (0.0..=127.0).contains(&target)).then_some(NoteEdit { start: n.start, end: n.end, pitch: n.pitch, target, modulation: 1.0 })
        })
        .collect()
}

/// The key `notes` are heard in, played `shift` semitones up: the one that
/// fits what sounds longest.
pub fn sung_key(notes: &[SungNote], shift: f32) -> Option<Key> {
    let mut weights = [0f64; 12];
    for n in notes {
        weights[((n.pitch + shift).round() as i32).rem_euclid(12) as usize] += (n.end - n.start).max(0.0);
    }
    Key::detect(&weights)
}

fn fingerprint(edits: &[NoteEdit]) -> u32 {
    // FNV-1a over where each note goes.
    let mut hash: u32 = 0x811c_9dc5;
    for e in edits {
        for word in [e.start.to_bits() as u32, (e.start.to_bits() >> 32) as u32, e.target.to_bits()] {
            for byte in word.to_le_bytes() {
                hash = (hash ^ byte as u32).wrapping_mul(0x0100_0193);
            }
        }
    }
    hash
}

/// The harmonies waiting for their voice to be analysed.
#[derive(Default)]
pub struct Harmonizer {
    waiting: Vec<(ClipRef, String, Voice)>,
}

impl PulseApp {
    /// A harmony `voice` of the audio clip `clip`, on a new track under its
    /// own (once its voice is analysed: see `follow_harmonies`).
    pub fn harmonize(&mut self, clip: ClipRef, voice: Voice) {
        let Some(Clip::Audio(audio)) = self.clip(clip).cloned() else { return };
        if self.project.tracks.len() >= MAX_TRACKS {
            self.status = Some(fill(tr("Máximo de {} pistas"), &[&MAX_TRACKS]));
            return;
        }
        if !self.analyse_voice(&audio.sample) {
            self.status = Some(tr("No se encuentra el audio de este clip").into());
            return;
        }
        if self.tuner.analysis(&audio.sample).is_some() {
            self.place_harmony(clip, voice);
        } else {
            self.harmonizer.waiting.push((clip, audio.sample, voice));
            self.status = Some(tr("Analizando la voz para armonizarla…").into());
        }
    }

    /// Every frame, after the analyses that finished: their harmonies.
    pub fn follow_harmonies(&mut self) {
        if self.harmonizer.waiting.is_empty() {
            return;
        }
        let (ready, waiting): (Vec<_>, Vec<_>) = std::mem::take(&mut self.harmonizer.waiting).into_iter().partition(|(_, source, _)| !self.tuner.analysing(source));
        self.harmonizer.waiting = waiting;
        for (clip, source, voice) in ready {
            // Still the clip it was asked of (the tracks may have changed).
            if matches!(self.clip(clip), Some(Clip::Audio(a)) if a.sample == source) {
                self.place_harmony(clip, voice);
            } else {
                self.status = Some(tr("El clip ha cambiado mientras se analizaba: armonízalo otra vez").into());
            }
        }
    }

    /// The scale each note of `audio` (placed at song beat `start`, if it is
    /// in the Arrangement) is harmonized in, by the file's seconds.
    fn harmony_scale(&self, audio: &AudioClip, start: Option<f64>, key: Key) -> impl Fn(f64) -> [bool; 12] {
        let (chords, tempo, audio) = (self.project.chords.clone(), self.project.tempo, audio.clone());
        move |seconds| {
            start
                .and_then(|start| chord_at(&chords, start + audio.beats_until(seconds, tempo)))
                .map_or(key.scale(), |chord| chord_scale(&chord, Some(key)))
        }
    }

    fn place_harmony(&mut self, clip: ClipRef, voice: Voice) {
        let Some(Clip::Audio(audio)) = self.clip(clip).cloned() else { return };
        let Some(analysis) = self.tuner.analysis(&audio.sample) else { return };
        if analysis.notes.is_empty() {
            self.status = Some(fill(tr("No se oyen notas en «{}»: la armonía es para una voz o un instrumento que toque una nota a la vez"), &[&audio.name]));
            return;
        }
        let Some(key) = self.project.key.or_else(|| sung_key(&analysis.notes, audio.transpose)) else {
            self.status = Some(tr("No se sabe en qué escala canta: elige la escala del proyecto").into());
            return;
        };
        if self.project.tracks.len() >= MAX_TRACKS {
            self.status = Some(fill(tr("Máximo de {} pistas"), &[&MAX_TRACKS]));
            return;
        }
        let placed = match clip {
            ClipRef::Arrangement { track, index } => self.project.tracks.get(track).and_then(|t| t.arrangement.get(index)).map(|a| (a.start, a.length)),
            ClipRef::Session { .. } => None,
        };
        let edits = voice_edits(&analysis.notes, voice, audio.transpose, self.harmony_scale(&audio, placed.map(|p| p.0), key));
        let stem = std::path::Path::new(&audio.sample).file_stem().map_or("voz".into(), |s| s.to_string_lossy().into_owned());
        let dir = self.media_dir(HARMONIES);
        let path = dir.join(format!("{} ({} {:08x}).wav", crate::files::safe_name(&stem), voice.label().to_lowercase(), fingerprint(&edits)));
        let file = path.to_string_lossy().into_owned();
        if !path.exists() && self.samples.loaded(&file).is_none() {
            let sample = self.sample(&audio.sample);
            let mut moved = stems::tune::render(&[&sample.left, &sample.right], sample.sample_rate, &analysis, &edits);
            let (right, left) = (moved.pop().unwrap_or_default(), moved.pop().unwrap_or_default());
            if let Err(e) = std::fs::create_dir_all(&dir) {
                self.status = Some(fill(tr("No se pudo crear {}: {}"), &[&dir.display(), &e]));
                return;
            }
            let rate = sample.sample_rate;
            let sung = Arc::new(engine::Sample::from_channels(left, right, rate));
            self.samples.insert(file.clone(), sung.clone());
            self.tuner.writing(std::thread::spawn(move || {
                if let Err(e) = crate::export::write(&path, &sung.left, &sung.right, rate as u32, crate::export::BitDepth::Float32, 1.0) {
                    crate::logs::note(&e);
                }
            }));
        }
        let name = format!("{} · {}", audio.name, voice.label());
        let harmony = Clip::Audio(AudioClip { name: name.clone(), sample: file, gain_db: audio.gain_db - UNDER, takes: Vec::new(), ..audio.clone() });
        let source = clip.track();
        let mut track = crate::project::Track::new_audio(name, audio.color);
        match (clip, placed) {
            (ClipRef::Session { slot, .. }, _) => track.clips[slot] = Some(harmony),
            (_, Some((start, length))) => track.arrangement.push(ArrangementClip { start, length, clip: harmony }),
            _ => return,
        }
        // Under the voice's track, in the same group.
        let at = (source + 1).min(self.project.tracks.len());
        track.depth = self.project.tracks[source].depth;
        let ids = self.track_ids();
        self.project.tracks.insert(at, track);
        self.follow_tracks(&ids);
        self.selected_target = Target::Track(at);
        self.sync_all();
        self.select_clip(match clip {
            ClipRef::Session { slot, .. } => ClipRef::Session { track: at, slot },
            ClipRef::Arrangement { .. } => ClipRef::Arrangement { track: at, index: 0 },
        });
        self.status = Some(match self.project.key {
            Some(_) => fill(tr("{} de «{}» en una pista nueva: {} notas"), &[&voice.label(), &audio.name, &edits.len()]),
            None => fill(tr("{} de «{}» en una pista nueva: {} notas, en {} (la escala en la que canta)"), &[&voice.label(), &audio.name, &edits.len(), &music(&key.name())]),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chord_track::SongChord;
    use crate::project::{Project, Track};
    use engine::model::{Fades, WarpMode};
    use std::path::PathBuf;

    const SR: f32 = 48_000.0;

    fn sung(start: f64, pitch: f32) -> SungNote {
        SungNote { start, end: start + 0.5, pitch }
    }

    fn targets(edits: &[NoteEdit]) -> Vec<f32> {
        edits.iter().map(|e| e.target).collect()
    }

    const C: Key = Key { tonic: 0, minor: false };

    #[test]
    fn a_third_above_stays_in_the_scale() {
        // C D E in C major: E F G above (a major third, then two minor).
        let notes = [sung(0.0, 60.0), sung(0.5, 62.0), sung(1.0, 64.0)];
        assert_eq!(targets(&voice_edits(&notes, Voice::ThirdUp, 0.0, |_| C.scale())), [64.0, 65.0, 67.0]);
        assert_eq!(targets(&voice_edits(&notes, Voice::ThirdDown, 0.0, |_| C.scale())), [57.0, 59.0, 60.0]);
        assert_eq!(targets(&voice_edits(&notes, Voice::FifthUp, 0.0, |_| C.scale())), [67.0, 69.0, 71.0]);
        assert_eq!(targets(&voice_edits(&notes, Voice::SixthDown, 0.0, |_| C.scale())), [52.0, 53.0, 55.0]);
    }

    /// A clip transposed two semitones up plays C D E as D E F#: in D major
    /// its third above is F# G A, which the file sings as E F G. Taking the
    /// file's own notes for the song's gave notes out of the scale.
    #[test]
    fn a_transposed_clip_is_harmonized_as_it_is_heard() {
        let d = Key { tonic: 2, minor: false };
        let notes = [sung(0.0, 60.0), sung(0.5, 62.0), sung(1.0, 64.0)];
        let edits = voice_edits(&notes, Voice::ThirdUp, 2.0, |_| d.scale());
        assert_eq!(targets(&edits), [64.0, 65.0, 67.0]);
        // Every harmony note, as heard, is in the song's scale.
        for voice in Voice::ALL {
            for shift in [-5.0f32, -2.0, 1.0, 2.0, 7.0] {
                for e in voice_edits(&notes, voice, shift, |_| d.scale()) {
                    assert!(d.scale()[((e.target + shift).round() as i32).rem_euclid(12) as usize], "{voice:?} {shift}: {}", e.target + shift);
                }
            }
        }
    }

    #[test]
    fn a_note_sung_out_of_tune_gets_a_harmony_in_tune() {
        // An E 30 cents sharp: its third is a G, in tune, and keeps its wavering.
        let edits = voice_edits(&[sung(0.0, 64.3)], Voice::ThirdUp, 0.0, |_| C.scale());
        assert_eq!((edits[0].pitch, edits[0].target, edits[0].modulation), (64.3, 67.0, 1.0));
    }

    #[test]
    fn the_key_of_a_voice_is_the_one_its_notes_fit() {
        let notes: Vec<SungNote> = [57.0, 59.0, 60.0, 62.0, 64.0, 65.0, 67.0, 57.0, 64.0, 57.0].iter().enumerate().map(|(i, &p)| sung(i as f64 * 0.5, p)).collect();
        assert_eq!(sung_key(&notes, 0.0), Some(Key { tonic: 9, minor: true }));
        assert_eq!(sung_key(&notes, 3.0), Some(Key { tonic: 0, minor: true }));
        assert_eq!(sung_key(&[], 0.0), None);
    }

    fn dir(name: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/test-media").join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A voice singing a C4 for 0.7 s, then an E4: a vowel's harmonics.
    fn voice(dir: &std::path::Path) -> String {
        let path = dir.join("voz.wav");
        let mut phase = 0f32;
        let l: Vec<f32> = (0..(1.4 * SR) as usize)
            .map(|i| {
                let t = i as f32 / SR;
                let hz = if t < 0.7 { 261.63 } else { 329.63 };
                phase = (phase + hz / SR).fract();
                0.2 * (1..8).map(|k| (std::f32::consts::TAU * phase * k as f32).sin() / (1.0 + ((k as f32 * hz - 700.0) / 200.0).powi(2))).sum::<f32>()
            })
            .collect();
        crate::export::write(&path, &l, &l, SR as u32, crate::export::BitDepth::Float32, 1.0).unwrap();
        path.to_string_lossy().into_owned()
    }

    fn clip(sample: &str) -> AudioClip {
        AudioClip { aligned: true, clean: true, hard_start: false, seamless: false, hard_laps: false, fades: Fades::new(0.0, 0.0), name: "voz".into(), color: [200, 80, 80], sample: sample.into(), length: 2.8, offset: 0.0, warp: WarpMode::Off, original_bpm: 120.0, gain_db: 0.0, transpose: 0.0, envelopes: Vec::new(), warp_markers: Vec::new(), takes: Vec::new(), key: None, muted: false }
    }

    /// An app in C major with a voice track (the clip at beat 4) and a track
    /// under it.
    fn app(name: &str) -> PulseApp {
        let dir = dir(name);
        let sample = voice(&dir);
        let mut p = Project::empty();
        p.tempo = 120.0;
        p.key = Some(C);
        let mut t = Track::new_audio("Voz", [0; 3]);
        t.id = 1;
        t.arrangement = vec![ArrangementClip { start: 4.0, length: 2.8, clip: Clip::Audio(clip(&sample)) }];
        let mut other = Track::new_audio("Guitarra", [0; 3]);
        other.id = 2;
        p.tracks = vec![t, other];
        let mut app = PulseApp::headless(p);
        app.file = Some(dir.join("voz.pulse"));
        app
    }

    const VOICE: ClipRef = ClipRef::Arrangement { track: 0, index: 0 };

    fn harmonized(app: &mut PulseApp, voice: Voice) {
        let Some(Clip::Audio(audio)) = app.clip(VOICE).cloned() else { unreachable!() };
        app.harmonize(VOICE, voice);
        app.wait_tuning_analysis(&audio.sample);
        app.follow_harmonies();
    }

    /// The pitch (fractional MIDI) the file `path` sings between `from` and `to` s.
    fn pitch(app: &mut PulseApp, path: &str, from: f32, to: f32) -> f32 {
        let sample = app.sample(path);
        let window = (0.04 * SR) as usize;
        let mut v = Vec::new();
        let mut at = (from * SR) as usize;
        while at + window <= (to * SR) as usize {
            if let Some((hz, _)) = stems::pitch::live(&sample.left[at..at + window], SR, 60.0, 1000.0) {
                v.push((69.0 + 12.0 * (hz / 440.0).log2()) as f32);
            }
            at += 480;
        }
        v.sort_by(f32::total_cmp);
        v[v.len() / 2]
    }

    fn harmony(app: &PulseApp) -> (ArrangementClip, AudioClip) {
        let placed = app.project.tracks[1].arrangement[0].clone();
        let Clip::Audio(audio) = placed.clip.clone() else { unreachable!() };
        (placed, audio)
    }

    #[test]
    fn a_voice_gets_its_third_on_a_track_under_it() {
        let mut app = app("harmony-third");
        harmonized(&mut app, Voice::ThirdUp);
        let names: Vec<&str> = app.project.tracks.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["Voz", "voz · Tercera arriba", "Guitarra"], "{:?}", app.status);
        let (placed, audio) = harmony(&app);
        assert!(app.project.tracks[1].is_audio());
        assert_eq!((placed.start, placed.length, audio.gain_db), (4.0, 2.8, -3.0), "in the voice's place, under it");
        assert!(audio.sample.contains(HARMONIES), "{}", audio.sample);
        // C then E in C major: E then G.
        let (first, second) = (pitch(&mut app, &audio.sample, 0.1, 0.6), pitch(&mut app, &audio.sample, 0.8, 1.3));
        assert!((first - 64.0).abs() < 0.1 && (second - 67.0).abs() < 0.1, "{first} {second}");
        // The voice itself is as it was.
        let Some(Clip::Audio(voice)) = app.clip(VOICE).cloned() else { unreachable!() };
        assert!((pitch(&mut app, &voice.sample, 0.1, 0.6) - 60.0).abs() < 0.1);
        // The file is on the disk once the project is saved.
        app.finish_tuning_writes();
        assert!(std::path::Path::new(&audio.sample).exists());
    }

    #[test]
    fn the_harmony_follows_the_songs_chords() {
        // A C sung over A major (a C# in it): its third above is an E either
        // way, but the E sung after, over E major, goes to G#, not G.
        let mut app = app("harmony-chords");
        let chord = |root, start: f64| SongChord { start, length: 1.4, chord: stems::chord::Chord { root, quality: stems::chord::Quality::Major, bass: None } };
        app.project.chords = vec![chord(9, 4.0), chord(4, 5.4)];
        harmonized(&mut app, Voice::ThirdUp);
        let (_, audio) = harmony(&app);
        let second = pitch(&mut app, &audio.sample, 0.8, 1.3);
        assert!((second - 68.0).abs() < 0.1, "{second}: {:?}", app.status);
    }

    #[test]
    fn with_no_key_the_voice_is_harmonized_in_the_key_it_sings() {
        let mut app = app("harmony-no-key");
        app.project.key = None;
        harmonized(&mut app, Voice::ThirdDown);
        assert_eq!(app.project.tracks.len(), 3, "{:?}", app.status);
        assert!(app.status.as_deref().is_some_and(|s| s.contains("la escala en la que canta")), "{:?}", app.status);
    }

    #[test]
    fn undo_takes_the_harmony_track_away() {
        let mut app = app("harmony-undo");
        app.commit_history();
        harmonized(&mut app, Voice::ThirdUp);
        app.commit_history();
        app.undo();
        assert_eq!(app.project.tracks.len(), 2);
        app.redo();
        assert_eq!(app.project.tracks[1].name, "voz · Tercera arriba");
    }

    #[test]
    fn a_session_clip_gets_its_harmony_in_the_same_slot() {
        let mut app = app("harmony-session");
        let placed = app.project.tracks[0].arrangement.remove(0);
        app.project.tracks[0].clips[2] = Some(placed.clip);
        let clip = ClipRef::Session { track: 0, slot: 2 };
        let Some(Clip::Audio(audio)) = app.clip(clip).cloned() else { unreachable!() };
        app.harmonize(clip, Voice::ThirdUp);
        app.wait_tuning_analysis(&audio.sample);
        app.follow_harmonies();
        assert!(matches!(&app.project.tracks[1].clips[2], Some(Clip::Audio(a)) if a.sample.contains(HARMONIES)), "{:?}", app.status);
    }
}
