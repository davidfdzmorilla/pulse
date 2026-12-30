use crate::history::History;
use crate::i18n::{fill, tr};
use crate::project::{Mixer, Project, Track, PALETTE};
use std::collections::HashSet;
use std::path::Path;
use crate::capture::{write_wav, InputCapture};
use crate::input::{ComputerKeyboard, MidiInputs};
use crate::recording::{Finished, Recorder};
use crate::sync::{self, SampleCache};
use crate::{arrangement, browser, detail, piano_roll, session, theme, transport};
use eframe::egui;
use engine::model::{
    ArrangementClip, AudioClip, AutomationLane, Clip, Device, Effect, InstrumentKind, MidiClip, Param, ParamInfo, PluginId, SynthParams, WarpMode,
    PAN_PARAM, RACK_PADS, SEND_PARAM, VOLUME_PARAM,
};
use engine::{
    build_chain, guess_loop_bpm, AudioOutput, ChainSlot, Command, EngineHandle, LiveInput,
    RecordedNote, Sample, SharedState,
    Target, MAX_TRACKS, MAX_RETURNS, NUM_SCENES,
};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;

/// Wraps the optional audio connection so the UI keeps working without a device.
pub struct Audio {
    _output: Option<AudioOutput>,
    handle: Option<EngineHandle>,
    pub error: Option<String>,
}

impl Audio {
    /// No audio (headless, or between two starts).
    pub(crate) fn none() -> Self {
        Self { _output: None, handle: None, error: None }
    }

    /// The device name, sample rate and buffer size in use.
    pub fn info(&self) -> (String, f32, Option<u32>) {
        match &self.handle {
            Some(h) => (h.device_name.clone(), h.sample_rate, h.buffer),
            None => (tr("Sin audio").into(), 48_000.0, None),
        }
    }

    pub(crate) fn start(settings: &engine::AudioSettings) -> Self {
        match engine::start_with(settings) {
            Ok((output, handle)) => Self {
                _output: Some(output),
                handle: Some(handle),
                error: None,
            },
            Err(error) => Self {
                _output: None,
                handle: None,
                error: Some(error),
            },
        }
    }

    /// Audio from an engine the caller runs by hand (tests).
    #[cfg(test)]
    pub(crate) fn detached() -> (Self, engine::Engine) {
        Self::detached_at(48_000.0)
    }

    /// The same at another sample rate.
    #[cfg(test)]
    pub(crate) fn detached_at(sample_rate: f32) -> (Self, engine::Engine) {
        let (engine, handle) = engine::detached(sample_rate);
        (Self { _output: None, handle: Some(handle), error: None }, engine)
    }

    pub fn send(&mut self, command: Command) {
        if let Some(handle) = &mut self.handle {
            if !handle.send(command) {
                eprintln!("engine command queue full; command dropped");
            }
        }
    }

    pub fn state(&self) -> Option<Arc<SharedState>> {
        self.handle.as_ref().map(|h| h.state.clone())
    }

    pub fn sample_rate(&self) -> f32 {
        self.handle.as_ref().map_or(48_000.0, |h| h.sample_rate)
    }

    pub fn is_playing(&self) -> bool {
        self.handle.as_ref().is_some_and(|h| h.state.playing.load(Ordering::Relaxed))
    }

    pub fn position(&self) -> f64 {
        self.handle.as_ref().map_or(0.0, |h| h.state.position())
    }

    pub fn live(&self) -> Option<LiveInput> {
        self.handle.as_ref().map(|h| h.live.clone())
    }

    fn take_recorded(&mut self) -> Vec<RecordedNote> {
        self.handle.as_mut().map_or_else(Vec::new, |h| h.take_recorded())
    }

    fn take_recorded_controls(&mut self) -> Vec<engine::RecordedControl> {
        self.handle.as_mut().map_or_else(Vec::new, |h| h.take_recorded_controls())
    }

    pub(crate) fn collect_garbage(&mut self) {
        if let Some(handle) = &mut self.handle {
            handle.collect_garbage();
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum View {
    Session,
    Arrangement,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Detail {
    Clip,
    Devices,
}

/// A clip the editor can open: a session slot or a clip on the arrangement timeline.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ClipRef {
    Session { track: usize, slot: usize },
    Arrangement { track: usize, index: usize },
}

impl ClipRef {
    pub fn track(self) -> usize {
        match self {
            ClipRef::Session { track, .. } | ClipRef::Arrangement { track, .. } => track,
        }
    }
}

/// File extensions offered when choosing samples.
pub const AUDIO_EXTENSIONS: [&str; 9] = ["wav", "aif", "aiff", "flac", "mp3", "ogg", "m4a", "caf", "wave"];

/// The audio files in `paths`, a folder giving those in it (and in its
/// folders), by name; other files are left in `others`.
pub fn audio_in(paths: Vec<PathBuf>, others: &mut Vec<PathBuf>) -> Vec<PathBuf> {
    fn walk(dir: &Path, found: &mut Vec<PathBuf>, depth: usize) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        let mut entries: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(|p| !p.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.'))).collect();
        entries.sort_by_key(|p| p.file_name().map(|n| n.to_string_lossy().to_lowercase()));
        for path in entries {
            if path.is_dir() && depth < 8 {
                walk(&path, found, depth + 1);
            } else if is_audio_file(&path) {
                found.push(path);
            }
        }
    }
    let mut audio = Vec::new();
    for path in paths {
        if path.is_dir() {
            walk(&path, &mut audio, 0);
        } else if is_audio_file(&path) {
            audio.push(path);
        } else {
            others.push(path);
        }
    }
    audio
}

pub fn is_audio_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| AUDIO_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
}

/// The instruments with an editor window of their own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstrumentEditor {
    Kick,
    Wave,
    Poly,
    Modular,
}

/// The app's own windows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Panel {
    Settings,
    Shortcuts,
    Guide,
    Versions,
    Mix,
    Arrange,
    Updates,
    Export,
    About,
}

/// Where newly added samples go.
#[derive(Clone, Copy)]
pub enum Placement {
    /// The selected audio track (or a new one), in the current view.
    Auto,
    Session { track: usize, slot: usize },
    Arrangement { track: usize, start: f64 },
}

pub struct Meters {
    pub tracks: [f32; MAX_TRACKS],
    pub returns: [f32; MAX_RETURNS],
    pub master: f32,
    /// The master's highest peak since it was last cleared (linear): over 1
    /// (0 dBFS) the song clips, and the meter says so until it is clicked.
    pub master_hold: f32,
    /// The song's short-term loudness on the master (LUFS, the last 3 s).
    pub master_lufs: Option<f32>,
}

impl Default for Meters {
    fn default() -> Self {
        Self { tracks: [0.0; MAX_TRACKS], returns: [0.0; MAX_RETURNS], master: 0.0, master_hold: 0.0, master_lufs: None }
    }
}

impl Meters {
    /// `dt`: seconds since the last frame (the meters fall at the same speed
    /// whatever the frame rate).
    fn update(&mut self, state: &SharedState, dt: f32) {
        let k = 0.86f32.powf(dt * 60.0);
        let fall = |meter: &mut f32, peak: f32| *meter = peak.max(*meter * k);
        for (meter, status) in self.tracks.iter_mut().zip(&state.tracks) {
            fall(meter, status.peak.take());
        }
        for (meter, peak) in self.returns.iter_mut().zip(&state.returns) {
            fall(meter, peak.take());
        }
        let master = state.master.take();
        fall(&mut self.master, master);
        self.master_hold = self.master_hold.max(master);
        self.master_lufs = state.master_loudness();
    }

    /// Whether any meter still shows something.
    pub fn sounding(&self) -> bool {
        self.tracks.iter().chain(&self.returns).chain([&self.master]).any(|&m| m > 1e-4)
    }

    pub fn of(&self, target: Target) -> f32 {
        match target {
            Target::Track(i) => self.tracks[i],
            Target::Return(i) => self.returns[i],
            Target::Master => self.master,
        }
    }
}

pub struct PulseApp {
    pub project: Project,
    pub audio: Audio,
    pub view: View,
    pub detail: Detail,
    pub selected_clip: Option<ClipRef>,
    /// The empty session slot clicked last (with no clip selected): where pasting goes.
    pub paste_slot: Option<(usize, usize)>,
    /// A track being frozen.
    pub freeze_job: Option<crate::freeze::FreezeJob>,
    /// «Convertir el tramo en audio» or «Remuestrear» rendering (see `bounce`).
    pub bounce_job: Option<crate::bounce::BounceJob>,
    /// The audio clip editor shows the whole file (else just the clip's part).
    pub sample_view_whole: bool,
    /// Clips selected together with the selected one (⌘ clic, recuadro); see `clip_select`.
    pub selected_clips: Vec<ClipRef>,
    /// A selection rectangle or session clips being dragged.
    pub clip_gesture: Option<crate::clip_select::Gesture>,
    pub selected_target: Target,
    /// Tracks selected together with the selected one (⌘ or ⇧ clic); see `tracks`.
    pub selected_tracks: Vec<usize>,
    /// Track headers being dragged to a new place.
    pub track_drag: Option<crate::tracks::TrackDrag>,
    pub meters: Meters,
    /// The audio's load and dropouts (see `cpu_meter`).
    pub cpu: crate::cpu_meter::CpuMeter,
    /// What the EQ Eight on view hears (see `eq_ui`).
    pub spectrum: crate::eq_ui::Spectrum,
    pub piano_roll: piano_roll::State,
    /// The clip editor fills the window (⇧⌘E, double click on its edge).
    pub editor_max: bool,
    /// How tall the detail panel has to be for two octaves of notes (see
    /// `detail::height`): a guess until the editor says.
    pub editor_need: f32,
    /// Since when (the UI's clock) the panel has had nothing to edit, and
    /// whether it is folded to its tabs (see `PulseApp::fold_detail`).
    pub(crate) detail_empty_since: Option<f64>,
    pub(crate) detail_folded: bool,
    pub arrangement: arrangement::State,
    pub show_browser: bool,
    /// Decoded audio files by path.
    pub(crate) samples: SampleCache,
    pub midi: MidiInputs,
    pub keyboard: ComputerKeyboard,
    pub recorder: Recorder,
    /// Controls moved while recording onto the arrangement (see `automation_rec`).
    pub automation_take: Option<crate::automation_rec::AutomationTake>,
    /// Controls moved while recording session clips, for their envelopes.
    pub clip_automation: Vec<crate::automation_rec::ClipAutomationTake>,
    /// Audio input, opened when an audio track is armed.
    pub capture: Option<InputCapture>,
    /// The input could not be opened: not retried every frame.
    pub capture_failed: bool,
    /// A take of the recording under way could not be written: its safety copy stays.
    pub take_failed: bool,
    /// Tab pressed this frame (with shift?), kept from egui's focus navigation.
    tab_pressed: Option<bool>,
    pub export: crate::export::Dialog,
    /// Automated parameters the user moved by hand; their automation is
    /// suspended until "Back to Arrangement", as in Live.
    pub overridden: HashSet<(Target, Param)>,
    /// Drum rack pad shown in the device view.
    pub selected_pad: usize,
    /// Track whose kick designer editor window is open.
    pub kick_window: Option<usize>,
    /// Track whose wavetable synth editor window is open.
    pub wave_window: Option<usize>,
    pub table_editor: Option<crate::table_editor::TableEditor>,
    /// Track whose polychrome synth editor window is open.
    pub poly_window: Option<usize>,
    /// Track whose modular synth editor window is open.
    pub modular_window: Option<usize>,
    /// The VST3 plugins found on this computer, and the parameter window.
    pub plugin_library: crate::plugins::Library,
    /// The plugins' own editor windows.
    pub editors: crate::editor::Editors,
    /// MIDI learn, and the controllers linked to controls.
    pub learn: crate::midi_map::Learn,
    /// Grid controllers (see `grid_io`).
    pub grids: crate::grid_io::Grids,
    /// The control the user touched this frame (for MIDI learn).
    pub touched_control: std::cell::Cell<Option<crate::midi_map::Control>>,
    /// How loops are cut into drum rack pads.
    pub slice_mode: crate::slicing::SliceMode,
    /// How soft a hit «Transitorios» still cuts at, 0..1.
    pub slice_sensitivity: f32,
    /// Shows where a clip will be sliced, to move, add or remove cuts by hand.
    pub show_cuts: bool,
    pub slice_cuts: Option<crate::slicing::SliceCuts>,
    /// Sample slots drawn this frame, where dropped files can land: (area, track, slot).
    pub sample_drop_zones: Vec<(egui::Rect, usize, usize)>,
    /// The library browser's state, and where what it drags can land.
    pub browser: crate::browser::State,
    /// «Sonidos de Pulse» being made, and a kit waiting for its sounds.
    pub factory: crate::factory_sounds::State,
    pub drop_targets: crate::browser::DropTargets,
    /// Input track last sent to the engine.
    pub(crate) input_track: Option<Option<usize>>,
    pub(crate) history: History,
    pub(crate) file: Option<PathBuf>,
    pub(crate) saved: Project,
    /// A plugin changed inside itself since the last save (its state lives in
    /// the plugin until saving, so it isn't part of `project`).
    pub(crate) plugins_edited: bool,
    /// Autosave and recovery (see `recovery`); none for tests and scripts.
    pub(crate) recovery: Option<crate::recovery::Recovery>,
    pub(crate) autosave: crate::recovery::Autosave,
    /// Invalid sound the engine silenced (see `engine::Fault`), as last told.
    seen_faults: u32,
    /// Settings changed and not yet saved, since when (see `set_settings`).
    pub(crate) settings_changed: Option<std::time::Instant>,
    /// Recent projects, newest first.
    pub recent: Vec<PathBuf>,
    /// What new projects can start from (see `templates`).
    pub templates: Vec<crate::templates::Template>,
    /// A copied or cut clip.
    pub clip_clipboard: Option<crate::clip_select::Clipboard>,
    /// Whether notes were copied last (⌘V pastes notes in the clip editor).
    pub paste_notes: bool,
    /// Answers to questions (unsaved changes…) for tests and headless apps, in order.
    pub answers: std::collections::VecDeque<crate::commands::Answer>,
    /// Whether dialogs may be shown (false in tests and headless apps).
    pub interactive: bool,
    /// The window is closing (the user chose to quit).
    pub quitting: bool,
    pub show_shortcuts: bool,
    pub show_about: bool,
    pub guide: crate::guide::Guide,
    /// «¿Qué quieres hacer?» (see `welcome`).
    pub welcome: crate::welcome::Welcome,
    /// The lessons' panel (see `lessons`).
    pub lessons: crate::lessons::Lessons,
    pub versions: crate::versions::Window,
    pub macro_window: crate::macros::Window,
    pub mix: crate::mix_assist::Assistant,
    pub arrange: crate::arrange::Window,
    /// Playing with the voice (see `voice_play`).
    pub voice: crate::voice_play::Voice,
    /// Tuning recorded voices note by note (see `tuning`).
    pub tuner: crate::tuning::Tuner,
    pub harmonizer: crate::harmonize::Harmonizer,
    pub cleaner: crate::clean_take::Cleaner,
    /// A hummed tune being heard, to make a song of (see `hum_song`).
    pub hum_song: Option<crate::hum_song::HumJob>,
    /// The accompaniment written last (see `accompany`).
    pub accompaniment: Option<crate::accompany::Generated>,
    /// The Arrangement's chord strip (see `chord_track`).
    pub chord_lane: crate::chord_track::Lane,
    /// The session clips playing while recording onto the arrangement.
    pub session_capture: Option<crate::session_rec::SessionCapture>,
    /// What was played lately, for «Capturar MIDI» (see `midi_capture`).
    pub(crate) midi_capture: crate::midi_capture::Listener,
    /// Preferences, the window for them and the devices it shows.
    pub settings: crate::settings::Settings,
    pub show_settings: bool,
    /// New versions from GitHub (see `updates`).
    pub updates: crate::updates::Updates,
    /// A clip being separated into stems (see `stems_ui`).
    pub stems: Option<crate::stems_ui::StemJob>,
    /// An audio clip being turned into MIDI.
    pub to_midi: Option<crate::to_midi::MidiJob>,
    /// Lyrics being read, asked about or corrected (see `lyrics_ui`).
    pub lyrics_ui: crate::lyrics_ui::LyricsUi,
    /// Something the user must see (title, text), in a window until dismissed.
    pub notice: Option<(String, String)>,
    /// Imported audio's tempo, found in the background (see `tempo_ui`).
    pub tempo: crate::tempo_ui::Tempo,
    pub devices: crate::settings::Devices,
    /// A text field has the keyboard: editing shortcuts are its.
    pub text_focus: bool,
    /// The macOS menu bar.
    pub(crate) menu_bar: Option<crate::native_menu::MenuBar>,
    pub status: Option<String>,
    title: String,
    /// Debug aid: with `PULSE_SCREENSHOT=<file.ppm>` the app saves a screenshot of
    /// its own window after a few seconds and quits. `PULSE_VIEW=arrangement`
    /// opens the arrangement view and `PULSE_PLAY=1` starts playback.
    screenshot: Option<(String, u32)>,
    /// A test script driving the app (`PULSE_SCRIPT`).
    pub script: Option<crate::script::Script>,
}

/// The version of a newer Pulse that saved `project`, if one did. Only a
/// published Pulse compares (a build from the code is not a version).
fn newer_pulse(project: &Project) -> Option<String> {
    let saved_by = project.saved_by.0.as_deref()?;
    (option_env!("PULSE_VERSION").is_some() || cfg!(test)).then_some(())?;
    crate::updates::newer(saved_by, crate::updates::VERSION).then(|| saved_by.to_string())
}

/// Whether a file's first frame is silent next to its loudest (40 dB under):
/// played from there, nothing clicks without a fade-in.
fn starts_from_silence(sample: &Sample) -> bool {
    let peak = sample.peaks.iter().fold(0f32, |m, &(lo, hi)| m.max(lo.abs()).max(hi.abs()));
    match (sample.left.first(), sample.right.first()) {
        (Some(l), Some(r)) => peak > 0.0 && l.abs().max(r.abs()) <= peak * 0.01,
        _ => false,
    }
}

impl PulseApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        theme::apply(&cc.egui_ctx);
        let settings = crate::settings::Settings::load();
        crate::library::set_root(settings.library.clone());
        let mut app = Self::with_audio(Project::demo(), Audio::start(&settings.audio));
        let untouched = app.project.clone();
        app.settings = settings;
        app.samples.blocked = app.settings.blocked_plugins.clone();
        crate::plugins::set_trusted(&app.settings.plugin_folders);
        app.plugin_library = crate::plugins::Library::load_cache();
        app.learn = crate::midi_map::Learn::load();
        app.grids = crate::grid_io::Grids::load();
        // Screenshots (a debug aid) leave the user's settings and recent projects alone.
        // So do test scripts.
        app.script = crate::script::Script::from_env();
        let screenshot = std::env::var_os("PULSE_SCREENSHOT").is_some() || app.script.is_some();
        app.interactive = !screenshot;
        // Scripts and screenshots find widgets by their Spanish text.
        crate::i18n::set(if screenshot { crate::i18n::Language::Spanish } else { crate::i18n::resolve(app.settings.language) });
        app.recent = crate::commands::load_recent();
        if app.interactive {
            app.recovery = Some(crate::recovery::Recovery::standard());
            // Before any plugin loads: did one close Pulse last time?
            app.samples.guard = Some(Arc::new(crate::plugin_guard::Guard::standard()));
            app.offer_plugin_recovery();
        }
        crate::library::prepare();
        app.templates = crate::templates::all();
        app.menu_bar = crate::native_menu::MenuBar::install();
        // A project opened from Finder or given on the command line, else the
        // last one (if wanted).
        crate::open_files::set_context(&cc.egui_ctx);
        let project = |p: &PathBuf| p.extension().is_some_and(|e| e == "pulse" || e == "als");
        let from_finder = crate::open_files::take().into_iter().find(project);
        let argument = std::env::args().nth(1).map(PathBuf::from).filter(project);
        // Screenshots and scripts open the project they're given, not the last one.
        let last = app.settings.reopen_last.then(|| app.recent.first().cloned()).flatten().filter(|_| !screenshot);
        // Changes Pulse closed without saving come first.
        let recovering = app.offer_recovery();
        if !recovering {
            let reopening = from_finder.is_none() && argument.is_none();
            if let Some(path) = from_finder.or(argument).or(last) {
                if path.extension().is_some_and(|e| e == "als") {
                    app.import_live_set_from(&path);
                } else if reopening {
                    app.reopen_guarded(&path);
                } else {
                    app.open_from(&path);
                }
            }
        }
        // Nothing opened: the example song, and «¿Qué quieres hacer?». Screenshots
        // and scripts keep the small demo they were made for.
        if !recovering && !screenshot && app.project == untouched {
            app.start_fresh();
        }
        app.sync_all();
        app.check_updates_on_start();
        app.midi = MidiInputs::connect(app.audio.live(), app.learn.shared.clone(), app.grids.inbox.clone());
        app.grids.connect();
        app.sync_midi_map();
        if std::env::var("PULSE_VIEW").as_deref() == Ok("arrangement") {
            app.view = View::Arrangement;
        }
        if std::env::var("PULSE_DETAIL").as_deref() == Ok("clip") {
            app.detail = Detail::Clip;
        }
        if let Ok(scene) = std::env::var("PULSE_SCENE") {
            app.apply_scene(&scene);
        }
        if std::env::var("PULSE_PLAY").is_ok() {
            match app.view {
                View::Session => app.audio.send(Command::LaunchScene(1)),
                View::Arrangement => app.audio.send(Command::Play),
            }
        }
        app
    }

    /// An app without an audio device or a window, for testing the interface.
    #[cfg(test)]
    pub fn headless(project: Project) -> Self {
        let mut app = Self::with_audio(project, Audio { _output: None, handle: None, error: None });
        app.screenshot = None;
        app.sync_all();
        app
    }

    fn with_audio(mut project: Project, audio: Audio) -> Self {
        // Ids given before anything compares with it (so it does not look edited).
        project.assign_ids();
        Self {
            history: History::new(&project),
            saved: project.clone(),
            plugins_edited: false,
            recovery: None,
            autosave: Default::default(),
            seen_faults: 0,
            settings_changed: None,
            project,
            audio,
            view: View::Session,
            detail: Detail::Devices,
            selected_clip: Some(ClipRef::Session { track: 0, slot: 0 }),
            paste_slot: None,
            freeze_job: None,
            bounce_job: None,
            sample_view_whole: false,
            selected_clips: Vec::new(),
            clip_gesture: None,
            selected_target: Target::Track(0),
            selected_tracks: Vec::new(),
            track_drag: None,
            meters: Meters::default(),
            cpu: Default::default(),
            spectrum: Default::default(),
            piano_roll: Default::default(),
            editor_max: false,
            editor_need: crate::detail::NEED_GUESS,
            detail_empty_since: None,
            detail_folded: false,
            arrangement: Default::default(),
            show_browser: true,
            samples: SampleCache::default(),
            midi: MidiInputs::default(),
            keyboard: ComputerKeyboard::default(),
            recorder: Recorder::default(),
            automation_take: None,
            clip_automation: Vec::new(),
            capture: None,
            capture_failed: false,
            take_failed: false,
            tab_pressed: None,
            overridden: HashSet::new(),
            selected_pad: 0,
            slice_mode: crate::slicing::SliceMode::Transients,
            slice_sensitivity: crate::slicing::DEFAULT_SENSITIVITY,
            show_cuts: false,
            slice_cuts: None,
            kick_window: None,
            wave_window: None,
            table_editor: None,
            poly_window: None,
            modular_window: None,
            plugin_library: Default::default(),
            editors: Default::default(),
            learn: Default::default(),
            grids: Default::default(),
            touched_control: Default::default(),
            sample_drop_zones: Vec::new(),
            browser: Default::default(),
            factory: Default::default(),
            drop_targets: Default::default(),
            export: Default::default(),
            input_track: None,
            file: None,
            recent: Vec::new(),
            templates: Vec::new(),
            clip_clipboard: None,
            paste_notes: false,
            answers: Default::default(),
            interactive: false,
            quitting: false,
            show_shortcuts: false,
            show_about: false,
            guide: Default::default(),
            welcome: Default::default(),
            lessons: Default::default(),
            versions: Default::default(),
            macro_window: Default::default(),
            mix: Default::default(),
            arrange: Default::default(),
            voice: Default::default(),
            tuner: Default::default(),
            harmonizer: Default::default(),
            cleaner: Default::default(),
            hum_song: None,
            accompaniment: None,
            chord_lane: Default::default(),
            session_capture: None,
            midi_capture: Default::default(),
            settings: Default::default(),
            show_settings: false,
            updates: Default::default(),
            stems: None,
            to_midi: None,
            lyrics_ui: Default::default(),
            notice: None,
            tempo: Default::default(),
            devices: Default::default(),
            text_focus: false,
            menu_bar: None,
            status: None,
            title: String::new(),
            screenshot: std::env::var("PULSE_SCREENSHOT").ok().map(|path| (path, 0)),
            script: None,
        }
    }

    // ----- Engine synchronisation -------------------------------------------------

    /// Pushes the whole project to the engine (after loading or undo).
    pub fn sync_all(&mut self) {
        self.project.assign_ids();
        // Plugins are loaded again from their state: take it from the running ones first.
        self.capture_plugins();
        self.suspend_editors();
        self.samples.plugins.clear();
        let sample_rate = self.audio.sample_rate();
        let commands = sync::project_commands(&self.project, &mut self.samples, sample_rate, &self.overridden);
        for command in commands {
            self.audio.send(command);
        }
        self.audio.send(Command::SetCountIn(self.settings.count_in_bars as f64));
        self.audio.send(Command::SetSpokenCount(self.spoken_count()));
        self.audio.send(Command::SetCompensation(self.settings.compensate));
        self.sync_midi_map();
        self.show_sample_errors();
    }

    /// Like [`PulseApp::sync_all`], when the engine plays `before` (as it does
    /// right before an undo, say): only what changed is sent, so the rest goes
    /// on sounding (voices, effect tails, plugins and their editors).
    pub fn sync_from(&mut self, before: &Project) {
        self.project.assign_ids();
        self.capture_plugins();
        self.samples.reloaded.clear();
        let sample_rate = self.audio.sample_rate();
        let commands = sync::changed_commands(before, &self.project, &mut self.samples, sample_rate, &self.overridden);
        for command in commands {
            self.audio.send(command);
        }
        // Editors of plugins loaded again open on the new instance; those of
        // plugins gone close.
        for id in std::mem::take(&mut self.samples.reloaded) {
            self.suspend_editor(id);
        }
        let project = &self.project;
        self.samples.plugins.retain(|id, _| project.plugin(*id).is_some());
        self.audio.send(Command::SetCountIn(self.settings.count_in_bars as f64));
        self.audio.send(Command::SetCompensation(self.settings.compensate));
        self.sync_midi_map();
        self.show_sample_errors();
    }

    fn show_sample_errors(&mut self) {
        if let Some(error) = self.samples.errors.pop() {
            self.status = Some(error);
            self.samples.errors.clear();
        }
    }

    /// Sends a channel's lanes that have points and are not overridden.
    pub fn sync_automation(&mut self, target: Target) {
        let lanes = sync::active_lanes(self.automation(target), target, &self.overridden);
        self.audio.send(Command::SetAutomation { target, lanes });
    }

    pub fn sync_mixer(&mut self, target: Target) {
        let mixer = self.mixer(target).clone();
        self.audio.send(Command::SetGain { target, gain: mixer.gain });
        self.audio.send(Command::SetPan { target, pan: mixer.pan });
        self.audio.send(Command::SetMute { target, mute: !mixer.active });
    }

    pub fn sync_chain(&mut self, target: Target) {
        let chain = build_chain(self.devices(target), self.audio.sample_rate());
        self.audio.send(Command::ReplaceChain { target, chain });
    }

    pub fn sync_clip(&mut self, track: usize, slot: usize) {
        // An empty slot has no follow action: a clip put there later starts without.
        if self.project.tracks[track].clips[slot].is_none() {
            self.project.tracks[track].follow[slot] = Default::default();
        }
        let clip = self.project.tracks[track].clips[slot].clone();
        let clip = clip.map(|c| Box::new(sync::play_clip(&c, &mut self.samples)));
        self.audio.send(Command::SetClip { track, slot, clip });
        self.audio.send(Command::SetFollow { track, slot, follow: self.project.tracks[track].follow[slot] });
        self.show_sample_errors();
    }

    pub fn sync_arrangement(&mut self, track: usize) {
        let clips = crate::chord_track::placed_clips(&self.project, &self.project.tracks[track], &mut self.samples);
        self.audio.send(Command::SetArrangement { track, clips });
        self.show_sample_errors();
    }

    // ----- Samples ----------------------------------------------------------------

    /// Returns the decoded file, loading it on first use.
    pub fn sample(&mut self, path: &str) -> Arc<Sample> {
        let sample = self.samples.get(path);
        self.show_sample_errors();
        sample
    }

    /// The decoded file if it is already loaded (for drawing).
    pub fn loaded_sample(&self, path: &str) -> Option<&Arc<Sample>> {
        self.samples.loaded(path)
    }

    /// Builds a clip for a file, guessing whether it is a tempo-synced loop or a one-shot.
    /// A file that starts from silence plays its attack whole (no fade-in at
    /// the clip's start, nor at each lap).
    pub(crate) fn new_audio_clip(&self, path: &Path, sample: &Sample, color: [u8; 3]) -> AudioClip {
        let duration = sample.duration();
        let tempo = self.project.tempo;
        let name = path.file_stem().map_or("Audio".into(), |s| s.to_string_lossy().into_owned());
        // A first guess while the tempo is found (see `tempo_ui`): short files are
        // likely loops cut to whole bars; longer ones play as they are.
        let guess = if duration <= 30.0 { crate::tempo_ui::name_bpm(&name, duration).or_else(|| guess_loop_bpm(duration, tempo)) } else { None };
        let (warp, original_bpm, length) = match guess {
            Some(bpm) => {
                let warp = if crate::tempo_ui::is_drum_loop(&name, sample) { WarpMode::Beats } else { WarpMode::Stretch };
                (warp, bpm, (duration * bpm / 60.0).round().max(1.0))
            }
            None => (WarpMode::Off, tempo, ((duration * tempo / 60.0) * 4.0).ceil().max(1.0) / 4.0),
        };
        let quiet = starts_from_silence(sample);
        AudioClip { aligned: true, clean: true, hard_start: quiet, seamless: false, hard_laps: quiet, fades: Default::default(),
            envelopes: Vec::new(),
            name,
            color,
            sample: path.to_string_lossy().into_owned(),
            length,
            offset: 0.0,
            warp,
            original_bpm,
            warp_markers: Vec::new(),
            takes: Vec::new(),
            key: None,
            gain_db: 0.0,
            transpose: 0.0, muted: false,
        }
    }

    pub fn choose_samples(&mut self, placement: Placement) {
        let dialog = rfd::FileDialog::new().add_filter("Audio", &AUDIO_EXTENSIONS);
        if let Some(paths) = crate::files::pick_files(dialog) {
            self.add_samples(paths, placement);
        }
    }

    /// Adds audio files as clips: consecutive session slots or back to back on the timeline.
    pub fn add_samples(&mut self, paths: Vec<PathBuf>, placement: Placement) {
        let mut placement = match placement {
            Placement::Auto => {
                let track = match self.selected_target {
                    Target::Track(t) if self.project.tracks[t].is_audio() => Some(t),
                    _ => self.add_audio_track(),
                };
                let Some(track) = track else { return };
                match self.view {
                    View::Session => {
                        let free = (0..NUM_SCENES).find(|&s| self.project.tracks[track].clips[s].is_none());
                        let Some(slot) = free else {
                            self.status = Some(tr("No quedan slots libres en esa pista").into());
                            return;
                        };
                        Placement::Session { track, slot }
                    }
                    View::Arrangement => {
                        let start = self.project.meter.next_bar(self.project.tracks[track].arrangement_end());
                        Placement::Arrangement { track, start }
                    }
                }
            }
            explicit => explicit,
        };

        let (mut added, mut unreadable, mut new_tracks) = (0, 0, 0);
        let mut created = Vec::new();
        for path in paths {
            let sample = self.sample(&path.to_string_lossy());
            if sample.frames() == 0 {
                unreadable += 1;
                continue;
            }
            // The track is full: the rest go on in a new one.
            if let Placement::Session { slot, .. } = placement {
                if slot >= NUM_SCENES {
                    let Some(track) = self.add_audio_track() else { break };
                    new_tracks += 1;
                    placement = Placement::Session { track, slot: 0 };
                }
            }
            match placement {
                Placement::Session { track, slot } => {
                    let clip = self.new_audio_clip(&path, &sample, self.project.tracks[track].color);
                    self.set_clip(track, slot, Some(Clip::Audio(clip)));
                    self.select_clip(ClipRef::Session { track, slot });
                    created.push(ClipRef::Session { track, slot });
                    let next = (slot + 1..NUM_SCENES).find(|&s| self.project.tracks[track].clips[s].is_none());
                    placement = Placement::Session { track, slot: next.unwrap_or(NUM_SCENES) };
                }
                Placement::Arrangement { track, start } => {
                    let clip = self.new_audio_clip(&path, &sample, self.project.tracks[track].color);
                    let length = clip.length;
                    let lane = &mut self.project.tracks[track].arrangement;
                    lane.push(engine::model::ArrangementClip { start, length, clip: Clip::Audio(clip) });
                    let index = lane.len() - 1;
                    self.sync_arrangement(track);
                    self.select_clip(ClipRef::Arrangement { track, index });
                    created.push(ClipRef::Arrangement { track, index });
                    placement = Placement::Arrangement { track, start: start + length };
                }
                Placement::Auto => unreachable!("resolved above"),
            }
            added += 1;
        }
        // Each file's key, so its clips follow the project's, and its tempo.
        self.find_clip_keys(&created);
        for clip in created {
            self.detect_tempo(vec![clip], false);
        }
        if added + unreadable > 0 {
            let mut status = fill(tr("{} muestra(s) añadida(s)"), &[&added]);
            if new_tracks > 0 {
                status += " · ";
                status += &fill(tr("{} pista(s) nueva(s) para las que no cabían"), &[&new_tracks]);
            }
            if unreadable > 0 {
                status += " · ";
                status += &fill(tr("{} archivo(s) no se pudieron leer"), &[&unreadable]);
            }
            self.status = Some(status + " · " + tr("analizando su tempo…"));
        }
    }

    pub fn sync_clip_ref(&mut self, clip: ClipRef) {
        match clip {
            ClipRef::Session { track, slot } => self.sync_clip(track, slot),
            ClipRef::Arrangement { track, .. } => self.sync_arrangement(track),
        }
    }

    pub fn sync_loop(&mut self) {
        let p = &self.project;
        let command = Command::SetLoop {
            enabled: p.loop_enabled,
            start: p.loop_start,
            end: p.loop_end,
        };
        self.audio.send(command);
    }

    // ----- Model access -----------------------------------------------------------

    pub fn mixer(&self, target: Target) -> &Mixer {
        match target {
            Target::Track(i) => &self.project.tracks[i].mixer,
            Target::Return(i) => &self.project.returns[i].mixer,
            Target::Master => &self.project.master.mixer,
        }
    }

    pub fn mixer_mut(&mut self, target: Target) -> &mut Mixer {
        match target {
            Target::Track(i) => &mut self.project.tracks[i].mixer,
            Target::Return(i) => &mut self.project.returns[i].mixer,
            Target::Master => &mut self.project.master.mixer,
        }
    }

    pub fn devices(&self, target: Target) -> &Vec<Device> {
        match target {
            Target::Track(i) => &self.project.tracks[i].devices,
            Target::Return(i) => &self.project.returns[i].devices,
            Target::Master => &self.project.master.devices,
        }
    }

    pub fn devices_mut(&mut self, target: Target) -> &mut Vec<Device> {
        match target {
            Target::Track(i) => &mut self.project.tracks[i].devices,
            Target::Return(i) => &mut self.project.returns[i].devices,
            Target::Master => &mut self.project.master.devices,
        }
    }

    pub fn target_name(&self, target: Target) -> String {
        match target {
            Target::Track(i) => self.project.tracks[i].name.clone(),
            Target::Return(i) => self.project.returns[i].name.clone(),
            Target::Master => "Master".into(),
        }
    }

    pub fn target_color(&self, target: Target) -> egui::Color32 {
        match target {
            Target::Track(i) => theme::rgb(self.project.tracks[i].color),
            Target::Return(i) => theme::rgb(self.project.returns[i].color),
            Target::Master => theme::CONTROL_HOVER,
        }
    }

    pub fn clip(&self, clip: ClipRef) -> Option<&Clip> {
        match clip {
            ClipRef::Session { track, slot } => self.project.tracks.get(track)?.clips[slot].as_ref(),
            ClipRef::Arrangement { track, index } => {
                self.project.tracks.get(track)?.arrangement.get(index).map(|a| &a.clip)
            }
        }
    }

    pub fn clip_mut(&mut self, clip: ClipRef) -> Option<&mut Clip> {
        match clip {
            ClipRef::Session { track, slot } => self.project.tracks.get_mut(track)?.clips[slot].as_mut(),
            ClipRef::Arrangement { track, index } => self.project.tracks.get_mut(track)?.arrangement.get_mut(index).map(|a| &mut a.clip),
        }
    }

    // ----- Parameters and automation ----------------------------------------------

    pub fn automation(&self, target: Target) -> &Vec<AutomationLane> {
        match target {
            Target::Track(i) => &self.project.tracks[i].automation,
            Target::Return(i) => &self.project.returns[i].automation,
            Target::Master => &self.project.master.automation,
        }
    }

    pub fn automation_mut(&mut self, target: Target) -> &mut Vec<AutomationLane> {
        match target {
            Target::Track(i) => &mut self.project.tracks[i].automation,
            Target::Return(i) => &mut self.project.returns[i].automation,
            Target::Master => &mut self.project.master.automation,
        }
    }

    /// The lane for `param`, created empty if needed.
    pub fn lane_mut(&mut self, target: Target, param: Param) -> &mut AutomationLane {
        let lanes = self.automation_mut(target);
        let index = match lanes.iter().position(|l| l.param == param) {
            Some(index) => index,
            None => {
                lanes.push(AutomationLane::new(param));
                lanes.len() - 1
            }
        };
        &mut lanes[index]
    }

    /// The plugin and plugin parameter behind `param`, if it is one: a plugin's
    /// parameters are its instrument or device parameters, numbered by their ids.
    pub fn plugin_param(&self, target: Target, param: Param) -> Option<(PluginId, u32)> {
        let id = match param {
            Param::Instrument(i) => match (target, self.project.tracks.get(target_track(target)?)?.instrument) {
                (Target::Track(_), InstrumentKind::Plugin(id)) => return Some((id, i as u32)),
                _ => return None,
            },
            Param::Device { device, param } => match self.devices(target).get(device)?.effect {
                Effect::Plugin(id) => (id, param as u32),
                _ => return None,
            },
            _ => return None,
        };
        Some(id)
    }

    /// Where a plugin's parameter is automated: its track (or return) and parameter.
    pub fn plugin_target_param(&self, id: PluginId, param: u32) -> Option<(Target, Param)> {
        for (t, track) in self.project.tracks.iter().enumerate() {
            if track.instrument == InstrumentKind::Plugin(id) {
                return Some((Target::Track(t), Param::Instrument(param as usize)));
            }
        }
        let targets = (0..self.project.tracks.len()).map(Target::Track).chain((0..self.project.returns.len()).map(Target::Return)).chain([Target::Master]);
        for target in targets {
            if let Some(device) = self.devices(target).iter().position(|d| d.effect == Effect::Plugin(id)) {
                return Some((target, Param::Device { device, param: param as usize }));
            }
        }
        None
    }

    pub fn param_info(&self, target: Target, param: Param) -> Option<ParamInfo> {
        if let Some((id, p)) = self.plugin_param(target, param) {
            let default = self.samples.plugins.get(&id)?.param(p)?.default as f32;
            return Some(ParamInfo::linear("Plugin", 0.0, 1.0, default, engine::model::Unit::Percent));
        }
        match param {
            Param::Volume => Some(VOLUME_PARAM),
            Param::Pan => Some(PAN_PARAM),
            Param::Send(_) => Some(SEND_PARAM),
            Param::Device { device, param } => self.devices(target).get(device)?.effect.params().get(param).copied(),
            Param::Instrument(i) => match target {
                Target::Track(t) if !self.project.tracks[t].is_audio() => self.project.tracks[t].instrument.param_info(i),
                _ => None,
            },
            Param::Tempo => (target == Target::Master).then_some(engine::model::TEMPO_PARAM),
        }
    }

    pub fn param_name(&self, target: Target, param: Param) -> String {
        if let Some((id, p)) = self.plugin_param(target, param) {
            let name = self.samples.plugins.get(&id).and_then(|h| h.param(p)).map_or_else(|| fill(tr("parámetro {}"), &[&p]), |p| p.name.clone());
            return format!("{}: {name}", self.plugin_name(id));
        }
        let info = self.param_info(target, param).map_or("?", |i| i.name);
        match param {
            Param::Volume => tr("Volumen").into(),
            Param::Pan => "Pan".into(),
            Param::Send(i) => fill(tr("Envío {}"), &[&crate::project::return_letter(i)]),
            Param::Device { device, .. } => {
                let label = self.devices(target).get(device).map_or("?", |d| d.effect.label());
                format!("{} {label}: {info}", device + 1)
            }
            Param::Instrument(_) => match target {
                Target::Track(t) => format!("{}: {info}", self.project.tracks[t].instrument.label()),
                _ => info.to_string(),
            },
            Param::Tempo => "Tempo".into(),
        }
    }

    /// Every parameter of a channel that can be automated.
    pub fn automatable(&self, target: Target) -> Vec<Param> {
        let mut params = vec![Param::Volume, Param::Pan];
        if target == Target::Master {
            params.insert(0, Param::Tempo);
        }
        if let Target::Track(t) = target {
            params.extend((0..self.project.returns.len()).map(Param::Send));
            if !self.project.tracks[t].is_audio() {
                let instrument = &self.project.tracks[t].instrument;
                // Only settings that exist now (a modular synth's lane effects come and go).
                params.extend((0..instrument.params().len()).filter(|&i| instrument.param_info(i).is_some()).map(Param::Instrument));
                if let InstrumentKind::Plugin(id) = *instrument {
                    params.extend(self.plugin_params(id).map(|p| Param::Instrument(p as usize)));
                }
            }
        }
        for (device, d) in self.devices(target).iter().enumerate() {
            params.extend((0..d.effect.params().len()).map(|param| Param::Device { device, param }));
            if let Effect::Plugin(id) = d.effect {
                params.extend(self.plugin_params(id).map(|param| Param::Device { device, param: param as usize }));
            }
        }
        params
    }

    /// The automatable parameter ids of a loaded plugin.
    fn plugin_params(&self, id: PluginId) -> impl Iterator<Item = u32> + '_ {
        self.samples.plugins.get(&id).into_iter().flat_map(|h| h.params().iter().filter(|p| p.automatable).map(|p| p.id))
    }

    /// The value set by hand (what plays where there is no automation).
    pub fn param_value(&self, target: Target, param: Param) -> f32 {
        if let Some((id, p)) = self.plugin_param(target, param) {
            return self.samples.plugins.get(&id).map_or(0.0, |h| h.value(p) as f32);
        }
        let mixer = self.mixer(target);
        match param {
            Param::Volume => mixer.gain,
            Param::Pan => mixer.pan,
            Param::Send(i) => match target {
                Target::Track(t) => self.project.tracks[t].sends.get(i).copied().unwrap_or(0.0),
                _ => 0.0,
            },
            Param::Device { device, param } => self.devices(target).get(device).map_or(0.0, |d| d.effect.get(param)),
            Param::Instrument(i) => match target {
                Target::Track(t) => self.project.tracks[t].instrument.get(i),
                _ => 0.0,
            },
            Param::Tempo => self.project.tempo as f32,
        }
    }

    /// Whether `param` has automation, and whether it is currently overridden.
    pub fn automation_state(&self, target: Target, param: Param) -> Option<bool> {
        let has_points = self.automation(target).iter().any(|l| l.param == param && !l.points.is_empty());
        has_points.then(|| self.overridden.contains(&(target, param)))
    }

    /// Value to display: the automated one while the transport plays, else the manual one.
    pub fn display_value(&self, target: Target, param: Param) -> f32 {
        if self.audio.is_playing() && self.automation_state(target, param) == Some(false) {
            let position = self.audio.position();
            if let Some(value) = self.automation(target).iter().find(|l| l.param == param).and_then(|l| l.value_at(position)) {
                return value;
            }
        }
        self.param_value(target, param)
    }

    /// Sets a parameter by hand. Moving an automated parameter overrides its automation.
    /// The time signature a clip plays in: on the Arrangement, where it starts;
    /// in the Session (where clips loop on their own), the song's first.
    pub fn clip_sig(&self, clip: ClipRef) -> engine::meter::TimeSig {
        let meter = &self.project.meter;
        match clip {
            ClipRef::Arrangement { track, index } => self.project.tracks.get(track).and_then(|t| t.arrangement.get(index)).map_or(meter.first(), |p| meter.sig_at(p.start)),
            ClipRef::Session { .. } => meter.first(),
        }
    }

    /// Puts the song in `meter` (its time signatures and changes).
    pub fn set_meter(&mut self, meter: engine::meter::Meter) {
        self.project.meter = meter;
        self.audio.send(Command::SetMeter(meter));
    }

    pub fn set_param(&mut self, target: Target, param: Param, value: f32) {
        self.touched(crate::midi_map::Control::Param { target, param });
        // Picking a control for MIDI learn sets it to itself: not a move (it would
        // override its automation).
        if self.picking() && self.param_value(target, param) == value {
            return;
        }
        if let Some((id, p)) = self.plugin_param(target, param) {
            if let Some(handle) = self.samples.plugins.get(&id) {
                handle.set(p, value as f64);
            }
            if self.automation_state(target, param) == Some(false) && self.overridden.insert((target, param)) {
                self.sync_automation(target);
            }
            return;
        }
        match param {
            Param::Volume => self.mixer_mut(target).gain = value.max(0.0),
            Param::Pan => self.mixer_mut(target).pan = value.clamp(-1.0, 1.0),
            Param::Send(i) => {
                if let Target::Track(t) = target {
                    if let Some(send) = self.project.tracks[t].sends.get_mut(i) {
                        *send = value.clamp(0.0, 1.0);
                    }
                    self.audio.send(Command::SetSend { track: t, send: i, amount: value.clamp(0.0, 1.0) });
                }
            }
            Param::Device { device, param } => {
                if let Some(d) = self.devices_mut(target).get_mut(device) {
                    d.effect.set(param, value);
                }
                self.update_device(target, device);
            }
            Param::Instrument(i) => {
                if let Target::Track(t) = target {
                    let instrument = &mut self.project.tracks[t].instrument;
                    instrument.set(i, value);
                    let kind = *instrument;
                    self.audio.send(Command::update_instrument(t, kind));
                }
            }
            Param::Tempo => {
                self.project.tempo = (value as f64).clamp(20.0, 999.0);
                self.audio.send(Command::SetTempo(self.project.tempo));
            }
        }
        if matches!(param, Param::Volume | Param::Pan) {
            self.sync_mixer(target);
        }
        if self.automation_state(target, param) == Some(false) && self.overridden.insert((target, param)) {
            self.sync_automation(target);
        }
    }

    /// Tells the user something in a window (a problem they must know about, not
    /// just a line in the status bar), and in the status bar too.
    pub fn notify(&mut self, title: &str, text: &str) {
        self.status = Some(text.to_string());
        self.notice = Some((title.to_string(), text.to_string()));
    }

    fn show_notice(&mut self, ctx: &egui::Context) {
        let Some((title, text)) = &self.notice else { return };
        let mut close = false;
        egui::Window::new(title.as_str()).collapsible(false).resizable(false).anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]).show(ctx, |ui| {
            ui.set_max_width(420.0);
            ui.label(text.as_str());
            ui.add_space(6.0);
            close = ui.button(tr("Aceptar")).clicked() || ui.input(|i| i.key_pressed(egui::Key::Enter) || i.key_pressed(egui::Key::Escape));
        });
        if close {
            self.notice = None;
        }
    }

    // ----- Edits ------------------------------------------------------------------

    /// Opens an instrument's editor window, closing any other one (they would
    /// stack on top of each other).
    pub fn open_instrument_editor(&mut self, editor: InstrumentEditor, track: usize) {
        self.kick_window = None;
        self.wave_window = None;
        self.poly_window = None;
        self.modular_window = None;
        let slot = match editor {
            InstrumentEditor::Kick => &mut self.kick_window,
            InstrumentEditor::Wave => &mut self.wave_window,
            InstrumentEditor::Poly => &mut self.poly_window,
            InstrumentEditor::Modular => &mut self.modular_window,
        };
        *slot = Some(track);
    }

    /// Opens one of the app's windows (settings, shortcuts, updates, export),
    /// closing the others: one at a time, in the middle.
    pub fn open_panel(&mut self, panel: Panel) {
        self.show_settings = panel == Panel::Settings;
        self.show_shortcuts = panel == Panel::Shortcuts;
        self.show_about = panel == Panel::About;
        self.guide.open = panel == Panel::Guide;
        self.versions.open = panel == Panel::Versions;
        self.mix.open = panel == Panel::Mix;
        self.arrange.open = panel == Panel::Arrange;
        self.updates.show = panel == Panel::Updates;
        self.export.open = panel == Panel::Export;
    }

    pub fn select_clip(&mut self, clip: ClipRef) {
        // Another clip (or another one where it was): the editor goes to its notes.
        if self.selected_clip != Some(clip) {
            self.piano_roll.recenter();
        }
        self.paste_slot = None;
        self.selected_clip = Some(clip);
        self.selected_clips.clear();
        self.selected_target = Target::Track(clip.track());
        self.detail = Detail::Clip;
    }

    /// An empty MIDI clip for `track`, named after it and as many bars long as
    /// the settings say (see `Settings::new_clip_bars`): in the Session, of the
    /// song's first signature; on the Arrangement from `start`, following the
    /// signature changes, and only up to the next clip there.
    pub fn new_midi_clip(&self, track: usize, start: Option<f64>) -> engine::model::MidiClip {
        let bars = self.settings.new_clip_bars.max(1);
        let meter = &self.project.meter;
        let t = &self.project.tracks[track];
        let length = match start {
            None => meter.first().bar() * bars as f64,
            Some(start) => {
                let next = t.arrangement.iter().filter(|c| c.start > start + 1e-9).map(|c| c.start).fold(f64::INFINITY, f64::min);
                (meter.add_bars(start, bars as i64) - start).min(next - start)
            }
        };
        engine::model::MidiClip::new(t.name.clone(), length, t.color)
    }

    pub fn set_clip(&mut self, track: usize, slot: usize, clip: Option<Clip>) {
        self.project.tracks[track].clips[slot] = clip;
        if self.selected_clip == Some(ClipRef::Session { track, slot }) && self.project.tracks[track].clips[slot].is_none() {
            self.selected_clip = None;
        }
        self.sync_clip(track, slot);
    }

    /// Deletes every selected clip.
    pub fn delete_selected_clip(&mut self) {
        let clips = self.clip_selection();
        self.delete_clips(&clips);
    }

    /// Duplicates every selected clip: below it in the session (in the next free
    /// slot), after it on the arrangement. Several arrangement clips go as a
    /// block, after the end of the whole selection. The copies end up selected.
    pub fn duplicate_selected_clip(&mut self) {
        let clips = self.clip_selection();
        if clips.len() <= 1 {
            return self.duplicate_clip();
        }
        let mut copies = Vec::new();
        // The arrangement's, all moved by the selection's length.
        let arranged: Vec<(usize, usize)> = clips.iter().filter_map(|c| match *c {
            ClipRef::Arrangement { track, index } => self.project.tracks.get(track)?.arrangement.get(index).map(|_| (track, index)),
            ClipRef::Session { .. } => None,
        }).collect();
        let placed: Vec<&engine::model::ArrangementClip> = arranged.iter().map(|&(t, i)| &self.project.tracks[t].arrangement[i]).collect();
        let start = placed.iter().map(|c| c.start).fold(f64::INFINITY, f64::min);
        let shift = placed.iter().map(|c| c.end()).fold(f64::NEG_INFINITY, f64::max) - start;
        let mut touched = Vec::new();
        for &(track, index) in &arranged {
            let lane = &mut self.project.tracks[track].arrangement;
            let mut copy = lane[index].clone();
            copy.start += shift;
            lane.push(copy);
            copies.push(ClipRef::Arrangement { track, index: lane.len() - 1 });
            if !touched.contains(&track) {
                touched.push(track);
            }
        }
        for track in touched {
            self.sync_arrangement(track);
        }
        for clip in clips.into_iter().filter(|c| matches!(c, ClipRef::Session { .. })) {
            self.selected_clip = Some(clip);
            self.duplicate_clip();
            if let Some(copy) = self.selected_clip.filter(|&c| c != clip) {
                copies.push(copy);
            }
        }
        self.set_clip_selection(copies);
    }

    fn duplicate_clip(&mut self) {
        match self.selected_clip {
            Some(ClipRef::Session { track, slot }) => {
                let free = (slot + 1..NUM_SCENES).find(|&s| self.project.tracks[track].clips[s].is_none());
                if let Some(target) = free {
                    let copy = self.project.tracks[track].clips[slot].clone();
                    self.project.tracks[track].follow[target] = self.project.tracks[track].follow[slot];
                    self.set_clip(track, target, copy);
                    self.select_clip(ClipRef::Session { track, slot: target });
                }
            }
            Some(ClipRef::Arrangement { track, index }) => {
                let lane = &mut self.project.tracks[track].arrangement;
                if let Some(original) = lane.get(index).cloned() {
                    let mut copy = original.clone();
                    copy.start = original.end();
                    lane.push(copy);
                    let index = lane.len() - 1;
                    self.sync_arrangement(track);
                    self.select_clip(ClipRef::Arrangement { track, index });
                }
            }
            None => {}
        }
    }

    /// Places a copy of a session clip at the end of the track's arrangement.
    pub fn copy_to_arrangement(&mut self, track: usize, slot: usize) {
        let meter = self.project.meter;
        let t = &mut self.project.tracks[track];
        let Some(clip) = t.clips[slot].clone() else { return };
        let start = meter.next_bar(t.arrangement_end());
        let length = clip.length().max(meter.bar_length_at(start));
        t.arrangement.push(engine::model::ArrangementClip { start, length, clip });
        self.sync_arrangement(track);
        self.status = Some(fill(tr("Clip copiado al Arrangement en el compás {}"), &[&(meter.bar_at(start).0 + 1)]));
    }

    pub fn add_device(&mut self, target: Target, device: Device) {
        let index = self.devices(target).len();
        let slot = ChainSlot::new(&device, self.audio.sample_rate());
        self.devices_mut(target).push(device);
        self.audio.send(Command::InsertDevice { target, index, slot });
        self.detail = Detail::Devices;
    }

    pub fn remove_device(&mut self, target: Target, index: usize) {
        if index < self.devices(target).len() {
            if let Effect::Plugin(id) = self.devices(target)[index].effect {
                self.capture_plugins();
                self.samples.plugins.remove(&id);
            }
            self.devices_mut(target).remove(index);
            self.audio.send(Command::RemoveDevice { target, index });
            // Lanes follow their device: drop the removed one's, shift the ones after it.
            let lanes = self.automation_mut(target);
            lanes.retain(|l| !matches!(l.param, Param::Device { device, .. } if device == index));
            for lane in lanes.iter_mut() {
                if let Param::Device { device, .. } = &mut lane.param {
                    if *device > index {
                        *device -= 1;
                    }
                }
            }
            self.sync_automation(target);
            self.clip_envelopes_follow(target, |device| match device.cmp(&index) {
                std::cmp::Ordering::Less => Some(device),
                std::cmp::Ordering::Equal => None,
                std::cmp::Ordering::Greater => Some(device - 1),
            });
            self.retarget(|t, param| match param {
                Param::Device { device, .. } if t == target && device == index => None,
                Param::Device { device, param } if t == target && device > index => Some((t, Param::Device { device: device - 1, param })),
                other => Some((t, other)),
            });
        }
    }

    /// The envelopes of a track's clips follow their devices through a change
    /// in its chain: `to` says where each device went (`None`: it is gone, and
    /// so are its envelopes).
    fn clip_envelopes_follow(&mut self, target: Target, to: impl Fn(usize) -> Option<usize>) {
        let Target::Track(track) = target else { return };
        let follow = |clip: &mut engine::model::Clip| {
            let before = clip.envelopes().to_vec();
            let lanes = clip.envelopes_mut();
            lanes.retain_mut(|lane| match &mut lane.param {
                Param::Device { device, .. } => to(*device).map(|new| *device = new).is_some(),
                _ => true,
            });
            *lanes != before
        };
        let Some(t) = self.project.tracks.get_mut(track) else { return };
        let slots: Vec<usize> = t.clips.iter_mut().enumerate().filter_map(|(slot, clip)| clip.as_mut().is_some_and(&follow).then_some(slot)).collect();
        let placed = t.arrangement.iter_mut().fold(false, |any, p| follow(&mut p.clip) || any);
        for slot in slots {
            self.sync_clip(track, slot);
        }
        if placed {
            self.sync_arrangement(track);
        }
    }

    pub fn update_device(&mut self, target: Target, index: usize) {
        if let Some(&device) = self.devices(target).get(index) {
            self.audio.send(Command::UpdateDevice { target, index, device });
        }
    }

    pub fn move_device(&mut self, target: Target, from: usize, to: usize) {
        let devices = self.devices_mut(target);
        if from < devices.len() && to < devices.len() {
            devices.swap(from, to);
            for lane in self.automation_mut(target).iter_mut() {
                if let Param::Device { device, .. } = &mut lane.param {
                    if *device == from {
                        *device = to;
                    } else if *device == to {
                        *device = from;
                    }
                }
            }
            self.sync_chain(target);
            self.sync_automation(target);
            let swap = |device: usize| if device == from { to } else if device == to { from } else { device };
            self.clip_envelopes_follow(target, |device| Some(swap(device)));
            self.retarget(|t, param| match param {
                Param::Device { device, param } if t == target => Some((t, Param::Device { device: swap(device), param })),
                other => Some((t, other)),
            });
        }
    }

    pub fn set_instrument(&mut self, track: usize, kind: InstrumentKind) {
        let previous = std::mem::replace(&mut self.project.tracks[track].instrument, kind);
        // A plugin replaced by something else: its instance goes (its state stays in the
        // project, for undo).
        if let InstrumentKind::Plugin(id) = previous {
            if kind != previous {
                self.capture_plugins();
                self.samples.plugins.remove(&id);
            }
        }
        if let InstrumentKind::Plugin(_) = kind {
            if kind != previous {
                // A plugin comes back (undo, presets): load it from its state.
                let sample_rate = self.audio.sample_rate();
                let command = sync::instrument_command(&self.project, track, kind, &mut self.samples, sample_rate);
                self.audio.send(command);
                self.show_sample_errors();
            }
            return;
        }
        if !previous.needs_rebuild(&kind) {
            self.audio.send(Command::update_instrument(track, kind));
        } else {
            let sample_rate = self.audio.sample_rate();
            self.audio.send(Command::set_instrument(track, kind, sample_rate));
        }
        if let InstrumentKind::Modular(after) = kind {
            self.sync_tables(track);
            let kinds_changed = match previous {
                InstrumentKind::Modular(before) => before.modules.map(|g| (g.kind, g.table)) != after.modules.map(|g| (g.kind, g.table)),
                _ => true,
            };
            if kinds_changed {
                self.sync_samples(track);
            }
        }
        if let Some(after) = kind.wave() {
            self.sync_tables(track);
            // The oscillators' files are sent as samples once their kind plays them.
            let kinds_changed = match previous.wave() {
                Some(before) => before.osc.map(|o| o.kind) != after.osc.map(|o| o.kind),
                None => true,
            };
            if kinds_changed {
                self.sync_samples(track);
            }
        }
        // Another instrument has other parameters: its automation no longer applies.
        if previous.label() != kind.label() {
            let target = Target::Track(track);
            self.automation_mut(target).retain(|l| !matches!(l.param, Param::Instrument(_)));
            self.sync_automation(target);
            // Nor what pointed at them: MIDI controllers, macros, the lane shown.
            self.retarget(|t, p| (!(t == target && matches!(p, Param::Instrument(_)))).then_some((t, p)));
            // Nor do its clips' envelopes of those parameters.
            let drop = |clip: &mut engine::model::Clip| {
                let lanes = clip.envelopes_mut();
                let before = lanes.len();
                lanes.retain(|l| !matches!(l.param, Param::Instrument(_)));
                lanes.len() != before
            };
            let t = &mut self.project.tracks[track];
            let slots: Vec<usize> = t.clips.iter_mut().enumerate().filter_map(|(slot, clip)| clip.as_mut().is_some_and(&drop).then_some(slot)).collect();
            let placed = t.arrangement.iter_mut().fold(false, |any, p| drop(&mut p.clip) || any);
            for slot in slots {
                self.sync_clip(track, slot);
            }
            if placed {
                self.sync_arrangement(track);
            }
        }
    }

    /// Sends the wavetables the track's wavetable synth reads (built-in or loaded).
    pub fn sync_tables(&mut self, track: usize) {
        let tables = sync::instrument_tables(&self.project.tracks[track], &mut self.samples);
        self.audio.send(Command::SetWavetables { track, tables });
        self.show_sample_errors();
    }


    /// The table an oscillator plays, if loaded (wavetable tracks always have theirs).
    pub fn cached_wavetable(&self, track: usize, osc: usize) -> Option<Arc<engine::wavetable::Wavetable>> {
        sync::cached_table_for(&self.project.tracks[track], osc, &self.samples)
    }

    /// Loads a wavetable file into oscillator `osc` of a wavetable synth.
    pub fn choose_wavetable(&mut self, track: usize, osc: usize) {
        let Some(path) = crate::files::pick_file(rfd::FileDialog::new().add_filter("Wavetable", &AUDIO_EXTENSIONS)) else { return };
        let path = path.to_string_lossy().into_owned();
        let table = self.samples.table(&path);
        if table.frames() == 0 || self.samples.errors.last().is_some() {
            self.show_sample_errors();
            return;
        }
        let kind = self.project.tracks[track].instrument;
        let Some(mut params) = kind.wave().copied() else { return };
        params.osc[osc].table = engine::model::WAVE_USER_TABLE;
        self.project.tracks[track].set_sample(osc, Some(path));
        self.set_instrument(track, kind.with_wave(params));
        self.status = Some(format!("Wavetable: {} ({} frames)", table.name, table.frames()));
    }

    /// Connects modulator `modulator` of a modular synth to parameter `dest` (depth 50 %).
    pub fn add_modular_target(&mut self, track: usize, modulator: usize, dest: usize) {
        use engine::model::ModTarget;
        let InstrumentKind::Modular(mut params) = self.project.tracks[track].instrument else { return };
        let name = params.param_name(dest);
        let targets = &mut params.modulators[modulator].targets;
        if targets.iter().any(|t| t.dest as usize == dest) {
            self.status = Some(fill(tr("Ya modula {}"), &[&name]));
            return;
        }
        let Some(free) = targets.iter().position(|t| t.dest == engine::model::MOD_NO_TARGET) else {
            self.status = Some(tr("Este modulador ya tiene 8 destinos").into());
            return;
        };
        targets[free] = ModTarget::new(dest, 0.5);
        self.set_instrument(track, InstrumentKind::Modular(params));
        self.status = Some(fill(tr("→ {} (50 %) · clic derecho en el knob para ajustar"), &[&name]));
    }

    /// Edits a modular synth's stack, moving the modules' files along with them.
    pub fn edit_stack(&mut self, track: usize, edit: crate::modular_ui::StackEdit) {
        use crate::modular_ui::StackEdit;
        use engine::model::MOD_MODULES;
        let InstrumentKind::Modular(mut params) = self.project.tracks[track].instrument else { return };
        let mut files: Vec<String> = (0..MOD_MODULES).map(|i| self.project.tracks[track].sample(i).unwrap_or_default().to_string()).collect();
        match edit {
            StackEdit::Insert(after, kind) => {
                let Some(at) = params.insert_module(after, engine::model::Module::new(kind)) else {
                    self.status = Some(fill(tr("La pila admite {} módulos"), &[&MOD_MODULES]));
                    return;
                };
                files.insert(at, String::new());
                files.truncate(MOD_MODULES);
            }
            StackEdit::Duplicate(i) => {
                let module = params.modules[i];
                let Some(at) = params.insert_module(Some(i), module) else { return };
                let file = files[i].clone();
                files.insert(at, file);
                files.truncate(MOD_MODULES);
            }
            StackEdit::Remove(i) => {
                params.remove_module(i);
                files.remove(i);
                files.push(String::new());
            }
            StackEdit::Move(i, up) => {
                let j = if up { i.checked_sub(1) } else { Some(i + 1).filter(|&j| j < MOD_MODULES && params.modules[j].kind != engine::model::ModuleKind::Empty) };
                let Some(j) = j else { return };
                params.swap_modules(i, j);
                files.swap(i, j);
            }
        }
        let t = &mut self.project.tracks[track];
        t.samples.clear();
        for (i, file) in files.into_iter().enumerate() {
            if !file.is_empty() {
                t.set_sample(i, Some(file));
            }
        }
        self.set_instrument(track, InstrumentKind::Modular(params));
        self.sync_samples(track);
        self.sync_tables(track);
    }

    /// Connects module `source`'s audio to `param` of module `target`.
    pub fn connect_audio(&mut self, track: usize, source: usize, target: usize, param: engine::model::AudioParam) {
        let InstrumentKind::Modular(mut params) = self.project.tracks[track].instrument else { return };
        if source == target {
            return;
        }
        match params.connect_audio(source, target, param) {
            Some(_) => {
                self.status = Some(format!("Audio {} → {} {} (50 %)", source + 1, target + 1, param.label()));
                self.set_instrument(track, InstrumentKind::Modular(params));
            }
            None => self.status = Some(tr("No quedan conexiones de audio libres").into()),
        }
    }

    /// Loads the audio or wavetable file a modular generator plays.
    pub fn choose_gen_file(&mut self, track: usize, g: usize) {
        let Some(path) = crate::files::pick_file(rfd::FileDialog::new().add_filter("Audio", &AUDIO_EXTENSIONS)) else { return };
        let path = path.to_string_lossy().into_owned();
        if self.sample(&path).frames() == 0 {
            return;
        }
        let InstrumentKind::Modular(mut params) = self.project.tracks[track].instrument else { return };
        if params.modules[g].kind == engine::model::ModuleKind::Wavetable {
            params.modules[g].table = engine::model::WAVE_USER_TABLE;
        }
        self.project.tracks[track].set_sample(g, Some(path));
        self.set_instrument(track, InstrumentKind::Modular(params));
        self.sync_samples(track);
        self.sync_tables(track);
    }

    /// Routes `source` to parameter `dest` in the first free matrix slot (50 %).
    pub fn add_modulation(&mut self, track: usize, source: engine::model::ModSource, dest: usize) {
        use engine::model::{ModSlot, WAVE_PARAMS};
        let kind = self.project.tracks[track].instrument;
        let Some(mut params) = kind.wave().copied() else { return };
        let name = WAVE_PARAMS.get(dest).map_or("?", |p| p.name);
        if params.matrix.iter().any(|s| s.source == source && s.dest as usize == dest) {
            self.status = Some(fill(tr("{} ya modula {}"), &[&source.label(), &name]));
            return;
        }
        let Some(slot) = params.matrix.iter().position(|s| s.source == engine::model::ModSource::None) else {
            self.status = Some(tr("La matriz de modulación está llena").into());
            return;
        };
        params.matrix[slot] = ModSlot { source, dest: dest as u8, amount: 0.5, bipolar: false };
        self.set_instrument(track, kind.with_wave(params));
        self.status = Some(fill(tr("{} → {} (50 %) · clic derecho en el knob para ajustar"), &[&source.label(), &name]));
    }

    /// Loads the audio file oscillator `osc` plays in sample, granular or spectral mode.
    pub fn choose_osc_sample(&mut self, track: usize, osc: usize) {
        let Some(path) = crate::files::pick_file(rfd::FileDialog::new().add_filter("Audio", &AUDIO_EXTENSIONS)) else { return };
        let path = path.to_string_lossy().into_owned();
        if self.sample(&path).frames() == 0 {
            return;
        }
        self.project.tracks[track].set_sample(osc, Some(path));
        self.sync_samples(track);
        self.sync_tables(track);
        self.status = Some(fill(tr("Muestra del oscilador: {}"), &[&self.project.tracks[track].shown_sample_name(osc).unwrap_or_default()]));
    }

    pub fn sync_samples(&mut self, track: usize) {
        let samples = sync::instrument_samples(&self.project.tracks[track], &mut self.samples);
        self.audio.send(Command::SetSamples { track, samples });
        self.show_sample_errors();
    }

    /// Loads files into consecutive sample slots of a sampler or drum rack, starting at `slot`.
    pub fn set_instrument_samples(&mut self, track: usize, slot: usize, paths: Vec<PathBuf>) {
        // Several files on a sampler: spread over the keyboard.
        if let InstrumentKind::Sampler(params) = self.project.tracks[track].instrument {
            if paths.len() > 1 {
                return self.load_multisample(track, paths);
            }
            if params.zone_count > 0 {
                // One file: back to a single sample over the whole keyboard.
                self.project.tracks[track].samples.clear();
                self.set_instrument(track, InstrumentKind::Sampler(engine::model::SamplerParams { zone_count: 0, zones: Default::default(), ..params }));
            }
        }
        let slots = match self.project.tracks[track].instrument {
            InstrumentKind::Sampler(_) | InstrumentKind::Kick(_) => 1,
            InstrumentKind::DrumRack(_) => RACK_PADS,
            _ => return,
        };
        let mut loaded = 0;
        for (slot, path) in (slot..slots).zip(paths) {
            let path = path.to_string_lossy().into_owned();
            if self.sample(&path).frames() == 0 {
                continue;
            }
            self.project.tracks[track].set_sample(slot, Some(path));
            loaded += 1;
        }
        if loaded > 0 {
            self.sync_samples(track);
            let name = self.project.tracks[track].shown_sample_name(slot).unwrap_or_default();
            self.status = Some(if loaded == 1 { fill(tr("Cargado: {}"), &[&name]) } else { fill(tr("{} muestras cargadas"), &[&loaded]) });
        }
    }

    pub fn clear_instrument_sample(&mut self, track: usize, slot: usize) {
        self.project.tracks[track].set_sample(slot, None);
        self.sync_samples(track);
    }

    pub fn choose_instrument_samples(&mut self, track: usize, slot: usize) {
        let dialog = rfd::FileDialog::new().add_filter("Audio", &AUDIO_EXTENSIONS);
        let paths = match self.project.tracks[track].instrument {
            InstrumentKind::DrumRack(_) | InstrumentKind::Sampler(_) => crate::files::pick_files(dialog),
            _ => crate::files::pick_file(dialog).map(|p| vec![p]),
        };
        if let Some(paths) = paths {
            self.set_instrument_samples(track, slot, paths);
        }
    }

    /// Fills a drum rack with the starter kit rendered from the drum machine.
    pub fn load_basic_kit(&mut self, track: usize) {
        match crate::kits::basic_kit(&crate::kits::kits_dir().join("Basic Kit")) {
            Ok((params, files)) => {
                self.set_instrument(track, InstrumentKind::DrumRack(params));
                self.project.tracks[track].samples = files;
                self.sync_samples(track);
                self.status = Some(tr("Kit básico cargado").into());
            }
            Err(error) => self.status = Some(error),
        }
    }

    /// Loads a preset's settings (and samples, for instruments that play them).
    pub fn apply_preset(&mut self, track: usize, preset: crate::presets::Preset) {
        // A factory sound it plays that isn't made yet is made now (a moment).
        if let Err(error) = crate::sampler_presets::make_missing(&crate::factory_sounds::root(), &preset.samples) {
            self.status = Some(error);
            return;
        }
        self.set_instrument(track, preset.instrument);
        if preset.instrument.uses_samples() {
            self.project.tracks[track].samples = preset.samples;
            self.sync_samples(track);
        }
        self.status = Some(format!("Preset: {}", preset.name));
    }

    /// Saves the track's instrument as a user preset named `name`.
    pub fn save_preset(&mut self, track: usize, name: String) {
        let t = &self.project.tracks[track];
        let samples = if t.instrument.uses_samples() { t.samples.clone() } else { Vec::new() };
        let preset = crate::presets::Preset { name, instrument: t.instrument, samples };
        self.status = Some(match crate::presets::save(&crate::presets::user_root(), &preset) {
            Ok(_) => fill(tr("Preset guardado: {}"), &[&preset.name]),
            Err(error) => error,
        });
    }

    pub fn delete_preset(&mut self, preset: &crate::presets::Preset) {
        self.status = Some(match crate::presets::delete(&crate::presets::user_root(), preset) {
            Ok(()) => fill(tr("Preset borrado: {}"), &[&preset.name]),
            Err(error) => error,
        });
    }

    /// Drum Pads sliced before they were marked (`Track::melodic`, #197),
    /// heard again from their slices as the project opens: a chord loop's
    /// count as harmony, a break's stay drums. Only Drum Pads whose pads are
    /// all slices of one sound (one folder of the project's «Trozos») and
    /// unmarked; at most their first 30 seconds are heard (the files are
    /// loaded to play anyway), so opening stays quick.
    fn mark_melodic_slices(&mut self) {
        const LISTEN: f64 = 30.0;
        for t in 0..self.project.tracks.len() {
            let track = &self.project.tracks[t];
            if !track.is_drums() || track.melodic {
                continue;
            }
            let files: Vec<String> = track.samples.iter().filter(|f| !f.is_empty()).cloned().collect();
            let Some(name) = sliced_from(&files) else { continue };
            let mut slices = Vec::with_capacity(files.len());
            for file in &files {
                let slice = self.sample(file);
                if slice.frames() == 0 {
                    break;
                }
                slices.push(slice);
            }
            if slices.len() != files.len() {
                continue;
            }
            let rate = slices[0].sample_rate;
            let (left, right): (Vec<f32>, Vec<f32>) = slices.iter().filter(|s| s.sample_rate == rate).flat_map(|s| s.left.iter().copied().zip(s.right.iter().copied())).unzip();
            let whole = Sample::from_channels(left, right, rate);
            self.project.tracks[t].melodic = crate::loop_key::melodic_slices(&whole, (0.0, whole.duration().min(LISTEN)), &name);
        }
    }

    /// A new folder for the slices of `name`, with the project's media.
    fn slices_dir(&self, name: &str) -> PathBuf {
        let base = self.media_dir(crate::library::SLICES);
        let clean: String = name.chars().map(|c| if c == '/' || c == ':' { '-' } else { c }).collect();
        (1..)
            .map(|n| base.join(if n == 1 { clean.clone() } else { format!("{clean} {n}") }))
            .find(|dir| !dir.exists())
            .expect("an unused folder name")
    }

    /// Slices a whole file into the drum rack on `track`, replacing its pads, and
    /// puts the clip that replays it in the first free session slot.
    pub fn slice_file_into(&mut self, track: usize) {
        let Some(path) = crate::files::pick_file(rfd::FileDialog::new().add_filter("Audio", &AUDIO_EXTENSIONS)) else { return };
        let sample = self.sample(&path.to_string_lossy());
        if sample.frames() == 0 {
            return;
        }
        let name = path.file_stem().map_or("Loop".into(), |s| s.to_string_lossy().into_owned());
        // Its tempo from its beats; a loop without clear ones by how long it is.
        let bpm = self
            .file_bpm(&path.to_string_lossy())
            .or_else(|| guess_loop_bpm(sample.duration(), self.project.tempo))
            .unwrap_or(self.project.tempo);
        let color = self.project.tracks[track].color;
        let region = (0.0, sample.duration());
        match crate::slicing::slice(&sample, region, bpm, self.slice_mode, self.slice_sensitivity, &name, &self.slices_dir(&name), color, self.project.key) {
            Ok((sliced, _)) => {
                let pads = crate::slicing::slices_text(sliced.clip.notes.len());
                self.set_instrument(track, InstrumentKind::DrumRack(sliced.params));
                self.project.tracks[track].samples = sliced.files;
                self.project.tracks[track].melodic = crate::loop_key::melodic_slices(&sample, region, &name);
                self.sync_samples(track);
                let free = (0..NUM_SCENES).find(|&s| self.project.tracks[track].clips[s].is_none());
                match free {
                    Some(slot) => {
                        self.set_clip(track, slot, Some(Clip::Midi(sliced.clip)));
                        self.status = Some(fill(tr("{}: {} a {} BPM, clip en la escena {}"), &[&name, &pads, &format!("{bpm:.1}"), &(slot + 1)]));
                    }
                    None => self.status = Some(fill(tr("{}: {} (no quedan slots libres para el clip)"), &[&name, &pads])),
                }
            }
            Err(error) => self.status = Some(error),
        }
    }

    /// Cuts an audio clip into a new drum rack track, with a MIDI clip in the same
    /// place that plays the slices in order (like "Slice to New MIDI Track").
    pub fn slice_clip(&mut self, clip_ref: ClipRef) {
        let Some(Clip::Audio(audio)) = self.clip(clip_ref).cloned() else { return };
        let sample = self.sample(&audio.sample);
        if sample.frames() == 0 {
            self.status = Some(tr("No se encuentra la muestra del clip").into());
            return;
        }
        let (region, bpm) = crate::slicing::clip_region(&audio, self.project.tempo);
        let mode = self.slice_mode;
        let dir = self.slices_dir(&audio.name);
        // The cuts edited by hand, if they are shown for this clip.
        let edited = self.show_cuts.then(|| self.cuts_for(clip_ref)).flatten();
        let key = self.project.key;
        let result = match &edited {
            Some(cuts) => crate::slicing::slice_at(&sample, region, bpm, cuts, &audio.name, &dir, audio.color, key).map(|s| (s, 0.0)),
            None => crate::slicing::slice(&sample, region, bpm, mode, self.slice_sensitivity, &audio.name, &dir, audio.color, key),
        };
        let (mut sliced, grid) = match result {
            Ok(result) => result,
            Err(error) => {
                self.status = Some(error);
                return;
            }
        };
        // As long as the audio clip, so the two loop together (the file may end
        // before the clip's last bar).
        sliced.clip.length = audio.length;
        sliced.params.tune = [audio.transpose; RACK_PADS];
        sliced.params.level = [engine::model::db_to_gain(audio.gain_db).min(1.0); RACK_PADS];
        let pads = crate::slicing::slices_text(sliced.clip.notes.len());
        let name = audio.name.clone();
        let melodic = crate::loop_key::melodic_slices(&sample, region, &name) && !std::path::Path::new(&audio.sample).file_stem().is_some_and(|f| crate::loop_key::is_drums(&f.to_string_lossy()));
        let midi = Clip::Midi(sliced.clip);
        let placed = match clip_ref {
            ClipRef::Arrangement { track, index } => self.project.tracks[track].arrangement.get(index).map(|a| (a.start, a.length)),
            ClipRef::Session { .. } => None,
        };
        let added = self.push_track(|_, color| {
            let mut track = Track::new(format!("{name} troceado"), color, InstrumentKind::DrumRack(sliced.params));
            track.samples = sliced.files;
            track.melodic = melodic;
            match (clip_ref, placed) {
                (ClipRef::Session { slot, .. }, _) => track.clips[slot] = Some(midi),
                (_, Some((start, length))) => track.arrangement.push(ArrangementClip { start, length, clip: midi }),
                _ => {}
            }
            track
        });
        let Some(track) = added else { return };
        self.select_clip(match clip_ref {
            ClipRef::Session { slot, .. } => ClipRef::Session { track, slot },
            ClipRef::Arrangement { .. } => ClipRef::Arrangement { track, index: 0 },
        });
        // Said only when the grid had to widen to fit the pads.
        self.status = Some(match mode {
            crate::slicing::SliceMode::Grid(asked) if edited.is_none() && grid > asked + 1e-9 => fill(
                tr("{}: {} en un Drum Pads nuevo (cada {}: a {} no caben en {} pads)"),
                &[&name, &pads, &crate::slicing::grid_label(grid), &crate::slicing::grid_label(asked), &RACK_PADS],
            ),
            _ => fill(tr("{}: {} en un Drum Pads nuevo"), &[&name, &pads]),
        });
    }

    fn push_track(&mut self, make: impl FnOnce(usize, [u8; 3]) -> Track) -> Option<usize> {
        let index = self.project.tracks.len();
        if index >= MAX_TRACKS {
            self.status = Some(fill(tr("Máximo de {} pistas"), &[&MAX_TRACKS]));
            return None;
        }
        let color = PALETTE[(index * 5 + 1) % PALETTE.len()];
        let before = self.project.clone();
        self.project.tracks.push(make(index, color));
        self.selected_target = Target::Track(index);
        // The others go on as they were.
        self.sync_from(&before);
        Some(index)
    }

    pub fn add_track(&mut self) {
        self.push_track(|i, color| Track::new(format!("{} MIDI", i + 1), color, InstrumentKind::Synth(SynthParams::default())));
    }

    pub fn add_audio_track(&mut self) -> Option<usize> {
        self.push_track(|i, color| Track::new_audio(format!("{} Audio", i + 1), color))
    }

    pub fn delete_track(&mut self, track: usize) {
        // A group goes with everything in it.
        let block = crate::groups::block(&self.project.tracks, track);
        if self.project.tracks.len() <= block.len() || track >= self.project.tracks.len() {
            return;
        }
        // Takes go by track number: it would land on another track.
        if self.recording_anything() {
            self.status = Some(tr("No se pueden eliminar pistas mientras se graba").into());
            return;
        }
        let ids = self.track_ids();
        self.project.tracks.drain(block);
        self.follow_tracks(&ids);
        crate::groups::normalize(&mut self.project.tracks);
        self.selected_clip = None;
        self.selected_target = Target::Track(track.min(self.project.tracks.len() - 1));
        self.sync_all();
    }

    pub fn duplicate_track(&mut self, track: usize) {
        // A group, with copies of everything in it, after it.
        let block = crate::groups::block(&self.project.tracks, track);
        if self.project.tracks.len() + block.len() > MAX_TRACKS {
            self.status = Some(fill(tr("Máximo de {} pistas"), &[&MAX_TRACKS]));
            return;
        }
        if self.recording_anything() {
            self.status = Some(tr("No se pueden duplicar pistas mientras se graba").into());
            return;
        }
        // A drum sound plays on one track only: a track taking one is
        // duplicated with the drums it takes it from.
        let originals: Vec<u32> = block.clone().map(|t| self.project.tracks[t].id).collect();
        if let Some(taker) = block.clone().map(|t| &self.project.tracks[t]).find(|t| t.sounds_from != 0 && t.audio_from.is_some_and(|id| !originals.contains(&id))) {
            let source = self.project.tracks.iter().find(|t| Some(t.id) == taker.audio_from).map_or(String::new(), |t| t.name.clone());
            self.status = Some(fill(tr("«{}» toca un sonido de «{}», que suena en una sola pista: duplica «{}» (o su grupo) con ella"), &[&taker.name, &source, &source]));
            return;
        }
        self.capture_plugins();
        let end = block.end;
        let mut copies: Vec<Track> = block.map(|t| self.copy_track(t)).collect();
        copies[0].name = format!("{} copia", copies[0].name);
        let at = end;
        let ids = self.track_ids();
        let count = copies.len();
        self.project.tracks.splice(at..at, copies);
        self.follow_tracks(&ids);
        // Inside the copy, what pointed at a track of the block (a drum sound,
        // a rumble, a sidechain) points at that track's copy.
        let copied: Vec<u32> = self.project.tracks[at..at + count].iter().map(|t| t.id).collect();
        let to_copy = |id: u32| originals.iter().position(|&o| o == id).map_or(id, |k| copied[k]);
        for track in &mut self.project.tracks[at..at + count] {
            track.audio_from = track.audio_from.map(to_copy);
            for device in &mut track.devices {
                if let Some(sidechain) = device.effect.sidechain_mut() {
                    *sidechain = sidechain.map(to_copy);
                }
                // A plugin's (its copy is an instance of its own).
                if let Effect::Plugin(id) = device.effect {
                    if let Some(plugin) = self.project.plugins.iter_mut().find(|p| p.id == id) {
                        plugin.sidechain = plugin.sidechain.map(to_copy);
                    }
                }
            }
        }
        self.selected_target = Target::Track(at);
        self.sync_all();
    }

    /// A copy of a track, with plugin instances of its own (from the same state).
    pub(crate) fn copy_track(&mut self, track: usize) -> Track {
        let mut copy = self.project.tracks[track].clone();
        let fresh = |project: &mut Project, id: PluginId| -> PluginId {
            let new = project.new_plugin_id();
            if let Some(mut plugin) = project.plugin(id).cloned() {
                plugin.id = new;
                project.plugins.push(plugin);
            }
            new
        };
        if let InstrumentKind::Plugin(id) = copy.instrument {
            copy.instrument = InstrumentKind::Plugin(fresh(&mut self.project, id));
        }
        for device in &mut copy.devices {
            if let Effect::Plugin(id) = device.effect {
                device.effect = Effect::Plugin(fresh(&mut self.project, id));
            }
        }
        copy
    }

    /// Returns tracks to their arrangement clips and re-enables overridden automation.
    pub fn back_to_arrangement(&mut self) {
        self.audio.send(Command::BackToArrangement);
        let targets: Vec<Target> = self.overridden.drain().map(|(target, _)| target).collect();
        for target in targets {
            self.sync_automation(target);
        }
    }

    pub fn back_to_arrangement_needed(&self) -> bool {
        !self.overridden.is_empty()
            || self.audio.state().is_some_and(|s| {
            s.tracks[..self.project.tracks.len()]
                .iter()
                .any(|t| !t.follows_arrangement.load(Ordering::Relaxed))
        })
    }

    // ----- Live input and recording ------------------------------------------------

    pub fn rescan_midi(&mut self) {
        self.midi = MidiInputs::default();
        self.midi = MidiInputs::connect(self.audio.live(), self.learn.shared.clone(), self.grids.inbox.clone());
        self.grids.connect();
        self.status = Some(match self.midi.names.len() {
            0 => tr("No hay dispositivos MIDI conectados").into(),
            1 => fill(tr("1 dispositivo MIDI: {}"), &[&self.midi.names.join(", ")]),
            n => fill(tr("{} dispositivos MIDI: {}"), &[&n, &self.midi.names.join(", ")]),
        });
    }

    pub fn toggle_keyboard(&mut self) {
        let live = self.audio.live();
        self.keyboard.toggle(live.as_ref());
    }

    pub fn toggle_arm(&mut self, track: usize) {
        if self.project.tracks[track].is_group() {
            self.status = Some(tr("Un grupo no graba: arma las pistas que tiene dentro").into());
            return;
        }
        // Disarmed in the middle of a take: the track keeps what it has
        // recorded so far (it would be lost: the take's end skips it).
        if self.project.tracks[track].armed && self.project.tracks[track].is_audio() {
            let passes = self.recorder.passes_so_far(self.project.punch());
            if !passes.is_empty() {
                let looped = self.project.loop_enabled.then_some((self.project.loop_start, self.project.loop_end));
                self.land_audio_take(track, &passes, looped);
            }
        }
        let t = &mut self.project.tracks[track];
        t.armed = !t.armed;
        let (armed, audio) = (t.armed, t.is_audio());
        self.audio.send(Command::SetArm { track, armed });
        if armed && audio {
            self.capture_failed = false;
            self.ensure_capture();
        }
        self.sync_monitor(track);
    }

    /// Sets when an audio track plays its input.
    pub fn set_monitor(&mut self, track: usize, monitor: crate::project::Monitor) {
        let Some(t) = self.project.tracks.get_mut(track) else { return };
        t.monitor = monitor;
        self.status = Some(monitor.hint().into());
        if t.monitors() {
            self.capture_failed = false;
            self.ensure_capture();
        }
        self.sync_monitor(track);
    }

    /// Sets the channels of the audio input an audio track hears and records.
    pub fn set_input_channels(&mut self, track: usize, input: engine::InputChannels) {
        let Some(t) = self.project.tracks.get_mut(track) else { return };
        if t.input == input {
            return;
        }
        t.input = input;
        self.status = Some(if input.stereo {
            fill(tr("«{}» oye y graba las entradas {} (estéreo)"), &[&t.name, &input.label()])
        } else {
            fill(tr("«{}» oye y graba la entrada {} (mono, en el centro)"), &[&t.name, &input.label()])
        });
        self.sync_monitor(track);
    }

    /// The inputs an audio track can choose from: the open input's, or a
    /// pair and its two (with the track's own, if it is further on).
    pub fn input_choices(&self, track: usize) -> Vec<engine::InputChannels> {
        let current = self.project.tracks.get(track).map(|t| t.input).unwrap_or_default();
        let mut choices = engine::InputChannels::choices(self.capture.as_ref().map_or(2, |c| c.channels()));
        if !choices.contains(&current) {
            choices.push(current);
        }
        choices
    }

    fn sync_monitor(&mut self, track: usize) {
        let Some(t) = self.project.tracks.get(track) else { return };
        let on = t.monitors() && t.frozen.is_none();
        self.audio.send(Command::SetMonitor { track, on, input: t.input });
    }

    /// Opens the audio input (macOS asks for microphone permission the first time).
    pub(crate) fn ensure_capture(&mut self) -> bool {
        if self.capture.is_some() {
            return true;
        }
        let Some(state) = self.audio.state() else { return false };
        match InputCapture::open(state, &self.settings.audio) {
            Ok(mut capture) => {
                self.status = Some(fill(tr("Entrada de audio: {}"), &[&capture.device_name()]));
                // The engine resamples it if the input runs at another rate than the output.
                if let Some(monitor) = capture.take_monitor() {
                    self.audio.send(Command::SetMonitorInput(Some(Box::new(monitor))));
                }
                self.capture = Some(capture);
                true
            }
            Err(error) => {
                self.status = Some(fill(tr("No se pudo abrir la entrada de audio: {}"), &[&error]));
                self.capture_failed = true;
                false
            }
        }
    }

    /// Keeps the input flowing while audio tracks are armed; closes it otherwise.
    fn pump_capture(&mut self) {
        let wanted = self.voice.enabled
            || self.project.tracks.iter().any(|t| (t.armed && t.is_audio()) || t.monitors())
            || self.recorder.session.iter().any(|take| self.project.tracks.get(take.track).is_some_and(|t| t.is_audio()));
        if !wanted {
            if self.capture.take().is_some() {
                self.audio.send(Command::SetMonitorInput(None));
            }
            return;
        }
        // A project opened with tracks that monitor: open the input for them (once).
        if self.capture.is_none() && !self.capture_failed && self.project.tracks.iter().any(|t| t.monitors()) {
            self.ensure_capture();
        }
        let keep_all = !self.recorder.session.is_empty() || self.recorder.arrangement.is_some();
        let recordings = self.recordings_dir();
        if let Some(capture) = &mut self.capture {
            // While recording, the input is also copied to the disk as it comes.
            match (keep_all, capture.safety_path().is_some()) {
                (true, false) => {
                    if let Err(e) = capture.start_safety(&recordings) {
                        crate::logs::note(&e);
                    }
                }
                // A take that could not be written: the copy is all there is of it.
                (false, true) if self.take_failed => {
                    self.take_failed = false;
                    if let Some(kept) = capture.keep_safety() {
                        self.status = Some(fill(tr("No se pudo guardar la toma: la grabación entera queda en {}"), &[&kept.display()]));
                    }
                }
                (false, true) => capture.finish_safety(),
                _ => {}
            }
            capture.pump(keep_all);
            let lost = capture.take_lost();
            if lost > 0 {
                let seconds = format!("{:.1}", lost as f64 / capture.sample_rate() as f64);
                self.status = Some(fill(tr("Pulse estuvo demasiado tiempo sin atender la entrada de audio: faltan {} s en la toma (quedan en silencio)"), &[&seconds]));
            }
        }
    }

    /// Where the project keeps media of `kind` (see `library`): its folder's
    /// `Samples/`, or Pulse's `Sin guardar/` until it is saved.
    pub(crate) fn media_dir(&self, kind: &str) -> PathBuf {
        crate::library::media_dir(self.file.as_deref(), kind)
    }

    /// Folder for recorded takes.
    pub(crate) fn recordings_dir(&self) -> PathBuf {
        self.media_dir(crate::library::RECORDINGS)
    }

    /// Cuts `beats` of input starting at `start` (transport beats) into a new audio clip.
    fn audio_take(&mut self, track: usize, start: f64, beats: f64) -> Option<AudioClip> {
        let (left, right, _) = self.take_audio(track, start, beats, 0)?;
        self.save_take(track, left, right, start, beats)
    }

    /// Sends the playhead to `beat`. In the middle of a take over the
    /// Arrangement, what was recorded so far stays where it was played and the
    /// take goes on from there.
    pub fn seek(&mut self, beat: f64) {
        if let Some(state) = self.audio.state() {
            if state.arrangement_recording.load(Ordering::Relaxed) {
                self.recorder.jump(state.position(), beat);
            }
        }
        self.audio.send(Command::SetPosition(beat));
    }

    /// The clips of an audio recording with no loop: one, or one for each
    /// stretch between the times the playhead was moved.
    fn stretch_takes(&mut self, track: usize, passes: &[(f64, f64)]) -> Vec<ArrangementClip> {
        let mut clips = Vec::new();
        let mut after = 0;
        for &(from, to) in passes {
            let beats = ((to - from) * 4.0).round() / 4.0;
            if beats <= 0.0 {
                continue;
            }
            let Some((left, right, rendered)) = self.take_audio(track, from, beats, after) else { continue };
            // A stretch over beats already played is looked for after them.
            after = rendered + self.take_frames(from, to) as u64;
            if let Some(clip) = self.save_take(track, left, right, from, beats) {
                clips.push(ArrangementClip { start: from, length: beats, clip: Clip::Audio(clip) });
            }
        }
        clips
    }

    /// The input `track` listens to, played while `beats` from `start` were
    /// heard, from input frame `after` on, and the frame (before latency) where
    /// `start` was rendered.
    fn take_audio(&self, track: usize, start: f64, beats: f64, after: u64) -> Option<(Vec<f32>, Vec<f32>, u64)> {
        let capture = self.capture.as_ref()?;
        let rate = capture.sample_rate();
        // The take is what was played while `start` was heard: the input got it this
        // much later than the engine rendered that beat.
        let latency = self.audio.state().map_or(0.0, |s| s.output_latency()) + capture.latency() + self.settings.record_offset_ms as f64 / 1000.0;
        let rendered = capture.frame_at_beat_after(start, after)?;
        let first = (rendered as i64 + (latency * rate as f64).round() as i64).max(0) as u64;
        let input = self.project.tracks.get(track).map(|t| t.input).unwrap_or_default();
        let (left, right) = capture.extract(first, self.take_frames(start, start + beats), input);
        Some((left, right, rendered))
    }

    /// The tempo automation the song plays with, if any.
    fn tempo_lane(&self) -> Option<&engine::model::AutomationLane> {
        let lane = self.project.master.automation.iter().find(|l| l.param == Param::Tempo && !l.points.is_empty())?;
        (!self.overridden.contains(&(Target::Master, Param::Tempo))).then_some(lane)
    }

    /// How long the beats `from..to` of the song take to play, in seconds.
    fn take_seconds(&self, from: f64, to: f64) -> f64 {
        match self.tempo_lane() {
            Some(lane) => engine::seconds_between(lane, from, to),
            None => (to - from) * 60.0 / self.project.tempo,
        }
    }

    /// Input frames played while the beats `from..to` were heard.
    fn take_frames(&self, from: f64, to: f64) -> usize {
        let rate = self.capture.as_ref().map_or(48_000.0, |c| c.sample_rate());
        (self.take_seconds(from, to) * rate as f64).round() as usize
    }

    /// The tempo a take over `beats` from `start` was played at, and, where
    /// the tempo automation moved it on the way, the file's time at each beat
    /// (its warp markers: the take stays on the beats it was played on).
    fn take_tempo(&self, start: f64, beats: f64) -> (f64, Vec<engine::model::WarpMarker>) {
        let whole = self.take_seconds(start, start + beats);
        if self.tempo_lane().is_none() || whole <= 0.0 {
            return (self.project.tempo, Vec::new());
        }
        let tempo = beats * 60.0 / whole;
        let markers: Vec<_> = (0..=beats.ceil() as usize).map(|k| (k as f64).min(beats)).map(|beat| engine::model::WarpMarker { beat, seconds: self.take_seconds(start, start + beat) }).collect();
        let steady = markers.iter().all(|m| (m.seconds - m.beat * 60.0 / tempo).abs() < 1e-5);
        (tempo, if steady { Vec::new() } else { markers })
    }

    /// Writes a take to the recordings folder and makes it a clip of `beats`
    /// (played from beat `start` of the song).
    fn save_take(&mut self, track: usize, left: Vec<f32>, right: Vec<f32>, start: f64, beats: f64) -> Option<AudioClip> {
        let (tempo, warp_markers) = self.take_tempo(start, beats);
        let rate = self.capture.as_ref()?.sample_rate();
        let dir = self.recordings_dir();
        if let Err(e) = std::fs::create_dir_all(&dir) {
            self.status = Some(fill(tr("No se pudo crear {}: {}"), &[&dir.display(), &e]));
            return None;
        }
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        // Takes of one loop recording are written in the same second: each
        // claims its name (`base 2`, `base 3`…), so two at once never share one.
        let base = format!("{} {stamp}", crate::files::safe_name(&self.project.tracks[track].name));
        let path = crate::library::claim(&dir.join(format!("{base}.wav")));
        let name = path.file_stem().map_or(base, |s| s.to_string_lossy().into_owned());
        if let Err(error) = write_wav(&path, &left, &right, rate) {
            let _ = std::fs::remove_file(&path);
            self.status = Some(error);
            self.take_failed = true;
            return None;
        }
        let key = path.to_string_lossy().into_owned();
        self.samples.insert(key.clone(), Arc::new(Sample::from_channels(left, right, rate)));
        Some(AudioClip { aligned: true, clean: true, hard_start: false, seamless: false, hard_laps: false, fades: Default::default(),
            envelopes: Vec::new(),
            name,
            color: self.project.tracks[track].color,
            sample: key,
            length: beats,
            offset: 0.0,
            // Recorded at the song's tempo; Stretch keeps the pitch if the tempo changes later.
            warp: WarpMode::Stretch,
            original_bpm: tempo,
            warp_markers,
            key: None,
            takes: Vec::new(),
            gain_db: 0.0,
            transpose: 0.0, muted: false,
        })
    }

    /// Plays take `k` of a loop recording's clip.
    pub fn choose_take(&mut self, track: usize, index: usize, k: usize) {
        let Some(placed) = self.project.tracks.get_mut(track).and_then(|t| t.arrangement.get_mut(index)) else { return };
        let Clip::Audio(audio) = &mut placed.clip else { return };
        let Some(take) = audio.takes.get(k).cloned() else { return };
        audio.sample = take;
        audio.name = format!("Toma {}", k + 1);
        self.sync_arrangement(track);
        self.status = Some(fill(tr("Suena la toma {}"), &[&(k + 1)]));
    }

    /// The clips of an audio recording over the loop: each pass is a take of the
    /// loop (silent where the pass did not play), the last one playing; what was
    /// played before the loop is a clip of its own.
    fn loop_takes(&mut self, track: usize, passes: &[(f64, f64)], (loop_start, loop_end): (f64, f64)) -> Vec<ArrangementClip> {
        let mut clips = Vec::new();
        let mut takes: Vec<AudioClip> = Vec::new();
        let mut after = 0;
        for &(from, to) in passes {
            if to - from <= 1e-6 {
                continue;
            }
            let Some((left, right, rendered)) = self.take_audio(track, from, to - from, after) else { continue };
            // The next pass is looked for from where this one ended (the markers
            // across the wrap don't count, so landing a block off is harmless).
            after = rendered + self.take_frames(from, to) as u64;
            let mut skip = 0;
            if from < loop_start - 1e-6 {
                skip = self.take_frames(from, loop_start).min(left.len());
                let beats = loop_start - from;
                if let Some(clip) = self.save_take(track, left[..skip].to_vec(), right[..skip].to_vec(), from, beats) {
                    clips.push(ArrangementClip { start: from, length: beats, clip: Clip::Audio(clip) });
                }
            }
            let begin = from.max(loop_start);
            // Too little of the loop to be a take (stopped right after it wrapped).
            if to - begin < 0.5 {
                continue;
            }
            let frames = self.take_frames(loop_start, loop_end);
            let offset = self.take_frames(loop_start, begin).min(frames);
            let (mut l, mut r) = (vec![0.0; frames], vec![0.0; frames]);
            let n = (left.len() - skip).min(frames - offset);
            l[offset..offset + n].copy_from_slice(&left[skip..skip + n]);
            r[offset..offset + n].copy_from_slice(&right[skip..skip + n]);
            if let Some(clip) = self.save_take(track, l, r, loop_start, loop_end - loop_start) {
                takes.push(clip);
            }
        }
        if let Some(mut last) = takes.pop() {
            if !takes.is_empty() {
                takes.push(last.clone());
                last.takes = takes.iter().map(|t| t.sample.clone()).collect();
                last.name = format!("Toma {}", last.takes.len());
            }
            clips.push(ArrangementClip { start: loop_start, length: loop_end - loop_start, clip: Clip::Audio(last) });
        }
        clips
    }

    /// Records a new clip into an empty session slot, starting at the next launch boundary.
    pub fn record_slot(&mut self, track: usize, slot: usize) {
        if self.project.tracks[track].is_audio() && !self.ensure_capture() {
            return;
        }
        if !self.project.tracks[track].armed {
            self.toggle_arm(track);
        }
        self.recorder.start_session(track, slot);
        self.selected_target = Target::Track(track);
        self.audio.send(Command::RecordClip { track, slot });
    }

    pub fn stop_session_recording(&mut self, track: usize) {
        let position = self.audio.position();
        self.recorder.stop_session(track, position);
        self.audio.send(Command::StopRecording(track));
    }

    pub fn is_arrangement_recording(&self) -> bool {
        self.recorder.arrangement.is_some()
    }

    /// Starts or stops recording armed tracks onto the arrangement.
    pub fn toggle_arrangement_record(&mut self) {
        if self.recorder.arrangement.is_some() {
            self.audio.send(Command::SetArrangementRecord(false));
            return;
        }
        // Nothing armed: the selected tracks are, as in Live (unless session clips
        // are playing: recording them onto the arrangement is enough).
        let session_playing = self.audio.state().is_some_and(|s| (0..self.project.tracks.len()).any(|t| s.tracks[t].playing.load(Ordering::Relaxed) != engine::NONE));
        if !self.project.tracks.iter().any(|t| t.armed) && !session_playing {
            let selection = self.track_selection();
            if selection.is_empty() {
                self.status = Some(tr("Selecciona una pista (o ármala con su botón ●) para grabar en ella").into());
                return;
            }
            for t in selection {
                self.toggle_arm(t);
            }
        }
        if self.project.tracks.iter().any(|t| t.armed && t.is_audio()) && !self.ensure_capture() {
            return;
        }
        self.recorder.start_arrangement(self.audio.position());
        self.start_session_capture(self.audio.position());
        if self.settings.automation_arm {
            self.start_automation_take();
        }
        self.audio.send(Command::SetArrangementRecord(true));
        self.audio.send(Command::Play);
        let meter = self.project.meter;
        let bar = |beat: f64| crate::transport::bars_label(crate::transport::bars_between(&meter, 0.0, beat) + 1.0).trim_end_matches(" c.").to_string();
        match self.project.punch() {
            (Some(i), Some(o)) => self.status = Some(fill(tr("Punch: graba del compás {} al {}"), &[&bar(i), &bar(o)])),
            (Some(i), None) => self.status = Some(fill(tr("Punch in: empieza a grabar en el compás {}"), &[&bar(i)])),
            (None, Some(o)) => self.status = Some(fill(tr("Punch out: deja de grabar en el compás {}"), &[&bar(o)])),
            (None, None) => {}
        }
    }

    /// Snaps recorded note starts to the record quantization grid, if one is set.
    /// The grid is the song's, so a take that began off the beat still lands on it.
    fn quantize_take(&self, notes: Vec<engine::model::Note>, start: f64, length: f64) -> Vec<engine::model::Note> {
        let Some(grid) = self.project.record_quantize else { return notes };
        let mut absolute: Vec<_> = notes.into_iter().map(|n| engine::model::Note { start: n.start + start, ..n }).collect();
        let all: Vec<usize> = (0..absolute.len()).collect();
        crate::note_edit::quantize(&mut absolute, &all, grid, 1.0, false, start + length);
        absolute
            .into_iter()
            .map(|n| engine::model::Note { start: (n.start - start).max(0.0), ..n })
            .filter(|n| n.start < length)
            .collect()
    }

    /// Live input follows the selected track when no track is armed.
    fn update_input_track(&mut self) {
        // A group has no instrument to play.
        let desired = match self.selected_target {
            Target::Track(t) if !self.project.tracks.get(t).is_some_and(|t| t.is_group()) => Some(t),
            _ => None,
        };
        if self.input_track != Some(desired) {
            self.audio.send(Command::SetInputTrack(desired));
            self.input_track = Some(desired);
        }
    }

    pub(crate) fn update_recording(&mut self) {
        let Some(state) = self.audio.state() else { return };
        self.pump_capture();
        let punch = self.project.punch();
        let position = state.position();
        let inside = punch.0.is_none_or(|p| position >= p) && punch.1.is_none_or(|p| position < p);
        if self.automation_take.is_some() && state.arrangement_recording.load(Ordering::Relaxed) && inside {
            self.record_automation(position);
        }
        // Past the punch-out (the loop not playing, or it would have jumped back):
        // recording stops, playback goes on.
        if let (Some(out), Some(take)) = (punch.1, self.recorder.arrangement.as_mut()) {
            if position >= out && !take.punched_out && !self.project.loop_enabled && state.arrangement_recording.load(Ordering::Relaxed) {
                take.punched_out = true;
                self.audio.send(Command::SetArrangementRecord(false));
            }
        }
        // Notes were played while hearing what the engine rendered a moment before.
        let lag = state.output_latency() * self.project.tempo / 60.0;
        let notes: Vec<_> = self.audio.take_recorded().into_iter().map(|n| engine::RecordedNote { start: (n.start - lag).max(0.0), ..n }).collect();
        let controls: Vec<_> = self.audio.take_recorded_controls().into_iter().map(|c| engine::RecordedControl { beat: (c.beat - lag).max(0.0), ..c }).collect();
        self.recorder.add_controls(controls);
        let armed: Vec<bool> = self.project.tracks.iter().map(|t| t.armed && !t.is_audio()).collect();
        let looped = self.project.loop_enabled.then_some((self.project.loop_start, self.project.loop_end));
        if state.arrangement_recording.load(Ordering::Relaxed) {
            self.follow_session_capture(&state);
        }
        let meter = self.project.meter;
        let midi: Vec<bool> = self.project.tracks.iter().map(|t| !t.is_audio()).collect();
        let finished = self.recorder.update(notes, &state, &armed, &midi, looped, punch, &meter);
        let recording: Vec<(usize, usize, f64)> = self
            .recorder
            .session
            .iter()
            .filter(|take| state.tracks[take.track].recording.load(Ordering::Relaxed) == take.slot as i32)
            .filter_map(|take| take.start.map(|start| (take.track, take.slot, start)))
            .collect();
        self.record_clip_automation(state.position(), &recording);
        for take in finished {
            match take {
                Finished::Session { track, slot, start, length, notes, controls } => {
                    let Some(t) = self.project.tracks.get(track) else { continue };
                    let audio = t.is_audio();
                    // Its slot filled meanwhile (a clip pasted or dragged
                    // there): the take goes to the nearest free one.
                    let free = (slot..t.clips.len()).chain((0..slot).rev()).find(|&s| t.clips[s].is_none());
                    let envelopes = self.take_clip_envelopes(track, slot, length);
                    let Some(slot) = free else {
                        self.status = Some(fill(tr("«{}» no tiene slots libres: la toma no se guardó"), &[&self.project.tracks[track].name]));
                        // An audio take's input is still in its copy on the disk.
                        self.take_failed |= audio;
                        continue;
                    };
                    let moved = envelopes.len();
                    if audio {
                        if let Some(mut clip) = self.audio_take(track, start, length) {
                            clip.envelopes = envelopes;
                            self.set_clip(track, slot, Some(Clip::Audio(clip)));
                            self.select_clip(ClipRef::Session { track, slot });
                            self.status = Some(fill(tr("Toma de audio guardada en {}"), &[&self.recordings_dir().display()]));
                        }
                        continue;
                    }
                    let count = notes.len();
                    let notes = self.quantize_take(notes, start, length);
                    let expression = crate::expression::expression_note(&controls);
                    self.show_recorded_expression(&controls);
                    let t = &self.project.tracks[track];
                    let clip = MidiClip { name: format!("Toma {}", slot + 1), length, notes, color: t.color, envelopes, groove: None, muted: false, controls };
                    self.set_clip(track, slot, Some(Clip::Midi(clip)));
                    self.select_clip(ClipRef::Session { track, slot });
                    let name = &self.project.tracks[track].name;
                    self.status = Some(match moved {
                        0 => fill(tr("Grabadas {} notas{} en {}"), &[&count, &expression, name]),
                        1 => fill(tr("Grabadas {} notas{} y la automatización de 1 control en {}"), &[&count, &expression, name]),
                        n => fill(tr("Grabadas {} notas{} y la automatización de {} controles en {}"), &[&count, &expression, &n, name]),
                    });
                }
                Finished::Arrangement { track, start, length, notes, controls } => {
                    let notes = self.quantize_take(notes, start, length);
                    let expression = crate::expression::expression_note(&controls);
                    self.show_recorded_expression(&controls);
                    let tempo = self.project.tempo;
                    let Some(t) = self.project.tracks.get_mut(track) else { continue };
                    let count = notes.len();
                    // The take goes over what was there, as an audio take does.
                    crate::session_rec::clear(&mut t.arrangement, start, start + length, tempo);
                    let clip = MidiClip { name: "Toma".into(), length, notes, color: t.color, envelopes: Vec::new(), groove: None, muted: false, controls };
                    t.arrangement.push(ArrangementClip { start, length, clip: Clip::Midi(clip) });
                    let index = t.arrangement.len() - 1;
                    self.sync_arrangement(track);
                    self.select_clip(ClipRef::Arrangement { track, index });
                    self.status = Some(fill(tr("Grabadas {} notas{} en el Arrangement"), &[&count, &expression]));
                }
                Finished::ArrangementEnded { passes } => {
                    let clips = self.finish_session_capture();
                    if clips > 0 {
                        self.status = Some(match clips {
                            1 => tr("Grabado 1 clip de Session en el Arrangement").to_string(),
                            n => fill(tr("Grabados {} clips de Session en el Arrangement"), &[&n]),
                        });
                    }
                    let moved = self.finish_automation_take();
                    if moved > 0 {
                        self.status = Some(match moved {
                            1 => tr("Grabada la automatización de 1 control").to_string(),
                            n => fill(tr("Grabada la automatización de {} controles"), &[&n]),
                        });
                    }
                    // Nothing between the punch-in and the punch-out.
                    if passes.is_empty() {
                        continue;
                    }
                    let tracks: Vec<usize> = (0..self.project.tracks.len())
                        .filter(|&t| self.project.tracks[t].armed && self.project.tracks[t].is_audio())
                        .collect();
                    for track in tracks {
                        self.land_audio_take(track, &passes, looped);
                    }
                }
                Finished::Cancelled => {}
            }
        }
    }

    /// Puts what an audio track recorded over `passes` of the Arrangement on
    /// its lane, one clip per stretch (a clip with its takes over the loop).
    fn land_audio_take(&mut self, track: usize, passes: &[(f64, f64)], looped: Option<(f64, f64)>) {
        let clips = match looped {
            Some(region) if passes.len() > 1 => self.loop_takes(track, passes, region),
            _ => self.stretch_takes(track, passes),
        };
        let Some(last) = clips.last() else { return };
        let takes = match &last.clip {
            Clip::Audio(a) => a.takes.len(),
            Clip::Midi(_) => 0,
        };
        let tempo = self.project.tempo;
        let lane = &mut self.project.tracks[track].arrangement;
        // The take goes over what was there: it would sound under it.
        for clip in &clips {
            crate::session_rec::clear(lane, clip.start, clip.end(), tempo);
        }
        lane.extend(clips);
        let index = lane.len() - 1;
        self.sync_arrangement(track);
        self.select_clip(ClipRef::Arrangement { track, index });
        if takes > 1 {
            self.arrangement.takes.insert(track);
        }
        self.status = Some(if takes > 1 {
            fill(tr("{} tomas grabadas en el loop: arrastra en sus filas para quedarte con lo mejor de cada una"), &[&takes])
        } else {
            fill(tr("Toma de audio guardada en {}"), &[&self.recordings_dir().display()])
        });
    }

    pub fn toggle_play(&mut self) {
        let command = if self.audio.is_playing() { Command::Stop } else { Command::Play };
        self.audio.send(command);
    }

    // ----- History and files -----------------------------------------------------

    pub fn can_undo(&self) -> bool {
        self.history.can_undo()
    }

    pub fn can_redo(&self) -> bool {
        self.history.can_redo()
    }

    pub fn undo(&mut self) {
        self.step_history(false);
    }

    pub fn redo(&mut self) {
        self.step_history(true);
    }

    fn step_history(&mut self, redo: bool) {
        // The step left behind keeps its plugins as they are now.
        self.capture_plugins();
        let before = self.project.clone();
        let step = |history: &mut History, project: &mut Project, redo: bool| if redo { history.redo(project) } else { history.undo(project) };
        if !step(&mut self.history, &mut self.project, redo) {
            return;
        }
        // Takes go by track number: with other tracks, one going on would
        // land on another. The step is taken back.
        if self.recording_anything() && !before.tracks.iter().map(|t| t.id).eq(self.project.tracks.iter().map(|t| t.id)) {
            step(&mut self.history, &mut self.project, !redo);
            self.status = Some(if redo { tr("No se puede rehacer un cambio de pistas mientras se graba") } else { tr("No se puede deshacer un cambio de pistas mientras se graba") }.into());
            return;
        }
        // A plugin that comes back is as it was left when it went, not as
        // it was when the step was taken (a state is kept only now and then).
        for plugin in &mut self.project.plugins {
            if !self.samples.plugins.contains_key(&plugin.id) {
                if let Some(left) = before.plugins.iter().find(|p| p.id == plugin.id) {
                    plugin.state = left.state.clone();
                }
            }
        }
        // The lanes' heights are the view's: they stay as they are.
        self.project.take_heights(&before);
        self.after_project_replaced(Some(&before));
    }

    /// After undo, redo or going back to a version: what is selected or open
    /// stays within the project, and the engine gets what changed from `before`
    /// (all of it, without).
    pub(crate) fn after_project_replaced(&mut self, before: Option<&Project>) {
        // A knob still gliding would move back what was just undone.
        self.stop_glides();
        // Nor is it a move to record as automation.
        self.automation_takes_see_the_project();
        if self.selected_clip.is_some_and(|c| self.clip(c).is_none()) {
            self.selected_clip = None;
        }
        let clips: Vec<ClipRef> = self.selected_clips.iter().copied().filter(|&c| self.clip(c).is_some()).collect();
        self.selected_clips = clips;
        let (tracks, returns) = (self.project.tracks.len(), self.project.returns.len());
        match self.selected_target {
            Target::Track(t) if t >= tracks => self.selected_target = Target::Track(0),
            Target::Return(r) if r >= returns => self.selected_target = if returns > 0 { Target::Return(returns - 1) } else { Target::Master },
            _ => {}
        }
        self.selected_tracks.retain(|&t| t < tracks);
        for window in [&mut self.kick_window, &mut self.wave_window, &mut self.poly_window, &mut self.modular_window] {
            if window.is_some_and(|t| t >= tracks) {
                *window = None;
            }
        }
        if self.table_editor.as_ref().is_some_and(|e| e.track >= tracks) {
            self.table_editor = None;
        }
        match before {
            Some(before) => self.sync_from(before),
            None => self.sync_all(),
        }
    }

    pub(crate) fn replace_project(&mut self, project: Project, file: Option<PathBuf>) {
        // The changes being replaced were saved or let go (see `may_discard`).
        self.clear_recovery();
        self.put_project(project, file);
    }

    /// [`Self::replace_project`], leaving the recovery copy as it is.
    pub(crate) fn put_project(&mut self, project: Project, file: Option<PathBuf>) {
        self.audio.send(Command::Stop);
        // A take going on was the other project's: it ends here, without landing.
        for take in &self.recorder.session {
            self.audio.send(Command::StopRecording(take.track));
        }
        self.audio.send(Command::SetArrangementRecord(false));
        self.recorder = Recorder::default();
        self.automation_take = None;
        self.clip_automation.clear();
        self.session_capture = None;
        self.audio.take_recorded();
        self.audio.take_recorded_controls();
        self.project = project;
        // What the assistant kept to compare with was of the other.
        self.mix.before = None;
        self.mix.listening = None;
        self.project.assign_ids();
        crate::freeze::refresh_frozen(&mut self.project);
        self.mark_melodic_slices();
        self.saved = self.project.clone();
        self.history.reset(&self.project);
        self.file = file;
        // Nothing of the project before stays selected, open or overridden.
        self.selected_clip = None;
        self.selected_clips.clear();
        self.selected_tracks.clear();
        self.selected_target = Target::Track(0);
        self.overridden.clear();
        self.arrangement.forget_project();
        self.arrangement.take_lane_height(&self.project);
        for window in [&mut self.kick_window, &mut self.wave_window, &mut self.poly_window, &mut self.modular_window] {
            *window = None;
        }
        self.table_editor = None;
        self.sync_all();
        // Loading their states may have touched the new plugins.
        self.forget_plugin_edits();
    }

    pub fn is_dirty(&self) -> bool {
        // A lane made higher isn't a change to undo, but it is to save.
        self.plugins_edited || self.project != self.saved || !self.project.same_heights(&self.saved)
    }

    /// Tells the user when the engine had to silence a channel whose sound
    /// stopped being valid numbers (a damaged file, a plugin that blew up).
    pub(crate) fn report_faults(&mut self) {
        let Some(state) = self.audio.state() else { return };
        let faults = state.faults.load(std::sync::atomic::Ordering::Relaxed);
        if faults == self.seen_faults {
            return;
        }
        self.seen_faults = faults;
        let fault = state.last_fault();
        // In Spanish for pulse.log; in the interface's language for the status bar.
        let name = match fault {
            engine::Fault::Track(t) => self.project.tracks.get(t).map_or_else(|| format!("la pista {}", t + 1), |t| format!("«{}»", t.name)),
            engine::Fault::Return(r) => self.project.returns.get(r).map_or_else(|| format!("el retorno {}", r + 1), |r| format!("«{}»", r.name)),
            engine::Fault::Master => "el master".into(),
        };
        let message = format!("El sonido de {name} dejó de ser válido (NaN o infinito: un archivo dañado o un plugin): Pulse lo silenció y vació sus efectos");
        crate::logs::note(&message);
        let name = match fault {
            engine::Fault::Track(t) => self.project.tracks.get(t).map_or_else(|| fill(tr("la pista {}"), &[&(t + 1)]), |t| fill(tr("«{}»"), &[&t.name])),
            engine::Fault::Return(r) => self.project.returns.get(r).map_or_else(|| fill(tr("el retorno {}"), &[&(r + 1)]), |r| fill(tr("«{}»"), &[&r.name])),
            engine::Fault::Master => tr("el master").into(),
        };
        self.status = Some(fill(tr("El sonido de {} dejó de ser válido (NaN o infinito: un archivo dañado o un plugin): Pulse lo silenció y vació sus efectos"), &[&name]));
    }

    /// Notes changes made inside plugins (their editors, presets, controllers).
    pub(crate) fn poll_plugin_edits(&mut self) {
        // Every flag is taken, not only up to the first set one.
        let edited = self.samples.plugins.values().fold(false, |edited, h| h.take_edited() | edited);
        self.plugins_edited |= edited;
    }

    /// Forgets plugin changes so far: what loading a state did, or what a save kept.
    fn forget_plugin_edits(&mut self) {
        for handle in self.samples.plugins.values() {
            handle.take_edited();
        }
        self.plugins_edited = false;
    }

    pub fn new_project(&mut self) {
        self.replace_project(Project::empty(), None);
        self.status = Some(tr("Proyecto nuevo").into());
    }

    pub fn open(&mut self) {
        let dialog = rfd::FileDialog::new().add_filter(tr("Proyecto Pulse"), &["pulse"]).set_directory(crate::library::folder(crate::library::PROJECTS));
        if let Some(path) = crate::files::pick_file(dialog) {
            self.open_from(&path);
        }
    }

    pub fn import_live_set(&mut self) {
        let dialog = rfd::FileDialog::new().add_filter(tr("Set de Ableton Live"), &["als"]);
        if let Some(path) = crate::files::pick_file(dialog) {
            self.import_live_set_from(&path);
        }
    }

    fn import_live_set_from(&mut self, path: &std::path::Path) {
        match crate::als::import(path) {
            Ok((project, report)) => {
                // No file is attached, so saving asks for a new .pulse and never touches the .als.
                self.replace_project(project, None);
                // Mark the import as unsaved work.
                self.saved = Project::empty();
                self.status = Some(report.summary());
            }
            Err(error) => self.status = Some(fill(tr("No se pudo importar: {}"), &[&error])),
        }
    }

    /// Whether the system menu bar has the commands (otherwise the in-app menu does).
    pub fn has_menu_bar(&self) -> bool {
        self.menu_bar.is_some()
    }

    /// Opens a project file (without asking about unsaved changes: see `commands`).
    pub(crate) fn open_path(&mut self, path: &std::path::Path) {
        self.open_from(path);
    }

    pub(crate) fn open_from(&mut self, path: &std::path::Path) {
        match Project::load(path) {
            Ok(project) => {
                let missing = crate::library::missing_files(&project);
                self.status = Some(match missing.first() {
                    None => fill(tr("Abierto {}"), &[&path.display()]),
                    Some(first) => fill(
                        tr("Abierto {} · {} audio(s) no encontrados (p. ej. {}): se conservan sus rutas; vuelve a importarlos o pon los archivos en su sitio"),
                        &[&path.display(), &missing.len(), first],
                    ),
                });
                let newer = newer_pulse(&project);
                self.replace_project(project, Some(path.to_path_buf()));
                self.remember_recent(path);
                if let Some(version) = newer {
                    self.status = Some(fill(tr("Abierto {} · lo guardó Pulse {}, más nuevo que este ({}): si lo guardas aquí, se perderá lo que esta versión no conoce"), &[&path.display(), &version, &crate::updates::VERSION]));
                }
            }
            Err(error) => self.status = Some(error),
        }
    }

    /// Before saving over a project a newer Pulse saved: what this one doesn't
    /// know of it would be lost. True to go ahead.
    fn may_overwrite_newer(&mut self, path: &Path) -> bool {
        if self.file.as_deref() != Some(path) {
            return true;
        }
        let Some(version) = newer_pulse(&self.project) else { return true };
        if let Some(answer) = self.answers.pop_front() {
            return answer == crate::commands::Answer::Save;
        }
        if !self.interactive {
            return false;
        }
        let result = rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Warning)
            .set_title(fill(tr("Este proyecto lo guardó Pulse {}"), &[&version]))
            .set_description(fill(tr("Es más nuevo que este Pulse ({}). Si lo guardas aquí, se perderá lo que esta versión no conoce (instrumentos, efectos o ajustes nuevos). Puedes guardarlo como una copia con «Guardar como…»."), &[&crate::updates::VERSION]))
            .set_buttons(rfd::MessageButtons::OkCancelCustom(tr("Guardar igualmente").into(), tr("Cancelar").into()))
            .show();
        matches!(result, rfd::MessageDialogResult::Ok) || matches!(&result, rfd::MessageDialogResult::Custom(label) if label == tr("Guardar igualmente"))
    }

    /// Where dropped audio files go when a sampler or drum rack is on screen: the
    /// slot under the pointer, else the sampler or the selected pad.
    fn instrument_drop_slot(&self, ctx: &egui::Context) -> Option<(usize, usize)> {
        let (_, track, _) = *self.sample_drop_zones.first()?;
        let pointer = ctx.input(|i| i.pointer.latest_pos());
        let under = pointer.and_then(|p| self.sample_drop_zones.iter().find(|(rect, ..)| rect.contains(p)));
        if let Some(&(_, track, slot)) = under {
            return Some((track, slot));
        }
        match self.project.tracks.get(track)?.instrument {
            InstrumentKind::DrumRack(_) => Some((track, self.selected_pad)),
            _ => Some((track, 0)),
        }
    }

    /// Opens `.pulse` projects and imports `.als` sets dropped onto the window.
    pub(crate) fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        let dropped: Vec<PathBuf> = ctx.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).collect());
        // A folder brings the audio files in it.
        let mut other = Vec::new();
        let (midi, dropped): (Vec<PathBuf>, Vec<PathBuf>) = dropped.into_iter().partition(|p| crate::midi_file::is_midi(p));
        if !midi.is_empty() {
            let pos = if self.script.is_some() { ctx.pointer_latest_pos() } else { crate::open_files::pointer_in_window() };
            match pos {
                Some(p) => {
                    self.drop_midi(midi, p);
                }
                None => {
                    for path in midi {
                        self.import_midi(&path, None);
                    }
                }
            }
        }
        let audio = audio_in(dropped, &mut other);
        // ⌘ or ⌥ held: on the Arrangement, off the grid.
        self.drop_targets.free = ctx.input(|i| i.modifiers.command || i.modifiers.alt);
        if !audio.is_empty() {
            // Where the mouse is (macOS knows; the drop doesn't say): the slot, lane
            // or pad under it, as when dragging from the browser.
            let pos = if self.script.is_some() { ctx.pointer_latest_pos() } else { crate::open_files::pointer_in_window() };
            if pos.is_some_and(|p| self.drop_files(audio.clone(), p)) {
                // Placed.
            } else {
                match self.instrument_drop_slot(ctx) {
                    Some((track, slot)) => self.set_instrument_samples(track, slot, audio),
                    None => self.add_samples(audio, Placement::Auto),
                }
            }
        }
        self.open_documents(other);
    }

    /// Opens projects (dropped on the window or sent by Finder), asking first about
    /// unsaved changes.
    pub(crate) fn open_documents(&mut self, paths: Vec<PathBuf>) {
        for path in paths {
            match path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).as_deref() {
                Some("als") if self.may_discard() => self.import_live_set_from(&path),
                Some("pulse") if self.may_discard() => self.open_from(&path),
                Some("als" | "pulse") => {}
                _ => self.status = Some(fill(tr("Formato no compatible: {}"), &[&path.display()])),
            }
        }
    }

    pub fn save(&mut self) {
        match self.file.clone() {
            Some(path) => self.save_to(path),
            None => self.save_as(),
        }
    }

    /// Saves under a new name: in Pulse's Proyectos folder unless another is
    /// chosen, and always in a folder of the project's own (see `library`).
    pub fn save_as(&mut self) {
        let dialog = rfd::FileDialog::new()
            .add_filter(tr("Proyecto Pulse"), &["pulse"])
            .set_directory(crate::library::folder(crate::library::PROJECTS))
            .set_file_name(format!("{}.pulse", self.file_name()));
        if let Some(path) = crate::files::save_file(dialog) {
            self.save_to(crate::library::project_file(&path));
        }
    }

    #[cfg(test)]
    pub fn save_to_path(&mut self, path: &Path) {
        self.save_to(path.to_path_buf());
    }

    #[cfg(test)]
    pub fn commit_history(&mut self) {
        self.history.commit(&self.project, false);
    }

    fn save_to(&mut self, path: PathBuf) {
        if !self.may_overwrite_newer(&path) {
            self.status = Some(tr("No se guardó: usa «Guardar como…» para guardar una copia").into());
            return;
        }
        self.capture_plugins();
        // The tuned files written, and those nothing uses gone.
        self.clean_tunings();
        // Every audio file it uses goes into its folder (a lone .pulse from before
        // stays as it was: "Guardar como…" gives it a folder).
        let collected = match path.parent().filter(|_| crate::library::in_own_folder(&path)) {
            Some(dir) => {
                let before = self.project.clone();
                let (collected, renamed) = crate::library::collect_renaming(&mut self.project, dir);
                if self.project != before {
                    // Not a step of its own: every state to undo to points at the
                    // files where they are now (the moved ones are gone from before).
                    self.history.rewrite(|p| crate::library::rename_files(p, &renamed));
                    // And the copied clips: pasted, they play from there too.
                    for item in self.clip_clipboard.iter_mut().flat_map(|board| &mut board.items) {
                        if let Clip::Audio(audio) = &mut item.clip {
                            for file in std::iter::once(&mut audio.sample).chain(&mut audio.takes) {
                                if let Some(new) = renamed.get(file.as_str()) {
                                    *file = new.clone();
                                }
                            }
                        }
                    }
                    self.sync_all();
                }
                Some(collected)
            }
            None => None,
        };
        match self.project.save(&path) {
            Ok(repaired) => {
                if repaired > 0 {
                    // What was saved: the invalid numbers as 0, here too (they would
                    // reach the engine as they are).
                    if let Ok(fixed) = Project::load(&path) {
                        self.project = fixed;
                        self.project.assign_ids();
                        self.history.commit(&self.project, false);
                        self.sync_all();
                    }
                }
                self.project.saved_by = crate::project::SavedBy(Some(crate::updates::VERSION.into()));
                self.saved = self.project.clone();
                self.tunings_saved();
                self.forget_plugin_edits();
                self.clear_recovery();
                let mut status = fill(tr("Guardado en {}"), &[&path.display()]);
                if repaired > 0 {
                    status += " · ";
                    status += &fill(tr("{} valor(es) no válidos (NaN o infinito) guardados como 0"), &[&repaired]);
                }
                match collected {
                    Some(c) if c.copied + c.moved > 0 => status += &format!(" · {}", fill(tr("{} audio(s) traídos a su carpeta"), &[&(c.copied + c.moved)])),
                    None => status += &format!(" · {}", tr("usa «Guardar como…» para darle su propia carpeta con sus audios")),
                    _ => {}
                }
                if let Some(c) = collected.filter(|c| c.missing > 0) {
                    status += &format!(" · {}", fill(tr("{} audio(s) no encontrados"), &[&c.missing]));
                }
                self.status = Some(status);
                self.remember_recent(&path);
                self.file = Some(path);
                self.auto_version();
            }
            Err(error) => self.status = Some(error),
        }
    }

    pub fn file_name(&self) -> String {
        self.file
            .as_ref()
            .and_then(|p| p.file_stem())
            .map_or(tr("Sin título").into(), |s| s.to_string_lossy().into_owned())
    }

    /// The input's latency (if it is open), the output's and the effects'
    /// that sound late (see `Engine::compensate`), in seconds.
    pub fn latencies(&self) -> (Option<f64>, f64, f64) {
        let (heard, effects) = self.audio.state().map_or((0.0, 0.0), |s| (s.output_latency(), s.compensation()));
        (self.capture.as_ref().map(|c| c.latency()), heard - effects, effects)
    }

    // ----- Frame ------------------------------------------------------------------

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        if ctx.egui_wants_keyboard_input() {
            self.tab_pressed = None;
            return;
        }
        // ⌘F: the browser's search (shown if it was hidden). ⌃⌘F is full screen.
        let mac_ctrl = cfg!(target_os = "macos") && ctx.input(|i| i.modifiers.ctrl);
        if !mac_ctrl && ctx.input(|i| i.modifiers.command && !i.modifiers.alt && !i.modifiers.shift && i.key_pressed(egui::Key::F)) {
            self.show_browser = true;
            self.browser.focus_search = true;
        }
        let input = ctx.input(|i| {
            // ⌘ shortcuts without ⌥: with it they are others (⌥⌘T makes a
            // return, ⌥⌘S opens the versions), read by the menus.
            let cmd = i.modifiers.command && !i.modifiers.alt;
            let shift = i.modifiers.shift;
            [
                i.key_pressed(egui::Key::Space),
                self.tab_pressed == Some(false),
                self.tab_pressed == Some(true),
                i.key_pressed(egui::Key::Delete) || i.key_pressed(egui::Key::Backspace),
                cmd && i.key_pressed(egui::Key::D),
                cmd && !shift && i.key_pressed(egui::Key::Z),
                cmd && shift && i.key_pressed(egui::Key::Z),
                cmd && !shift && i.key_pressed(egui::Key::S),
                cmd && shift && i.key_pressed(egui::Key::S),
                cmd && i.key_pressed(egui::Key::O),
                cmd && i.key_pressed(egui::Key::N),
                cmd && !shift && i.key_pressed(egui::Key::T),
                cmd && shift && i.key_pressed(egui::Key::T),
                cmd && i.key_pressed(egui::Key::I),
                cmd && shift && i.key_pressed(egui::Key::R),
                !i.modifiers.command && i.key_pressed(egui::Key::M),
                i.key_pressed(egui::Key::F9),
                i.modifiers.command && i.modifiers.alt && i.key_pressed(egui::Key::S),
                cmd && !shift && i.key_pressed(egui::Key::G),
                cmd && shift && i.key_pressed(egui::Key::G),
                !i.modifiers.command && i.key_pressed(egui::Key::Num0),
            ]
        });
        let [space, tab, shift_tab, delete, duplicate, undo, redo, save, save_as, open, new, add_track, add_audio, import, export, keyboard, record, versions, group, ungroup, mute_clips] =
            input;
        if mute_clips {
            self.toggle_clips_muted();
        }
        self.tab_pressed = None;
        // Without a system menu bar the menus' other shortcuts are read here.
        if !self.has_menu_bar() {
            use crate::commands::Command as C;
            let here = [C::Duplicate, C::Undo, C::Redo, C::Save, C::SaveAs, C::Open, C::New, C::NewMidiTrack, C::NewAudioTrack, C::ImportLive, C::Export, C::Versions, C::GroupTracks, C::Ungroup];
            for command in crate::native_menu::pressed(ctx, &here) {
                self.run(command, ctx);
            }
        }
        if versions {
            self.open_panel(Panel::Versions);
        }
        if group {
            self.run(crate::commands::Command::GroupTracks, ctx);
        }
        if ungroup {
            self.run(crate::commands::Command::Ungroup, ctx);
        }
        if export {
            self.open_panel(Panel::Export);
        }
        if keyboard {
            self.toggle_keyboard();
        }
        if record {
            self.toggle_arrangement_record();
        }
        if add_audio {
            self.add_audio_track();
        }
        if import {
            self.run(crate::commands::Command::ImportLive, ctx);
        }
        if space {
            self.toggle_play();
        }
        if tab {
            self.view = match self.view {
                View::Session => View::Arrangement,
                View::Arrangement => View::Session,
            };
        }
        if shift_tab {
            self.detail = match self.detail {
                Detail::Clip => Detail::Devices,
                Detail::Devices => Detail::Clip,
            };
        }
        // With notes selected in the clip editor, these act on the notes instead.
        let editing_notes = self.detail == Detail::Clip && self.piano_roll.has_selection();
        if delete && !editing_notes {
            self.delete_selected_clip();
        }
        if duplicate && !editing_notes {
            self.duplicate_selected_clip();
        }
        if undo {
            self.undo();
        }
        if redo {
            self.redo();
        }
        if save {
            self.save();
        }
        if save_as {
            self.save_as();
        }
        if open {
            self.run(crate::commands::Command::Open, ctx);
        }
        if new {
            self.run(crate::commands::Command::New, ctx);
        }
        if add_track {
            self.add_track();
        }
    }

    /// A file dragged from the browser: its name follows the pointer, and it lands
    /// where the button is let go.
    fn follow_browser_drag(&mut self, ctx: &egui::Context) {
        let Some(dragged) = egui::DragAndDrop::payload::<crate::browser::Dragged>(ctx) else { return };
        let Some(pos) = ctx.pointer_latest_pos() else { return };
        let name = dragged.0.file_stem().map_or(String::new(), |n| n.to_string_lossy().into_owned());
        let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Tooltip, egui::Id::new("browser_drag")));
        let text = painter.layout_no_wrap(format!("♪ {name}"), theme::body(), theme::TEXT);
        let rect = egui::Rect::from_min_size(pos + egui::vec2(12.0, 8.0), text.size() + egui::vec2(10.0, 4.0));
        painter.rect_filled(rect, 3.0, theme::CONTROL);
        painter.galley(rect.min + egui::vec2(5.0, 2.0), text, theme::TEXT);
        if ctx.input(|i| i.pointer.any_released()) {
            egui::DragAndDrop::clear_payload(ctx);
            self.drop_targets.free = ctx.input(|i| i.modifiers.command || i.modifiers.alt);
            self.drop_from_browser((*dragged).clone(), pos);
        }
    }

    fn update_title(&mut self, ctx: &egui::Context) {
        let title = format!("{}{} — Pulse", self.file_name(), if self.is_dirty() { " *" } else { "" });
        if title != self.title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.title = title;
        }
    }

    fn debug_screenshot(&mut self, ctx: &egui::Context) {
        let Some((path, frames)) = &mut self.screenshot else { return };
        *frames += 1;
        // Frames come one after another, not only on input.
        ctx.request_repaint();
        if *frames == 60 {
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
        }
        let image = ctx.input(|i| {
            i.raw.events.iter().find_map(|e| match e {
                egui::Event::Screenshot { image, .. } => Some(image.clone()),
                _ => None,
            })
        });
        if let Some(image) = image {
            let [w, h] = image.size;
            let mut ppm = format!("P6 {w} {h} 255\n").into_bytes();
            for p in &image.pixels {
                ppm.extend_from_slice(&[p.r(), p.g(), p.b()]);
            }
            if let Err(e) = std::fs::write(&*path, ppm) {
                eprintln!("cannot write screenshot: {e}");
            }
            // Nothing to save: the scene's changes are throwaway.
            self.quitting = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }
}

impl eframe::App for PulseApp {
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        self.script_input(ctx, raw_input);
        // Tab is Pulse's (Session/Arrangement, Clip/Devices), not egui's focus
        // navigation: that would leave the tempo field focused, and the shortcuts
        // off until a click elsewhere. Inside a text field it stays egui's.
        if !ctx.egui_wants_keyboard_input() {
            raw_input.events.retain(|event| match event {
                egui::Event::Key { key: egui::Key::Tab, pressed, modifiers, .. } => {
                    if *pressed {
                        self.tab_pressed = Some(modifiers.shift);
                    }
                    false
                }
                _ => true,
            });
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        crate::widgets::set_learning(&ctx, self.picking());
        // The menu bar's choices, and the window's close button.
        let chosen = self.menu_bar.as_ref().map(|bar| bar.chosen()).unwrap_or_default();
        for command in chosen {
            self.run(command, &ctx);
        }
        self.handle_close_request(&ctx);
        if self.settings_changed.is_some_and(|since| self.quitting || since.elapsed() >= std::time::Duration::from_secs(1)) {
            self.save_settings_now();
        } else if self.settings_changed.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_secs(1));
        }
        if self.quitting {
            // Asked and answered: nothing is left to recover.
            self.clear_recovery();
            // The controllers dark and back to their own modes.
            self.grids.release();
        }
        self.autosave_now_and_then(&ctx);
        self.audio.collect_garbage();
        crate::export::drop_later();
        self.report_faults();
        if let Some(state) = self.audio.state() {
            let dt = ctx.input(|i| i.stable_dt).min(0.1);
            self.meters.update(&state, dt);
        }
        // The guide covers the window: keys don't reach what is under it.
        let reading = self.guide.open;
        if !reading {
            self.handle_shortcuts(&ctx);
        }
        self.handle_dropped_files(&ctx);
        // Sent by Finder or the Dock: projects open, audio files land as samples.
        let mut opened = Vec::new();
        let audio = audio_in(crate::open_files::take(), &mut opened);
        if !audio.is_empty() {
            self.add_samples(audio, Placement::Auto);
        }
        self.open_documents(opened);
        self.sample_drop_zones.clear();
        self.drop_targets = Default::default();
        let live = self.audio.live();
        if !reading {
            self.keyboard.handle(&ctx, live.as_ref());
        }
        self.update_input_track();
        self.listen_midi();
        self.update_recording();
        self.follow_voice(&ctx);

        if !reading {
            let bar = egui::Frame::new().fill(theme::SURFACE).inner_margin(egui::Margin::symmetric(8, 5));
            egui::Panel::top("transport").frame(bar).show(ui, |ui| transport::show(self, ui));
            let status = egui::Frame::new().fill(theme::SURFACE).inner_margin(egui::Margin::symmetric(8, 2));
            egui::Panel::bottom("status").frame(status).show(ui, |ui| transport::status_bar(self, ui));
            if self.show_browser {
                let frame = egui::Frame::new().fill(theme::PANEL).inner_margin(egui::Margin::same(6));
                egui::Panel::left("browser")
                    .frame(frame)
                    .resizable(true)
                    .default_size(180.0)
                    .min_size(140.0)
                    .show(ui, |ui| browser::show(self, ui));
            }
            if self.lessons.open {
                let frame = egui::Frame::new().fill(theme::PANEL).inner_margin(egui::Margin::same(8));
                egui::Panel::right("lessons").frame(frame).resizable(false).exact_size(crate::lessons::width()).show(ui, |ui| crate::lessons::panel(self, ui));
            }
            let frame = egui::Frame::new().fill(theme::PANEL).inner_margin(egui::Margin::same(6));
            // Its height is ours (a share of the window, see `detail::height`);
            // egui only moves it while its edge is dragged.
            let room = ui.available_rect_before_wrap().height();
            let id = egui::Id::new("detail");
            // With nothing to edit, only its tabs: the view above gets the room.
            let empty = self.fold_detail(&ctx);
            let height = if empty { detail::EMPTY } else { detail::height(room, self.settings.detail_share, self.editor_need, self.editor_max) };
            let state = egui::containers::panel::PanelState { outer_rect: egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1.0, height)) };
            ctx.data_mut(|d| d.insert_persisted(id, state));
            let shown = egui::Panel::bottom(id)
                .frame(frame)
                .resizable(!empty)
                .min_size(if empty { detail::EMPTY } else { detail::MIN })
                .max_size(if empty { detail::EMPTY } else { detail::highest(room) })
                .show(ui, |ui| detail::show(self, ui));
            if !empty {
                self.follow_detail_edge(&ctx, id, shown.response.rect.height(), room);
            }
            let frame = egui::Frame::new().fill(theme::BG).inner_margin(egui::Margin::same(6));
            egui::CentralPanel::default().frame(frame).show(ui, |ui| {
                self.drop_targets.view = Some(ui.max_rect());
                match self.view {
                    View::Session => session::show(self, ui),
                    View::Arrangement => arrangement::show(self, ui),
                }
            });
        }
        crate::kick_ui::window(self, &ctx);
        crate::wave_ui::window(self, &ctx);
        crate::poly_ui::window(self, &ctx);
        crate::modular_ui::window(self, &ctx);
        crate::table_editor::window(self, &ctx);

        crate::plugins::window(self, &ctx);
        crate::cpu_meter::window(self, &ctx);
        self.poll_editors();
        if self.tick_grids() {
            ctx.request_repaint();
        }
        if !self.grids.controllers.is_empty() || self.grids.learning.is_some() {
            // Their presses come from another thread, and their lights follow what plays.
            ctx.request_repaint_after(std::time::Duration::from_millis(40));
        }
        self.poll_plugin_edits();
        self.poll_factory_sounds(&ctx);
        self.show_plugin_automation();
        self.poll_midi_map();
        if self.learn.gliding() {
            ctx.request_repaint();
        }
        crate::midi_map::window(self, &ctx);
        crate::macros::window(self, &ctx);
        crate::commands::shortcuts_window(self, &ctx);
        crate::about::window(self, &ctx);
        crate::welcome::window(self, &ctx);
        crate::guide::window(self, &ctx);
        crate::versions::window(self, &ctx);
        crate::mix_assist::window(self, &ctx);
        crate::arrange::window(self, &ctx);
        crate::settings::window(self, &ctx);
        self.follow_updates();
        self.follow_stems(&ctx);
        self.follow_to_midi(&ctx);
        self.follow_lyrics(&ctx);
        self.follow_mix(&ctx);
        self.follow_tempo(&ctx);
        self.show_notice(&ctx);
        crate::updates::window(self, &ctx);
        self.text_focus = ctx.egui_wants_keyboard_input();
        if let Some(mut bar) = self.menu_bar.take() {
            let templates: Vec<String> = self.templates.iter().map(|t| t.name.clone()).collect();
            bar.update(|c| self.command_enabled(c), &self.recent, &templates);
            self.menu_bar = Some(bar);
        }

        // A sweep of a controller is one undo step, like a drag.
        // So is a transformation tried in the clip editor until it is applied.
        let interacting = ctx.input(|i| i.pointer.any_down()) || self.learn.moving() || self.piano_roll.transform.trying();
        if self.history.commit(&self.project, interacting) {
            self.check_frozen();
        }
        self.follow_freeze(&ctx);
        if self.follow_bounce() {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
        self.follow_tuning(&ctx);
        self.follow_harmonies();
        self.follow_cleaning(&ctx);
        self.follow_hum_song(&ctx);
        self.update_title(&ctx);
        crate::export::window(self, &ctx);
        self.follow_browser_drag(&ctx);
        self.debug_screenshot(&ctx);
        self.script_output(&ctx);
        // Meters and playheads move while anything plays or sounds (60 frames a
        // second is plenty); otherwise a few frames a second are enough for what
        // comes in without input (MIDI, the menu bar, background jobs). Every vsync
        // (144 Hz on some displays) kept a core a fifth busy doing nothing.
        let moving = self.audio.is_playing() || self.meters.sounding() || self.capture.is_some();
        ctx.request_repaint_after(std::time::Duration::from_millis(if moving { 16 } else { 100 }));
    }
}

/// The track of a target, if it is one.
/// The sound `files` are slices of, by its name: when they all are in one
/// folder of a project's «Trozos» (see `slices_dir`).
fn sliced_from(files: &[String]) -> Option<String> {
    let folder = |f: &String| Path::new(f).parent().map(Path::to_path_buf);
    let first = folder(files.first()?)?;
    let in_slices = first.parent().and_then(Path::file_name).is_some_and(|n| n == crate::library::SLICES);
    if !in_slices || files.iter().any(|f| folder(f).as_ref() != Some(&first)) {
        return None;
    }
    first.file_name().map(|n| n.to_string_lossy().into_owned())
}

fn target_track(target: Target) -> Option<usize> {
    match target {
        Target::Track(t) => Some(t),
        _ => None,
    }
}

#[cfg(test)]
mod window_tests {
    use super::*;

    /// Without a system menu bar, ⌥⌘T makes a return and nothing else (it
    /// also made a MIDI track, read as ⌘T); ⌘T and ⇧⌘T still make tracks, and
    /// ⌥⌘0 doesn't mute clips.
    #[test]
    fn option_command_t_only_makes_a_return() {
        let mut app = PulseApp::headless(Project::demo());
        assert!(!app.has_menu_bar());
        let ctx = egui::Context::default();
        let press = |app: &mut PulseApp, key: egui::Key, modifiers: egui::Modifiers| {
            let mut input = egui::RawInput::default();
            input.events.push(egui::Event::ModifiersChanged(modifiers));
            input.events.push(egui::Event::Key { key, physical_key: Some(key), pressed: true, repeat: false, modifiers });
            let _ = ctx.run_ui(input, |ui| app.handle_shortcuts(ui.ctx()));
            (app.project.tracks.len(), app.project.returns.len())
        };
        let (tracks, returns) = (app.project.tracks.len(), app.project.returns.len());
        assert!(returns < engine::MAX_RETURNS);
        let alt_cmd = egui::Modifiers::COMMAND | egui::Modifiers::ALT;
        assert_eq!(press(&mut app, egui::Key::T, alt_cmd), (tracks, returns + 1));
        assert_eq!(press(&mut app, egui::Key::T, egui::Modifiers::COMMAND), (tracks + 1, returns + 1));
        assert_eq!(press(&mut app, egui::Key::T, egui::Modifiers::COMMAND | egui::Modifiers::SHIFT), (tracks + 2, returns + 1));
        let before = app.project.clone();
        press(&mut app, egui::Key::Num0, alt_cmd);
        assert!(app.project == before, "⌥⌘0 isn't 0");
    }

    /// One instrument editor and one of the app's windows at a time: they don't stack.
    #[test]
    fn windows_open_one_at_a_time() {
        let mut app = PulseApp::headless(Project::demo());
        app.open_instrument_editor(InstrumentEditor::Kick, 0);
        app.open_instrument_editor(InstrumentEditor::Wave, 1);
        assert_eq!((app.kick_window, app.wave_window, app.poly_window, app.modular_window), (None, Some(1), None, None));
        app.open_panel(Panel::Settings);
        app.open_panel(Panel::Shortcuts);
        assert!(app.show_shortcuts && !app.show_settings && !app.updates.show && !app.export.open);
        assert_eq!(app.wave_window, Some(1), "an editor and a window can be open together");
    }

    /// Opening another project leaves nothing of the one before: what was
    /// selected or open, and the automation overridden by hand (which then
    /// didn't play in the new one).
    #[test]
    fn opening_a_project_forgets_the_one_before() {
        let mut app = PulseApp::headless(Project::demo());
        app.overridden.insert((Target::Track(0), engine::model::Param::Volume));
        app.selected_tracks = vec![3];
        app.kick_window = Some(3);
        app.arrangement.automation.insert(0, engine::model::Param::Pan);
        app.replace_project(Project::demo(), None);
        assert!(app.overridden.is_empty() && app.selected_tracks.is_empty() && app.kick_window.is_none() && app.arrangement.automation.is_empty());
    }

    /// A dropped folder brings its audio (in its folders too, by name); in the
    /// session, files past a track's eight slots go on in a new track (they
    /// were dropped), and those that can't be read are said.
    #[test]
    fn dropped_folders_and_many_files_all_land() {
        let dir = std::env::temp_dir().join(format!("pulse-drop-folder-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("Más")).unwrap();
        let tone: Vec<f32> = (0..4800).map(|i| (i as f32 * 0.05).sin() * 0.3).collect();
        for i in 0..18 {
            crate::capture::write_wav(&dir.join(format!("Loop {i:02}.wav")), &tone, &tone, 48_000.0).unwrap();
        }
        crate::capture::write_wav(&dir.join("Más/Último.wav"), &tone, &tone, 48_000.0).unwrap();
        std::fs::write(dir.join("Notas.txt"), "x").unwrap();
        std::fs::write(dir.join("Roto.wav"), "no es audio").unwrap();
        let mut others = Vec::new();
        let audio = audio_in(vec![dir.clone()], &mut others);
        assert_eq!(audio.len(), 20, "{audio:?}");
        assert!(audio[0].ends_with("Loop 00.wav") && audio[18].ends_with("Más/Último.wav") && audio[19].ends_with("Roto.wav"), "by name, folders in place");
        assert!(others.is_empty(), "a text file inside a folder isn't a document to open");

        let mut app = PulseApp::headless(Project::demo());
        app.view = View::Session;
        let tracks = app.project.tracks.len();
        app.add_samples(audio, Placement::Auto);
        let clips = |t: usize| app.project.tracks[t].clips.iter().flatten().count();
        assert_eq!(app.project.tracks.len(), tracks + 2, "one new track, and one for what didn't fit");
        assert_eq!((clips(tracks), clips(tracks + 1)), (NUM_SCENES, 19 - NUM_SCENES));
        let status = app.status.clone().unwrap();
        assert!(status.starts_with("19 muestra(s)") && status.contains("1 pista(s) nueva(s)") && status.contains("1 archivo(s) no se pudieron leer"), "{status}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The status bar and the automation lanes' names speak English too.
    #[test]
    fn status_messages_in_english() {
        use crate::i18n::{with, Language};
        let mut app = PulseApp::headless(Project::demo());
        with(Language::English, || {
            assert_eq!(app.param_name(Target::Track(0), Param::Volume), "Volume");
            assert_eq!(app.param_name(Target::Track(0), Param::Send(0)), "Send A");
            while app.project.tracks.len() < MAX_TRACKS {
                app.add_track();
            }
            app.add_track();
            assert_eq!(app.status.as_deref(), Some(format!("{MAX_TRACKS} tracks at most").as_str()));
        });
        assert_eq!(app.param_name(Target::Track(0), Param::Send(0)), "Envío A");
    }
}
