//! Automatic arrangement: from the Session's scenes to a song on the
//! Arrangement. A structure (electronic, pop, short) is laid out in sections;
//! each takes the scene that fits its energy (the fullest for the chorus or
//! drop, a lighter one for verses, the lightest for the intro) and only the
//! tracks whose role it wants (no bass in an intro, no drums in a break).
//! Builds end with a snare roll, and the beat before a drop is cut. The plan can
//! be changed in its window before it is laid out; laying it out replaces the
//! Arrangement (⌘Z brings it back).

use crate::app::PulseApp;
use crate::i18n::{fill, named, tr};
use crate::project::{Project, Track};
use crate::theme::{ACCENT, TEXT_DIM};
use eframe::egui::{self, RichText};
use engine::model::{ArrangementClip, Clip, InstrumentKind, MidiClip, Note};
use engine::NUM_SCENES;

/// What a track does in the song.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Drums,
    Bass,
    Harmony,
    Lead,
}

impl Role {
    fn label(self) -> &'static str {
        match self {
            Role::Drums => tr("batería"),
            Role::Bass => tr("bajo"),
            Role::Harmony => tr("armonía"),
            Role::Lead => tr("melodía"),
        }
    }

    /// How much it adds to a scene's energy.
    fn weight(self) -> f64 {
        match self {
            Role::Drums => 3.0,
            Role::Bass => 3.0,
            Role::Harmony => 1.5,
            Role::Lead => 2.0,
        }
    }
}

fn has(name: &str, words: &[&str]) -> bool {
    let lower = name.to_lowercase();
    words.iter().any(|w| lower.contains(w))
}

/// A track's role: from its instrument, its name (or its audio loops'), and
/// how low its notes are.
pub fn role(track: &Track) -> Role {
    // Pads cut from a chord loop or a melody are harmony, whatever they are
    // played on (their notes are the pads', not the sound's).
    if track.is_drums() && track.melodic {
        return if has(&track.name, &["bass", "bajo", "sub", "808"]) {
            Role::Bass
        } else if has(&track.name, &["lead", "melod", "vox", "voz", "vocal", "voice", "solo"]) {
            Role::Lead
        } else {
            Role::Harmony
        };
    }
    if track.plays_drums() || matches!(track.instrument, InstrumentKind::Kick(_)) || has(&track.name, &["drum", "bater", "kick", "bombo", "perc", "hat", "snare", "caja", "beat"]) {
        return Role::Drums;
    }
    // Audio: what its loops are. Drum loops come in in Beats, or say so in
    // their name («Tops_150»); a loop that says nothing is harmony.
    let loops: Vec<&engine::model::AudioClip> = track.clips.iter().flatten().filter_map(|c| if let Clip::Audio(a) = c { Some(a) } else { None }).collect();
    if !loops.is_empty() {
        let file = |a: &engine::model::AudioClip| std::path::Path::new(&a.sample).file_stem().map_or(String::new(), |s| s.to_string_lossy().into_owned());
        let says = |words: &[&str]| loops.iter().any(|a| has(&a.name, words) || has(&file(a), words));
        if loops.iter().any(|a| a.warp == engine::model::WarpMode::Beats || crate::loop_key::is_drums(&a.name) || crate::loop_key::is_drums(&file(a))) {
            return Role::Drums;
        }
        if says(&["bass", "bajo", "sub"]) {
            return Role::Bass;
        }
        if says(&["lead", "melod", "vox", "voz", "vocal", "voice"]) {
            return Role::Lead;
        }
    }
    if matches!(track.instrument, InstrumentKind::Acid(_)) || has(&track.name, &["bass", "bajo", "sub"]) {
        return Role::Bass;
    }
    // Backing vocals («Backing vocals», as «Coros») aren't the lead.
    if has(&track.name, &["lead", "melod", "vox", "voz", "vocal", "voice", "solo"]) && !has(&track.name, &["backing"]) {
        return Role::Lead;
    }
    // MIDI notes: low ones are a bass; one at a time, a lead; together, harmony.
    let notes: Vec<&Note> = track.clips.iter().flatten().filter_map(|c| if let Clip::Midi(m) = c { Some(&m.notes) } else { None }).flatten().collect();
    if notes.is_empty() {
        return Role::Harmony;
    }
    let mean = notes.iter().map(|n| n.pitch as f64).sum::<f64>() / notes.len() as f64;
    if mean < 48.0 {
        return Role::Bass;
    }
    let together = notes.iter().filter(|a| notes.iter().filter(|b| (b.start - a.start).abs() < 1e-6).count() > 1).count();
    if together * 2 > notes.len() { Role::Harmony } else { Role::Lead }
}

/// Which scene a section takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Base {
    /// The fullest scene: chorus, drop.
    Main,
    /// A lighter one: verse.
    Verse,
    /// The lightest: intro, outro.
    Light,
}

/// A structure's section: its name, bars, scene, the roles that play, and
/// whether it ends in a roll (a build) or a cut (the beat before what follows).
struct Shape {
    name: &'static str,
    bars: u32,
    base: Base,
    roles: &'static [Role],
    roll: bool,
    cut: bool,
}

const ALL: &[Role] = &[Role::Drums, Role::Bass, Role::Harmony, Role::Lead];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Template {
    Electronic,
    Pop,
    Short,
}

impl Template {
    pub const ALL: [Template; 3] = [Template::Electronic, Template::Pop, Template::Short];

    pub fn label(self) -> &'static str {
        match self {
            Template::Electronic => tr("Electrónica (intro, subida, drop, break, drop, outro)"),
            Template::Pop => tr("Pop (intro, estrofa, estribillo, puente, final)"),
            Template::Short => tr("Corta (intro, A, B, final)"),
        }
    }

    fn shapes(self) -> &'static [Shape] {
        use Role::*;
        match self {
            Template::Electronic => &[
                Shape { name: "Intro", bars: 16, base: Base::Light, roles: &[Drums, Harmony], roll: false, cut: false },
                Shape { name: "Subida", bars: 8, base: Base::Verse, roles: &[Drums, Harmony, Lead], roll: true, cut: true },
                Shape { name: "Drop", bars: 16, base: Base::Main, roles: ALL, roll: false, cut: false },
                Shape { name: "Break", bars: 16, base: Base::Verse, roles: &[Harmony, Lead], roll: false, cut: false },
                Shape { name: "Subida", bars: 8, base: Base::Verse, roles: &[Drums, Harmony, Lead], roll: true, cut: true },
                Shape { name: "Drop", bars: 16, base: Base::Main, roles: ALL, roll: false, cut: false },
                Shape { name: "Outro", bars: 16, base: Base::Light, roles: &[Drums, Harmony], roll: false, cut: false },
            ],
            Template::Pop => &[
                Shape { name: "Intro", bars: 8, base: Base::Light, roles: &[Harmony, Lead], roll: false, cut: false },
                Shape { name: "Estrofa", bars: 16, base: Base::Verse, roles: &[Drums, Bass, Harmony], roll: true, cut: false },
                Shape { name: "Estribillo", bars: 16, base: Base::Main, roles: ALL, roll: false, cut: false },
                Shape { name: "Estrofa", bars: 16, base: Base::Verse, roles: &[Drums, Bass, Harmony], roll: true, cut: false },
                Shape { name: "Estribillo", bars: 16, base: Base::Main, roles: ALL, roll: false, cut: false },
                Shape { name: "Puente", bars: 8, base: Base::Verse, roles: &[Harmony, Lead], roll: true, cut: true },
                Shape { name: "Estribillo", bars: 16, base: Base::Main, roles: ALL, roll: false, cut: false },
                Shape { name: "Final", bars: 8, base: Base::Light, roles: &[Harmony, Lead], roll: false, cut: false },
            ],
            Template::Short => &[
                Shape { name: "Intro", bars: 8, base: Base::Light, roles: &[Drums, Harmony], roll: true, cut: false },
                Shape { name: "A", bars: 16, base: Base::Verse, roles: ALL, roll: true, cut: true },
                Shape { name: "B", bars: 16, base: Base::Main, roles: ALL, roll: false, cut: false },
                Shape { name: "Final", bars: 8, base: Base::Light, roles: &[Drums, Harmony], roll: false, cut: false },
            ],
        }
    }
}

/// A section as it will be laid out: editable in the window.
#[derive(Clone, Debug, PartialEq)]
pub struct Section {
    pub name: String,
    pub bars: u32,
    pub scene: usize,
    /// For each track (by index), the scene whose clip it plays, if it plays:
    /// the section's, or, in a full section, another of its own.
    pub tracks: Vec<Option<usize>>,
    pub roll: bool,
    pub cut: bool,
}

/// Words in scene names that say which part they are.
const MAIN_WORDS: [&str; 5] = ["drop", "chorus", "estribillo", "coro", "hook"];
const VERSE_WORDS: [&str; 4] = ["verse", "estrofa", "verso", "groove"];
const LIGHT_WORDS: [&str; 6] = ["intro", "break", "outro", "final", "puente", "bridge"];

/// The words of a scene named for a section itself: a «Break» scene is the
/// break, whatever else there is.
fn section_words(section: &str) -> &'static [&'static str] {
    match section {
        "Intro" => &["intro"],
        "Subida" => &["subida", "build", "riser"],
        "Drop" => &["drop"],
        "Break" => &["break"],
        "Outro" => &["outro"],
        "Estrofa" => &["estrofa", "verse", "verso"],
        "Estribillo" => &["estribillo", "chorus", "coro"],
        "Puente" => &["puente", "bridge"],
        "Final" => &["final", "outro", "end"],
        _ => &[],
    }
}

/// The scenes that have clips, fullest first, by the energy of their tracks.
fn scenes_by_energy(tracks: &[Track], roles: &[Role]) -> Vec<usize> {
    let energy = |s: usize| -> f64 {
        tracks.iter().zip(roles).filter(|(t, _)| !t.is_group() && t.clips[s].is_some()).map(|(_, r)| r.weight()).sum()
    };
    let mut scenes: Vec<usize> = (0..NUM_SCENES).filter(|&s| tracks.iter().any(|t| t.clips[s].is_some())).collect();
    // Fullest first; equal ones in their order.
    scenes.sort_by(|&a, &b| energy(b).total_cmp(&energy(a)).then(a.cmp(&b)));
    scenes
}

/// The sections of `template` for the project's scenes; empty without clips.
/// Scenes named for a part («Drop», «Estrofa», «Intro»…) are taken for it;
/// otherwise the fullest is the chorus or drop, the next the verse, the
/// lightest the intro.
pub fn plan(tracks: &[Track], scene_names: &[String], template: Template) -> Vec<Section> {
    let roles: Vec<Role> = tracks.iter().map(role).collect();
    let scenes = scenes_by_energy(tracks, &roles);
    let Some(&fullest) = scenes.first() else { return Vec::new() };
    let named = |words: &[&str]| scenes.iter().copied().find(|&s| scene_names.get(s).is_some_and(|n| has(n, words)));
    let main = named(&MAIN_WORDS).unwrap_or(fullest);
    let verse = named(&VERSE_WORDS).or_else(|| scenes.iter().copied().find(|&s| s != main)).unwrap_or(main);
    let light = named(&LIGHT_WORDS).or_else(|| scenes.iter().rev().copied().find(|&s| s != main)).unwrap_or(main);
    template
        .shapes()
        .iter()
        .map(|shape| {
            // A scene named for the section is its scene; else the one its
            // energy asks for.
            let scene = named(section_words(shape.name)).unwrap_or(match shape.base {
                Base::Main => main,
                Base::Verse => verse,
                Base::Light => light,
            });
            let tracks = tracks
                .iter()
                .zip(&roles)
                .map(|(t, r)| {
                    if t.is_group() || !shape.roles.contains(r) {
                        return None;
                    }
                    // A full section has every track that has something: from its
                    // own scene, or the fullest of its others. Drums play wherever
                    // the structure asks for them (a club intro and outro keep the
                    // kick for the DJ, a build rolls): from the lightest scene
                    // that has them, if the section's has not.
                    let full = shape.base == Base::Main;
                    let own = t.clips[scene].is_some().then_some(scene);
                    let has = |s: &usize| t.clips[*s].is_some();
                    own.or_else(|| {
                        if full {
                            scenes.iter().copied().find(has)
                        } else if *r == Role::Drums {
                            scenes.iter().rev().copied().find(has)
                        } else {
                            None
                        }
                    })
                })
                .collect();
            Section { name: shape.name.to_string(), bars: shape.bars, scene, tracks, roll: shape.roll, cut: shape.cut }
        })
        .collect()
}

/// The note a drum track's snare is: its snare or clap if they play on the
/// backbeat (the bar's even pulses: 2 and 4 in 4/4, the second dotted beat in
/// 6/8); else the one played most there more than on the other pulses (not a kick
/// on every beat, which would roll the kick). `sig` is the song's meter.
fn snare(track: &Track, sig: engine::meter::TimeSig) -> u8 {
    use engine::model::drum_note::{CLAP, KICK, SNARE};
    let (mut backbeat, mut downbeat) = ([0i32; 128], [0i32; 128]);
    let pulses = sig.pulses();
    for clip in track.clips.iter().flatten() {
        if let Clip::Midi(m) = clip {
            for n in &m.notes {
                let at = n.start.rem_euclid(sig.bar());
                let Some(k) = pulses.iter().position(|p| (at - p.0).abs() < 0.1 || (at - p.0 - sig.bar()).abs() < 0.1) else { continue };
                if k % 2 == 1 {
                    backbeat[n.pitch as usize & 127] += 1;
                } else {
                    downbeat[n.pitch as usize & 127] += 1;
                }
            }
        }
    }
    if let Some(p) = [SNARE, CLAP].into_iter().filter(|&p| backbeat[p as usize] > 0).max_by_key(|&p| backbeat[p as usize]) {
        return p;
    }
    (0..128)
        .filter(|&p| p != KICK as usize && p != 35)
        .map(|p| (p, backbeat[p] - downbeat[p]))
        .filter(|&(_, score)| score > 0)
        .max_by_key(|&(_, score)| score)
        .map_or(SNARE, |(p, _)| p as u8)
}

/// A bar's snare roll, `bar` beats long: eighths, then sixteenths, getting louder.
fn roll(pitch: u8, color: [u8; 3], bar: f64) -> MidiClip {
    let mut clip = MidiClip::new(named("Redoble"), bar, color);
    let mut beat = 0.0;
    while beat < bar - 1e-9 {
        let step = if beat < bar / 2.0 { 0.5 } else { 0.25 };
        clip.notes.push(Note { start: beat, length: step * 0.8, pitch, velocity: (0.45 + 0.52 * (beat / bar) as f32).min(1.0), chance: 1.0 });
        beat += step;
    }
    clip
}

/// How a part `length` beats long from `start` plays `clip`: looping, if it
/// lasts whole bars of `bar` beats (or is MIDI); an audio that doesn't (a
/// voice in Off, 30.75 beats) once on the first beat of each phrase of whole
/// bars it fits in (1, 2, 4, 8… bars), silent until the next, so its second
/// lap comes in on a phrase's first beat and not before.
fn laps(clip: &Clip, start: f64, length: f64, bar: f64) -> Vec<ArrangementClip> {
    let whole = |beats: f64| (beats / bar - (beats / bar).round()).abs() < 1e-3;
    let lap = match clip {
        Clip::Audio(a) if a.length > 0.0 && bar > 0.0 && !whole(a.length) => a.length,
        _ => return vec![ArrangementClip { start, length, clip: clip.clone() }],
    };
    let bars = ((lap / bar) - 1e-6).ceil().max(1.0) as u32;
    let phrase = bars.next_power_of_two() as f64 * bar;
    let mut out = Vec::new();
    let mut at = start;
    while at < start + length - 1e-6 {
        out.push(ArrangementClip { start: at, length: lap.min(start + length - at), clip: clip.clone() });
        at += phrase;
    }
    out
}

/// A looping clip's notes over `bar` beats from `from` (in the clip's time,
/// from its start), moved to start at 0.
fn bar_of(clip: &MidiClip, from: f64, bar: f64) -> Vec<Note> {
    if clip.length <= 0.0 {
        return Vec::new();
    }
    let offset = from.rem_euclid(clip.length);
    let mut notes = Vec::new();
    let mut lap = -offset;
    while lap < bar {
        notes.extend(clip.notes.iter().filter(|n| n.start + lap >= -1e-9 && n.start + lap < bar - 1e-9).map(|n| Note { start: n.start + lap, ..*n }));
        lap += clip.length;
    }
    notes
}

/// Whether a section's drums are a half-time beat (trap: the snare or clap on
/// 3), in bars of four beats.
fn half_time_section(tracks: &[Track], section: &Section, bar: f64) -> bool {
    (bar - 4.0).abs() < 1e-9
        && section.tracks.iter().enumerate().any(|(t, &source)| {
            let Some(track) = tracks.get(t).filter(|t| t.plays_drums()) else { return false };
            let Some(Some(Clip::Midi(m))) = source.and_then(|s| track.clips.get(s)) else { return false };
            crate::drum_gen::half_time(&m.notes, &crate::drum_gen::Kit::from_rows(&track.drum_rows()))
        })
}

/// Lays the sections out on `project`'s Arrangement, replacing what it had,
/// with a marker each and the loop over the song.
pub fn lay_out_project(project: &mut Project, sections: &[Section]) {
    for track in &mut project.tracks {
        track.arrangement.clear();
    }
    let mut start = 0.0;
    project.markers.clear();
    let meter = project.meter;
    for (k, section) in sections.iter().enumerate() {
        // Its bars in the song's meter, and the last one's length (for the roll).
        let length = meter.add_bars(start, section.bars as i64) - start;
        let last_bar = meter.bar_length_at(meter.add_bars(start, section.bars as i64 - 1));
        project.markers.push(crate::project::SongMarker { beat: start, name: marker_name(&section.name).to_string() });
        // A cut: the last beat silent, before what comes next.
        let cut = if section.cut && k + 1 < sections.len() { 1.0 } else { 0.0 };
        // A build's last bar is the roll alone: the kick and the other
        // drums stop under it.
        let rolling = section.roll && section.bars > 1 && section.tracks.iter().enumerate().any(|(t, s)| s.is_some() && project.tracks.get(t).is_some_and(|t| t.plays_drums()));
        // A half-time beat (trap) turns around on its hats, with a gap,
        // not with a snare roll.
        let trap = rolling && half_time_section(&project.tracks, section, last_bar);
        for (t, &source) in section.tracks.iter().enumerate() {
            let Some(track) = project.tracks.get_mut(t) else { continue };
            let Some(clip) = source.and_then(|s| track.clips.get(s).cloned().flatten()) else { continue };
            let rolls = rolling && track.plays_drums() && matches!(clip, Clip::Midi(_));
            let drums = rolling && role(track) == Role::Drums;
            let body = if rolls || (drums && !trap) { length - last_bar } else if drums { length - f64::max(cut, 1.0) } else { length - cut };
            track.arrangement.extend(laps(&clip, start, body, meter.bar_length_at(start)));
            if rolls {
                let turn = match &clip {
                    Clip::Midi(m) if trap => {
                        let kit = crate::drum_gen::Kit::from_rows(&track.drum_rows());
                        let (notes, rolled) = crate::drum_gen::hat_turnaround(&bar_of(m, length - last_bar, last_bar), &kit, last_bar);
                        let name = if rolled { named("Redoble de charles") } else { named("Hueco") };
                        MidiClip { notes, groove: m.groove.clone(), ..MidiClip::new(name, last_bar, track.color) }
                    }
                    _ => roll(snare(track, meter.first()), track.color, last_bar),
                };
                track.arrangement.push(ArrangementClip { start: start + length - last_bar, length: last_bar - cut, clip: Clip::Midi(turn) });
            }
        }
        start += length;
    }
    project.loop_start = 0.0;
    project.loop_end = start;
    // The chord track: the chords the song plays now.
    project.chords.clear();
    let chords = crate::chord_track::song_chords(project, 0.0, start);
    crate::chord_track::put_all(&mut project.chords, 0.0, start, &chords);
}

impl PulseApp {
    /// Lays the sections out on the Arrangement, replacing what it had.
    pub fn lay_out(&mut self, sections: &[Section]) {
        if sections.is_empty() {
            return;
        }
        lay_out_project(&mut self.project, sections);
        self.selected_clip = None;
        self.view = crate::app::View::Arrangement;
        self.sync_all();
        self.sync_loop();
        self.back_to_arrangement();
        let bars: u32 = sections.iter().map(|s| s.bars).sum();
        self.status = Some(crate::theme::keys(&fill(tr("Canción de {} compases en {} partes en el Arrangement (⌘Z la deshace)"), &[&bars, &sections.len()])));
    }
}

/// The marker a section leaves on the song: its name in the interface's
/// language when it's laid out («Subida» a Build, «Estribillo» a Chorus),
/// kept so afterwards. A section's own name stays the Spanish one (the key
/// its scene is found by).
pub fn marker_name(section: &str) -> &str {
    match section {
        "Subida" => named("Subida"),
        "Estrofa" => named("Estrofa"),
        "Estribillo" => named("Estribillo"),
        "Puente" => named("Puente"),
        "Final" => named("Final"),
        _ => section,
    }
}

/// A section's name as the window shows it (its key stays Spanish).
fn section_shown(name: &str) -> &str {
    match name {
        "Subida" => tr("Subida hacia el drop"),
        "Estrofa" => tr("Estrofa"),
        "Estribillo" => tr("Estribillo"),
        "Puente" => tr("Puente"),
        "Final" => tr("Final"),
        _ => name,
    }
}

/// The window's state.
#[derive(Default)]
pub struct Window {
    pub open: bool,
    template: Option<Template>,
    sections: Vec<Section>,
}

pub fn window(app: &mut PulseApp, ctx: &egui::Context) {
    if !app.arrange.open {
        return;
    }
    let mut open = true;
    egui::Window::new(tr("Arreglo automático"))
        .id(egui::Id::new("arrange"))
        .open(&mut open)
        .collapsible(false)
        .resizable(true)
        .default_size([760.0, 520.0])
        .pivot(egui::Align2::CENTER_CENTER)
        .default_pos(ctx.content_rect().center())
        .show(ctx, |ui| contents(app, ui));
    app.arrange.open &= open;
}

fn contents(app: &mut PulseApp, ui: &mut egui::Ui) {
    ui.label(RichText::new(tr("De las escenas de Session a una canción en el Arrangement. Elige una estructura, retócala y créala.")).color(TEXT_DIM));
    ui.horizontal(|ui| {
        for template in Template::ALL {
            if ui.selectable_label(app.arrange.template == Some(template), template.label()).clicked() {
                app.arrange.template = Some(template);
                app.arrange.sections = plan(&app.project.tracks, &app.project.scene_names, template);
            }
        }
    });
    let Some(_) = app.arrange.template else { return };
    if app.arrange.sections.is_empty() {
        ui.label(RichText::new(tr("No hay clips en las escenas de Session de los que hacer una canción.")).color(ACCENT));
        return;
    }
    // Tracks that ever play (rows), sections (columns).
    let tracks = &app.project.tracks;
    let shown: Vec<usize> = (0..tracks.len()).filter(|&t| !tracks[t].is_group() && tracks[t].clips.iter().any(Option::is_some)).collect();
    let names: Vec<String> = shown.iter().map(|&t| format!("{} ({})", tracks[t].name, role(&tracks[t]).label())).collect();
    let scene_names = app.project.scene_names.clone();
    let sections = &mut app.arrange.sections;
    egui::ScrollArea::both().max_height(380.0).show(ui, |ui| {
        egui::Grid::new("arrange grid").striped(true).spacing(egui::vec2(10.0, 4.0)).show(ui, |ui| {
            ui.label("");
            for s in sections.iter_mut() {
                ui.vertical(|ui| {
                    ui.label(RichText::new(section_shown(&s.name)).strong());
                    ui.add(egui::DragValue::new(&mut s.bars).range(1..=64).suffix(tr(" c.")));
                    let scene = scene_names.get(s.scene).cloned().unwrap_or_default();
                    ui.label(RichText::new(fill(tr("Escena {}"), &[&scene])).color(TEXT_DIM).size(10.5));
                });
            }
            ui.end_row();
            for (row, &t) in shown.iter().enumerate() {
                ui.label(&names[row]);
                for s in sections.iter_mut() {
                    // Its clip in the section's scene, or else its fullest one.
                    let clips = &app.project.tracks[t].clips;
                    let fallback = if clips[s.scene].is_some() { Some(s.scene) } else { (0..NUM_SCENES).find(|&k| clips[k].is_some()) };
                    if let Some(source) = s.tracks.get_mut(t) {
                        let mut plays = source.is_some();
                        let other = source.is_some_and(|k| k != s.scene);
                        let hint = if other { tr("Toca su clip de otra escena (aquí no tiene)") } else { tr("Suena en esta parte") };
                        if ui.add_enabled(fallback.is_some(), egui::Checkbox::without_text(&mut plays)).on_hover_text(hint).changed() {
                            *source = if plays { fallback } else { None };
                        }
                    }
                }
                ui.end_row();
            }
            ui.label(RichText::new(tr("Redoble al final")).color(TEXT_DIM));
            for s in sections.iter_mut() {
                ui.checkbox(&mut s.roll, "").on_hover_text(tr("El último compás de la batería, un redoble de caja que sube; en trap, un redoble de charles y un hueco antes de lo siguiente"));
            }
            ui.end_row();
            ui.label(RichText::new(tr("Corte antes de lo siguiente")).color(TEXT_DIM));
            for s in sections.iter_mut() {
                ui.checkbox(&mut s.cut, "").on_hover_text(tr("El último tiempo en silencio, para que lo que sigue entre con fuerza"));
            }
            ui.end_row();
        });
    });
    ui.separator();
    let bars: u32 = app.arrange.sections.iter().map(|s| s.bars).sum();
    let replaces = app.project.tracks.iter().any(|t| !t.arrangement.is_empty());
    ui.horizontal(|ui| {
        let label = if replaces { tr("Crear (sustituye el Arrangement)") } else { tr("Crear en el Arrangement") };
        if ui.button(label).on_hover_text(crate::theme::keys(tr("⌘Z lo deshace"))).clicked() {
            let sections = app.arrange.sections.clone();
            app.lay_out(&sections);
            app.arrange.open = false;
        }
        ui.label(RichText::new(fill(tr("{} compases"), &[&bars])).color(TEXT_DIM));
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::Project;

    #[test]
    fn roles_come_from_instruments_names_and_notes() {
        let demo = Project::demo();
        let roles: Vec<(String, Role)> = demo.tracks.iter().map(|t| (t.name.clone(), role(t))).collect();
        let of = |name: &str| roles.iter().find(|(n, _)| n == name).map(|r| r.1);
        assert_eq!(of("Drums"), Some(Role::Drums));
        assert_eq!(of("Bass"), Some(Role::Bass));
        assert_eq!(of("Chords"), Some(Role::Harmony));
        assert_eq!(of("Lead"), Some(Role::Lead));
    }

    #[test]
    fn the_fullest_scene_is_the_drop_and_breaks_have_no_drums() {
        let demo = Project::demo();
        let sections = plan(&demo.tracks, &demo.scene_names, Template::Electronic);
        assert_eq!(sections.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["Intro", "Subida", "Drop", "Break", "Subida", "Drop", "Outro"]);
        let drums = demo.tracks.iter().position(|t| t.name == "Drums").unwrap();
        let bass = demo.tracks.iter().position(|t| t.name == "Bass").unwrap();
        let drop = &sections[2];
        // The demo's second scene is called «Drop»: it is the drop's, and the bass
        // (which has no clip there) brings its own from the other scene.
        assert_eq!(drop.scene, 1);
        assert_eq!((drop.tracks[drums], drop.tracks[bass]), (Some(1), Some(0)));
        let brk = &sections[3];
        assert!(brk.tracks[drums].is_none() && brk.tracks[bass].is_none());
        assert!(sections[0].tracks[bass].is_none(), "no bass in the intro");
        assert_eq!(sections[0].scene, 0, "«Intro» for the intro");
        // Unnamed scenes: the fullest is the drop (the first: drums, bass, chords).
        let mut unnamed = demo.clone();
        unnamed.scene_names = (1..=NUM_SCENES).map(|i| i.to_string()).collect();
        assert_eq!(plan(&unnamed.tracks, &unnamed.scene_names, Template::Electronic)[2].scene, 0);
        // Without clips, nothing.
        let empty = Project::empty();
        assert!(plan(&empty.tracks, &empty.scene_names, Template::Pop).is_empty());
    }

    /// A hard techno track in scenes (from the 2026-10b audit): its kick on a
    /// Kick Designer track, the rest of the beat (claps rolling, no kick) on a
    /// Drum Machine, an acid bass, stabs, and a loop of tops on an audio track
    /// with no name. The tops are drums, the «Break» scene is the break, the
    /// build rolls the clap, and the kick stops under the roll.
    #[test]
    fn a_hard_techno_song_in_scenes() {
        use crate::drum_gen::{self, Level, Style};
        use engine::model::{AudioClip, KickParams, WarpMode};
        let mut project = Project::empty();
        project.tempo = 147.0;
        let kit = drum_gen::Kit::from_rows(&engine::model::DRUM_VOICES.iter().map(|&(p, n)| (p, n.to_string())).collect::<Vec<_>>());
        let mut drums = Track::new("Drums", [0; 3], InstrumentKind::DrumMachine(Style::HardTechno.sound()));
        let mut sounds = Style::HardTechno.sounds();
        sounds[drum_gen::Sound::Kick as usize] = false;
        for (scene, level) in [(0, Level::Basic), (1, Level::Medium), (2, Level::Intense)] {
            let settings = drum_gen::Settings { style: Style::HardTechno, level, bars: 4, sounds, ..Default::default() };
            let (notes, groove) = drum_gen::generate(&kit, &settings, 16.0, &[], 0, engine::meter::TimeSig::COMMON);
            drums.clips[scene] = Some(Clip::Midi(MidiClip { notes, groove, ..MidiClip::new("Beat", 16.0, [0; 3]) }));
        }
        let mut kick = Track::new("Bd", [0; 3], InstrumentKind::Kick(KickParams::presets().into_iter().find(|(n, _)| *n == "Hard · Contundente").unwrap().1));
        let mut four = MidiClip::new("4/4", 16.0, [0; 3]);
        four.notes = (0..16).map(|b| Note { start: b as f64, length: 0.25, pitch: 36, velocity: 1.0, chance: 1.0 }).collect();
        for scene in 0..3 {
            kick.clips[scene] = Some(Clip::Midi(four.clone()));
        }
        let mut bass = Track::new("Acid", [0; 3], InstrumentKind::Acid(Default::default()));
        bass.clips[1] = Some(Clip::Midi(MidiClip { notes: vec![Note { start: 0.5, length: 0.25, pitch: 29, velocity: 1.0, chance: 1.0 }], ..MidiClip::new("Bass", 16.0, [0; 3]) }));
        bass.clips[2] = bass.clips[1].clone();
        let mut stab = Track::new("Stab", [0; 3], InstrumentKind::Synth(Default::default()));
        let chord: Vec<Note> = [65u8, 68, 72].iter().map(|&p| Note { start: 0.5, length: 0.25, pitch: p, velocity: 0.8, chance: 1.0 }).collect();
        stab.clips[2] = Some(Clip::Midi(MidiClip { notes: chord, ..MidiClip::new("Stab", 16.0, [0; 3]) }));
        stab.clips[3] = stab.clips[2].clone();
        let mut audio = Track::new_audio("6 Audio", [0; 3]);
        let tops = AudioClip {
            aligned: true, clean: true, hard_start: false, seamless: false, hard_laps: false,
            fades: Default::default(),
            name: "Tops_150".into(),
            color: [0; 3],
            sample: "/loops/Tops_150.wav".into(),
            length: 16.0,
            offset: 0.0,
            warp: WarpMode::Beats,
            original_bpm: 150.0,
            warp_markers: Vec::new(),
            takes: Vec::new(),
            key: None,
            gain_db: 0.0,
            transpose: 0.0,
            envelopes: Vec::new(),
            muted: false,
        };
        for scene in 0..3 {
            audio.clips[scene] = Some(Clip::Audio(tops.clone()));
        }
        project.tracks = vec![kick, drums, bass, stab, audio];
        for (scene, name) in ["Intro", "Groove", "Drop", "Break"].into_iter().enumerate() {
            project.scene_names[scene] = name.into();
        }
        assert_eq!(project.tracks.iter().map(role).collect::<Vec<_>>(), [Role::Drums, Role::Drums, Role::Bass, Role::Harmony, Role::Drums]);
        let sections = plan(&project.tracks, &project.scene_names, Template::Electronic);
        let brk = sections.iter().find(|s| s.name == "Break").unwrap();
        assert_eq!(brk.scene, 3, "the «Break» scene");
        assert_eq!(brk.tracks, [None, None, None, Some(3), None], "no drums or bass: the stabs");
        let mut app = PulseApp::headless(project);
        app.lay_out(&sections);
        let roll = app.project.tracks[1].arrangement.iter().find_map(|a| if let Clip::Midi(m) = &a.clip { (m.name == "Redoble").then(|| m.notes[0].pitch) } else { None });
        assert_eq!(roll, Some(engine::model::drum_note::CLAP), "the claps roll, not a kick");
        // The first build (bars 17 to 24): the kick and the tops stop for its last bar.
        let (build_end, last_bar) = (24.0 * 4.0, 23.0 * 4.0);
        for t in [0, 4] {
            let lane = &app.project.tracks[t].arrangement;
            assert!(lane.iter().all(|c| c.start >= build_end || c.end() <= last_bar + 1e-9), "{}: {:?}", app.project.tracks[t].name, lane.iter().map(|c| (c.start, c.end())).collect::<Vec<_>>());
        }
    }

    /// The 2026-11 audit's song: the drums only in the «Drop» scene, chords,
    /// pad and lead also in a «Break» one. The intro, the outro and the builds
    /// take the drums from the drop (a club intro keeps the kick for the DJ),
    /// and the builds roll, as «Redoble al final» says; the break has none.
    #[test]
    fn club_intros_keep_the_drums_and_builds_roll() {
        use engine::model::RackParams;
        let mut project = Project::empty();
        let beat = |pitches: &[u8]| -> Clip {
            let notes = (0..16).flat_map(|b| pitches.iter().map(move |&p| Note { start: b as f64, length: 0.25, pitch: p, velocity: 1.0, chance: 1.0 })).collect();
            Clip::Midi(MidiClip { notes, ..MidiClip::new("Beat", 16.0, [0; 3]) })
        };
        let mut kick = Track::new("Kit Techno", [0; 3], InstrumentKind::DrumRack(RackParams::default()));
        kick.clips[0] = Some(beat(&[36, 38]));
        let mut perc = Track::new("Kit Minimal", [0; 3], InstrumentKind::DrumRack(RackParams::default()));
        perc.clips[0] = Some(beat(&[42]));
        let chord: Vec<Note> = [62u8, 65, 69].iter().map(|&p| Note { start: 0.0, length: 16.0, pitch: p, velocity: 0.8, chance: 1.0 }).collect();
        let mut chords = Track::new("Acordes", [0; 3], InstrumentKind::Synth(Default::default()));
        chords.clips[0] = Some(Clip::Midi(MidiClip { notes: chord, ..MidiClip::new("Dm", 16.0, [0; 3]) }));
        chords.clips[1] = chords.clips[0].clone();
        let mut bass = Track::new("Bajo", [0; 3], InstrumentKind::Acid(Default::default()));
        bass.clips[0] = Some(beat(&[38 - 12]));
        project.tracks = vec![kick, perc, chords, bass];
        project.scene_names[0] = "Drop".into();
        project.scene_names[1] = "Break".into();
        let sections = plan(&project.tracks, &project.scene_names, Template::Electronic);
        let names: Vec<&str> = sections.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["Intro", "Subida", "Drop", "Break", "Subida", "Drop", "Outro"]);
        for s in &sections {
            let drums = s.name != "Break";
            assert_eq!(s.tracks[0].is_some() && s.tracks[1].is_some(), drums, "{}: {:?}", s.name, s.tracks);
            assert_eq!(s.tracks[3].is_some(), s.name == "Drop", "{}: the bass only in the drops", s.name);
        }
        let mut app = PulseApp::headless(project);
        app.lay_out(&sections);
        let rolls: Vec<f64> = app.project.tracks[0].arrangement.iter().filter(|c| c.clip.name() == "Redoble").map(|c| c.start).collect();
        // Builds of 8 bars from bar 17 and from bar 57: each one's last bar.
        assert_eq!(rolls, [23.0 * 4.0, 63.0 * 4.0]);
        // The intro starts with the kick.
        assert_eq!(app.project.tracks[0].arrangement[0].start, 0.0);
    }

    /// A trap song (the 2026-11 trap audit): the beat on one Drum Machine,
    /// the hats on another, in «Estrofa» and «Estribillo» scenes. Pop's verses
    /// end on a hat roll and a gap before the chorus, not on an EDM snare
    /// roll; a four-on-the-floor song keeps its snare roll.
    #[test]
    fn trap_verses_turn_around_on_the_hats() {
        use crate::drum_gen::{self, Level, Style};
        use engine::model::drum_note::{CLAP, CLOSED_HAT, KICK, SNARE};
        let kit = drum_gen::Kit::from_rows(&engine::model::DRUM_VOICES.iter().map(|&(p, n)| (p, n.to_string())).collect::<Vec<_>>());
        let beat = |sounds: &[drum_gen::Sound], level| {
            let mut chosen = [false; stems::drums::VOICES];
            sounds.iter().for_each(|&s| chosen[s as usize] = true);
            let settings = drum_gen::Settings { style: Style::Trap, level, bars: 4, sounds: chosen, ..Default::default() };
            let (notes, groove) = drum_gen::generate(&kit, &settings, 16.0, &[], 0, engine::meter::TimeSig::COMMON);
            Clip::Midi(MidiClip { notes, groove, ..MidiClip::new("Trap", 16.0, [0; 3]) })
        };
        use drum_gen::Sound as S;
        let mut drums = Track::new("Batería", [0; 3], InstrumentKind::DrumMachine(Style::Trap.sound()));
        let mut hats = Track::new("Charles", [0; 3], InstrumentKind::DrumMachine(Style::Trap.sound()));
        for (scene, level) in [(0, Level::Medium), (1, Level::Intense)] {
            drums.clips[scene] = Some(beat(&[S::Kick, S::Snare, S::Clap], level));
            hats.clips[scene] = Some(beat(&[S::Hat], level));
        }
        let mut bass = Track::new("808", [0; 3], InstrumentKind::Synth(Default::default()));
        bass.clips[0] = Some(Clip::Midi(MidiClip { notes: vec![Note { start: 0.0, length: 2.0, pitch: 29, velocity: 1.0, chance: 1.0 }], ..MidiClip::new("808", 16.0, [0; 3]) }));
        bass.clips[1] = bass.clips[0].clone();
        let mut project = Project::empty();
        project.tempo = 140.0;
        project.tracks = vec![drums, hats, bass];
        project.scene_names[0] = "Estrofa".into();
        project.scene_names[1] = "Estribillo".into();
        let sections = plan(&project.tracks, &project.scene_names, Template::Pop);
        assert!(sections[1].roll && sections[1].name == "Estrofa");
        let mut app = PulseApp::headless(project);
        app.lay_out(&sections);
        // The first verse: bars 9 to 24; its last bar from beat 92.
        let at = |t: usize, start: f64| app.project.tracks[t].arrangement.iter().find(|c| (c.start - start).abs() < 1e-9).cloned();
        let Some(Clip::Midi(roll)) = at(1, 92.0).map(|c| c.clip) else { panic!("the hats' turnaround") };
        assert_eq!(roll.name, "Redoble de charles");
        let triplet = |b: f64| ((b * 6.0) - (b * 6.0).round()).abs() < 1e-6 && ((b * 4.0) - (b * 4.0).round()).abs() > 1e-6;
        assert!(roll.notes.iter().any(|n| n.pitch == CLOSED_HAT && triplet(n.start)), "triplets");
        let last: Vec<&Note> = roll.notes.iter().filter(|n| n.start >= 3.0).collect();
        assert!(last.len() >= 8 && last.windows(2).all(|w| w[1].velocity > w[0].velocity), "rising into the chorus");
        let Some(Clip::Midi(gap)) = at(0, 92.0).map(|c| c.clip) else { panic!("the beat's last bar") };
        assert_eq!(gap.name, "Hueco");
        assert!(gap.notes.iter().any(|n| n.pitch == KICK && n.start == 0.0) && gap.notes.iter().any(|n| [CLAP, SNARE].contains(&n.pitch) && n.start == 2.0), "its first half, the snare on 3");
        assert!(gap.notes.iter().all(|n| n.start < 3.0), "the last beat empty");
        let snare_rolls = app.project.tracks.iter().flat_map(|t| &t.arrangement).filter(|c| c.clip.name() == "Redoble").count();
        assert_eq!(snare_rolls, 0, "no snare roll in trap");
        // The 808 plays on through.
        assert!(app.project.tracks[2].arrangement.iter().any(|c| c.start == 32.0 && c.length == 64.0));
        // A house song in the same scenes keeps its snare roll.
        let mut house = app.project.clone();
        let four: Vec<Note> = (0..16).flat_map(|b| [Note { start: b as f64, length: 0.25, pitch: KICK, velocity: 1.0, chance: 1.0 }, Note { start: b as f64 + 0.5, length: 0.25, pitch: CLOSED_HAT, velocity: 0.7, chance: 1.0 }]).chain((0..8).map(|b| Note { start: b as f64 * 2.0 + 1.0, length: 0.25, pitch: CLAP, velocity: 1.0, chance: 1.0 })).collect();
        for t in 0..2 {
            for scene in 0..2 {
                house.tracks[t].clips[scene] = Some(Clip::Midi(MidiClip { notes: four.clone(), ..MidiClip::new("House", 16.0, [0; 3]) }));
            }
        }
        let sections = plan(&house.tracks, &house.scene_names, Template::Pop);
        let mut app = PulseApp::headless(house);
        app.lay_out(&sections);
        assert!(app.project.tracks[0].arrangement.iter().any(|c| c.start == 92.0 && c.clip.name() == "Redoble"));
    }

    /// In 3/4 the sections are bars of three and the roll fills the last one.
    #[test]
    fn a_waltz_lays_out_in_its_bars() {
        let mut app = PulseApp::headless(Project::demo());
        app.project.meter = engine::meter::Meter::new(engine::meter::TimeSig::new(3, 4));
        let sections = plan(&app.project.tracks, &app.project.scene_names, Template::Electronic);
        app.lay_out(&sections);
        let drums = app.project.tracks.iter().position(|t| t.name == "Drums").unwrap();
        let lane = &app.project.tracks[drums].arrangement;
        assert_eq!((lane[0].start, lane[0].length), (0.0, 48.0), "16 bars of 3");
        let roll = lane.iter().find(|c| c.clip.name() == "Redoble").expect("a roll");
        assert_eq!((roll.start, roll.length), (48.0 + 21.0, 2.0), "the build's last bar, a beat short");
        assert_eq!(app.project.loop_end, 96.0 * 3.0);
    }

    #[test]
    fn the_window_shows_the_plan() {
        let mut app = PulseApp::headless(Project::demo());
        app.open_panel(crate::app::Panel::Arrange);
        app.arrange.template = Some(Template::Pop);
        app.arrange.sections = plan(&app.project.tracks, &app.project.scene_names, Template::Pop);
        let ctx = egui::Context::default();
        let input = || egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1600.0, 1000.0))), ..Default::default() };
        let _ = ctx.run_ui(input(), |ui| window(&mut app, ui.ctx()));
        let output = ctx.run_ui(input(), |ui| window(&mut app, ui.ctx()));
        let mut texts = Vec::new();
        fn collect(shape: &egui::Shape, texts: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(t) => texts.push(t.galley.text().to_string()),
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| collect(s, texts)),
                _ => {}
            }
        }
        output.shapes.iter().for_each(|s| collect(&s.shape, &mut texts));
        for expected in ["Estribillo", "Puente", "Bass (bajo)"] {
            assert!(texts.iter().any(|t| t == expected), "{expected}: {texts:?}");
        }
        assert!(texts.iter().any(|t| t.starts_with("Crear")));
    }

    /// In English the window, and the generators' and voice tools' texts,
    /// speak English; the sections keep their Spanish keys, and what laying
    /// them out makes (markers, rolls) is named in English.
    #[test]
    fn the_generators_speak_english() {
        crate::i18n::with(crate::i18n::Language::English, || {
            let mut app = PulseApp::headless(Project::demo());
            app.open_panel(crate::app::Panel::Arrange);
            app.arrange.template = Some(Template::Pop);
            app.arrange.sections = plan(&app.project.tracks, &app.project.scene_names, Template::Pop);
            let ctx = egui::Context::default();
            let input = || egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1600.0, 1000.0))), ..Default::default() };
            let _ = ctx.run_ui(input(), |ui| window(&mut app, ui.ctx()));
            let output = ctx.run_ui(input(), |ui| window(&mut app, ui.ctx()));
            let mut texts = Vec::new();
            fn collect(shape: &egui::Shape, texts: &mut Vec<String>) {
                match shape {
                    egui::Shape::Text(t) => texts.push(t.galley.text().to_string()),
                    egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| collect(s, texts)),
                    _ => {}
                }
            }
            output.shapes.iter().for_each(|s| collect(&s.shape, &mut texts));
            for expected in ["Auto-arrange", "Pop (intro, verse, chorus, bridge, ending)", "Chorus", "Bridge", "Verse", "Bass (bass)", "Roll at the end", "Cut before the next section"] {
                assert!(texts.iter().any(|t| t == expected), "{expected}: {texts:?}");
            }
            assert!(texts.iter().any(|t| t.starts_with("Create")), "{texts:?}");
            assert!(!texts.iter().any(|t| t == "Estribillo" || t.contains("Redoble")), "{texts:?}");
            assert_eq!(app.arrange.sections[1].name, "Estrofa", "the section's key stays Spanish");
            let sections = app.arrange.sections.clone();
            app.lay_out(&sections);
            let markers: Vec<&str> = app.project.markers.iter().map(|m| m.name.as_str()).collect();
            assert_eq!(markers, ["Intro", "Verse", "Chorus", "Verse", "Chorus", "Bridge", "Chorus", "Ending"]);
            assert!(app.project.tracks.iter().flat_map(|t| &t.arrangement).any(|c| c.clip.name() == "Roll"));
            assert!(!app.project.tracks.iter().flat_map(|t| &t.arrangement).any(|c| c.clip.name() == "Redoble"));

            use engine::follow::{Follow, FollowKind};
            let next = Follow { a: FollowKind::Next, count: 2, ..Default::default() };
            assert_eq!(crate::follow_ui::summary(&next), "Next after 2 loops");
            assert_eq!(crate::follow_ui::summary(&Follow::default()), "No follow action");
            let bass = crate::accompany::Part::BassWalking;
            assert_eq!((bass.label(), bass.name()), ("Bass: walking", "Bajo: caminante"), "the Spanish name finds the clips old projects have");
            assert!(bass.hint().starts_with("One note per beat"));
            assert_eq!(crate::to_midi::ToMidi::Chords.label(), "Chords");
            assert_eq!(crate::drum_gen::Level::Intense.label(), "Intense");
            assert_eq!(crate::beatbox::Drum::Kick.sound(), "\"boom\"");
            assert_eq!(crate::lyrics_ui::Language::Spanish.label(), "Spanish");
            assert_eq!(crate::lyrics_ui::language_name("en"), "English");
        });
    }

    #[test]
    fn laying_out_makes_the_song_with_rolls_and_cuts() {
        let mut app = PulseApp::headless(Project::demo());
        let sections = plan(&app.project.tracks, &app.project.scene_names, Template::Electronic);
        app.lay_out(&sections);
        let drums = app.project.tracks.iter().position(|t| t.name == "Drums").unwrap();
        let lane = &app.project.tracks[drums].arrangement;
        // Intro 16 bars (64 beats) from 0; the first build (8 bars) from 64 ends
        // with a roll in its last bar, cut a beat short; the drop from 96.
        assert_eq!(lane[0].start, 0.0);
        assert_eq!(lane[0].length, 64.0);
        let roll = lane.iter().find(|c| c.clip.name() == "Redoble").expect("a roll");
        assert_eq!((roll.start, roll.length), (64.0 + 28.0, 3.0));
        assert!(lane.iter().any(|c| c.start == 96.0), "the drop");
        // The bass only plays in the drops.
        let bass = app.project.tracks.iter().position(|t| t.name == "Bass").unwrap();
        let starts: Vec<f64> = app.project.tracks[bass].arrangement.iter().map(|c| c.start).collect();
        assert_eq!(starts, vec![96.0, 256.0]);
        assert_eq!(app.project.loop_end, 384.0, "96 bars");
        // A marker at each part.
        let markers: Vec<(f64, &str)> = app.project.markers.iter().map(|m| (m.beat, m.name.as_str())).collect();
        assert_eq!(markers[..3], [(0.0, "Intro"), (64.0, "Subida"), (96.0, "Drop")]);
        assert_eq!(markers.len(), 7);
        assert!(app.view == crate::app::View::Arrangement);
    }

    /// An audio clip in Off for the project's tempo, `beats` long.
    fn audio(name: &str, path: &str, beats: f64) -> engine::model::AudioClip {
        engine::model::AudioClip {
            aligned: true, clean: true, hard_start: false, seamless: false, hard_laps: false,
            fades: Default::default(),
            name: name.into(),
            color: [0; 3],
            sample: path.into(),
            length: beats,
            offset: 0.0,
            warp: engine::model::WarpMode::Off,
            original_bpm: 120.0,
            warp_markers: Vec::new(),
            takes: Vec::new(),
            key: None,
            gain_db: 0.0,
            transpose: 0.0,
            envelopes: Vec::new(),
            muted: false,
        }
    }

    /// The 2026-11 trap audit: a chord sample cut into a Drum Pads («Trocear»)
    /// plays chords, not drums. Sliced for real, the chord loop's pads are
    /// harmony and a drum break's stay drums; in the arrangement the chords'
    /// pads don't come into the verses (their scene doesn't have them) nor roll,
    /// and the mix assistant takes them for chords (no drum compressor).
    #[test]
    fn slices_of_a_chord_sample_are_harmony_and_a_break_stays_drums() {
        use crate::app::ClipRef;
        let rate = 48_000u32;
        let n = 4 * rate as usize;
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/test-media");
        std::fs::create_dir_all(&dir).unwrap();
        // The audit's Fm, Eb, Db, C: a chord every two beats at 120 BPM (1 s).
        let chords = [[53.0, 56.0, 60.0], [51.0, 55.0, 58.0], [49.0, 53.0, 56.0], [48.0, 52.0, 55.0]];
        let pitched: Vec<f32> = (0..n)
            .map(|i| {
                let t = i as f32 / rate as f32;
                let chord = chords[t as usize % 4];
                let env = (-(t % 1.0) * 1.5).exp();
                chord.iter().map(|&p: &f32| (std::f32::consts::TAU * 440.0 * 2f32.powf((p - 69.0) / 12.0) * t).sin()).sum::<f32>() * 0.2 * env
            })
            .collect();
        // A break that doesn't say so in its name: a kick every two beats
        // (a sweep down to 50 Hz) and noisy hats every eighth.
        let mut seed = 1u32;
        let hits: Vec<f32> = (0..n)
            .map(|i| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let noise = (seed >> 9) as f32 / (1u32 << 23) as f32 * 2.0 - 1.0;
                let t = i as f32 / rate as f32;
                let (hat, kick) = (t % 0.25, t % 1.0);
                let thump = (std::f32::consts::TAU * (50.0 * kick + 60.0 * (1.0 - (-kick * 30.0).exp()) / 30.0)).sin() * (-kick * 8.0).exp();
                noise * 0.4 * (-hat * 40.0).exp() + 0.6 * thump
            })
            .collect();
        let mut project = Project::empty();
        project.tempo = 120.0;
        project.tracks.clear();
        let mut paths = Vec::new();
        for (name, sound) in [("Acordes Fm", &pitched), ("Loop 7", &hits)] {
            let path = dir.join(format!("trozos-{name}-{}.wav", std::process::id()));
            crate::export::write(&path, sound, sound, rate, crate::export::BitDepth::Float32, 1.0).unwrap();
            let mut track = Track::new_audio(name, [0; 3]);
            track.clips[0] = Some(Clip::Audio(audio(name, &path.to_string_lossy(), 8.0)));
            project.tracks.push(track);
            paths.push(path);
        }
        let mut app = PulseApp::headless(project);
        app.slice_mode = crate::slicing::SliceMode::Grid(1.0);
        app.slice_clip(ClipRef::Session { track: 0, slot: 0 });
        app.slice_clip(ClipRef::Session { track: 1, slot: 0 });
        let (sample, brk) = (&app.project.tracks[2], &app.project.tracks[3]);
        assert!(sample.is_drums() && brk.is_drums(), "{:?}", app.status);
        assert!(sample.melodic && !brk.melodic);
        assert_eq!((role(sample), role(brk)), (Role::Harmony, Role::Drums));
        assert!(!crate::mix_assist::is_drums(sample) && crate::mix_assist::is_drums(brk));
        assert_eq!(crate::mix_assist::track_role(sample), Some(crate::mix_assist::Role::Chords));
        assert_eq!(crate::mix_assist::track_role(brk), Some(crate::mix_assist::Role::Drums));
        // The saved project keeps it; one from before loads as drums.
        let json = serde_json::to_string(sample).unwrap();
        assert!(serde_json::from_str::<Track>(&json).unwrap().melodic);
        assert!(!serde_json::to_string(brk).unwrap().contains("melodic"));
        // A project saved before the mark: opened, its chord slices are
        // heard again and marked (not a change to save), the break's not.
        let mut old = app.project.clone();
        old.tracks.iter_mut().for_each(|t| t.melodic = false);
        let started = std::time::Instant::now();
        app.replace_project(old, None);
        println!("recalculado al abrir en {:.1} ms", started.elapsed().as_secs_f64() * 1000.0);
        assert!(app.project.tracks[2].melodic && !app.project.tracks[3].melodic);
        assert!(!app.is_dirty());
        // Drum Pads not made of slices are left as they are.
        let mut kit = app.project.clone();
        kit.tracks[2].melodic = false;
        kit.tracks[2].samples = kit.tracks[2].samples.iter().map(|_| paths[0].to_string_lossy().into_owned()).collect();
        app.replace_project(kit, None);
        assert!(!app.project.tracks[2].melodic);
        for path in paths {
            std::fs::remove_file(path).ok();
        }

        // In a song: the drums in both scenes, the chord pads only in the chorus.
        let mut song = Project::empty();
        song.tracks.clear();
        let beat = |pitches: &[u8]| -> Clip {
            let notes = (0..16).flat_map(|b| pitches.iter().map(move |&p| Note { start: b as f64, length: 0.25, pitch: p, velocity: 1.0, chance: 1.0 })).collect();
            Clip::Midi(MidiClip { notes, ..MidiClip::new("Beat", 16.0, [0; 3]) })
        };
        let mut drums = Track::new("Ritmo", [0; 3], InstrumentKind::DrumRack(Default::default()));
        drums.clips[0] = Some(beat(&[36, 38]));
        drums.clips[1] = drums.clips[0].clone();
        let mut pads = Track::new("Sample troceado", [0; 3], InstrumentKind::DrumRack(Default::default()));
        pads.melodic = true;
        pads.clips[1] = Some(beat(&[36, 37, 38, 39]));
        song.tracks = vec![drums, pads];
        song.scene_names[0] = "Estrofa".into();
        song.scene_names[1] = "Estribillo".into();
        let sections = plan(&song.tracks, &song.scene_names, Template::Pop);
        for s in &sections {
            assert_eq!(s.tracks[1].is_some(), s.name == "Estribillo", "{}: {:?}", s.name, s.tracks);
        }
        let mut app = PulseApp::headless(song);
        app.lay_out(&sections);
        assert!(app.project.tracks[1].arrangement.iter().all(|c| c.clip.name() != "Redoble"), "the chords don't roll");
        assert!(app.project.tracks[0].arrangement.iter().any(|c| c.clip.name() == "Redoble"), "the drums do");
    }

    /// The trap audit's voice: 30.75 beats in Off. In a 16-bar chorus it
    /// came in again 1.25 beats before bar 9; now it starts on bars 1 and 9
    /// of each part, and a loop of whole bars still loops as one clip.
    #[test]
    fn an_audio_of_uneven_length_starts_on_each_phrase() {
        let mut song = Project::empty();
        song.tracks.clear();
        let mut voice = Track::new_audio("Voz", [0; 3]);
        voice.clips[0] = Some(Clip::Audio(audio("Voz", "/voces/voz.wav", 30.75)));
        let mut tops = Track::new_audio("Tops", [0; 3]);
        tops.clips[0] = Some(Clip::Audio(audio("Tops", "/loops/tops.wav", 16.0)));
        song.tracks = vec![voice, tops];
        song.scene_names[0] = "Estribillo".into();
        let sections = plan(&song.tracks, &song.scene_names, Template::Pop);
        let mut app = PulseApp::headless(song);
        app.lay_out(&sections);
        let chorus = app.project.markers.iter().find(|m| m.name == "Estribillo").unwrap().beat;
        let lane: Vec<(f64, f64)> = app.project.tracks[0].arrangement.iter().filter(|c| c.start >= chorus && c.start < chorus + 64.0).map(|c| (c.start - chorus, c.length)).collect();
        assert_eq!(lane, [(0.0, 30.75), (32.0, 30.75)]);
        for clip in &app.project.tracks[0].arrangement {
            assert!(clip.start.rem_euclid(32.0) < 1e-9, "on a phrase's first beat: {}", clip.start);
            assert!(clip.length <= 30.75 + 1e-9);
        }
        let tops: Vec<(f64, f64)> = app.project.tracks[1].arrangement.iter().filter(|c| c.start == chorus).map(|c| (c.start - chorus, c.length)).collect();
        assert_eq!(tops, [(0.0, 64.0)], "whole bars: one clip that loops");
        // Shorter than a bar, it comes in on every bar.
        let short = laps(&Clip::Audio(audio("Grito", "/x.wav", 3.0)), 8.0, 16.0, 4.0);
        assert_eq!(short.iter().map(|c| (c.start, c.length)).collect::<Vec<_>>(), [(8.0, 3.0), (12.0, 3.0), (16.0, 3.0), (20.0, 3.0)]);
    }
}
