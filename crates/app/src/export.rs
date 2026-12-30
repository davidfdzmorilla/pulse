//! Rendering the arrangement to WAV files: the full mix or one file per track (stems).
//!
//! Rendering runs on a background thread with its own offline engine, faster than
//! real time and independent of the audio device. The output is not clipped while
//! rendering, so the true peak can be reported and the mix normalized.

use crate::app::PulseApp;
use crate::i18n::{fill, tr};
use crate::project::{Project, Track};
use engine::model::InstrumentKind;
use crate::sync::{self, SampleCache};
use crate::theme::TEXT_DIM;
use eframe::egui;
use engine::{Command, OfflineRenderer, MAX_TRACKS};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;

/// Longest effect tail rendered after the end of the song.
const MAX_TAIL_SECONDS: f64 = 10.0;
/// A tail still sounding when it has to end fades out over this, its last.
const TAIL_FADE_SECONDS: f64 = 2.0;
/// The tail ends once the output stays below this level (-80 dBFS) for a while.
const SILENCE: f32 = 1e-4;

#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
pub enum Range {
    Song,
    Loop,
    /// One file for each part of the song between its markers.
    Sections,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
pub enum BitDepth {
    Int16,
    Int24,
    Float32,
}

impl BitDepth {
    fn label(self) -> &'static str {
        match self {
            BitDepth::Int16 => "16 bits",
            BitDepth::Int24 => "24 bits",
            BitDepth::Float32 => "32 bits (float)",
        }
    }
}

/// The kind of file written.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, serde::Serialize, serde::Deserialize)]
pub enum Format {
    #[default]
    Wav,
    /// Lossless and about half the size (16 or 24 bits).
    Flac,
    /// For listening and sharing (CBR at `Settings::mp3_kbps`).
    Mp3,
}

impl Format {
    pub const ALL: [Format; 3] = [Format::Wav, Format::Flac, Format::Mp3];

    pub fn extension(self) -> &'static str {
        match self {
            Format::Wav => "wav",
            Format::Flac => "flac",
            Format::Mp3 => "mp3",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Format::Wav => "WAV",
            Format::Flac => "FLAC",
            Format::Mp3 => "MP3",
        }
    }
}

/// The export dialog's choices; the last ones are kept in the app's settings.
#[derive(Clone, Copy, PartialEq, Debug, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Settings {
    pub range: Range,
    pub stems: bool,
    pub bits: BitDepth,
    pub sample_rate: u32,
    /// Normalize the mix so its peak sits at this level (dBFS).
    pub normalize: Option<f32>,
    /// Stems through the master's effects (as heard), or without them (they
    /// then add up to the mix).
    pub stems_master: bool,
    pub format: Format,
    /// MP3's bit rate (kbps).
    pub mp3_kbps: u32,
    /// A file more with the song's metronome, as long as the others.
    pub click: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self { range: Range::Song, stems: false, bits: BitDepth::Int24, sample_rate: 48_000, normalize: None, stems_master: true, format: Format::Wav, mp3_kbps: 320, click: false }
    }
}

/// One file to render: its path and the commands that set the engine up for it.
pub struct Render {
    pub path: PathBuf,
    pub commands: Vec<Command>,
    /// The track a stem is of (none for the mix).
    pub track: Option<usize>,
    /// The beats it plays, and what it needs of the song.
    pub range: (f64, f64),
    pub song: Song,
    /// Files of the same group (the stems of one section of one version) are
    /// padded to the same length.
    pub group: usize,
    /// Files of the same level (the sections of one version) are normalized
    /// with one gain: they keep their levels against each other.
    pub level: usize,
    /// It plays plugins (see [`threads`]).
    pub plugins: bool,
}

#[derive(Debug, Default)]
pub struct Report {
    pub files: Vec<PathBuf>,
    pub seconds: f64,
    /// Highest peak before normalization, in dBFS.
    pub peak_db: f32,
    /// Samples that had to be clipped for integer formats.
    pub clipped: usize,
    /// Stems of sections left out: their track doesn't sound in that part.
    pub silent: usize,
}

impl Report {
    pub fn summary(&self) -> String {
        let (seconds, peak) = (format!("{:.1}", self.seconds), format!("{:.1}", self.peak_db));
        let mut text = if self.files.len() == 1 {
            fill(tr("Exportado 1 archivo, {} s, pico {} dBFS"), &[&seconds, &peak])
        } else {
            fill(tr("Exportados {} archivos, {} s, pico {} dBFS"), &[&self.files.len(), &seconds, &peak])
        };
        if self.clipped > 0 {
            text.push_str(" · ");
            text.push_str(&fill(tr("¡{} muestras saturadas! Baja el master o normaliza"), &[&self.clipped]));
        }
        if self.silent > 0 {
            text.push_str(" · ");
            text.push_str(&fill(tr("{} stem(s) en silencio, de pistas que no suenan en esa parte, no se escribieron"), &[&self.silent]));
        }
        if let Some(dir) = self.files.first().and_then(|f| f.parent()) {
            text.push_str(&format!(" · {}", dir.display()));
        }
        text
    }
}

/// The beat range to render, or `None` if there is nothing on the arrangement
/// (for [`Range::Sections`], the whole song).
pub fn beat_range(project: &Project, range: Range) -> Option<(f64, f64)> {
    match range {
        Range::Loop => (project.loop_end > project.loop_start).then_some((project.loop_start, project.loop_end)),
        Range::Song | Range::Sections => {
            // A frozen track's audio, with its tail, is part of the song.
            let end = project.tracks.iter().map(|t| crate::freeze::playing(t).arrangement_end()).fold(0.0, f64::max);
            (end > 0.0).then_some((0.0, end))
        }
    }
}

/// The parts of the song between its markers, named after them: from each
/// marker to the next, the last to the end of the song. What comes before the
/// first marker is «Inicio». Empty if the song is, or has no markers in it.
pub fn sections(project: &Project) -> Vec<(String, (f64, f64))> {
    let Some((_, end)) = beat_range(project, Range::Song) else { return Vec::new() };
    let mut markers: Vec<_> = project.markers.iter().filter(|m| m.beat < end - 1e-9).collect();
    markers.sort_by(|a, b| a.beat.total_cmp(&b.beat));
    if markers.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    if markers[0].beat > 1e-9 {
        out.push(("Inicio".to_string(), (0.0, markers[0].beat)));
    }
    for (i, marker) in markers.iter().enumerate() {
        let to = markers.get(i + 1).map_or(end, |next| next.beat);
        // Two markers in the same place: the part is the second's.
        if to > marker.beat + 1e-9 {
            let name = if marker.name.trim().is_empty() { format!("Sección {}", i + 1) } else { marker.name.clone() };
            out.push((name, (marker.beat.max(0.0), to)));
        }
    }
    out
}

/// `destination` with `label` added to its name: «Tema.wav» → «Tema - Drop.wav».
fn labelled(destination: &Path, label: &str) -> PathBuf {
    let base = destination.file_stem().map_or("Pulse".into(), |s| s.to_string_lossy().into_owned());
    destination.with_file_name(format!("{base} - {}.wav", sanitize(label)))
}

/// Builds the renders for the settings: the mix, or one solo render per track,
/// of the song, the loop, or each section.
pub fn plan(
    project: &Project,
    samples: &mut SampleCache,
    settings: &Settings,
    destination: &Path,
) -> Vec<Render> {
    plan_from(project, samples, settings, destination, 0)
}

/// [`plan`], numbering its groups from `group`.
fn plan_from(project: &Project, samples: &mut SampleCache, settings: &Settings, destination: &Path, group: usize) -> Vec<Render> {
    let parts: Vec<(Option<String>, (f64, f64))> = match settings.range {
        Range::Sections => sections(project).into_iter().enumerate().map(|(i, (name, range))| (Some(format!("{} {name}", i + 1)), range)).collect(),
        range => beat_range(project, range).map(|r| (None, r)).into_iter().collect(),
    };
    let mut renders = Vec::new();
    for (k, (label, range)) in parts.into_iter().enumerate() {
        let destination = label.map_or_else(|| destination.to_path_buf(), |l| labelled(destination, &l));
        renders.extend(plan_part(project, samples, settings, &destination, range, group + k));
    }
    for render in &mut renders {
        render.level = group;
    }
    renders
}

/// Gives renders that would write the same file (two versions with one name,
/// say) names of their own: «… 2», «… 3». Without telling case apart, as the
/// disk doesn't on macOS and Windows.
fn distinct(renders: &mut [Render]) {
    let mut taken = HashSet::new();
    for render in renders {
        let key = |p: &Path| p.to_string_lossy().to_lowercase();
        if taken.insert(key(&render.path)) {
            continue;
        }
        let stem = render.path.file_stem().map_or_else(String::new, |s| s.to_string_lossy().into_owned());
        let extension = render.path.extension().map_or_else(String::new, |e| format!(".{}", e.to_string_lossy()));
        let free = (2..).map(|n| render.path.with_file_name(format!("{stem} {n}{extension}"))).find(|p| !taken.contains(&key(p))).expect("a free name");
        taken.insert(key(&free));
        render.path = free;
    }
}

/// The versions to export besides what there is now: each one's mix (or
/// stems), named after it.
pub fn plan_versions(
    versions: &[(String, Project)],
    samples: &mut SampleCache,
    settings: &Settings,
    destination: &Path,
    group: usize,
) -> Vec<Render> {
    let mut renders = Vec::new();
    for (name, project) in versions {
        let first = group + renders.iter().map(|r: &Render| r.group + 1).max().unwrap_or(0);
        renders.extend(plan_from(project, samples, settings, &labelled(destination, name), first));
    }
    renders
}

fn plan_part(project: &Project, samples: &mut SampleCache, settings: &Settings, destination: &Path, range: (f64, f64), group: usize) -> Vec<Render> {
    let mut renders = plan_sound(project, samples, settings, destination, range, group);
    if settings.click {
        // The metronome over the song with nothing in it: its tempo and its
        // bars, as long as the other files and from the same beat.
        let silent = silent(project);
        let commands = sync::project_commands(&silent, samples, settings.sample_rate as f32, &HashSet::new());
        let song = Song { click: true, ..Song::of(&silent) };
        renders.push(Render { path: labelled(destination, tr("claqueta")), commands, track: None, range, song, group, level: group, plugins: false });
    }
    renders
}

/// `project` with its tempo, its bars and nothing that sounds.
fn silent(project: &Project) -> Project {
    let mut silent = project.clone();
    for track in &mut silent.tracks {
        let mut empty = Track::new(track.name.clone(), track.color, InstrumentKind::Synth(Default::default()));
        (empty.kind, empty.depth, empty.id) = (track.kind, track.depth, track.id);
        *track = empty;
    }
    silent.returns.iter_mut().for_each(|r| r.devices.clear());
    silent.master.devices.clear();
    silent
}

/// The mix, or one solo render per track.
fn plan_sound(project: &Project, samples: &mut SampleCache, settings: &Settings, destination: &Path, range: (f64, f64), group: usize) -> Vec<Render> {
    let sample_rate = settings.sample_rate as f32;
    let song = Song::of(project);
    // Exports always play the automation as written, ignoring knobs moved by hand.
    if !settings.stems {
        let commands = sync::project_commands(project, samples, sample_rate, &HashSet::new());
        return vec![Render { path: destination.to_path_buf(), commands, track: None, range, song, group, level: group, plugins: uses_plugins(project) }];
    }
    let base = destination.file_stem().map_or("Pulse".into(), |s| s.to_string_lossy().into_owned());
    let folder = destination.parent().unwrap_or(Path::new("."));
    // What is heard, one track at a time: not the ones switched off (or in a
    // group that is), and not groups, whose tracks come out each through it.
    // With something soloed, only what the solo lets through (the soloed
    // tracks and what is in a soloed group): the stems add up to the mix.
    let any_solo = project.tracks.iter().any(|t| t.solo);
    let heard = |t: usize| {
        let mut soloed = !any_solo;
        let mut at = Some(t);
        while let Some(i) = at {
            if !project.tracks[i].mixer.active {
                return false;
            }
            soloed |= project.tracks[i].solo;
            at = crate::groups::parent(&project.tracks, i);
        }
        soloed
    };
    project
        .tracks
        .iter()
        .enumerate()
        .filter(|&(t, track)| !track.is_group() && heard(t))
        .map(|(t, track)| {
            // Only what can be heard in it: the rest is rendered as empty tracks.
            let only = only(project, t);
            let mut list = sync::project_commands(&only, samples, sample_rate, &HashSet::new());
            // Soloing one track keeps its sends, so its reverb and delay are part of the stem.
            list.extend((0..MAX_TRACKS).map(|other| Command::SetSolo { track: other, solo: other == t }));
            if !settings.stems_master {
                list.push(Command::ReplaceChain { target: engine::Target::Master, chain: Box::default() });
            }
            let name = format!("{base} - {} {}.wav", t + 1, sanitize(&track.name));
            Render { path: folder.join(name), commands: list, track: Some(t), range, song, group, level: group, plugins: uses_plugins(&only) }
        })
        .collect()
}

/// Whether the stems (without the master's chain) add up to the mix: not if a
/// group or a return has an effect whose sound isn't the sum of what goes in
/// (compression of its own, saturation, a limiter, a plugin…).
pub fn stems_add_up(project: &Project) -> bool {
    use engine::model::Effect;
    let nonlinear = |d: &engine::model::Device| {
        d.enabled
            && match &d.effect {
                Effect::Compressor(p) => p.sidechain.is_none(),
                Effect::Glue(p) => p.sidechain.is_none(),
                Effect::Multiband(_) => true,
                // Each band's level, or the pitch heard, is of the sum.
                Effect::Vocoder(_) | Effect::VoiceShift(_) => true,
                Effect::Gate(p) => p.sidechain.is_none(),
                Effect::Saturator(_) | Effect::Bitcrusher(_) | Effect::Limiter(_) | Effect::Transient(_) | Effect::Tuner(_) | Effect::DeEsser(_) | Effect::Plugin(_) => true,
                Effect::AutoFilter(p) => p.drive_db > 0.0 || p.resonance > 0.95,
                _ => false,
            }
    };
    let buses = project.tracks.iter().filter(|t| t.is_group()).map(|t| &t.devices).chain(project.returns.iter().map(|r| &r.devices));
    !buses.flatten().any(nonlinear)
}

/// The project as track `t`'s stem hears it: the tracks that can't sound in it
/// are left empty, so rendering it costs little more than the track itself.
/// What stays: the track, the groups it is in, and the tracks whose sound
/// their effects, the returns' or the master's listen to (sidechains), and
/// theirs in turn. Nothing else reaches a soloed track's stem: the others are
/// silent, their sends too, and a track's sound doesn't depend on another's
/// (there is no latency compensation between them).
pub fn only(project: &Project, t: usize) -> Project {
    let tracks = &project.tracks;
    // The track and what it holds (a group's tracks), then the groups it is
    // in: only them, not their other tracks.
    let mut from = vec![(t, true)];
    let mut at = crate::groups::parent(tracks, t);
    while let Some(group) = at {
        from.push((group, false));
        at = crate::groups::parent(tracks, group);
    }
    from.extend(project.returns.iter().map(|r| &r.devices).chain([&project.master.devices]).flat_map(|d| listens(tracks, d, None)).map(|s| (s, true)));
    let keep = needed(project, from);
    let mut only = project.clone();
    for (track, _) in only.tracks.iter_mut().zip(&keep).filter(|(_, k)| !**k) {
        let mut empty = Track::new(track.name.clone(), track.color, InstrumentKind::Synth(Default::default()));
        (empty.kind, empty.depth, empty.id) = (track.kind, track.depth, track.id);
        // One that takes drum sounds still takes them (and isn't heard): the
        // drum track's stem is without them, as it sounds in the song.
        if track.sounds_from != 0 {
            (empty.audio_from, empty.sounds_from) = (track.audio_from, track.sounds_from);
        }
        *track = empty;
    }
    key_copies(&mut only, t);
    only
}

/// In `only` (track `t`'s stem, `t` soloed), the groups `t` is in are heard
/// with `t` alone: what listens to one of them (a gate on `t` keyed by its own
/// group) would hear only `t`. It listens to a copy of the group instead,
/// whole and unheard (a group left out by the solo still sums its tracks for
/// sidechains). Not when the copy would hold plugins (an instance each) or
/// not fit.
fn key_copies(only: &mut Project, t: usize) {
    let mut heard = Vec::new();
    let mut at = crate::groups::parent(&only.tracks, t);
    while let Some(group) = at {
        heard.push(group);
        at = crate::groups::parent(&only.tracks, group);
    }
    for group in heard {
        let id = only.tracks[group].id;
        let listened = only.tracks.iter().flat_map(|t| &t.devices).chain(only.returns.iter().flat_map(|r| &r.devices)).chain(&only.master.devices).any(|d| d.effect.sidechain() == Some(id));
        let block = crate::groups::block(&only.tracks, group);
        let mut copy: Vec<Track> = only.tracks[block.clone()].to_vec();
        if !listened || only.tracks.len() + copy.len() > engine::MAX_TRACKS || uses_plugins(&Project { tracks: copy.clone(), ..Project::empty() }) {
            continue;
        }
        let base = copy[0].depth;
        let first = only.tracks.iter().map(|t| t.id).max().unwrap_or(0).max(only.next_id) + 1;
        let originals: Vec<u32> = copy.iter().map(|t| t.id).collect();
        let to_copy = |id: u32| originals.iter().position(|&o| o == id).map_or(id, |k| first + k as u32);
        for (k, track) in copy.iter_mut().enumerate() {
            track.id = first + k as u32;
            track.depth -= base;
            track.solo = false;
            track.sends = Default::default();
            track.audio_from = track.audio_from.map(to_copy);
            for device in &mut track.devices {
                if let Some(sidechain) = device.effect.sidechain_mut() {
                    *sidechain = sidechain.map(to_copy);
                }
            }
        }
        let key = first;
        only.tracks.extend(copy);
        let devices = only.tracks.iter_mut().flat_map(|t| &mut t.devices).chain(only.returns.iter_mut().flat_map(|r| &mut r.devices)).chain(&mut only.master.devices);
        for device in devices {
            if let Some(sidechain) = device.effect.sidechain_mut() {
                if *sidechain == Some(id) {
                    *sidechain = Some(key);
                }
            }
        }
        only.next_id = key + 1 + (block.len() as u32);
    }
}

/// The tracks (indices) a chain's sidechains listen to (and, given the track
/// it belongs to, the one it plays the sound of).
fn listens(tracks: &[Track], devices: &[engine::model::Device], from: Option<u32>) -> Vec<usize> {
    devices
        .iter()
        .filter_map(|d| d.effect.sidechain())
        .chain(from)
        .filter_map(|id| tracks.iter().position(|o| o.id == id && id != 0))
        .collect()
}

/// Which tracks must play for `from` to sound as in the song: each of them
/// (with, if `true`, everything inside it when it is a group), and what their
/// sidechains listen to, in turn: a group listened to, with all its tracks.
fn needed(project: &Project, mut from: Vec<(usize, bool)>) -> Vec<bool> {
    let tracks = &project.tracks;
    let mut keep = vec![false; tracks.len()];
    let mut whole = vec![false; tracks.len()];
    while let Some((i, all)) = from.pop() {
        if i >= keep.len() || (keep[i] && (whole[i] || !all)) {
            continue;
        }
        keep[i] = true;
        // What a frozen track's effects listened to is in its audio already,
        // but keeping it costs nothing it wouldn't otherwise.
        from.extend(listens(tracks, &tracks[i].devices, tracks[i].audio_from).into_iter().map(|s| (s, true)));
        if all {
            whole[i] = true;
            from.extend(crate::groups::children(tracks, i).map(|c| (c, true)));
        }
    }
    keep
}

/// The tracks (indices) track `t`'s sound depends on through sidechains: what
/// its effects listen to, what those listen to, and a group's tracks.
pub fn sources(project: &Project, t: usize) -> Vec<usize> {
    let Some(track) = project.tracks.get(t) else { return Vec::new() };
    let keep = needed(project, listens(&project.tracks, &track.devices, track.audio_from).into_iter().map(|s| (s, true)).collect());
    keep.iter().enumerate().filter(|&(i, &k)| k && i != t).map(|(i, _)| i).collect()
}

/// Whether anything in the project is a plugin.
/// Things the UI thread lets go of, from other threads: a VST3 plugin must be
/// ended on the thread that made it (some crash otherwise).
static LATER: std::sync::Mutex<Vec<Box<dyn Send>>> = std::sync::Mutex::new(Vec::new());

/// Lets go, here, of what other threads left to be let go of on this one (the
/// UI thread: every frame).
pub fn drop_later() {
    let later = LATER.lock().map(|mut l| std::mem::take(&mut *l)).unwrap_or_default();
    drop(later);
}

/// Holds something with plugins in it (a renderer) on another thread; let go
/// of, it goes to the UI thread to be dropped there (see [`drop_later`]).
pub struct OnUi<T: Send + 'static>(Option<T>, bool);

impl<T: Send + 'static> OnUi<T> {
    /// `plugins`: whether it holds any (if not, it is just dropped).
    pub fn new(value: T, plugins: bool) -> Self {
        OnUi(Some(value), plugins)
    }
}

impl<T: Send + 'static> std::ops::Deref for OnUi<T> {
    type Target = T;
    fn deref(&self) -> &T {
        self.0.as_ref().expect("held until dropped")
    }
}

impl<T: Send + 'static> std::ops::DerefMut for OnUi<T> {
    fn deref_mut(&mut self) -> &mut T {
        self.0.as_mut().expect("held until dropped")
    }
}

impl<T: Send + 'static> Drop for OnUi<T> {
    fn drop(&mut self) {
        if let Some(value) = self.0.take().filter(|_| self.1) {
            if let Ok(mut later) = LATER.lock() {
                later.push(Box::new(value));
            }
        }
    }
}

pub(crate) fn uses_plugins(project: &Project) -> bool {
    let effects = |devices: &[engine::model::Device]| devices.iter().any(|d| matches!(d.effect, engine::model::Effect::Plugin(_)));
    project.tracks.iter().any(|t| matches!(t.instrument, InstrumentKind::Plugin(_)) || effects(&t.devices))
        || project.returns.iter().map(|r| &r.devices).chain([&project.master.devices]).any(|d| effects(d))
}

fn sanitize(name: &str) -> String {
    name.chars().map(|c| if c.is_alphanumeric() || " -_".contains(c) { c } else { '_' }).collect()
}

/// Renders `[start, end)` beats plus the effect tail. `progress` receives 0..1.
/// Beats a render of part of the song starts before it (see [`render_mapped`]).
const PREROLL_BEATS: f64 = 16.0;

/// Where a render that has to start at `start` begins playing: early enough
/// for the longest note of the song to be sounding already.
fn preroll(start: f64, song: Song) -> f64 {
    (start - PREROLL_BEATS.max(song.held + 1.0)).max(0.0)
}

/// What a render needs to know of the song besides its commands.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Song {
    pub tempo: f64,
    /// Seconds of silence after which the tail is over: longer than the gap
    /// between a delay's echoes (see [`Song::of`]).
    pub ring_out: f64,
    /// The longest a note of the arrangement lasts, in beats.
    pub held: f64,
    /// It has plugins: they are let go of on the UI thread (see [`OnUi`]).
    pub plugins: bool,
    /// The metronome sounds in it (the click's own file).
    pub click: bool,
}

impl Song {
    pub fn of(project: &crate::project::Project) -> Self {
        let held = project
            .tracks
            .iter()
            .flat_map(|t| &t.arrangement)
            .filter_map(|placed| match &placed.clip {
                engine::model::Clip::Midi(m) => m.notes.iter().map(|n| n.length.min(placed.length)).reduce(f64::max),
                _ => None,
            })
            .fold(0.0, f64::max);
        Song { tempo: project.tempo, ring_out: ring_out(project), held, plugins: uses_plugins(project), click: false }
    }
}

/// How long a tail can stay silent and still have echoes to come: the longest
/// delay in the project at its slowest tempo, plus a margin.
pub fn ring_out(project: &crate::project::Project) -> f64 {
    use engine::model::{Device, Effect, InstrumentKind};
    let slowest = project.master.automation.iter().filter(|l| l.param == engine::model::Param::Tempo).flat_map(|l| l.points.iter().map(|p| p.value as f64)).fold(project.tempo, f64::min).max(20.0);
    let delay = |d: &Device| match d.effect {
        Effect::Delay(p) if d.enabled => p.time_beats * 60.0 / slowest,
        _ => 0.0,
    };
    let mut longest = 0f64;
    for track in &project.tracks {
        longest = track.devices.iter().map(delay).fold(longest, f64::max);
        if let InstrumentKind::Wavetable(p) | InstrumentKind::Polychrome(p) = &track.instrument {
            longest = p.fx.iter().flatten().map(delay).fold(longest, f64::max);
        }
    }
    for devices in project.returns.iter().map(|r| &r.devices).chain([&project.master.devices]) {
        longest = devices.iter().map(delay).fold(longest, f64::max);
    }
    longest + 0.25
}

pub fn render(
    commands: Vec<Command>,
    range: (f64, f64),
    song: Song,
    sample_rate: f32,
    cancel: &AtomicBool,
    progress: &dyn Fn(f32),
) -> Option<(Vec<f32>, Vec<f32>)> {
    render_mapped(commands, range, song, sample_rate, cancel, progress, &mut Vec::new())
}

/// [`render`], noting in `map` where the transport was (beat) at frames along
/// the way: with tempo automation, where each beat fell in the file.
pub fn render_mapped(
    commands: Vec<Command>,
    range: (f64, f64),
    song: Song,
    sample_rate: f32,
    cancel: &AtomicBool,
    progress: &dyn Fn(f32),
    map: &mut Vec<(f64, usize)>,
) -> Option<(Vec<f32>, Vec<f32>)> {
    render_on(1, commands, range, song, sample_rate, cancel, progress, map)
}

/// [`render_mapped`] with the engine's work shared among `threads`: the same
/// samples, sooner when the song is heavy.
#[allow(clippy::too_many_arguments)]
fn render_on(
    threads: usize,
    commands: Vec<Command>,
    (start, end): (f64, f64),
    song: Song,
    sample_rate: f32,
    cancel: &AtomicBool,
    progress: &dyn Fn(f32),
    map: &mut Vec<(f64, usize)>,
) -> Option<(Vec<f32>, Vec<f32>)> {
    let tempo = song.tempo;
    let mut renderer = OfflineRenderer::new(sample_rate);
    renderer.set_threads(threads);
    // Its plugins are ended on the UI thread, whatever this one is.
    let mut renderer = OnUi::new(renderer, song.plugins);
    for command in commands {
        renderer.send(command);
    }
    for command in [
        Command::SetMetronome(song.click),
        Command::SetLoop { enabled: false, start: 0.0, end: 0.0 },
        Command::SetOutputLimit(false),
        Command::BackToArrangement,
        Command::SetPosition(preroll(start, song)),
        Command::Play,
    ] {
        renderer.send(command);
    }
    let chunk = (sample_rate as usize / 10).max(1);
    // From a few bars before (a region of the song): what sounds into it, held
    // notes and the effects' tails, is in it. That part is then dropped.
    let (mut left, mut right) = (Vec::new(), Vec::new());
    // Steps sized at the tempo playing (automation included), so they land
    // on `start` and `end`, not before or past them.
    let playing = |renderer: &OfflineRenderer| Some(renderer.state.tempo()).filter(|&t| t > 0.0).unwrap_or(tempo);
    while renderer.state.position() < start - 1e-9 {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        // Less a hair: the position adds up in floats, and 4800.0000001 frames
        // to go is 4800, not 4801 (the section would start a sample late).
        let frames = ((start - renderer.state.position()) * 60.0 / playing(&renderer) * sample_rate as f64 - 1e-6).ceil() as usize;
        renderer.render(frames.clamp(1, chunk), &mut left, &mut right);
    }
    // What comes out from here is the song from `start`, however late its
    // effects make it come out (see `Engine::compensate`): it starts the file.
    map.push((renderer.state.position(), 0));
    let late = renderer.skip_latency();

    // Until the transport reaches the end: with tempo automation the song is as
    // long as its tempos make it. Near the end, in steps the size of what is
    // left at `tempo` (the last few samples land on the end).
    let frames = ((end - start) * 60.0 / tempo * sample_rate as f64).ceil() as usize;
    let (mut left, mut right) = (Vec::with_capacity(frames), Vec::with_capacity(frames));
    // However slow it gets (20 BPM), it ends.
    let most = ((end - start) * 3.0 * sample_rate as f64).ceil() as usize + chunk;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let at = renderer.state.position();
        map.push((at, left.len() + late));
        if at >= end - 1e-9 || left.len() >= most {
            break;
        }
        let left_frames = ((end - at) * 60.0 / playing(&renderer) * sample_rate as f64 - 1e-6).ceil() as usize;
        renderer.render(chunk.min(left_frames.max(1)), &mut left, &mut right);
        progress(((renderer.state.position() - start) / (end - start)).clamp(0.0, 1.0) as f32);
    }
    // The song's last frames are still to come out.
    let frames = left.len() + late;

    // Let notes release and reverbs/delays ring out until the output falls silent.
    renderer.send(Command::Stop);
    let max_tail = (MAX_TAIL_SECONDS * sample_rate as f64) as usize;
    // Silence long enough to be the end, not the gap before a delay's next echo.
    let quiet_needed = ((song.ring_out.max(0.5) * sample_rate as f64) as usize).min(max_tail);
    let (mut tail, mut quiet) = (0, 0);
    while tail < max_tail && quiet < quiet_needed {
        let from = left.len();
        renderer.render(chunk, &mut left, &mut right);
        let peak = left[from..].iter().chain(&right[from..]).fold(0f32, |p, s| p.max(s.abs()));
        quiet = if peak < SILENCE { quiet + chunk } else { 0 };
        tail += chunk;
    }
    // Still sounding at the most a tail lasts (a delay that hardly dies away):
    // it fades out, not stops dead.
    if quiet < quiet_needed {
        let fade = ((TAIL_FADE_SECONDS * sample_rate as f64) as usize).min(tail);
        let from = left.len() - fade;
        for i in 0..fade {
            let gain = (0.5 + 0.5 * (std::f64::consts::PI * (i + 1) as f64 / fade as f64).cos()) as f32;
            left[from + i] *= gain;
            right[from + i] *= gain;
        }
    }
    // Trim the silent end, keeping a few milliseconds.
    let keep = left.iter().zip(&right).rposition(|(l, r)| l.abs().max(r.abs()) >= SILENCE).map_or(frames, |i| i + 1);
    let keep = (keep + (sample_rate as usize / 100)).max(frames).min(left.len());
    left.truncate(keep);
    right.truncate(keep);
    Some((left, right))
}

pub fn peak(left: &[f32], right: &[f32]) -> f32 {
    left.iter().chain(right).fold(0f32, |p, s| p.max(s.abs()))
}

fn db(gain: f32) -> f32 {
    if gain > 0.0 { 20.0 * gain.log10() } else { f32::NEG_INFINITY }
}

/// Writes a stereo WAV applying `gain`. Returns how many samples had to be clipped.
pub fn write(path: &Path, left: &[f32], right: &[f32], sample_rate: u32, bits: BitDepth, gain: f32) -> Result<usize, String> {
    let (bits_per_sample, sample_format) = match bits {
        BitDepth::Int16 => (16, hound::SampleFormat::Int),
        BitDepth::Int24 => (24, hound::SampleFormat::Int),
        BitDepth::Float32 => (32, hound::SampleFormat::Float),
    };
    let spec = hound::WavSpec { channels: 2, sample_rate, bits_per_sample, sample_format };
    let mut writer = hound::WavWriter::create(path, spec).map_err(|e| fill(tr("No se pudo crear {}: {}"), &[&path.display(), &e]))?;
    let mut clipped = 0;
    // TPDF dither for 16-bit, from a small xorshift generator.
    let mut seed: u32 = dither_seed(path);
    let mut noise = || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed as f32 / u32::MAX as f32
    };
    for (&l, &r) in left.iter().zip(right) {
        for sample in [l * gain, r * gain] {
            let result = match bits {
                BitDepth::Float32 => writer.write_sample(sample),
                BitDepth::Int16 | BitDepth::Int24 => {
                    let full_scale = if bits == BitDepth::Int16 { 32_767.0 } else { 8_388_607.0 };
                    let dither = if bits == BitDepth::Int16 { (noise() - noise()) / 32_768.0 } else { 0.0 };
                    let value = sample + dither;
                    if value.abs() > 1.0 {
                        clipped += 1;
                    }
                    writer.write_sample((value.clamp(-1.0, 1.0) * full_scale).round() as i32)
                }
            };
            result.map_err(|e| e.to_string())?;
        }
    }
    writer.finalize().map_err(|e| e.to_string())?;
    Ok(clipped)
}

/// The highest an MP3 is normalized to, in dBFS.
pub const MP3_CEILING_DB: f32 = -1.0;

/// The dither's seed for a file: its own name's, so stems each have their
/// own noise (summed, it grows as √N, not N), and a FLAC and a WAV of the
/// same name the same.
fn dither_seed(path: &Path) -> u32 {
    let name = final_of(path);
    let stem = name.file_stem().map_or_else(String::new, |s| s.to_string_lossy().into_owned());
    let hash = stem.bytes().fold(0x811c_9dc5u32, |h, b| (h ^ b as u32).wrapping_mul(0x0100_0193));
    hash | 1
}

/// Where a file to be encoded is first written: beside it, hidden.
fn temporary(path: &Path) -> PathBuf {
    let name = path.file_name().map_or_else(|| "export".into(), |n| n.to_string_lossy().into_owned());
    path.with_file_name(format!(".{name}.tmp.wav"))
}

/// Where a file written by [`temporary`] goes.
fn final_of(temporary: &Path) -> PathBuf {
    let name = temporary.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let name = name.strip_prefix('.').unwrap_or(&name);
    temporary.with_file_name(name.strip_suffix(".tmp.wav").unwrap_or(name))
}

/// Where an encoded file waits until all of its export are: beside where it
/// goes, hidden.
fn encoded(path: &Path) -> PathBuf {
    let name = path.file_name().map_or_else(|| "export".into(), |n| n.to_string_lossy().into_owned());
    path.with_file_name(format!(".{name}.part"))
}

/// Encodes the temporary WAVs to the settings' format, a few at a time, and
/// removes them. The files written; `clipped` counts the samples over full scale.
/// They only take their names once all are encoded: failed or cancelled on
/// the way, none is left, and what was there before stays.
fn encode_all(temporaries: Vec<PathBuf>, settings: &Settings, clipped: &mut usize, cancel: &AtomicBool) -> Result<Vec<PathBuf>, String> {
    let finals: Vec<PathBuf> = temporaries.iter().map(|t| final_of(t)).collect();
    let parts: Vec<PathBuf> = finals.iter().map(|f| encoded(f)).collect();
    let next = std::sync::atomic::AtomicUsize::new(0);
    let results: Vec<std::sync::Mutex<Option<Result<usize, String>>>> = temporaries.iter().map(|_| std::sync::Mutex::new(None)).collect();
    // FLAC holds a file's frames in memory until it is written: not too many at once.
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).min(4).min(temporaries.len()).max(1);
    let work = || loop {
        let i = next.fetch_add(1, Ordering::Relaxed);
        let Some(temporary) = temporaries.get(i) else { return };
        let result = if cancel.load(Ordering::Relaxed) { Err(tr("Exportación cancelada").to_string()) } else { encode(temporary, &finals[i], settings) };
        if let Ok(mut slot) = results[i].lock() {
            *slot = Some(result);
        }
    };
    std::thread::scope(|scope| {
        for _ in 1..threads {
            scope.spawn(work);
        }
        work();
    });
    for temporary in &temporaries {
        let _ = std::fs::remove_file(temporary);
    }
    let mut total = 0;
    let mut outcome = if cancel.load(Ordering::Relaxed) { Err(tr("Exportación cancelada").to_string()) } else { Ok(()) };
    for result in results {
        match result.into_inner().ok().flatten().unwrap_or_else(|| Err(tr("Exportación cancelada").into())) {
            Ok(count) => total += count,
            Err(e) => outcome = outcome.and(Err(e)),
        }
    }
    if outcome.is_ok() {
        for (part, to) in parts.iter().zip(&finals) {
            if let Err(e) = std::fs::rename(part, to) {
                outcome = Err(fill(tr("No se pudo guardar {}: {}"), &[&to.display(), &e]));
                break;
            }
        }
    }
    if let Err(e) = outcome {
        for part in &parts {
            let _ = std::fs::remove_file(part);
        }
        return Err(e);
    }
    *clipped += total;
    Ok(finals)
}

/// Encodes a 32-bit float WAV to the FLAC or MP3 that goes to `to`, written
/// where it waits (see [`encoded`]). How many samples were over full scale
/// (clipped).
fn encode(from: &Path, to: &Path, settings: &Settings) -> Result<usize, String> {
    let reader = hound::WavReader::open(from).map_err(|e| fill(tr("No se pudo leer {}: {}"), &[&from.display(), &e]))?;
    let rate = reader.spec().sample_rate;
    let mut samples = reader.into_samples::<f32>().map(|s| s.unwrap_or(0.0));
    let mut clipped = 0;
    let bytes = match settings.format {
        Format::Wav => return Ok(0),
        Format::Flac => {
            let bits = if settings.bits == BitDepth::Int16 { 16 } else { 24 };
            let mut source = FloatSource { samples: &mut samples, bits, rate, clipped: 0, seed: dither_seed(to), buffer: Vec::new() };
            use flacenc::error::Verify;
            let config = flacenc::config::Encoder::default().into_verified().map_err(|(_, e)| format!("FLAC: {e}"))?;
            let block = config.block_size;
            let stream = flacenc::encode_with_fixed_block_size(&config, &mut source, block).map_err(|e| fill(tr("No se pudo codificar en {}: {}"), &[&"FLAC", &e]))?;
            clipped = source.clipped;
            let mut sink = flacenc::bitsink::ByteSink::new();
            use flacenc::component::BitRepr;
            stream.write(&mut sink).map_err(|e| fill(tr("No se pudo codificar en {}: {}"), &[&"FLAC", &format!("{e:?}")]))?;
            let mut bytes = sink.into_inner();
            // Every block but the last is `block` long: STREAMINFO's smallest
            // block size says so, as libFLAC writes it (flacenc puts the last
            // one's there, and readers then take the stream for variable).
            if bytes.len() > 12 && &bytes[..4] == b"fLaC" && bytes[4] & 0x7f == 0 {
                let largest = [bytes[10], bytes[11]];
                bytes[8..10].copy_from_slice(&largest);
            }
            bytes
        }
        Format::Mp3 => {
            let mut encoder = rusty_mp3::Mp3Encoder::new(rusty_mp3::Mp3EncoderConfig { bitrate_kbps: settings.mp3_kbps, vbr_quality: None });
            let mut out = Vec::new();
            let mut chunk = Vec::with_capacity(2 * 4096);
            let mut frames = 0;
            loop {
                chunk.clear();
                chunk.extend(samples.by_ref().take(2 * 4096).map(|s| {
                    if s.abs() > 1.0 {
                        clipped += 1;
                    }
                    s.clamp(-1.0, 1.0)
                }));
                if chunk.is_empty() {
                    break;
                }
                frames += chunk.len() / 2;
                encoder.push_pcm_f32(&chunk, 2, rate).map_err(|e| fill(tr("No se pudo codificar en {}: {}"), &[&"MP3", &format!("{e:?}")]))?;
            }
            // Silence after the end: what is still inside the encoder's delay
            // gets encoded too (the tag then says to drop the silence).
            let flush = vec![0f32; 2 * 2 * 1152];
            encoder.push_pcm_f32(&flush, 2, rate).map_err(|e| fill(tr("No se pudo codificar en {}: {}"), &[&"MP3", &format!("{e:?}")]))?;
            // Only once it is all in: the Info frame goes first, before every other.
            encoder.finish();
            while let Ok(packet) = encoder.next_packet() {
                out.extend_from_slice(&packet);
            }
            gapless_tag(&mut out, frames);
            out
        }
    };
    crate::store::write_atomic(&encoded(to), &bytes)?;
    Ok(clipped)
}

/// Samples the MP3 encoder puts before the music (its analysis window); a
/// decoder adds 529 of its own.
const MP3_ENCODER_DELAY: usize = 528;

/// Completes the MP3's Info frame with the LAME extension players read to play
/// it gapless: how many samples to skip at the start (the encoder's delay) and
/// at the end (the last frame's padding), so it lines up with the WAV sample
/// for sample and is as long. Also counts only the frames with audio, as the
/// format wants. Left as it is if the first frame isn't that Info frame.
fn gapless_tag(bytes: &mut [u8], samples: usize) {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] & 0xFE != 0xFA {
        return; // MPEG-1 Layer III only, as the encoder writes.
    }
    let crc = bytes[1] & 1 == 0;
    let mono = bytes[3] >> 6 == 3;
    let at = 4 + if crc { 2 } else { 0 } + if mono { 17 } else { 32 };
    let rate = match (bytes[2] >> 2) & 3 { 0 => 44_100, 1 => 48_000, 2 => 32_000, _ => return };
    let kbps = [0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 0][(bytes[2] >> 4) as usize];
    let size = 144 * kbps * 1000 / rate + ((bytes[2] >> 1) & 1) as usize;
    if bytes.len() < size || (&bytes[at..at + 4] != b"Info" && &bytes[at..at + 4] != b"Xing") {
        return;
    }
    let flags = u32::from_be_bytes([bytes[at + 4], bytes[at + 5], bytes[at + 6], bytes[at + 7]]);
    if flags & 1 == 0 {
        return;
    }
    let mut lame = at + 8;
    // The frame count: without the Info frame itself.
    let counted = u32::from_be_bytes([bytes[lame], bytes[lame + 1], bytes[lame + 2], bytes[lame + 3]]);
    let audio_frames = counted.saturating_sub(1);
    bytes[lame..lame + 4].copy_from_slice(&audio_frames.to_be_bytes());
    lame += 4;
    if flags & 2 != 0 {
        lame += 4;
    }
    if flags & 4 != 0 {
        lame += 100;
    }
    if flags & 8 != 0 {
        lame += 4;
    }
    if lame + 36 > size {
        return;
    }
    let decoded = audio_frames as usize * 1152;
    let start = MP3_ENCODER_DELAY;
    let end = decoded.saturating_sub(start + 529 + samples) + 529;
    let mut tag = [0u8; 36];
    tag[..9].copy_from_slice(b"LAMEPulse");
    tag[9] = 0x01; // revision 0, CBR
    tag[20] = kbps.min(255) as u8;
    let trim = ((start.min(4095) as u32) << 12) | end.min(4095) as u32;
    tag[21..24].copy_from_slice(&trim.to_be_bytes()[1..]);
    tag[28..32].copy_from_slice(&(bytes.len() as u32).to_be_bytes());
    bytes[lame..lame + 36].copy_from_slice(&tag);
    // CRC-16 (ANSI, reflected, from 0) of the frame up to the tag's own CRC.
    let crc_at = lame + 34;
    let crc = bytes[..crc_at].iter().fold(0u16, |mut crc, &b| {
        crc ^= b as u16;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xA001 } else { crc >> 1 };
        }
        crc
    });
    bytes[crc_at..crc_at + 2].copy_from_slice(&crc.to_be_bytes());
}

/// Float samples as FLAC's integers, with TPDF dither at 16 bits (as WAV).
struct FloatSource<'a, I: Iterator<Item = f32>> {
    samples: &'a mut I,
    bits: usize,
    rate: u32,
    clipped: usize,
    seed: u32,
    buffer: Vec<i32>,
}

impl<I: Iterator<Item = f32>> flacenc::source::Source for FloatSource<'_, I> {
    fn channels(&self) -> usize {
        2
    }

    fn bits_per_sample(&self) -> usize {
        self.bits
    }

    fn sample_rate(&self) -> usize {
        self.rate as usize
    }

    fn read_samples<F: flacenc::source::Fill>(&mut self, block_size: usize, dest: &mut F) -> Result<usize, flacenc::error::SourceError> {
        let full_scale = if self.bits == 16 { 32_767.0 } else { 8_388_607.0 };
        self.buffer.clear();
        for sample in self.samples.by_ref().take(2 * block_size) {
            let dither = if self.bits == 16 {
                let mut noise = || {
                    self.seed ^= self.seed << 13;
                    self.seed ^= self.seed >> 17;
                    self.seed ^= self.seed << 5;
                    self.seed as f32 / u32::MAX as f32
                };
                (noise() - noise()) / 32_768.0
            } else {
                0.0
            };
            let value = sample + dither;
            if value.abs() > 1.0 {
                self.clipped += 1;
            }
            self.buffer.push((value.clamp(-1.0, 1.0) * full_scale).round() as i32);
        }
        dest.fill_interleaved(&self.buffer)?;
        Ok(self.buffer.len() / 2)
    }
}

/// Adds `frames` of silence at the end of a WAV written by [`write`].
fn pad(path: &Path, frames: usize, bits: BitDepth) -> Result<(), String> {
    let mut writer = hound::WavWriter::append(path).map_err(|e| fill(tr("No se pudo alargar {}: {}"), &[&path.display(), &e]))?;
    for _ in 0..frames * 2 {
        match bits {
            BitDepth::Float32 => writer.write_sample(0f32),
            BitDepth::Int16 | BitDepth::Int24 => writer.write_sample(0i32),
        }
        .map_err(|e| e.to_string())?;
    }
    writer.finalize().map_err(|e| e.to_string())
}

/// A running export.
pub struct Job {
    progress: Arc<AtomicU32>,
    cancel: Arc<AtomicBool>,
    handle: Option<JoinHandle<Result<Report, String>>>,
}

impl Job {
    pub fn start(renders: Vec<Render>, settings: Settings) -> Self {
        let progress = Arc::new(AtomicU32::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let (shared_progress, shared_cancel) = (progress.clone(), cancel.clone());
        let handle = std::thread::spawn(move || run(renders, settings, &shared_progress, &shared_cancel));
        Self { progress, cancel, handle: Some(handle) }
    }

    pub fn progress(&self) -> f32 {
        f32::from_bits(self.progress.load(Ordering::Relaxed))
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// The result once the job has finished.
    pub fn finished(&mut self) -> Option<Result<Report, String>> {
        if !self.handle.as_ref()?.is_finished() {
            return None;
        }
        let handle = self.handle.take()?;
        Some(handle.join().unwrap_or_else(|_| Err(tr("La exportación falló inesperadamente").into())))
    }
}

/// Renders at once on as many threads as the computer has cores: each render
/// has its own engine. Not with plugins, which aren't all safe to run on
/// several threads at the same time.
fn threads(renders: &[Render]) -> usize {
    if renders.iter().any(|r| r.plugins) {
        return 1;
    }
    std::thread::available_parallelism().map_or(1, |n| n.get()).min(renders.len()).max(1)
}

/// The most threads the engine of each render shares its blocks among, with
/// `at_once` renders going: what a song playing gets by default, while three
/// quarters of the cores hold them all (a thread on a slow core holds its
/// whole block up, so the last cores make a render slower, not faster).
fn engine_threads(at_once: usize) -> usize {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    ((cores - cores / 4) / at_once.max(1)).clamp(1, engine::default_threads())
}

/// Threads for the engine of the render these `commands` set up, of at most
/// `most`: one for every four tracks that play (with fewer tracks than that
/// the threads wait for each other more than they help). A stem is one
/// track and what it listens to: one thread.
fn threads_for(commands: &[Command], stem: bool, most: usize) -> usize {
    if stem {
        return 1;
    }
    let playing = commands.iter().filter(|c| matches!(c, Command::SetArrangement { clips, .. } if !clips.is_empty())).count();
    ((playing + 2) / 4).clamp(1, most.max(1))
}

/// Renders each of `renders` (on [`threads`] threads) and hands it to `each`
/// as it finishes, with what it was. The results in the order of `renders`, or
/// the first error: a cancellation, or one `each` returned (which stops the rest).
pub fn render_each<T: Send>(
    renders: Vec<Render>,
    sample_rate: f32,
    progress: &AtomicU32,
    cancel: &AtomicBool,
    each: impl Fn(&Render, Vec<f32>, Vec<f32>) -> Result<T, String> + Sync,
) -> Result<Vec<T>, String> {
    const CANCELLED: &str = "Cancelado";
    let count = renders.len().max(1);
    let threads = threads(&renders);
    let engine_threads = engine_threads(threads);
    // How far each render has got, 0..1, to add up into the progress.
    let done: Vec<AtomicU32> = (0..count).map(|_| AtomicU32::new(0)).collect();
    let next = std::sync::atomic::AtomicUsize::new(0);
    let queue: Vec<std::sync::Mutex<Option<Render>>> = renders.into_iter().map(|r| std::sync::Mutex::new(Some(r))).collect();
    let results: Vec<std::sync::Mutex<Option<Result<T, String>>>> = (0..queue.len()).map(|_| std::sync::Mutex::new(None)).collect();
    let work = || loop {
        let index = next.fetch_add(1, Ordering::Relaxed);
        let Some(mut render) = queue.get(index).and_then(|r| r.lock().ok()?.take()) else { return };
        let step = |p: f32| {
            done[index].store(p.to_bits(), Ordering::Relaxed);
            let total: f32 = done.iter().map(|d| f32::from_bits(d.load(Ordering::Relaxed))).sum();
            progress.store((total / count as f32).to_bits(), Ordering::Relaxed);
        };
        let commands = std::mem::take(&mut render.commands);
        let result = match render_on(threads_for(&commands, render.track.is_some(), engine_threads), commands, render.range, render.song, sample_rate, cancel, &step, &mut Vec::new()) {
            None => Err(CANCELLED.to_string()),
            Some((left, right)) => each(&render, left, right),
        };
        let failed = result.is_err();
        if let Ok(mut slot) = results[index].lock() {
            *slot = Some(result);
        }
        if failed {
            cancel.store(true, Ordering::Relaxed);
            return;
        }
    };
    std::thread::scope(|scope| {
        for _ in 1..threads {
            scope.spawn(work);
        }
        work();
    });
    // Renders never started (cancelled): their plugins end on the UI thread.
    for render in queue.into_iter().filter_map(|r| r.into_inner().ok().flatten()) {
        let plugins = render.plugins;
        drop(OnUi::new(render, plugins));
    }
    let mut out = Vec::new();
    let mut error: Option<String> = None;
    for result in results.into_iter().map(|r| r.into_inner().ok().flatten()) {
        match result {
            Some(Ok(value)) => out.push(value),
            // What went wrong, rather than the cancellation it caused.
            Some(Err(e)) if e != CANCELLED => error = error.filter(|e| e != CANCELLED).or(Some(e)),
            _ => error = error.or(Some(CANCELLED.to_string())),
        }
    }
    match error {
        Some(e) => Err(e),
        None => {
            progress.store(1f32.to_bits(), Ordering::Relaxed);
            Ok(out)
        }
    }
}

fn run(
    renders: Vec<Render>,
    settings: Settings,
    progress: &AtomicU32,
    cancel: &AtomicBool,
) -> Result<Report, String> {
    // Everything is written as a hidden WAV beside where it goes, so stems can
    // be padded to the same length and FLAC and MP3 encoded; the files only
    // take their names once all are whole. Cancelled or failed, none is left.
    let format = settings.format;
    let written_as = |path: &Path| temporary(&path.with_extension(format.extension()));
    let temporaries: Vec<PathBuf> = renders.iter().map(|r| written_as(&r.path)).collect();
    let result = write_all(renders, settings, progress, cancel, &written_as);
    if result.is_err() {
        for temporary in &temporaries {
            let _ = std::fs::remove_file(temporary);
        }
    }
    result
}

/// The gain that takes a file whose peak is `peak` to the level asked for
/// (1 without normalizing, or for silence).
fn normalizing(settings: &Settings, peak: f32) -> f32 {
    match settings.normalize {
        Some(target) if peak > 0.0 => {
            // MP3 goes over its samples' peak when decoded: −1 dB at most.
            let target = if settings.format == Format::Mp3 { target.min(MP3_CEILING_DB) } else { target };
            // At 16 bits the dither adds up to an LSB on top: room for it.
            let room = if settings.bits == BitDepth::Int16 && settings.format != Format::Mp3 { 1.0 - 2.0 / 32_768.0 } else { 1.0 };
            10f32.powf(target / 20.0) * room / peak
        }
        _ => 1.0,
    }
}

/// The two channels of a 32-bit float WAV written by [`write`].
fn read_float(path: &Path) -> Result<(Vec<f32>, Vec<f32>), String> {
    let unreadable = |e: hound::Error| fill(tr("No se pudo leer {}: {}"), &[&path.display(), &e]);
    let reader = hound::WavReader::open(path).map_err(unreadable)?;
    let (mut left, mut right) = (Vec::new(), Vec::new());
    for (i, sample) in reader.into_samples::<f32>().enumerate() {
        let sample = sample.map_err(unreadable)?;
        if i % 2 == 0 { left.push(sample) } else { right.push(sample) }
    }
    Ok((left, right))
}

fn write_all(renders: Vec<Render>, settings: Settings, progress: &AtomicU32, cancel: &AtomicBool, written_as: &(dyn Fn(&Path) -> PathBuf + Sync)) -> Result<Report, String> {
    let format = settings.format;
    let bits = if format == Format::Wav { settings.bits } else { BitDepth::Float32 };
    // The sections of the mix are normalized together: written as they are,
    // and given their gain once the loudest is known.
    let together = settings.normalize.is_some() && !settings.stems && settings.range == Range::Sections;
    let written = render_each(renders, settings.sample_rate as f32, progress, cancel, |render, left, right| {
        let peak = peak(&left, &right);
        // By sections, a track that doesn't sound in a part has no stem of it
        // (under -100 dBFS: nothing a file would carry).
        if settings.range == Range::Sections && render.track.is_some() && peak < 1e-5 {
            return Ok(None);
        }
        // Stems keep their relative levels, so only the full mix is normalized.
        // The click neither: it is no part of the mix.
        let gain = if settings.stems || together || render.song.click { 1.0 } else { normalizing(&settings, peak) };
        let path = written_as(&render.path);
        let clipped = write(&path, &left, &right, settings.sample_rate, if together { BitDepth::Float32 } else { bits }, gain)?;
        Ok(Some((path, render.group, render.level, left.len(), peak, clipped, render.song.click)))
    })
    .map_err(|e| if e == "Cancelado" { tr("Exportación cancelada").to_string() } else { e })?;
    let mut report = Report::default();
    let mut peak_overall = 0f32;
    let mut lengths = Vec::new();
    report.silent = written.iter().filter(|w| w.is_none()).count();
    let mut levels = Vec::new();
    for (path, group, level, frames, peak, clipped, click) in written.into_iter().flatten() {
        // The peak reported is the song's, and so is the level of its sections.
        let peak = if click { 0.0 } else { peak };
        peak_overall = peak_overall.max(peak);
        report.clipped += clipped;
        levels.push((level, peak, click));
        report.seconds = report.seconds.max(frames as f64 / settings.sample_rate as f64);
        lengths.push((group, frames));
        report.files.push(path);
    }
    // Stems as long as the longest of theirs (each ends with its own tail), so
    // they line up end to end too in another program.
    for (path, &(group, frames)) in report.files.iter().zip(&lengths) {
        let longest = lengths.iter().filter(|(g, _)| *g == group).map(|&(_, n)| n).max().unwrap_or(0);
        if frames < longest {
            pad(path, longest - frames, bits)?;
        }
    }
    if together {
        for (path, &(level, _, click)) in report.files.iter().zip(&levels) {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let loudest = levels.iter().filter(|(l, _, _)| *l == level).map(|&(_, p, _)| p).fold(0.0, f32::max);
            let (left, right) = read_float(path)?;
            let gain = if click { 1.0 } else { normalizing(&settings, loudest) };
            report.clipped += write(path, &left, &right, settings.sample_rate, bits, gain)?;
        }
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(tr("Exportación cancelada").into());
    }
    if format == Format::Wav {
        let mut finals = Vec::new();
        for temporary in &report.files {
            let to = final_of(temporary);
            std::fs::rename(temporary, &to).map_err(|e| fill(tr("No se pudo guardar {}: {}"), &[&to.display(), &e]))?;
            finals.push(to);
        }
        report.files = finals;
    } else {
        report.clipped = 0;
        report.files = encode_all(std::mem::take(&mut report.files), &settings, &mut report.clipped, cancel)?;
    }
    report.peak_db = db(peak_overall);
    progress.store(1f32.to_bits(), Ordering::Relaxed);
    Ok(report)
}

/// Headless export for `pulse --render <out.wav> [project.pulse]`: renders the whole
/// song (the example song if no project is given) as 24-bit, 48 kHz and prints a report.
pub fn render_from_command_line(output: &Path, project: Option<&Path>) -> Result<String, String> {
    let project = match project {
        Some(path) => Project::load(path)?,
        None => crate::example::song()?,
    };
    render_project(output, &project)
}

/// The whole of `project`'s Arrangement as 24-bit, 48 kHz, to `output`: a report.
pub fn render_project(output: &Path, project: &Project) -> Result<String, String> {
    let settings = Settings::default();
    beat_range(project, settings.range).ok_or(tr("El Arrangement está vacío"))?;
    let mut samples = SampleCache::default();
    let renders = plan(project, &mut samples, &settings, output);
    if let Some(error) = samples.errors.first() {
        eprintln!("{error}");
    }
    let progress = AtomicU32::new(0);
    let report = run(renders, settings, &progress, &AtomicBool::new(false));
    drop_later();
    Ok(report?.summary())
}

// ----- Dialog ---------------------------------------------------------------------------

#[derive(Default)]
pub struct Dialog {
    pub open: bool,
    pub settings: Settings,
    /// Saved versions (their files) to export too, each named after itself.
    pub versions: std::collections::BTreeSet<String>,
    /// Only those versions, not what there is now.
    pub only_versions: bool,
    job: Option<Job>,
    /// The settings were taken from the app's (see `window`).
    loaded: bool,
    /// Exports finished since Pulse started (the lessons look at it).
    pub exported: u32,
}

impl PulseApp {
    /// What the export dialog's settings make: what there is now and the
    /// versions chosen, to files beside `destination`.
    pub(crate) fn export_renders(&mut self, destination: &Path) -> Result<Vec<Render>, String> {
        let settings = self.export.settings;
        let mut versions = Vec::new();
        if !self.export.versions.is_empty() {
            let dir = self.versions_dir()?;
            for version in crate::versions::list(&dir).into_iter().filter(|v| self.export.versions.contains(&v.file)) {
                versions.push((version.name.clone(), crate::versions::load(&dir, &version)?));
            }
        }
        let now = !self.export.only_versions || versions.is_empty();
        if now {
            if beat_range(&self.project, settings.range).is_none() {
                return Err(tr("El Arrangement está vacío: coloca clips en él (o copia clips de la sesión) para exportar").into());
            }
            if settings.range == Range::Sections && sections(&self.project).is_empty() {
                return Err(tr("No hay marcadores en la canción: añade alguno (doble clic en la franja de marcadores) para exportar por secciones").into());
            }
        }
        self.capture_plugins();
        // The renders load plugin instances of their own; the live ones stay as they are.
        let live = std::mem::take(&mut self.samples.plugins);
        let mut renders = if now { plan(&self.project, &mut self.samples, &settings, destination) } else { Vec::new() };
        let next = renders.iter().map(|r| r.group + 1).max().unwrap_or(0);
        renders.extend(plan_versions(&versions, &mut self.samples, &settings, destination, next));
        self.samples.plugins = live;
        distinct(&mut renders);
        if renders.is_empty() {
            return Err(tr("Esas versiones no tienen nada que exportar en ese rango").into());
        }
        Ok(renders)
    }

    fn start_export(&mut self) {
        let format = self.export.settings.format;
        let name = format!("{}.{}", self.file_name(), format.extension());
        let dialog = rfd::FileDialog::new().add_filter(format.label(), &[format.extension()]).set_directory(crate::library::folder(crate::library::EXPORTS)).set_file_name(&name);
        let Some(destination) = crate::files::save_file(dialog) else { return };
        self.export_to(&destination);
    }

    /// Starts exporting beside `destination` (already chosen in the save
    /// dialog, which asked about replacing it), asking first about replacing
    /// the other files it writes (stems, sections, versions).
    pub(crate) fn export_to(&mut self, destination: &Path) {
        let renders = match self.export_renders(destination) {
            Ok(renders) => renders,
            Err(e) => {
                self.status = Some(e);
                return;
            }
        };
        let extension = self.export.settings.format.extension();
        let chosen = destination.with_extension(extension);
        let existing: Vec<PathBuf> = renders.iter().map(|r| r.path.with_extension(extension)).filter(|p| *p != chosen && p.exists()).collect();
        if !existing.is_empty() && !self.may_replace(&existing) {
            self.status = Some(tr("Exportación cancelada: no se ha sustituido nada").into());
            return;
        }
        self.export.job = Some(Job::start(renders, self.export.settings));
    }

    fn may_replace(&mut self, existing: &[PathBuf]) -> bool {
        if let Some(answer) = self.answers.pop_front() {
            return answer == crate::commands::Answer::Save;
        }
        if !self.interactive {
            return true;
        }
        let names: Vec<String> = existing.iter().take(6).map(|p| format!("· {}", p.file_name().unwrap_or_default().to_string_lossy())).collect();
        let more = if existing.len() > 6 { format!("\n{}", fill(tr("… y {} más"), &[&(existing.len() - 6)])) } else { String::new() };
        let result = rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Warning)
            .set_title(tr("¿Sustituir los archivos que ya existen?"))
            .set_description(format!("{}\n{}{more}", fill(tr("En {} ya hay {} archivo(s) con esos nombres:"), &[&existing[0].parent().map_or_else(String::new, |d| d.display().to_string()), &existing.len()]), names.join("\n")))
            .set_buttons(rfd::MessageButtons::OkCancelCustom(tr("Sustituir").into(), tr("Cancelar").into()))
            .show();
        matches!(&result, rfd::MessageDialogResult::Ok | rfd::MessageDialogResult::Yes) || matches!(&result, rfd::MessageDialogResult::Custom(label) if label == tr("Sustituir"))
    }
}

pub fn window(app: &mut PulseApp, ctx: &egui::Context) {
    if let Some(job) = &mut app.export.job {
        if let Some(result) = job.finished() {
            app.status = Some(match result {
                Ok(report) => {
                    app.export.exported += 1;
                    report.summary()
                }
                Err(error) => error,
            });
            app.export.job = None;
            app.export.open = false;
        }
    }
    if !app.export.open {
        return;
    }
    // The choices made last time.
    if !app.export.loaded {
        app.export.settings = app.settings.export;
        app.export.loaded = true;
    }
    let mut open = true;
    egui::Window::new(tr("Exportar audio"))
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
        .show(ctx, |ui| {
            if let Some(job) = &app.export.job {
                ui.label(tr("Renderizando…"));
                ui.add(egui::ProgressBar::new(job.progress()).show_percentage().desired_width(320.0));
                if ui.button(tr("Cancelar")).clicked() {
                    job.cancel();
                }
                return;
            }
            let s = &mut app.export.settings;
            egui::Grid::new("export").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                ui.label(tr("Qué"));
                ui.horizontal(|ui| {
                    ui.radio_value(&mut s.stems, false, tr("Mezcla completa"));
                    ui.radio_value(&mut s.stems, true, tr("Una pista por archivo (stems)"));
                });
                ui.end_row();
                ui.label(tr("Rango"));
                ui.horizontal(|ui| {
                    ui.radio_value(&mut s.range, Range::Song, tr("Toda la canción"));
                    ui.radio_value(&mut s.range, Range::Loop, tr("Región del loop"));
                    ui.radio_value(&mut s.range, Range::Sections, tr("Por secciones")).on_hover_text(tr("Un archivo por cada parte de la canción, de un marcador al siguiente"));
                });
                ui.end_row();
                ui.label(tr("Formato"));
                ui.horizontal(|ui| {
                    for format in Format::ALL {
                        ui.radio_value(&mut s.format, format, format.label()).on_hover_text(match format {
                            Format::Wav => tr("Sin pérdida, el de siempre"),
                            Format::Flac => tr("Sin pérdida y la mitad de grande (16 o 24 bits)"),
                            Format::Mp3 => tr("Para escuchar y compartir"),
                        });
                    }
                });
                ui.end_row();
                if s.format == Format::Mp3 {
                    ui.label(tr("Calidad"));
                    ui.horizontal(|ui| {
                        for kbps in [192, 256, 320] {
                            ui.radio_value(&mut s.mp3_kbps, kbps, format!("{kbps} kbps"));
                        }
                    });
                } else {
                    ui.label("Bits");
                    ui.horizontal(|ui| {
                        for bits in [BitDepth::Int16, BitDepth::Int24, BitDepth::Float32] {
                            if bits == BitDepth::Float32 && s.format == Format::Flac {
                                continue;
                            }
                            ui.radio_value(&mut s.bits, bits, bits.label());
                        }
                    });
                }
                ui.end_row();
                ui.label(tr("Frecuencia"));
                ui.horizontal(|ui| {
                    ui.radio_value(&mut s.sample_rate, 44_100, "44.1 kHz");
                    ui.radio_value(&mut s.sample_rate, 48_000, "48 kHz");
                });
                ui.end_row();
                ui.label(tr("Normalizar"));
                ui.add_enabled_ui(!s.stems, |ui| {
                    ui.horizontal(|ui| {
                        let mut on = s.normalize.is_some();
                        ui.checkbox(&mut on, tr("Pico a"));
                        let mut target = s.normalize.unwrap_or(-1.0);
                        ui.add_enabled(on, egui::DragValue::new(&mut target).range(-24.0..=0.0).speed(0.1).suffix(" dBFS"));
                        s.normalize = on.then_some(target);
                    });
                });
                ui.end_row();
                ui.label(tr("Claqueta"));
                ui.checkbox(&mut s.click, tr("En un archivo aparte")).on_hover_text(tr("Añade un archivo con el metrónomo de la canción, que empieza y acaba con los demás: para quien vaya a grabar encima"));
                ui.end_row();
                if s.stems {
                    ui.label("Master");
                    ui.checkbox(&mut s.stems_master, tr("Con la cadena del master")).on_hover_text(tr("Sin ella, los stems sumados dan la mezcla (sin los efectos del master), salvo que un grupo o un retorno compriman o saturen"));
                    ui.end_row();
                }
            });
            versions_list(app, ui);
            if app.export.settings.range == Range::Sections {
                let parts = sections(&app.project);
                let text = if parts.is_empty() {
                    tr("No hay marcadores en la canción: añade alguno (doble clic en la franja de marcadores).").to_string()
                } else {
                    let names: Vec<&str> = parts.iter().map(|(n, _)| n.as_str()).collect();
                    let template = if app.export.settings.stems {
                        tr("{} secciones: {}. Cada una con lo que suena en ella desde antes y su cola; sin los stems de las pistas que no suenan en ella.")
                    } else {
                        tr("{} secciones: {}. Cada una con lo que suena en ella desde antes y su cola.")
                    };
                    fill(template, &[&parts.len(), &names.join(", ")])
                };
                ui.label(egui::RichText::new(text).color(TEXT_DIM).size(10.5));
            } else if let Some((start, end)) = beat_range(&app.project, app.export.settings.range) {
                let seconds = (end - start) * 60.0 / app.project.tempo;
                ui.label(
                    egui::RichText::new(fill(
                        tr("{} compases · {} s, más la cola de los efectos. La automatización se exporta tal como está escrita."),
                        &[&crate::transport::bars_label(crate::transport::bars_between(&app.project.meter, start, end)).trim_end_matches(" c."), &format!("{seconds:.1}")],
                    ))
                    .color(TEXT_DIM)
                    .size(10.5),
                );
            }
            if app.export.settings.stems {
                ui.label(
                    egui::RichText::new(if app.export.settings.stems_master {
                        tr("Cada pista que suena se exporta en solo, con sus envíos de reverb y delay, su grupo y la cadena del master.")
                    } else {
                        if stems_add_up(&app.project) {
                            tr("Cada pista que suena se exporta en solo, con sus envíos de reverb y delay y su grupo, sin los efectos del master: sumados dan la mezcla.")
                        } else {
                            tr("Cada pista que suena se exporta en solo, con sus envíos de reverb y delay y su grupo, sin los efectos del master. Un grupo o un retorno comprime o satura (lo que suena junto se comprime junto), así que sumados se parecen a la mezcla pero no la dan exacta.")
                        }
                    })
                        .color(TEXT_DIM)
                        .size(10.5),
                );
            }
            ui.add_space(6.0);
            if ui.button(tr("Exportar…")).clicked() {
                app.start_export();
            }
        });
    if app.export.settings != app.settings.export {
        let mut next = app.settings.clone();
        next.export = app.export.settings;
        app.set_settings(next);
    }
    if !open {
        if let Some(job) = &app.export.job {
            job.cancel();
        }
        app.export.open = false;
    }
}

/// The saved versions to export too, when the project has any.
fn versions_list(app: &mut PulseApp, ui: &mut egui::Ui) {
    let Ok(dir) = app.versions_dir() else { return };
    // Named ones: the ones made on saving are too many to choose from.
    let versions: Vec<_> = crate::versions::list(&dir).into_iter().filter(|v| !v.auto).collect();
    let d = &mut app.export;
    d.versions.retain(|f| versions.iter().any(|v| &v.file == f));
    if versions.is_empty() {
        return;
    }
    ui.add_space(4.0);
    egui::CollapsingHeader::new(fill(tr("Versiones ({} marcadas)"), &[&d.versions.len()])).id_salt("export_versions").show(ui, |ui| {
        ui.label(egui::RichText::new(tr("Las marcadas se exportan también, cada una con su nombre al final del archivo.")).color(TEXT_DIM).size(10.5));
        for v in versions.iter().rev() {
            let mut on = d.versions.contains(&v.file);
            if ui.checkbox(&mut on, &v.name).changed() {
                if on {
                    d.versions.insert(v.file.clone());
                } else {
                    d.versions.remove(&v.file);
                }
            }
        }
        ui.add_enabled(!d.versions.is_empty(), egui::Checkbox::new(&mut d.only_versions, tr("Solo las versiones (no lo de ahora)")));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render_demo(settings: &Settings) -> (Vec<Render>, (f64, f64), f64) {
        let project = Project::demo();
        let mut samples = SampleCache::default();
        let range = beat_range(&project, settings.range).unwrap();
        let renders = plan(&project, &mut samples, settings, Path::new("/tmp/pulse-demo.wav"));
        (renders, range, project.tempo)
    }

    /// Exporting the loop region: a note held from before it sounds from its
    /// first sample (the render started at the region, after every note began).
    #[test]
    fn a_region_has_what_sounds_into_it() {
        use engine::model::{ArrangementClip, Clip, InstrumentKind, MidiClip, Note};
        let mut project = Project::empty();
        let mut track = crate::project::Track::new("Pad", [0, 0, 0], InstrumentKind::SuperSaw(Default::default()));
        let mut clip = MidiClip::new("A", 16.0, [0, 0, 0]);
        clip.notes.push(Note { start: 0.0, length: 16.0, pitch: 57, velocity: 0.8, chance: 1.0 });
        track.arrangement.push(ArrangementClip { start: 0.0, length: 16.0, clip: Clip::Midi(clip) });
        project.tracks = vec![track];
        (project.loop_start, project.loop_end) = (8.0, 12.0);
        let range = beat_range(&project, Range::Loop).unwrap();
        let commands = sync::project_commands(&project, &mut SampleCache::default(), 48_000.0, &HashSet::new());
        let (left, _) = render(commands, range, Song::of(&project), 48_000.0, &AtomicBool::new(false), &|_| {}).unwrap();
        let first = left[..480].iter().fold(0f32, |m, s| m.max(s.abs()));
        assert!(first > 0.05, "the held note from the first 10 ms: {first}");
        // Two seconds of region, its tail aside.
        assert!(left.len() >= 2 * 48_000 && left.len() < 2 * 48_000 + 10 * 48_000);
    }

    /// Effects that sound late (a limiter on the track and on the master,
    /// 1.5 ms each): the export still has the click where it is in the song,
    /// to the sample, and a track without them in time with it (playing it
    /// upside down, it cancels it).
    #[test]
    fn late_effects_dont_move_the_export() {
        use engine::model::{ArrangementClip, AudioClip, Clip, Device, Effect, LimiterParams, WarpMode};
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/test-media");
        std::fs::create_dir_all(&dir).unwrap();
        let click = |sign: f32| {
            let path = dir.join(format!("click-{}-{}.wav", sign, std::process::id()));
            let mut l = vec![0f32; 48_000];
            l[4_800] = 0.2 * sign;
            write(&path, &l, &l, 48_000, BitDepth::Float32, 1.0).unwrap();
            path.to_string_lossy().into_owned()
        };
        let track = |name: &str, sample: String, late: bool| {
            let mut t = crate::project::Track::new_audio(name, [0; 3]);
            let clip = AudioClip { aligned: true, clean: true, hard_start: false, seamless: false, hard_laps: false, fades: Default::default(), name: name.into(), color: [0; 3], sample, length: 2.0, offset: 0.0, warp: WarpMode::Off, original_bpm: 120.0, gain_db: 0.0, transpose: 0.0, envelopes: Vec::new(), warp_markers: Vec::new(), takes: Vec::new(), key: None, muted: false };
            t.arrangement.push(ArrangementClip { start: 0.0, length: 2.0, clip: Clip::Audio(clip) });
            if late {
                t.devices.push(Device::new(Effect::Limiter(LimiterParams { ceiling_db: 0.0, ..Default::default() })));
            }
            t
        };
        let limiter = Device::new(Effect::Limiter(LimiterParams { ceiling_db: 0.0, ..Default::default() }));
        let mut project = Project::empty();
        project.tempo = 120.0;
        project.tracks = vec![track("Tarde", click(1.0), true)];
        project.master.devices.push(limiter);
        let render_it = |project: &Project| {
            let commands = sync::project_commands(project, &mut SampleCache::default(), 48_000.0, &HashSet::new());
            render(commands, (0.0, 4.0), Song::of(project), 48_000.0, &AtomicBool::new(false), &|_| {}).unwrap().0
        };
        let left = render_it(&project);
        let at = left.iter().position(|s| s.abs() > 1e-6);
        assert_eq!(at, Some(4_800), "the click on its sample");
        assert!(left.len() >= 2 * 48_000, "the whole two seconds: {}", left.len());
        project.tracks.push(track("Al revés", click(-1.0), false));
        let loudest = render_it(&project).iter().fold(0f32, |m, s| m.max(s.abs()));
        assert!(loudest < 1e-4, "{loudest}");
    }

    /// A delay with echoes two seconds apart: the export waits for them instead of
    /// stopping at the first half second of silence.
    #[test]
    fn a_long_delays_echoes_are_in_the_tail() {
        use engine::model::{ArrangementClip, Clip, DelayParams, Device, Effect, InstrumentKind, MidiClip, Note};
        let mut project = Project::empty();
        project.tempo = 120.0;
        let mut track = crate::project::Track::new("Synth", [0, 0, 0], InstrumentKind::Synth(Default::default()));
        let mut clip = MidiClip::new("A", 1.0, [0, 0, 0]);
        clip.notes.push(Note { start: 0.0, length: 0.25, pitch: 60, velocity: 1.0, chance: 1.0 });
        track.arrangement.push(ArrangementClip { start: 0.0, length: 1.0, clip: Clip::Midi(clip) });
        // 4 beats at 120: an echo every 2 s.
        track.devices.push(Device::new(Effect::Delay(DelayParams { time_beats: 4.0, feedback: 0.5, mix: 0.5, ping_pong: false, ..Default::default() })));
        project.tracks = vec![track];
        assert!((ring_out(&project) - 2.25).abs() < 1e-9);
        let mut samples = SampleCache::default();
        let commands = sync::project_commands(&project, &mut samples, 48_000.0, &HashSet::new());
        let (left, _) = render(commands, (0.0, 1.0), Song::of(&project), 48_000.0, &AtomicBool::new(false), &|_| {}).unwrap();
        let level = |from: f64, to: f64| left[(from * 48_000.0) as usize..((to * 48_000.0) as usize).min(left.len())].iter().fold(0f32, |m, s| m.max(s.abs()));
        assert!(left.len() > 6 * 48_000, "{} s", left.len() as f64 / 48_000.0);
        assert!(level(1.9, 2.4) > 0.01 && level(3.9, 4.4) > 0.005, "the echoes at 2 and 4 s");
    }

    /// A delay that hardly dies away is still sounding when the tail has to
    /// end: the file fades out. It stopped dead in the middle of an echo.
    #[test]
    fn a_tail_that_does_not_die_away_fades_out() {
        use engine::model::{ArrangementClip, Clip, DelayParams, Device, Effect, InstrumentKind, MidiClip, Note};
        let mut project = Project::empty();
        project.tempo = 120.0;
        let mut track = crate::project::Track::new("Synth", [0, 0, 0], InstrumentKind::Synth(Default::default()));
        let mut clip = MidiClip::new("A", 1.0, [0, 0, 0]);
        clip.notes.push(Note { start: 0.0, length: 0.5, pitch: 60, velocity: 1.0, chance: 1.0 });
        track.arrangement.push(ArrangementClip { start: 0.0, length: 1.0, clip: Clip::Midi(clip) });
        track.devices.push(Device::new(Effect::Delay(DelayParams { time_beats: 0.5, feedback: 0.95, mix: 0.5, ping_pong: false, filter_hz: 20_000.0 })));
        project.tracks = vec![track];
        let mut samples = SampleCache::default();
        let commands = sync::project_commands(&project, &mut samples, 48_000.0, &HashSet::new());
        let (left, right) = render(commands, (0.0, 1.0), Song::of(&project), 48_000.0, &AtomicBool::new(false), &|_| {}).unwrap();
        let level = |from: usize, to: usize| left[from..to].iter().chain(&right[from..to]).fold(0f32, |m, s| m.max(s.abs()));
        let end = left.len();
        // The song and the longest tail, less the faded end too low to keep.
        assert!(end > 24_000 + 9 * 48_000 && end <= 24_000 + 10 * 48_000, "{end}");
        assert!(level(end - 3 * 48_000, end - 2 * 48_000) > 0.01, "still sounding before the fade: {}", level(end - 3 * 48_000, end - 2 * 48_000));
        assert!(level(end - 480, end) < 1e-4, "silent at the end: {}", level(end - 480, end));
        // Going down all the way: no step.
        let (third, last) = (level(end - 96_000, end - 72_000), level(end - 24_000, end));
        assert!(last < third * 0.2, "{third} then {last}");
    }

    /// With tempo automation the song lasts what its tempos make it: 4 beats at
    /// 120 BPM and 4 at 60 are 2 + 4 seconds.
    #[test]
    fn a_song_with_tempo_automation_renders_its_real_length() {
        let mut project = Project::demo();
        let mut lane = engine::model::AutomationLane::new(engine::model::Param::Tempo);
        for (beat, value) in [(0.0, 120.0), (3.99, 120.0), (4.0, 60.0)] {
            lane.points.push(engine::model::AutomationPoint { beat, value, curve: 0.0 });
        }
        project.master.automation.push(lane);
        project.tempo = 120.0;
        let mut samples = SampleCache::default();
        let commands = sync::project_commands(&project, &mut samples, 48_000.0, &HashSet::new());
        let (left, _) = render(commands, (0.0, 8.0), Song::of(&project), 48_000.0, &AtomicBool::new(false), &|_| {}).unwrap();
        let seconds = left.len() as f64 / 48_000.0;
        assert!(seconds >= 5.95, "{seconds}");
    }

    #[test]
    fn the_demo_song_renders_with_its_tail_and_without_problems() {
        let settings = Settings::default();
        let (mut renders, range, tempo) = render_demo(&settings);
        let render = renders.remove(0);
        let cancel = AtomicBool::new(false);
        let (left, right) = super::render(render.commands, range, Song { tempo, ring_out: 0.5, held: 0.0, plugins: false, click: false }, 48_000.0, &cancel, &|_| {}).unwrap();

        let song_frames = (range.1 - range.0) * 60.0 / tempo * 48_000.0;
        assert!(left.len() as f64 >= song_frames, "the whole song is rendered");
        assert!((left.len() as f64) < song_frames + 11.0 * 48_000.0, "the tail is bounded");
        assert!(left.iter().chain(&right).all(|s| s.is_finite()));

        // Every bar of the demo has something playing.
        let bar = (4.0 * 60.0 / tempo * 48_000.0) as usize;
        for (i, chunk) in left.chunks(bar).take(8).enumerate() {
            let rms = (chunk.iter().map(|s| s * s).sum::<f32>() / chunk.len() as f32).sqrt();
            assert!(rms > 0.01, "bar {} is silent (rms {rms})", i + 1);
        }
        let peak = peak(&left, &right);
        assert!(peak > 0.1 && peak < 4.0, "unexpected peak {peak}");
    }

    /// «Claqueta» adds a file with the metronome alone: a click on each beat
    /// of what is exported, the first of each bar higher, as long as the mix
    /// and left out of its normalizing and of the peak reported.
    #[test]
    fn the_click_is_exported_in_a_file_of_its_own() {
        let dir = std::env::temp_dir().join(format!("pulse-click-export-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut project = Project::demo();
        project.meter = engine::meter::Meter::new(engine::meter::TimeSig::new(3, 4));
        let settings = Settings { click: true, range: Range::Loop, bits: BitDepth::Float32, normalize: Some(-1.0), ..Default::default() };
        let plain = Settings { click: false, ..settings };
        let mut samples = SampleCache::default();
        let (start, end) = beat_range(&project, settings.range).unwrap();
        assert_eq!(plan(&project, &mut samples, &plain, &dir.join("sola.wav")).len(), 1);
        let renders = plan(&project, &mut samples, &settings, &dir.join("demo.wav"));
        let names: Vec<String> = renders.iter().map(|r| r.path.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["demo.wav", "demo - claqueta.wav"]);
        let report = run(renders, settings, &AtomicU32::new(0), &AtomicBool::new(false)).unwrap();
        let alone = run(plan(&project, &mut samples, &plain, &dir.join("sola.wav")), plain, &AtomicU32::new(0), &AtomicBool::new(false)).unwrap();
        assert_eq!(report.files.len(), 2);
        let (mix, _) = read_float(&report.files[0]).unwrap();
        let (click, right) = read_float(&report.files[1]).unwrap();
        let (mix_alone, _) = read_float(&alone.files[0]).unwrap();
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(click, right);
        assert_eq!(click.len(), mix.len(), "as long as the mix, tail and all");
        assert_eq!(mix, mix_alone, "the mix has no click in it");
        assert_eq!(report.peak_db, alone.peak_db, "the peak reported is the song's");
        let loudest = click.iter().fold(0f32, |m, s| m.max(s.abs()));
        assert!((0.3..0.36).contains(&loudest), "the click as it sounds, not normalized: {loudest}");

        let beat = 60.0 / project.tempo * 48_000.0;
        let ms = 48usize;
        for k in 0..(end - start) as usize {
            let at = (k as f64 * beat).round() as usize;
            let rms = |from: usize, to: usize| (click[from..to].iter().map(|s| s * s).sum::<f32>() / (to - from) as f32).sqrt();
            assert!(rms(at, at + 10 * ms) > 0.05, "a click on beat {k}");
            if k > 0 {
                assert!(rms(at - 10 * ms, at - ms) < 1e-3, "and silence before it");
            }
            // 1600 Hz on a bar's first beat, 1000 Hz on the others.
            let crossings = click[at..at + 5 * ms].windows(2).filter(|w| (w[0] >= 0.0) != (w[1] >= 0.0)).count();
            let downbeat = project.meter.bar_at(start + k as f64).1 < 1e-9;
            assert_eq!(crossings >= 13, downbeat, "beat {k}: {crossings} crossings");
        }
    }

    /// The click follows the tempo the Master's automation sets, not the
    /// project's own: at 60 BPM, a click a second.
    #[test]
    fn the_exported_click_follows_the_tempo_automation() {
        let mut project = Project::empty();
        project.tempo = 120.0;
        project.master.automation = vec![engine::model::AutomationLane { param: engine::model::Param::Tempo, points: [(0.0, 60.0), (64.0, 60.0)].iter().map(|&(beat, value)| engine::model::AutomationPoint { beat, value, curve: 0.0 }).collect() }];
        (project.loop_enabled, project.loop_start, project.loop_end) = (true, 0.0, 8.0);
        let settings = Settings { click: true, range: Range::Loop, ..Default::default() };
        let click = plan(&project, &mut SampleCache::default(), &settings, Path::new("/tmp/tempo.wav")).pop().unwrap();
        assert!(click.song.click);
        let (left, _) = render(click.commands, click.range, click.song, 48_000.0, &AtomicBool::new(false), &|_| {}).unwrap();
        assert!(left.len() >= 8 * 48_000, "{}", left.len());
        let rms = |from: usize| (left[from..from + 480].iter().map(|s| s * s).sum::<f32>() / 480.0).sqrt();
        for second in 0..8 {
            assert!(rms(second * 48_000) > 0.05, "a click at second {second}");
            assert!(rms(second * 48_000 + 24_000) < 1e-3, "and none half a second later");
        }
    }

    /// Each stem ends with its own tail; written, they all last as long as the longest.
    #[test]
    fn stems_are_written_all_the_same_length() {
        let dir = std::env::temp_dir().join(format!("pulse-stem-export-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let settings = Settings { stems: true, range: Range::Loop, bits: BitDepth::Int16, ..Default::default() };
        let project = Project::demo();
        let mut samples = SampleCache::default();
        let range = beat_range(&project, settings.range).unwrap();
        let renders = plan(&project, &mut samples, &settings, &dir.join("demo.wav"));
        let report = run(renders, settings, &AtomicU32::new(0), &AtomicBool::new(false)).unwrap();
        let lengths: Vec<u32> = report.files.iter().map(|f| hound::WavReader::open(f).unwrap().duration()).collect();
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(lengths.len(), 4);
        assert!(lengths.iter().all(|&n| n == lengths[0]), "{lengths:?}");
        assert!(lengths[0] as f64 >= (range.1 - range.0) * 60.0 / project.tempo * 48_000.0);
    }

    #[test]
    fn stems_solo_each_track() {
        let settings = Settings { stems: true, range: Range::Loop, ..Default::default() };
        let (renders, _, tempo) = render_demo(&settings);
        assert_eq!(renders.len(), 4);
        assert!(renders[0].path.to_string_lossy().ends_with("pulse-demo - 1 Drums.wav"));
        // The bass only plays from bar 5: its stem is silent over the first four bars.
        let bass = renders.into_iter().nth(1).unwrap();
        let cancel = AtomicBool::new(false);
        let (left, _) = super::render(bass.commands, (0.0, 16.0), Song { tempo, ring_out: 0.5, held: 0.0, plugins: false, click: false }, 48_000.0, &cancel, &|_| {}).unwrap();
        let first_bars = (16.0 * 60.0 / tempo * 48_000.0) as usize;
        assert!(left[..first_bars].iter().all(|s| s.abs() < 1e-3), "only the bass should be in its stem");
    }

    /// The demo with a group around keys and lead (compressed), a ducker on the
    /// bass listening to the drums, and a compressor on the master listening to
    /// the bass: everything that makes one track's stem depend on another.
    fn tangled_demo() -> Project {
        use engine::model::{CompressorParams, Device, DuckerParams, Effect};
        let mut project = Project::demo();
        let mut group = crate::project::Track::new_group("Grupo", [0, 0, 0]);
        group.devices.push(Device::new(Effect::Compressor(CompressorParams { threshold_db: -24.0, ratio: 6.0, ..Default::default() })));
        project.tracks.insert(2, group);
        project.tracks[3].depth = 1;
        project.tracks[4].depth = 1;
        project.assign_ids();
        let drums = project.tracks[0].id;
        project.tracks[1].devices.push(Device::new(Effect::Ducker(DuckerParams { depth: 0.9, sidechain: Some(drums), ..Default::default() })));
        let bass = project.tracks[1].id;
        project.master.devices.push(Device::new(Effect::Compressor(CompressorParams { threshold_db: -30.0, ratio: 4.0, sidechain: Some(bass), ..Default::default() })));
        project
    }

    /// What each stem keeps of the project: itself, its groups and what is
    /// listened to; the rest is left empty.
    #[test]
    fn a_stem_keeps_only_what_it_can_hear() {
        let project = tangled_demo();
        let kept = |t: usize| -> Vec<usize> {
            let only = only(&project, t);
            (0..only.tracks.len()).filter(|&i| only.tracks[i] == project.tracks[i]).collect()
        };
        // The master listens to the bass, the bass to the drums: in every stem.
        assert_eq!(kept(0), [0, 1]);
        assert_eq!(kept(1), [0, 1]);
        assert_eq!(kept(3), [0, 1, 2, 3], "chords: its group too");
        assert_eq!(kept(4), [0, 1, 2, 4], "lead: not the chords beside it");
        // The emptied ones stay where they were, with their ids and groups.
        let only = only(&project, 0);
        assert!(only.tracks[2].is_group() && only.tracks[2].devices.is_empty());
        assert_eq!((only.tracks[3].depth, only.tracks[3].id), (1, project.tracks[3].id));
        assert!(only.tracks[3].arrangement.is_empty() && only.tracks[3].clips.iter().all(|c| c.is_none()));
    }

    /// Rendered with only what it hears, each stem is the same, sample for
    /// sample, as rendered with the whole project.
    #[test]
    fn stems_sound_the_same_with_only_what_they_hear() {
        let project = tangled_demo();
        let range = (8.0, 24.0);
        let song = Song::of(&project);
        let mut samples = SampleCache::default();
        let settings = Settings { stems: true, ..Default::default() };
        let renders = plan(&project, &mut samples, &settings, Path::new("/tmp/pulse-iguales.wav"));
        assert_eq!(renders.iter().map(|r| r.track.unwrap()).collect::<Vec<_>>(), [0, 1, 3, 4]);
        for render in renders {
            let t = render.track.unwrap();
            let mut whole = sync::project_commands(&project, &mut samples, 48_000.0, &HashSet::new());
            whole.extend((0..MAX_TRACKS).map(|other| Command::SetSolo { track: other, solo: other == t }));
            let cancel = AtomicBool::new(false);
            let (l1, r1) = super::render(whole, range, song, 48_000.0, &cancel, &|_| {}).unwrap();
            let (l2, r2) = super::render(render.commands, range, song, 48_000.0, &cancel, &|_| {}).unwrap();
            assert!(peak(&l1, &r1) > 0.01, "track {t} sounds");
            assert_eq!(l1.len(), l2.len(), "track {t}");
            let difference = l1.iter().zip(&l2).chain(r1.iter().zip(&r2)).fold(0f32, |m, (a, b)| m.max((a - b).abs()));
            assert!(difference == 0.0, "track {t}: differs by {difference}");
        }
    }

    /// A render shared among the engine's threads is the one made on one,
    /// sample by sample (groups, sidechains and a master that listens).
    #[test]
    fn a_render_on_several_threads_is_the_same() {
        let project = tangled_demo();
        let range = beat_range(&project, Range::Loop).unwrap();
        let on = |threads: usize| {
            let commands = sync::project_commands(&project, &mut SampleCache::default(), 48_000.0, &HashSet::new());
            render_on(threads, commands, range, Song::of(&project), 48_000.0, &AtomicBool::new(false), &|_| {}, &mut Vec::new()).unwrap()
        };
        let (left, right) = on(1);
        assert!(peak(&left, &right) > 0.01, "it sounds");
        for threads in [2, 4] {
            let (l, r) = on(threads);
            let same = |a: &[f32], b: &[f32]| a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.to_bits() == y.to_bits());
            assert!(same(&left, &l) && same(&right, &r), "{threads} threads sound otherwise");
        }
    }

    /// How long the example song takes to render, as it is and with its
    /// tracks four times over, on one thread and on those an export uses.
    #[test]
    #[ignore = "benchmark: run with --ignored --nocapture bench_render_threads"]
    fn bench_render_threads() {
        let song = crate::example::song().unwrap();
        let mut big = song.clone();
        for _ in 0..3 {
            big.tracks.extend(song.tracks.iter().cloned());
        }
        big.assign_ids();
        for (name, project) in [("la canción de ejemplo", &song), ("cuatro veces sus pistas", &big)] {
            let range = beat_range(project, Range::Song).unwrap();
            let mut alone = (0.0, Vec::new());
            let commands = || sync::project_commands(project, &mut SampleCache::default(), 48_000.0, &HashSet::new());
            let chosen = threads_for(&commands(), false, engine_threads(1));
            println!("{name}: una exportación usa {chosen} hilos");
            for threads in [1, 2, 3, engine_threads(1)] {
                let commands = commands();
                let start = std::time::Instant::now();
                let (left, _) = render_on(threads, commands, range, Song::of(project), 48_000.0, &AtomicBool::new(false), &|_| {}, &mut Vec::new()).unwrap();
                let took = start.elapsed().as_secs_f64();
                if threads == 1 {
                    alone = (took, left.clone());
                }
                let same = left.iter().zip(&alone.1).all(|(a, b)| a.to_bits() == b.to_bits());
                println!("{name} ({} pistas, {:.0} s): {threads} hilos {took:.2} s · ×{:.2} · {}", project.tracks.len(), left.len() as f64 / 48_000.0, alone.0 / took, if same { "igual" } else { "DISTINTO" });
                assert!(same);
            }
        }
    }

    /// The mix gets a thread for every four tracks that play, up to its
    /// most; a stem, one.
    #[test]
    fn a_render_gets_threads_for_the_tracks_that_play() {
        let project = tangled_demo();
        let commands = sync::project_commands(&project, &mut SampleCache::default(), 48_000.0, &HashSet::new());
        let playing = project.tracks.iter().filter(|t| !t.arrangement.is_empty()).count();
        assert!(playing >= 2, "the demo plays");
        assert_eq!(threads_for(&commands, false, 16), ((playing + 2) / 4).max(1));
        assert_eq!(threads_for(&commands, false, 1), 1);
        assert_eq!(threads_for(&commands, true, 16), 1);
        assert_eq!(threads_for(&[], false, 16), 1);
        let many: Vec<Command> = (0..40).map(|track| Command::SetArrangement { track, clips: Box::new(vec![engine::PlacedClip::new(0.0, 4.0, engine::PlayClip::Midi(engine::model::MidiClip::new("c", 4.0, [0, 0, 0])))]) }).collect();
        assert_eq!(threads_for(&many, false, 5), 5);
        assert_eq!(threads_for(&many[..9], false, 5), 2);
    }

    /// One render gets what a song playing gets at most; many at once share
    /// the cores and never ask for more threads than there are.
    #[test]
    fn renders_at_once_share_the_cores() {
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        assert_eq!(engine_threads(1), engine::default_threads().min((cores - cores / 4).max(1)));
        assert_eq!(engine_threads(cores), 1);
        assert_eq!(engine_threads(1000), 1);
        for at_once in 1..=cores {
            let each = engine_threads(at_once);
            assert!(each >= 1 && (each == 1 || each * at_once <= cores), "{at_once} renders on {each} threads each with {cores} cores");
        }
    }

    /// Stems render on several threads and come out in order, all of them.
    #[test]
    fn stems_render_side_by_side() {
        let dir = std::env::temp_dir().join(format!("pulse-stems-hilos-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let project = tangled_demo();
        let settings = Settings { stems: true, range: Range::Loop, ..Default::default() };
        let renders = plan(&project, &mut SampleCache::default(), &settings, &dir.join("demo.wav"));
        assert!(threads(&renders) > 1 || std::thread::available_parallelism().map_or(1, |n| n.get()) == 1);
        let progress = AtomicU32::new(0);
        let report = run(renders, settings, &progress, &AtomicBool::new(false)).unwrap();
        let names: Vec<String> = report.files.iter().map(|f| f.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["demo - 1 Drums.wav", "demo - 2 Bass.wav", "demo - 4 Chords.wav", "demo - 5 Lead.wav"]);
        assert_eq!(f32::from_bits(progress.load(Ordering::Relaxed)), 1.0);
        // Cancelled, it says so and stops all of them.
        let renders = plan(&project, &mut SampleCache::default(), &settings, &dir.join("otra.wav"));
        let error = run(renders, settings, &AtomicU32::new(0), &AtomicBool::new(true)).unwrap_err();
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(error, "Exportación cancelada");
    }

    /// What holds plugins, let go of on a render's thread, is dropped on the
    /// UI thread (VST3 plugins must end where they were made); without
    /// plugins, right away.
    #[test]
    fn plugins_end_on_the_ui_thread() {
        struct Tracker(std::sync::Arc<std::sync::Mutex<Option<std::thread::ThreadId>>>);
        impl Drop for Tracker {
            fn drop(&mut self) {
                *self.0.lock().unwrap() = Some(std::thread::current().id());
            }
        }
        let (with, without) = (std::sync::Arc::new(std::sync::Mutex::new(None)), std::sync::Arc::new(std::sync::Mutex::new(None)));
        let (a, b) = (with.clone(), without.clone());
        let worker = std::thread::spawn(move || {
            drop(OnUi::new(Tracker(a), true));
            drop(OnUi::new(Tracker(b), false));
            std::thread::current().id()
        })
        .join()
        .unwrap();
        assert_eq!(*without.lock().unwrap(), Some(worker), "no plugins: dropped there");
        crate::test_audio::wait_for("los plugins que acaban en la interfaz", 60, || {
            drop_later();
            with.lock().unwrap().is_some()
        });
        assert_ne!(*with.lock().unwrap(), Some(worker), "with plugins: not on the render's thread");
    }

    fn marked(project: &mut Project, marks: &[(f64, &str)]) {
        project.markers = marks.iter().map(|&(beat, name)| crate::project::SongMarker { beat, name: name.into() }).collect();
    }

    /// A pad note held from the song's start past a marker far later: the
    /// section from that marker starts with it sounding, as the song does.
    #[test]
    fn a_section_starts_with_notes_held_from_long_before() {
        use engine::model::{ArrangementClip, Clip, MidiClip, Note};
        let mut p = Project::empty();
        let mut pad = crate::project::Track::new("Pad", [0; 3], InstrumentKind::SuperSaw(Default::default()));
        let notes = vec![Note { start: 0.0, length: 48.0, pitch: 57, velocity: 0.8, chance: 1.0 }];
        pad.arrangement = vec![ArrangementClip { start: 0.0, length: 48.0, clip: Clip::Midi(MidiClip { notes, ..MidiClip::new("pad", 48.0, [0; 3]) }) }];
        p.tracks = vec![pad];
        marked(&mut p, &[(0.0, "A"), (32.0, "B")]);
        let render_range = |range| {
            let commands = sync::project_commands(&p, &mut SampleCache::default(), 48_000.0, &HashSet::new());
            render(commands, range, Song::of(&p), 48_000.0, &AtomicBool::new(false), &|_| {}).unwrap()
        };
        let whole = render_range((0.0, 48.0));
        let section = render_range(sections(&p)[1].1);
        let at = (32.0 * 60.0 / p.tempo * 48_000.0) as usize;
        let loudest = |x: &[f32]| x[..48_000].iter().fold(0f32, |m, s| m.max(s.abs()));
        assert!(loudest(&section.0) > 0.5 * loudest(&whole.0[at..]), "{} vs {}", loudest(&section.0), loudest(&whole.0[at..]));
    }

    /// With the tempo automated away from the project's, each section's file
    /// starts on its marker and ends on the next.
    #[test]
    fn sections_land_on_their_markers_with_tempo_automation() {
        let mut p = Project::demo();
        p.tempo = 120.0;
        p.master.automation = vec![engine::model::AutomationLane { param: engine::model::Param::Tempo, points: [(0.0, 173.0), (64.0, 173.0)].iter().map(|&(beat, value)| engine::model::AutomationPoint { beat, value, curve: 0.0 }).collect() }];
        marked(&mut p, &[(0.0, "A"), (8.0, "B"), (12.0, "C")]);
        assert_eq!(sections(&p).len(), 3);
        for (name, range) in sections(&p) {
            let commands = sync::project_commands(&p, &mut SampleCache::default(), 48_000.0, &HashSet::new());
            let mut map = Vec::new();
            render_mapped(commands, range, Song::of(&p), 48_000.0, &AtomicBool::new(false), &|_| {}, &mut map).unwrap();
            let (first, last) = (map.first().unwrap().0, map.last().unwrap().0);
            // Within a sample at 173 BPM.
            let sample = 173.0 / 60.0 / 48_000.0;
            assert!((first - range.0).abs() <= sample && (last - range.1).abs() <= sample, "{name}: {first}..{last} for {range:?}");
        }
    }

    /// The song's parts, from marker to marker, the last to the end; what is
    /// before the first is «Inicio», and markers past the end are left out.
    #[test]
    fn sections_go_from_marker_to_marker() {
        let mut project = Project::demo();
        let (_, end) = beat_range(&project, Range::Song).unwrap();
        assert!(sections(&project).is_empty(), "no markers, no sections");
        marked(&mut project, &[(16.0, "Drop"), (4.0, "Intro"), (end + 8.0, "Después"), (16.0, "")]);
        let parts = sections(&project);
        assert_eq!(parts, [("Inicio".to_string(), (0.0, 4.0)), ("Intro".to_string(), (4.0, 16.0)), ("Sección 3".to_string(), (16.0, end))]);
    }

    /// Exported by sections, each is a file of its own, as long as its part
    /// (plus its tail); its stems are as long as each other, not as the others'.
    #[test]
    fn each_section_is_a_file() {
        let dir = std::env::temp_dir().join(format!("pulse-secciones-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut project = Project::demo();
        marked(&mut project, &[(0.0, "Intro"), (16.0, "Drop")]);
        let (_, end) = beat_range(&project, Range::Song).unwrap();
        let seconds = |beats: f64| beats * 60.0 / project.tempo;
        let settings = Settings { range: Range::Sections, bits: BitDepth::Int16, ..Default::default() };
        let report = run(plan(&project, &mut SampleCache::default(), &settings, &dir.join("Tema.wav")), settings, &AtomicU32::new(0), &AtomicBool::new(false)).unwrap();
        let names: Vec<String> = report.files.iter().map(|f| f.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["Tema - 1 Intro.wav", "Tema - 2 Drop.wav"]);
        let length = |f: &Path| hound::WavReader::open(f).unwrap().duration() as f64 / 48_000.0;
        let (intro, drop) = (length(&report.files[0]), length(&report.files[1]));
        assert!(intro >= seconds(16.0) && intro < seconds(16.0) + 10.0, "{intro}");
        assert!(drop >= seconds(end - 16.0) && drop < seconds(end - 16.0) + 10.0, "{drop}");
        // Stems by section: «Tema - 1 Intro - 1 Drums.wav»…, the same length within a section.
        let settings = Settings { stems: true, ..settings };
        let report = run(plan(&project, &mut SampleCache::default(), &settings, &dir.join("Tema.wav")), settings, &AtomicU32::new(0), &AtomicBool::new(false)).unwrap();
        let files: Vec<(String, f64)> = report.files.iter().map(|f| (f.file_name().unwrap().to_string_lossy().into_owned(), length(f))).collect();
        std::fs::remove_dir_all(&dir).ok();
        // The intro has no bass or lead: their stems are left out (see `sections_leave_out_silent_stems`).
        assert_eq!(files.len(), 6, "{files:?}");
        assert_eq!(files[0].0, "Tema - 1 Intro - 1 Drums.wav");
        assert_eq!(files[2].0, "Tema - 2 Drop - 1 Drums.wav");
        assert!(files[..2].iter().all(|f| f.1 == files[0].1) && files[2..].iter().all(|f| f.1 == files[2].1), "{files:?}");
    }

    /// Normalized by sections, the parts keep their levels against each other:
    /// one gain for all, that takes the loudest to the target (each was
    /// normalized alone, the quiet intro as loud as the drop).
    #[test]
    fn normalized_sections_keep_their_relative_levels() {
        let dir = std::env::temp_dir().join(format!("pulse-secciones-nivel-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut project = Project::demo();
        // Only the drums in the intro, and quieter there.
        marked(&mut project, &[(0.0, "Intro"), (16.0, "Drop")]);
        let peaks = |settings: Settings, name: &str| -> Vec<f32> {
            let report = run(plan(&project, &mut SampleCache::default(), &settings, &dir.join(name)), settings, &AtomicU32::new(0), &AtomicBool::new(false)).unwrap();
            assert_eq!(report.files.len(), 2);
            report.files.iter().map(|f| { let s = engine::Sample::load(f).unwrap(); peak(&s.left, &s.right) }).collect()
        };
        let plain = peaks(Settings { range: Range::Sections, bits: BitDepth::Float32, ..Default::default() }, "a.wav");
        assert!((db(plain[0]) - db(plain[1])).abs() > 1.0, "a test of two parts as loud as each other: {plain:?}");
        for bits in [BitDepth::Float32, BitDepth::Int16] {
            let made = peaks(Settings { range: Range::Sections, bits, normalize: Some(-1.0), ..Default::default() }, "b.wav");
            let loudest = made[0].max(made[1]);
            assert!((db(loudest) + 1.0).abs() < 0.05, "{bits:?}: the loudest at {} dBFS", db(loudest));
            let (before, after) = (db(plain[0]) - db(plain[1]), db(made[0]) - db(made[1]));
            assert!((before - after).abs() < 0.05, "{bits:?}: {before} dB apart before, {after} after");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// By sections, a track that doesn't play in a part has no stem of it (in
    /// the 2026-10b audit, 5 of 35 files were silence); the report says how many.
    #[test]
    fn sections_leave_out_silent_stems() {
        let dir = std::env::temp_dir().join(format!("pulse-secciones-mudas-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let project = {
            let mut p = Project::demo();
            marked(&mut p, &[(0.0, "Intro"), (16.0, "Drop")]);
            p
        };
        // The demo's bass and lead come in with the drop.
        let bass = project.tracks.iter().position(|t| t.name == "Bass").unwrap();
        assert!(project.tracks[bass].arrangement.iter().all(|c| c.start >= 16.0));
        let settings = Settings { range: Range::Sections, stems: true, bits: BitDepth::Int16, ..Default::default() };
        let report = run(plan(&project, &mut SampleCache::default(), &settings, &dir.join("Tema.wav")), settings, &AtomicU32::new(0), &AtomicBool::new(false)).unwrap();
        let names: Vec<String> = report.files.iter().map(|f| f.file_name().unwrap().to_string_lossy().into_owned()).collect();
        let written: Vec<String> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        std::fs::remove_dir_all(&dir).ok();
        let stem = |section: &str, track: &str| names.iter().any(|n| n.contains(section) && n.ends_with(&format!(" {track}.wav")));
        assert!(!stem("1 Intro", "Bass") && !stem("1 Intro", "Lead") && stem("2 Drop", "Bass") && stem("2 Drop", "Lead"), "{names:?}");
        assert!(stem("1 Intro", "Drums") && stem("1 Intro", "Chords"), "{names:?}");
        assert_eq!(report.silent, 2);
        assert!(report.summary().contains("2 stem(s) en silencio"), "{}", report.summary());
        assert_eq!(written.len(), names.len(), "no file left of it: {written:?}");
        // Exporting the whole song, every stem is there.
        let settings = Settings { range: Range::Song, ..settings };
        let renders = plan(&project, &mut SampleCache::default(), &settings, &dir.join("Tema.wav"));
        assert!(renders.iter().any(|r| r.track == Some(bass)));
    }

    /// Versions chosen in the dialog are exported too, each as it was (its own
    /// tempo) and named after itself; or only them.
    #[test]
    fn chosen_versions_are_exported_too() {
        let root = std::env::temp_dir().join(format!("pulse-versiones-export-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let file = root.join("Tema").join("Tema.pulse");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let mut app = PulseApp::headless(Project::demo());
        app.file = Some(file);
        app.project.tempo = 100.0;
        app.save_version("Lenta", "");
        app.project.tempo = 140.0;
        let dir = app.versions_dir().unwrap();
        let lenta = crate::versions::list(&dir)[0].file.clone();
        app.export.settings = Settings { bits: BitDepth::Int16, ..Default::default() };
        app.export.versions.insert(lenta);
        let out = root.join("Exportado.wav");
        let renders = app.export_renders(&out).unwrap();
        let report = run(renders, app.export.settings, &AtomicU32::new(0), &AtomicBool::new(false)).unwrap();
        let names: Vec<String> = report.files.iter().map(|f| f.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["Exportado.wav", "Exportado - Lenta.wav"]);
        let length = |f: &Path| hound::WavReader::open(f).unwrap().duration() as f64;
        let (now, slow) = (length(&report.files[0]), length(&report.files[1]));
        // The same song at 100 instead of 140 BPM (the tails aside).
        assert!((slow / now - 1.4).abs() < 0.1, "{slow} / {now}");
        app.export.only_versions = true;
        assert_eq!(app.export_renders(&out).unwrap().len(), 1);
        // Sections with no markers: said, nothing done.
        app.export.only_versions = false;
        app.export.settings.range = Range::Sections;
        assert!(app.export_renders(&out).err().unwrap().contains("marcadores"));
        std::fs::remove_dir_all(&root).ok();
    }

    /// The demo's loop rendered as the mix, and its stems summed.
    fn mix_and_stem_sum(p: &Project) -> ((Vec<f32>, Vec<f32>), (Vec<f32>, Vec<f32>), usize) {
        let range = beat_range(p, Range::Loop).unwrap();
        let commands = sync::project_commands(p, &mut SampleCache::default(), 48_000.0, &HashSet::new());
        let mix = render(commands, range, Song::of(p), 48_000.0, &AtomicBool::new(false), &|_| {}).unwrap();
        let settings = Settings { stems: true, stems_master: false, range: Range::Loop, ..Default::default() };
        let stems = plan(p, &mut SampleCache::default(), &settings, Path::new("/tmp/suma.wav"));
        let count = stems.len();
        let mut sum = (vec![0f32; mix.0.len()], vec![0f32; mix.0.len()]);
        for s in stems {
            let (l, r) = render(s.commands, s.range, s.song, 48_000.0, &AtomicBool::new(false), &|_| {}).unwrap();
            for i in 0..sum.0.len().min(l.len()) {
                sum.0[i] += l[i];
                sum.1[i] += r[i];
            }
        }
        (mix, sum, count)
    }

    fn residual_db(a: &(Vec<f32>, Vec<f32>), b: &(Vec<f32>, Vec<f32>)) -> f64 {
        let (mut sig, mut diff) = (0f64, 0f64);
        for (x, y) in a.0.iter().zip(&b.0).chain(a.1.iter().zip(&b.1)) {
            sig += (*x as f64).powi(2);
            diff += ((x - y) as f64).powi(2);
        }
        10.0 * (diff / sig.max(1e-30)).max(1e-30).log10()
    }

    /// With a track soloed, the mix is that track: its stems are only what
    /// the solo lets through, and they add up to it.
    #[test]
    fn stems_follow_the_solo() {
        let mut p = Project::demo();
        p.master.devices.clear();
        p.tracks[0].solo = true;
        let (mix, sum, count) = mix_and_stem_sum(&p);
        assert_eq!(count, 1);
        assert!(residual_db(&mix, &sum) < -60.0, "{:.1}", residual_db(&mix, &sum));
    }

    /// A compressed group: the dialog doesn't promise the stems add up.
    #[test]
    fn stems_add_up_unless_a_bus_compresses() {
        let mut p = Project::demo();
        assert!(stems_add_up(&p));
        let mut group = crate::project::Track::new_group("Grupo", [0; 3]);
        group.devices.push(engine::model::Device::new(engine::model::Effect::Compressor(Default::default())));
        p.tracks.insert(0, group);
        assert!(!stems_add_up(&p));
        p.tracks[0].devices[0].enabled = false;
        p.returns[0].devices.push(engine::model::Device::new(engine::model::Effect::Saturator(Default::default())));
        assert!(!stems_add_up(&p));
    }

    /// Each file has its own dither (two stems' noise doesn't add up in step),
    /// a FLAC and a WAV of one name the same; normalized to 0 dBFS at 16 bits,
    /// nothing is clipped.
    #[test]
    fn dither_is_each_files_own_and_leaves_room() {
        let dir = std::env::temp_dir().join(format!("pulse-dither-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let silence = vec![0f32; 4_800];
        let read = |p: &Path| hound::WavReader::open(p).unwrap().into_samples::<i32>().map(|s| s.unwrap()).collect::<Vec<_>>();
        write(&dir.join("a.wav"), &silence, &silence, 48_000, BitDepth::Int16, 1.0).unwrap();
        write(&dir.join("b.wav"), &silence, &silence, 48_000, BitDepth::Int16, 1.0).unwrap();
        assert_ne!(read(&dir.join("a.wav")), read(&dir.join("b.wav")));
        write(&dir.join(".b.wav.tmp.wav"), &silence, &silence, 48_000, BitDepth::Int16, 1.0).unwrap();
        assert_eq!(read(&dir.join("b.wav")), read(&dir.join(".b.wav.tmp.wav")), "the same as its final name");

        let p = Project::demo();
        for format in [Format::Wav, Format::Flac] {
            let settings = Settings { range: Range::Loop, format, bits: BitDepth::Int16, normalize: Some(0.0), ..Default::default() };
            let renders = plan(&p, &mut SampleCache::default(), &settings, &dir.join(format!("Tema.{}", format.extension())));
            let report = run(renders, settings, &AtomicU32::new(0), &AtomicBool::new(false)).unwrap();
            assert_eq!(report.clipped, 0, "{format:?}");
        }
        let flac = engine::Sample::load(&dir.join("Tema.flac")).unwrap();
        let wav = engine::Sample::load(&dir.join("Tema.wav")).unwrap();
        assert_eq!(flac.left, wav.left);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The MP3 lines up with the WAV, sample for sample, and is as long: its
    /// LAME tag says how much the encoder added at each end (gapless).
    #[test]
    fn mp3_starts_and_ends_with_the_wav() {
        let dir = std::env::temp_dir().join(format!("pulse-mp3-gapless-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = Project::demo();
        for rate in [48_000u32, 44_100] {
            let export_as = |format: Format| {
                let settings = Settings { range: Range::Loop, format, sample_rate: rate, bits: BitDepth::Float32, ..Default::default() };
                let renders = plan(&p, &mut SampleCache::default(), &settings, &dir.join(format!("t{rate}.{}", format.extension())));
                let report = run(renders, settings, &AtomicU32::new(0), &AtomicBool::new(false)).unwrap();
                engine::Sample::load(&report.files[0]).unwrap()
            };
            let (wav, mp3) = (export_as(Format::Wav), export_as(Format::Mp3));
            assert_eq!(mp3.frames(), wav.frames(), "{rate} Hz: as long");
            let from = wav.frames() / 3;
            let lag = (-2000i64..2000)
                .max_by(|&a, &b| {
                    let score = |lag: i64| (from..from + 8192).map(|i| wav.left[i] as f64 * mp3.left[(i as i64 + lag) as usize] as f64).sum::<f64>();
                    score(a).total_cmp(&score(b))
                })
                .unwrap();
            assert_eq!(lag, 0, "{rate} Hz: the MP3 starts with the WAV");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Two versions with one name write two files, not one over the other.
    #[test]
    fn versions_with_the_same_name_get_files_of_their_own() {
        let root = std::env::temp_dir().join(format!("pulse-versiones-mismo-nombre-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let file = root.join("Tema").join("Tema.pulse");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let mut app = PulseApp::headless(Project::demo());
        app.file = Some(file);
        app.export.settings = Settings { range: Range::Loop, bits: BitDepth::Int16, ..Default::default() };
        for tempo in [100.0, 140.0] {
            app.project.tempo = tempo;
            app.save_version("Mezcla", "");
        }
        let dir = app.versions_dir().unwrap();
        app.export.versions = crate::versions::list(&dir).into_iter().map(|v| v.file).collect();
        app.export.only_versions = true;
        let renders = app.export_renders(&root.join("Exportado.wav")).unwrap();
        let report = run(renders, app.export.settings, &AtomicU32::new(0), &AtomicBool::new(false)).unwrap();
        let names: Vec<String> = report.files.iter().map(|f| f.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["Exportado - Mezcla.wav", "Exportado - Mezcla 2.wav"]);
        let length = |f: &Path| hound::WavReader::open(f).unwrap().duration();
        assert_ne!(length(&report.files[0]), length(&report.files[1]), "each its own tempo");
        std::fs::remove_dir_all(&root).ok();
    }

    /// Files appear whole or not at all: a cancelled export leaves nothing (no
    /// half file, no temporary), and a finished one only its files.
    #[test]
    fn a_cancelled_export_leaves_nothing_behind() {
        for format in [Format::Wav, Format::Flac] {
            let dir = std::env::temp_dir().join(format!("pulse-export-cancel-{}-{format:?}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            // The whole song: long enough to be cancelled half way.
            let settings = Settings { stems: true, range: Range::Song, format, ..Default::default() };
            let project = Project::demo();
            let renders = plan(&project, &mut SampleCache::default(), &settings, &dir.join("demo.wav"));
            let (cancel, over) = (AtomicBool::new(false), AtomicBool::new(false));
            // Cancelled once the first stems are written (and no longer
            // waited for once the export is over, files or not).
            let watcher = std::thread::scope(|scope| {
                scope.spawn(|| {
                    crate::test_audio::wait_for("los primeros stems", 300, || std::fs::read_dir(&dir).map_or(0, |d| d.count()) > 0 || over.load(Ordering::Relaxed));
                    cancel.store(true, Ordering::Relaxed);
                });
                let result = run(renders, settings, &AtomicU32::new(0), &cancel);
                over.store(true, Ordering::Relaxed);
                result
            });
            assert!(watcher.is_err());
            let left: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name()).collect();
            assert!(left.is_empty(), "{format:?}: {left:?}");

            let renders = plan(&project, &mut SampleCache::default(), &settings, &dir.join("demo.wav"));
            let report = run(renders, settings, &AtomicU32::new(0), &AtomicBool::new(false)).unwrap();
            let mut left: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).collect();
            left.sort();
            let mut files = report.files.clone();
            files.sort();
            assert_eq!(left, files, "{format:?}: only the files");
            std::fs::remove_dir_all(&dir).ok();
        }
    }

    /// An export that fails (or is cancelled) while its files are encoded,
    /// some of them already done: none is left, and the files of an earlier
    /// export are as they were.
    #[test]
    fn an_export_stopped_while_encoding_leaves_nothing_behind() {
        for format in [Format::Flac, Format::Mp3] {
            let dir = std::env::temp_dir().join(format!("pulse-export-encode-{}-{format:?}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let settings = Settings { format, ..Default::default() };
            let names = ["a", "b", "c", "d"];
            let temporaries: Vec<PathBuf> = names.iter().map(|n| temporary(&dir.join(format!("{n}.{}", format.extension())))).collect();
            let tone: Vec<f32> = (0..4800).map(|i| (i as f32 * 0.05).sin() * 0.5).collect();
            for (k, temporary) in temporaries.iter().enumerate() {
                // The third can't be read: its encoding fails.
                if k == 2 {
                    std::fs::write(temporary, b"not a wav").unwrap();
                } else {
                    write(temporary, &tone, &tone, 48_000, BitDepth::Float32, 1.0).unwrap();
                }
            }
            let earlier = dir.join(format!("a.{}", format.extension()));
            std::fs::write(&earlier, b"earlier").unwrap();
            let result = encode_all(temporaries, &settings, &mut 0, &AtomicBool::new(false));
            assert!(result.is_err(), "{format:?}");
            let mut left: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).collect();
            left.sort();
            assert_eq!(left, vec![earlier.clone()], "{format:?}");
            assert_eq!(std::fs::read(&earlier).unwrap(), b"earlier", "{format:?}: the earlier export is untouched");
            std::fs::remove_dir_all(&dir).ok();
        }
    }

    /// Stems over the files of an earlier export: asked first; «Cancelar»
    /// leaves them as they were.
    #[test]
    fn replacing_earlier_files_is_asked() {
        let dir = std::env::temp_dir().join(format!("pulse-export-replace-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut app = PulseApp::headless(Project::demo());
        app.export.settings = Settings { stems: true, range: Range::Loop, bits: BitDepth::Int16, ..Default::default() };
        let destination = dir.join("demo.wav");
        let names: Vec<PathBuf> = app.export_renders(&destination).unwrap().iter().map(|r| r.path.clone()).collect();
        // Nothing there yet: not asked (an answer would be left over).
        app.export_to(&destination);
        let mut job = app.export.job.take().expect("started");
        let mut report = None;
        crate::test_audio::wait_for("la exportación", 300, || {
            report = job.finished();
            report.is_some()
        });
        let report = report.unwrap().unwrap();
        assert_eq!(report.files.len(), names.len());
        std::fs::write(&names[1], b"mio").unwrap();
        app.answers.push_back(crate::commands::Answer::Cancel);
        app.export_to(&destination);
        assert!(app.export.job.is_none() && app.answers.is_empty());
        assert_eq!(std::fs::read(&names[1]).unwrap(), b"mio");
        app.answers.push_back(crate::commands::Answer::Save);
        app.export_to(&destination);
        assert!(app.export.job.is_some());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Band energies (dB) of a mono mix: below 200 Hz, 200 Hz–5 kHz, above 5 kHz.
    fn bands(sample: &engine::Sample) -> [f32; 3] {
        let rate = sample.sample_rate;
        let mono: Vec<f32> = sample.left.iter().zip(&sample.right).map(|(l, r)| 0.5 * (l + r)).collect();
        let one_pole = |cutoff: f32, x: &[f32]| -> Vec<f32> {
            let a = (-std::f32::consts::TAU * cutoff / rate).exp();
            let mut y = 0.0;
            x.iter().map(|&v| { y = v + a * (y - v); y }).collect()
        };
        let low = one_pole(200.0, &one_pole(200.0, &mono));
        let below5k = one_pole(5000.0, &one_pole(5000.0, &mono));
        let high: Vec<f32> = mono.iter().zip(&below5k).map(|(m, l)| m - l).collect();
        let mid: Vec<f32> = below5k.iter().zip(&low).map(|(a, b)| a - b).collect();
        let db = |x: &[f32]| 10.0 * (x.iter().map(|v| v * v).sum::<f32>() / x.len() as f32 + 1e-20).log10();
        [db(&low), db(&mid), db(&high)]
    }

    /// FLAC holds the same samples as a WAV at its bits; MP3 sounds like it
    /// (each band within a dB), as long; nothing temporary is left behind.
    #[test]
    fn flac_and_mp3_are_written_too() {
        let dir = std::env::temp_dir().join(format!("pulse-formatos-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let project = Project::demo();
        let export = |format: Format| {
            let settings = Settings { range: Range::Loop, format, ..Default::default() };
            let renders = plan(&project, &mut SampleCache::default(), &settings, &dir.join(format!("Tema.{}", format.extension())));
            let report = run(renders, settings, &AtomicU32::new(0), &AtomicBool::new(false)).unwrap();
            assert_eq!(report.files.len(), 1);
            assert_eq!(report.files[0].extension().unwrap(), format.extension());
            engine::Sample::load(&report.files[0]).unwrap()
        };
        let wav = export(Format::Wav);
        let flac = export(Format::Flac);
        let mp3 = export(Format::Mp3);
        let names: Vec<String> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        std::fs::remove_dir_all(&dir).ok();
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(sorted, ["Tema.flac", "Tema.mp3", "Tema.wav"], "no temporary files: {names:?}");
        assert_eq!(flac.frames(), wav.frames());
        let difference = wav.left.iter().zip(&flac.left).chain(wav.right.iter().zip(&flac.right)).fold(0f32, |m, (a, b)| m.max((a - b).abs()));
        assert!(difference < 1e-6, "FLAC at 24 bits is the WAV at 24 bits: {difference}");
        let seconds = |s: &engine::Sample| s.duration();
        assert!((seconds(&mp3) - seconds(&wav)).abs() < 0.1, "{} vs {}", seconds(&mp3), seconds(&wav));
        let (a, b) = (bands(&wav), bands(&mp3));
        for k in 0..3 {
            assert!((a[k] - b[k]).abs() < 1.0, "band {k}: WAV {:.1} dB, MP3 {:.1} dB", a[k], b[k]);
        }
    }

    /// Stems in FLAC are as long as each other, as in WAV.
    #[test]
    fn flac_stems_line_up() {
        let dir = std::env::temp_dir().join(format!("pulse-stems-flac-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let project = Project::demo();
        let settings = Settings { range: Range::Loop, stems: true, format: Format::Flac, bits: BitDepth::Int16, ..Default::default() };
        let report = run(plan(&project, &mut SampleCache::default(), &settings, &dir.join("Tema.flac")), settings, &AtomicU32::new(0), &AtomicBool::new(false)).unwrap();
        let lengths: Vec<usize> = report.files.iter().map(|f| engine::Sample::load(f).unwrap().frames()).collect();
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(lengths.len(), 4);
        assert!(lengths.iter().all(|&n| n == lengths[0]), "{lengths:?}");
        assert!(report.files[0].to_string_lossy().ends_with("Tema - 1 Drums.flac"));
    }

    /// The dialog opens with the choices made last time, and changing them
    /// keeps them; settings from before have the defaults.
    #[test]
    fn the_export_choices_are_remembered() {
        let mut app = PulseApp::headless(Project::demo());
        app.settings.export = Settings { format: Format::Mp3, mp3_kbps: 256, stems: true, ..Default::default() };
        app.export.open = true;
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| window(&mut app, &ui.ctx().clone()));
        assert_eq!(app.export.settings.format, Format::Mp3);
        assert_eq!(app.export.settings.mp3_kbps, 256);
        app.export.settings.range = Range::Sections;
        let _ = ctx.run_ui(Default::default(), |ui| window(&mut app, &ui.ctx().clone()));
        assert_eq!(app.settings.export.range, Range::Sections);
        let text = serde_json::to_string(&app.settings).unwrap();
        let back: crate::settings::Settings = serde_json::from_str(&text).unwrap();
        assert_eq!(back.export, app.settings.export);
        let old: crate::settings::Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(old.export, Settings::default());
    }

    #[test]
    fn written_files_have_the_requested_format_and_normalization() {
        let dir = std::env::temp_dir().join(format!("pulse-export-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let left: Vec<f32> = (0..4800).map(|i| (i as f32 * 0.05).sin() * 0.25).collect();
        let right = left.clone();
        let target_gain = 10f32.powf(-1.0 / 20.0) / peak(&left, &right);
        for bits in [BitDepth::Int16, BitDepth::Int24, BitDepth::Float32] {
            let path = dir.join(format!("{bits:?}.wav"));
            let clipped = write(&path, &left, &right, 44_100, bits, target_gain).unwrap();
            assert_eq!(clipped, 0);
            let reader = hound::WavReader::open(&path).unwrap();
            assert_eq!(reader.spec().sample_rate, 44_100);
            assert_eq!(reader.len(), 9600);
            let sample = engine::Sample::load(&path).unwrap();
            let p = peak(&sample.left, &sample.right);
            assert!((db(p) + 1.0).abs() < 0.05, "{bits:?} peak {} dBFS", db(p));
        }
        // A hot signal is reported as clipped in integer formats.
        let clipped = write(&dir.join("hot.wav"), &[1.5, 0.2], &[0.2, 0.2], 44_100, BitDepth::Int24, 1.0).unwrap();
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(clipped, 1);
    }
}

#[cfg(test)]
mod diagnostics {
    use super::*;

    #[test]
    #[ignore = "diagnostic: prints the peak of each demo stem"]
    fn demo_stem_peaks() {
        let project = Project::demo();
        let settings = Settings { stems: true, ..Default::default() };
        let range = beat_range(&project, settings.range).unwrap();
        let renders = plan(&project, &mut SampleCache::default(), &settings, Path::new("/tmp/x.wav"));
        for render in renders {
            let name = render.path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            let (l, r) = super::render(render.commands, range, Song::of(&project), 48_000.0, &AtomicBool::new(false), &|_| {}).unwrap();
            let rms = (l.iter().chain(&r).map(|s| s * s).sum::<f32>() / (l.len() * 2) as f32).sqrt();
            println!("{name:12} pico {:6.1} dBFS  rms {:6.1} dBFS", db(peak(&l, &r)), db(rms));
        }
    }

    #[test]
    #[ignore = "diagnostic: writes every kick designer preset, one per second, to $PULSE_OUT"]
    fn kick_presets_to_wav() {
        let out = std::env::var("PULSE_OUT").unwrap();
        let mut audio = Vec::new();
        for (name, preset) in engine::model::KickParams::presets() {
            let mut hit = engine::render_kick(preset, None, 48_000.0, 120.0);
            let peak = peak(&hit, &hit);
            println!("{name:14} {:5.0} ms  pico {:6.1} dBFS", engine::kick_length_ms(&preset), db(peak));
            hit.resize(96_000, 0.0);
            audio.extend(hit);
        }
        crate::capture::write_wav(Path::new(&out), &audio, &audio, 48_000.0).unwrap();
    }
}

#[cfg(test)]
mod playback {
    use super::*;
    use crate::project::{Track, PALETTE};
    use engine::model::{Clip, InstrumentKind, MidiClip, Note, SynthParams};
    use std::sync::atomic::Ordering;

    /// A track added like `PulseApp::add_track`, holding a C major chord.
    fn project_with_new_chord_track() -> (Project, usize) {
        let mut project = Project::demo();
        let index = project.tracks.len();
        let mut track = Track::new(format!("{} MIDI", index + 1), PALETTE[1], InstrumentKind::Synth(SynthParams::default()));
        let mut clip = MidiClip::new("MIDI", 4.0, PALETTE[1]);
        for pitch in [60, 64, 67] {
            clip.notes.push(Note { start: 0.0, length: 2.0, pitch, velocity: 0.8, chance: 1.0 });
        }
        track.clips[0] = Some(Clip::Midi(clip));
        project.tracks.push(track);
        (project, index)
    }

    #[test]
    fn a_new_synth_track_plays_its_chord_clip() {
        let (project, index) = project_with_new_chord_track();
        let mut renderer = OfflineRenderer::new(48_000.0);
        for command in sync::project_commands(&project, &mut SampleCache::default(), 48_000.0, &HashSet::new()) {
            renderer.send(command);
        }
        renderer.send(Command::LaunchClip { track: index, slot: 0 });
        let (mut l, mut r) = (Vec::new(), Vec::new());
        renderer.render(24_000, &mut l, &mut r);
        let state = renderer.state.clone();
        let playing = state.tracks[index].playing.load(Ordering::Relaxed);
        let track_peak = state.tracks[index].peak.take();
        assert_eq!(playing, 0);
        assert!(track_peak > 0.01, "the new track should sound");
    }

    /// Renders `project` for `frames` with clip 0 of `track` launched; returns the track's peak.
    fn track_peak(project: &Project, track: usize, frames: usize) -> f32 {
        let mut renderer = OfflineRenderer::new(48_000.0);
        for command in sync::project_commands(project, &mut SampleCache::default(), 48_000.0, &HashSet::new()) {
            renderer.send(command);
        }
        renderer.send(Command::LaunchClip { track, slot: 0 });
        let (mut l, mut r) = (Vec::new(), Vec::new());
        renderer.render(frames, &mut l, &mut r);
        renderer.state.tracks[track].peak.take()
    }

    fn clip_with(pitches: &[u8]) -> Clip {
        let mut clip = MidiClip::new("MIDI", 4.0, PALETTE[1]);
        for (i, &pitch) in pitches.iter().enumerate() {
            clip.notes.push(Note { start: i as f64 * 0.25, length: 0.25, pitch, velocity: 1.0, chance: 1.0 });
        }
        Clip::Midi(clip)
    }

    #[test]
    fn a_drum_rack_with_the_basic_kit_plays_its_pads() {
        let dir = std::env::temp_dir().join(format!("pulse-rack-{}", std::process::id()));
        let (params, files) = crate::kits::basic_kit(&dir).unwrap();
        let mut project = Project::empty();
        let mut track = Track::new("Rack", PALETTE[1], InstrumentKind::DrumRack(params));
        track.clips[0] = Some(clip_with(&[36, 38, 42]));
        project.tracks = vec![track.clone()];
        assert_eq!(track_peak(&project, 0, 24_000), 0.0, "no samples, no sound");

        track.samples = files;
        project.tracks = vec![track];
        let peak = track_peak(&project, 0, 24_000);
        std::fs::remove_dir_all(&dir).ok();
        assert!(peak > 0.1 && peak < 2.0, "kick, snare and hat should sound: {peak}");
    }

    #[test]
    fn a_sampler_plays_a_file_chromatically() {
        let dir = std::env::temp_dir().join(format!("pulse-sampler-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tone.wav");
        let tone: Vec<f32> = (0..44_100).map(|i| (i as f32 * 440.0 * std::f32::consts::TAU / 44_100.0).sin() * 0.5).collect();
        crate::capture::write_wav(&path, &tone, &tone, 44_100.0).unwrap();

        let mut project = Project::empty();
        let mut track = Track::new("Keys", PALETTE[1], InstrumentKind::Sampler(Default::default()));
        track.clips[0] = Some(clip_with(&[60, 64, 67]));
        track.set_sample(0, Some(path.to_string_lossy().into_owned()));
        project.tracks = vec![track];
        let peak = track_peak(&project, 0, 24_000);
        std::fs::remove_dir_all(&dir).ok();
        assert!(peak > 0.2 && peak < 1.5, "the sampler should sound: {peak}");
    }

    #[test]
    fn a_sliced_loop_replays_like_the_original() {
        // Four hits of different loudness, one per beat at 120 BPM.
        let rate = 48_000.0;
        let mut audio = vec![0.0f32; 96_000];
        for (k, amp) in [0.9f32, 0.3, 0.6, 0.15].into_iter().enumerate() {
            for i in 0..12_000 {
                let t = i as f32 / rate;
                audio[k * 24_000 + i] += amp * (t * 180.0 * std::f32::consts::TAU).sin() * (-t / 0.04).exp();
            }
        }
        let sample = engine::Sample::from_channels(audio.clone(), audio.clone(), rate);
        let dir = std::env::temp_dir().join(format!("pulse-slice-play-{}", std::process::id()));
        let mode = crate::slicing::SliceMode::Transients;
        let (sliced, _) = crate::slicing::slice(&sample, (0.0, 2.0), 120.0, mode, crate::slicing::DEFAULT_SENSITIVITY, "Loop", &dir, PALETTE[1], None).unwrap();
        assert_eq!(sliced.clip.notes.len(), 4);

        let mut project = Project::empty();
        project.tempo = 120.0;
        let mut track = Track::new("Slices", PALETTE[1], InstrumentKind::DrumRack(sliced.params));
        track.samples = sliced.files;
        track.clips[0] = Some(Clip::Midi(sliced.clip));
        project.tracks = vec![track];
        let mut renderer = OfflineRenderer::new(rate);
        for command in sync::project_commands(&project, &mut SampleCache::default(), rate, &HashSet::new()) {
            renderer.send(command);
        }
        renderer.send(Command::LaunchClip { track: 0, slot: 0 });
        let (mut l, mut r) = (Vec::new(), Vec::new());
        renderer.render(96_000, &mut l, &mut r);
        std::fs::remove_dir_all(&dir).ok();

        // Each beat keeps its hit's loudness. The first hit is left out: the channel
        // gain ramps up from silence when playback starts.
        let peak = |x: &[f32]| x.iter().fold(0f32, |m, s| m.max(s.abs()));
        let original: Vec<f32> = audio.chunks(24_000).map(peak).collect();
        let replayed: Vec<f32> = l.chunks(24_000).map(peak).collect();
        assert!(replayed[0] > 0.1);
        for k in 1..4 {
            let (a, b) = (original[k] / original[2], replayed[k] / replayed[2]);
            assert!((a - b).abs() < 0.03, "beat {k}: original {a:.2}, sliced {b:.2}");
        }
    }

    #[test]
    fn a_kick_designer_track_plays_every_preset() {
        for (name, preset) in engine::model::KickParams::presets() {
            let mut project = Project::empty();
            let mut track = Track::new("Kick", PALETTE[1], InstrumentKind::Kick(preset));
            track.clips[0] = Some(clip_with(&[60, 60, 60, 60]));
            project.tracks = vec![track];
            let peak = track_peak(&project, 0, 24_000);
            assert!(peak > 0.1 && peak < 1.5, "{name}: peak {peak}");
        }
    }

    /// The export dialog and the windows around files (versions, about,
    /// updates) speak English, and so do their messages.
    #[test]
    fn the_file_windows_speak_english() {
        crate::i18n::with(crate::i18n::Language::English, || {
            let app = PulseApp::headless(Project::demo());
            let dir = std::env::temp_dir().join(format!("pulse-ventanas-en-{}", std::process::id()));
            let mut s = crate::produccion::Studio::new(app, dir);
            s.app.export.open = true;
            s.frames(4);
            for text in ["Export audio", "Full mix", "One track per file (stems)", "Whole song", "Format", "Sample rate", "Normalize", "plus the effects' tail", "Export…"] {
                assert!(s.has(text), "falta «{text}»");
            }
            assert!(!s.has("Mezcla completa") && !s.has("Toda la canción"));
            s.app.export.open = false;
            s.app.versions.open = true;
            s.frames(4);
            assert!(s.has("Versions of \"Untitled\"") && s.has("to be able to save versions"));
            s.app.versions.open = false;
            s.app.show_about = true;
            s.frames(4);
            for text in ["About Pulse", "Source code:", "License (GPL-3.0)", "Third-party components", "Pulse is free software"] {
                assert!(s.has(text), "falta «{text}»");
            }
            s.app.show_about = false;
            s.app.updates.show = true;
            s.frames(4);
            for text in ["Updates", "Installed version: Pulse", "Check now", "Check for updates at startup", "GitHub access (optional)"] {
                assert!(s.has(text), "falta «{text}»");
            }
            assert!(!s.has("Buscar ahora"));
            let report = Report { files: vec![PathBuf::from("/tmp/Tema.wav")], seconds: 12.0, peak_db: -1.0, clipped: 3, silent: 0 };
            assert!(report.summary().starts_with("Exported 1 file, 12.0 s, peak -1.0 dBFS · 3 clipped samples!"), "{}", report.summary());
            assert_eq!(crate::versions::ago(0, 7200), "2 h ago");
        });
        let report = Report { files: vec![PathBuf::from("/tmp/a.wav"), PathBuf::from("/tmp/b.wav")], ..Default::default() };
        assert!(report.summary().starts_with("Exportados 2 archivos"), "{}", report.summary());
    }
}

