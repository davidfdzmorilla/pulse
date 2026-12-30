//! Turns notes captured by the engine into clips.
//!
//! The engine decides when a take starts (quantized) and reports each note on
//! note-off. The UI collects them per take and builds the clip when the engine
//! reports the take has ended, so notes flushed at the very end are included.
//! The controllers moved meanwhile (pitch bend, the wheel…) become the clip's
//! lanes (see `expression`).

use engine::model::{ControlLane, Note};
use engine::{RecordedControl, RecordedNote, SharedState};
use std::sync::atomic::Ordering;

pub struct SessionTake {
    pub track: usize,
    pub slot: usize,
    /// Set once the engine has started the take.
    pub start: Option<f64>,
    /// Whether the engine has acknowledged the take (queued or recording).
    seen: bool,
    /// Frames waited for acknowledgement; a take the engine never accepts is dropped.
    waited: u32,
    /// Transport position when the user stopped the take.
    pub stop_at: Option<f64>,
    /// Transport position seen on the last frame while recording.
    last_position: f64,
    notes: Vec<RecordedNote>,
    controls: Vec<(usize, RecordedControl)>,
}

pub struct ArrangementTake {
    pub start: f64,
    /// Transport position seen on the last frame while recording.
    pub last_position: f64,
    seen: bool,
    notes: Vec<RecordedNote>,
    /// Controllers moved, with the pass over the loop each came in.
    controls: Vec<(usize, RecordedControl)>,
    /// The passes over the loop finished so far (beats from, to), and where the
    /// current one began.
    passes: Vec<(f64, f64)>,
    pass_start: f64,
    /// The engine's count of times round the loop, as last seen.
    laps: u32,
    /// Past the punch-out: the engine has been told to stop recording.
    pub punched_out: bool,
    /// Where the playhead has just been sent, until the transport gets there
    /// (see [`Recorder::jump`]).
    jumping: Option<(f64, u32)>,
}

/// A finished take, ready to become a clip.
pub enum Finished {
    Session { track: usize, slot: usize, start: f64, length: f64, notes: Vec<Note>, controls: Vec<ControlLane> },
    Arrangement { track: usize, start: f64, length: f64, notes: Vec<Note>, controls: Vec<ControlLane> },
    /// An arrangement take ended; audio tracks record exactly these spans, one per
    /// pass over the loop (one alone without a loop), in the order they were played.
    ArrangementEnded { passes: Vec<(f64, f64)> },
    /// The engine never started the take (e.g. the slot was filled meanwhile).
    Cancelled,
}

#[derive(Default)]
pub struct Recorder {
    pub session: Vec<SessionTake>,
    pub arrangement: Option<ArrangementTake>,
}

/// Rounds a take starting at `start` up to whole bars of the song, at least one.
fn bars(meter: &engine::meter::Meter, start: f64, length: f64) -> f64 {
    let end = meter.next_bar(start + length - 1e-9);
    (end - start).max(meter.add_bars(start, 1) - start)
}

/// After the playhead is sent somewhere, the transport is taken to be there
/// when it is within these beats past it, or after these frames.
const JUMP_REACH: f64 = 1.0;
const JUMP_FRAMES: u32 = 30;

/// How early, in beats, a note may come and still belong to a take.
const EARLY: f64 = 0.125;

fn local_notes(notes: &[RecordedNote], start: f64, length: f64) -> Vec<Note> {
    let mut local: Vec<Note> = notes
        .iter()
        .map(|n| Note {
            start: n.start - start,
            length: n.length,
            pitch: n.pitch,
            velocity: n.velocity, chance: 1.0,
        })
        // A note played a hair early (the downbeat, or after latency compensation) is its first.
        .filter(|n| n.start >= -EARLY && n.start < length)
        .map(|mut n| {
            n.start = n.start.max(0.0);
            n.length = n.length.min(length - n.start);
            n
        })
        .collect();
    local.sort_by(|a, b| a.start.total_cmp(&b.start).then(a.pitch.cmp(&b.pitch)));
    local
}

/// Only what was played between the punch-in and the punch-out.
fn punched(passes: &[(f64, f64)], punch: (Option<f64>, Option<f64>)) -> Vec<(f64, f64)> {
    let (punch_in, punch_out) = (punch.0.unwrap_or(f64::NEG_INFINITY), punch.1.unwrap_or(f64::INFINITY));
    passes.iter().map(|&(from, to)| (from.max(punch_in), to.min(punch_out))).filter(|(from, to)| to - from > 1e-6).collect()
}

impl Recorder {
    /// The spans the arrangement take going on would record if it ended now
    /// (none before the engine has started it).
    pub fn passes_so_far(&self, punch: (Option<f64>, Option<f64>)) -> Vec<(f64, f64)> {
        let Some(take) = self.arrangement.as_ref().filter(|t| t.seen) else { return Vec::new() };
        let mut passes = take.passes.clone();
        passes.push((take.pass_start, take.last_position.max(take.pass_start)));
        punched(&passes, punch)
    }

    /// After tracks were added, removed or moved (`new` is where each one is
    /// now): what a take holds stays with its track, and goes with it.
    pub fn follow(&mut self, new: impl Fn(usize) -> Option<usize>) {
        self.session.retain_mut(|take| new(take.track).map(|t| take.track = t).is_some());
        let takes = self.session.iter_mut().map(|t| (&mut t.notes, &mut t.controls));
        for (notes, controls) in takes.chain(self.arrangement.as_mut().map(|t| (&mut t.notes, &mut t.controls))) {
            notes.retain_mut(|n| new(n.track).map(|t| n.track = t).is_some());
            controls.retain_mut(|(_, c)| new(c.track).map(|t| c.track = t).is_some());
        }
    }

    pub fn start_session(&mut self, track: usize, slot: usize) {
        self.session.retain(|t| t.track != track);
        self.session.push(SessionTake { track, slot, start: None, seen: false, waited: 0, stop_at: None, last_position: 0.0, notes: Vec::new(), controls: Vec::new() });
    }

    pub fn stop_session(&mut self, track: usize, position: f64) {
        if let Some(take) = self.session.iter_mut().find(|t| t.track == track) {
            take.stop_at.get_or_insert(position);
        }
    }

    pub fn start_arrangement(&mut self, start: f64) {
        self.arrangement = Some(ArrangementTake { start, last_position: start, seen: false, notes: Vec::new(), controls: Vec::new(), passes: Vec::new(), pass_start: start, laps: 0, punched_out: false, jumping: None });
    }

    /// The playhead is sent from `from` to `to` in the middle of an arrangement
    /// take: what was played so far is a stretch of its own, and the take goes
    /// on from `to`.
    pub fn jump(&mut self, from: f64, to: f64) {
        let Some(take) = &mut self.arrangement else { return };
        if !take.seen {
            return;
        }
        take.passes.push((take.pass_start, from.max(take.pass_start)));
        take.pass_start = to;
        take.last_position = to;
        take.jumping = Some((to, 0));
    }

    /// Distributes controllers moved while recording among the takes. Over the
    /// Arrangement each goes with the pass over the loop it came in.
    pub fn add_controls(&mut self, controls: Vec<RecordedControl>) {
        for control in controls {
            if let Some(take) = self.session.iter_mut().find(|t| t.track == control.track) {
                take.controls.push((0, control));
            } else if let Some(take) = &mut self.arrangement {
                // Back before the last one of its track: the loop came round.
                let last = take.controls.iter().rev().find(|(_, c)| c.track == control.track).map(|&(pass, c)| (pass, c.beat));
                let pass = match last {
                    Some((pass, beat)) if control.beat + 1e-6 < beat => (pass + 1).max(take.passes.len()),
                    Some((pass, _)) => pass.max(take.passes.len()),
                    None => take.passes.len(),
                };
                take.controls.push((pass, control));
            }
        }
    }

    /// Distributes captured notes and returns the takes that ended this frame.
    /// `looped` is the arrangement loop, if it is on: passes wrap at its end.
    /// `punch` (in, out): an arrangement take keeps only what was played between
    /// them. `midi` are the tracks notes land on; one no longer in `armed` was
    /// disarmed on the way and keeps what it had.
    pub fn update(&mut self, notes: Vec<RecordedNote>, state: &SharedState, armed: &[bool], midi: &[bool], looped: Option<(f64, f64)>, punch: (Option<f64>, Option<f64>), meter: &engine::meter::Meter) -> Vec<Finished> {
        for note in notes {
            if let Some(take) = self.session.iter_mut().find(|t| t.track == note.track) {
                take.notes.push(note);
            } else if let Some(take) = &mut self.arrangement {
                take.notes.push(note);
            }
        }

        let mut finished = Vec::new();
        let position = state.position();
        self.session.retain_mut(|take| {
            let status = &state.tracks[take.track];
            let recording = status.recording.load(Ordering::Relaxed);
            let queued = status.queued_record.load(Ordering::Relaxed)
                && status.queued.load(Ordering::Relaxed) == take.slot as i32;
            if recording == take.slot as i32 {
                take.seen = true;
                take.start = Some(status.record_start());
                take.last_position = position;
                return true;
            }
            if queued {
                take.seen = true;
                return true;
            }
            match take.start {
                Some(start) => {
                    let notes_end = take.notes.iter().map(|n| n.start + n.length).fold(start, f64::max);
                    // Stopping the transport ends the take and takes the position
                    // back to the start: the take reaches where it had got to.
                    let stopped = if state.playing.load(Ordering::Relaxed) { position } else { take.last_position };
                    let end = take.stop_at.unwrap_or(stopped).max(notes_end);
                    let length = bars(meter, start, end - start);
                    finished.push(Finished::Session {
                        track: take.track,
                        slot: take.slot,
                        start,
                        length,
                        notes: local_notes(&take.notes, start, length),
                        controls: crate::expression::take_lanes(&take.controls, start, length),
                    });
                    false
                }
                None => {
                    take.waited += 1;
                    let gave_up = take.seen || take.waited > 30;
                    if gave_up {
                        finished.push(Finished::Cancelled);
                    }
                    !gave_up
                }
            }
        });

        let engine_recording = state.arrangement_recording.load(Ordering::Relaxed);
        if let Some(take) = &mut self.arrangement {
            // Until the transport is where it was sent, its position says nothing.
            let arriving = match &mut take.jumping {
                Some((to, waited)) => {
                    *waited += 1;
                    !(position >= *to && position < *to + JUMP_REACH) && *waited < JUMP_FRAMES
                }
                None => false,
            };
            if !arriving {
                take.jumping = None;
            }
            if engine_recording && arriving {
            } else if engine_recording {
                // Back at the loop's start: a pass is done. Counted by the engine:
                // the window not drawn, several go by between two looks.
                let laps = state.laps();
                let done = if take.seen { laps.wrapping_sub(take.laps) } else { 0 };
                match looped {
                    Some((loop_start, loop_end)) => {
                        for _ in 0..done {
                            take.passes.push((take.pass_start, loop_end.max(take.pass_start)));
                            take.pass_start = loop_start;
                        }
                    }
                    // The loop switched off on the way back.
                    None if take.seen && position + 1e-6 < take.last_position => {
                        take.passes.push((take.pass_start, take.last_position.max(take.pass_start)));
                        take.pass_start = position;
                    }
                    None => {}
                }
                take.laps = laps;
                take.seen = true;
                take.last_position = position;
            } else if take.seen {
                let mut take = self.arrangement.take().expect("checked above");
                take.passes.push((take.pass_start, take.last_position));
                let wrapped = take.passes.len() > 1;
                let (punch_in, punch_out) = (punch.0.unwrap_or(f64::NEG_INFINITY), punch.1.unwrap_or(f64::INFINITY));
                let passes = punched(&take.passes, punch);
                finished.push(Finished::ArrangementEnded { passes });
                // Looped, the notes of every pass land in the loop (overdubbed).
                let start = match looped {
                    Some((loop_start, _)) if wrapped => take.start.min(loop_start).floor(),
                    _ => take.start.floor(),
                };
                let start = if start < punch_in { punch_in } else { start };
                for (track, &is_midi) in midi.iter().enumerate() {
                    let notes: Vec<RecordedNote> = take.notes.iter().filter(|n| n.track == track).copied().collect();
                    let controls: Vec<(usize, RecordedControl)> = take.controls.iter().filter(|(_, c)| c.track == track && c.beat >= punch_in - 1e-9 && c.beat < punch_out).copied().collect();
                    if !is_midi || (notes.is_empty() && controls.is_empty()) {
                        continue;
                    }
                    let length = match looped {
                        Some((_, loop_end)) if wrapped => loop_end - start,
                        _ if punch.1.is_some() && take.last_position >= punch_out - 1e-6 => punch_out - start,
                        _ => {
                            // Disarmed on the way: up to the last it played.
                            let reached = if armed.get(track) == Some(&true) { take.last_position } else { controls.iter().map(|(_, c)| c.beat).fold(start, f64::max) };
                            bars(meter, start, notes.iter().map(|n| n.start + n.length).fold(reached, f64::max) - start)
                        }
                    };
                    if length <= 0.0 {
                        continue;
                    }
                    let controls = crate::expression::take_lanes(&controls, start, length);
                    let notes = local_notes(&notes, start, length);
                    if notes.is_empty() && controls.is_empty() {
                        continue;
                    }
                    finished.push(Finished::Arrangement { track, start, length, notes, controls });
                }
            }
        }
        finished
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(start: f64, length: f64, pitch: u8) -> RecordedNote {
        RecordedNote { track: 0, pitch, velocity: 0.8, start, length }
    }

    #[test]
    fn takes_round_up_to_bars_and_use_clip_time() {
        let notes = [note(8.5, 1.0, 60), note(10.0, 0.5, 62), note(7.0, 0.5, 40)];
        let common = engine::meter::Meter::COMMON;
        let local = local_notes(&notes, 8.0, bars(&common, 8.0, 3.0));
        assert_eq!(bars(&common, 8.0, 3.0), 4.0);
        assert_eq!(bars(&common, 8.0, 4.5), 8.0);
        // In 3/4 a take ends on its bars: from bar 2 (beat 3), 4 beats make two bars.
        let waltz = engine::meter::Meter::new(engine::meter::TimeSig::new(3, 4));
        assert_eq!(bars(&waltz, 3.0, 4.0), 6.0);
        assert_eq!(bars(&waltz, 3.0, 0.5), 3.0, "at least one bar");
        // The note before the take start is dropped; the rest are relative to it.
        assert_eq!(local.iter().map(|n| (n.start, n.pitch)).collect::<Vec<_>>(), vec![(0.5, 60), (2.0, 62)]);
    }

    #[test]
    fn notes_running_past_the_end_are_trimmed() {
        let local = local_notes(&[note(3.5, 2.0, 60)], 0.0, 4.0);
        assert_eq!(local[0].length, 0.5);
    }

    /// The record button with nothing armed, on a real engine run by hand: it arms
    /// the selected track, records what is played, and the take becomes a clip.
    #[test]
    fn the_record_button_arms_the_selected_track_and_records_it() {
        use crate::midi_map::Transport;
        let mut app = crate::app::PulseApp::headless(crate::project::Project::demo());
        let (audio, mut engine) = crate::app::Audio::detached();
        app.audio = audio;
        for track in &mut app.project.tracks {
            track.armed = false;
            track.arrangement.clear();
        }
        app.sync_all();
        let mut run = |app: &mut crate::app::PulseApp, beats: f64| {
            // 120 BPM: half a second per beat, in blocks of 512 frames.
            let mut buffer = vec![0.0; 1024];
            for _ in 0..((beats * 0.5 * 48_000.0) / 512.0).ceil() as usize {
                engine.process(&mut buffer, 2);
                app.update_recording();
            }
        };
        app.project.tempo = 120.0;
        app.sync_all();

        // The master selected: nothing to arm, and it says so.
        app.selected_target = engine::Target::Master;
        app.transport(Transport::Record);
        assert!(!app.is_arrangement_recording());
        assert!(app.status.as_deref().unwrap_or("").contains("Selecciona una pista"));

        // A MIDI track selected: armed, recording and playing.
        app.selected_target = engine::Target::Track(1);
        app.transport(Transport::Record);
        assert!(app.project.tracks[1].armed, "the selected track is armed");
        assert!(app.is_arrangement_recording());
        run(&mut app, 0.5);
        assert!(app.audio.is_playing());
        let live = app.audio.live().unwrap();
        live.send(engine::LiveNote::note(60, 0.8));
        run(&mut app, 1.0);
        live.send(engine::LiveNote::note(60, 0.0));
        run(&mut app, 0.5);
        // Pressed again: the take ends and lands on the arrangement.
        app.transport(Transport::Record);
        run(&mut app, 0.5);
        assert!(!app.is_arrangement_recording());
        let lane = &app.project.tracks[1].arrangement;
        assert_eq!(lane.len(), 1, "one take");
        let engine::model::Clip::Midi(clip) = &lane[0].clip else { panic!("a MIDI take") };
        assert_eq!(clip.notes.iter().map(|n| n.pitch).collect::<Vec<_>>(), vec![60]);
        // Recording again keeps the armed track and doesn't arm others.
        app.selected_target = engine::Target::Track(2);
        app.transport(Transport::Record);
        assert!(app.project.tracks[1].armed && !app.project.tracks[2].armed);
    }

    /// A MIDI knob linked with MIDI learn, turned while recording: its moves become
    /// automation that plays back.
    #[test]
    fn a_linked_knob_turned_while_recording_becomes_automation() {
        use crate::midi_map::{Control, Mapping, Transport};
        use engine::model::Param;
        use engine::Target;
        let mut app = crate::app::PulseApp::headless(crate::project::Project::demo());
        let (audio, mut engine) = crate::app::Audio::detached();
        app.audio = audio;
        for track in &mut app.project.tracks {
            track.armed = false;
            track.automation.clear();
        }
        app.project.tempo = 120.0;
        let volume = Control::Param { target: Target::Track(1), param: Param::Volume };
        app.project.midi_map.push(Mapping::new(74, volume));
        app.sync_all();
        let mut run = |app: &mut crate::app::PulseApp, beats: f64| {
            let mut buffer = vec![0.0; 1024];
            for _ in 0..((beats * 0.5 * 48_000.0) / 512.0).ceil() as usize {
                engine.process(&mut buffer, 2);
                app.update_recording();
            }
        };
        app.selected_target = Target::Track(1);
        app.transport(Transport::Record);
        run(&mut app, 1.0);
        // The knob turns up over two beats.
        for step in 0..=16 {
            app.apply_cc(74, 40 + step * 5);
            run(&mut app, 0.125);
        }
        run(&mut app, 1.0);
        app.transport(Transport::Record);
        run(&mut app, 0.5);
        assert!(!app.is_arrangement_recording());
        let lane = app.automation(Target::Track(1)).iter().find(|l| l.param == Param::Volume).expect("a volume lane");
        let (first, last) = (lane.points.first().unwrap(), lane.points.last().unwrap());
        assert!(lane.points.len() >= 10, "{} points", lane.points.len());
        assert!(first.beat > 0.5 && first.beat < 1.5, "starts where the knob started: {first:?}");
        assert!(last.beat > 2.5 && last.beat < 3.5, "ends where it stopped: {last:?}");
        assert!(last.value > first.value);
        assert!(app.status.as_deref().unwrap_or("").contains("automatización"), "{:?}", app.status);
        // It plays back: not overridden, and the engine has it.
        assert_eq!(app.automation_state(Target::Track(1), Param::Volume), Some(false));
    }

    /// With Automation Arm off nothing is written; turned on while recording, the
    /// moves from then on are; turned off, what was recorded is kept.
    #[test]
    fn automation_arm_decides_whether_moves_are_recorded() {
        use crate::midi_map::{Control, Mapping, Transport};
        use engine::model::Param;
        use engine::Target;
        let mut app = crate::app::PulseApp::headless(crate::project::Project::demo());
        let (audio, mut engine) = crate::app::Audio::detached();
        app.audio = audio;
        for track in &mut app.project.tracks {
            track.armed = false;
            track.automation.clear();
        }
        app.project.tempo = 120.0;
        app.project.midi_map.push(Mapping::new(74, Control::Param { target: Target::Track(1), param: Param::Volume }));
        app.project.midi_map.push(Mapping::new(20, Control::Transport(Transport::AutomationArm)));
        app.sync_all();
        let mut run = |app: &mut crate::app::PulseApp, beats: f64| {
            let mut buffer = vec![0.0; 1024];
            for _ in 0..((beats * 0.5 * 48_000.0) / 512.0).ceil() as usize {
                engine.process(&mut buffer, 2);
                app.update_recording();
            }
        };
        let sweep = |app: &mut crate::app::PulseApp, run: &mut dyn FnMut(&mut crate::app::PulseApp, f64), from: u8| {
            for step in 0..8 {
                app.apply_cc(74, from + step * 4);
                run(app, 0.125);
            }
        };
        let lane = |app: &crate::app::PulseApp| app.automation(Target::Track(1)).iter().find(|l| l.param == Param::Volume).map(|l| l.points.clone()).unwrap_or_default();
        assert!(app.settings.automation_arm, "on by default");

        // Off: a take with the knob turned writes nothing.
        app.transport(Transport::AutomationArm);
        assert!(!app.settings.automation_arm);
        app.selected_target = Target::Track(1);
        app.transport(Transport::Record);
        run(&mut app, 0.5);
        sweep(&mut app, &mut run, 40);
        app.transport(Transport::Record);
        run(&mut app, 0.5);
        assert!(lane(&app).is_empty(), "nothing recorded with Automation Arm off");

        // On halfway through a take (with a button linked to it): only what follows.
        app.transport(Transport::Record);
        run(&mut app, 0.5);
        sweep(&mut app, &mut run, 20);
        let turned_on = app.audio.position();
        app.apply_cc(20, 127);
        assert!(app.settings.automation_arm);
        run(&mut app, 0.25);
        sweep(&mut app, &mut run, 60);
        // Off again before the take ends: what was recorded stays.
        app.transport(Transport::AutomationArm);
        let points = lane(&app);
        assert!(!points.is_empty(), "kept when turned off");
        assert!(points.first().unwrap().beat >= turned_on - 0.1, "nothing from before it was on: {:?} vs {turned_on}", points.first());
        let count = points.len();
        sweep(&mut app, &mut run, 90);
        app.transport(Transport::Record);
        run(&mut app, 0.5);
        assert_eq!(lane(&app).len(), count, "nothing after it was turned off");
    }

    /// Recording a session clip while a linked knob turns: the moves become the
    /// clip's envelope (in clip time), not the track's automation, and play with it.
    #[test]
    fn a_knob_turned_while_recording_a_session_clip_becomes_its_envelope() {
        use crate::midi_map::{Control, Mapping};
        use engine::model::Param;
        use engine::Target;
        let mut app = crate::app::PulseApp::headless(crate::project::Project::demo());
        let (audio, mut engine) = crate::app::Audio::detached();
        app.audio = audio;
        for track in &mut app.project.tracks {
            track.armed = false;
            track.automation.clear();
            track.clips = Default::default();
        }
        app.project.tempo = 120.0;
        app.project.midi_map.push(Mapping::new(74, Control::Param { target: Target::Track(1), param: Param::Volume }));
        app.sync_all();
        let mut run = |app: &mut crate::app::PulseApp, beats: f64| {
            let mut buffer = vec![0.0; 1024];
            for _ in 0..((beats * 0.5 * 48_000.0) / 512.0).ceil() as usize {
                engine.process(&mut buffer, 2);
                app.update_recording();
            }
        };
        app.toggle_arm(1);
        app.record_slot(1, 0);
        run(&mut app, 0.5);
        let start = app.recorder.session.first().and_then(|t| t.start).expect("the take started");
        // Turn the knob over two beats, a beat into the take.
        run(&mut app, 1.0);
        for step in 0..=16 {
            app.apply_cc(74, 20 + step * 6);
            run(&mut app, 0.125);
        }
        run(&mut app, 0.5);
        app.stop_session_recording(1);
        run(&mut app, 4.5);
        let Some(engine::model::Clip::Midi(clip)) = &app.project.tracks[1].clips[0] else { panic!("a recorded clip") };
        let envelope = clip.envelopes.iter().find(|l| l.param == Param::Volume).expect("a volume envelope in the clip");
        let (first, last) = (envelope.points.first().unwrap(), envelope.points.last().unwrap());
        assert!(first.beat > 0.5 && first.beat < 2.0, "in clip time (the take started at {start}): {first:?}");
        assert!(last.beat > 2.5 && last.beat < 4.0 && last.beat <= clip.length, "{last:?} in {}", clip.length);
        assert!(last.value > first.value);
        assert!(app.automation(Target::Track(1)).iter().all(|l| l.points.is_empty()), "not the track's automation");
        assert!(app.status.as_deref().unwrap_or("").contains("automatización"), "{:?}", app.status);
        assert!(app.clip_automation.is_empty());
    }

    /// Moving the playhead in the middle of an audio take: what was played
    /// before stays where it was played, and what comes after is a clip of its
    /// own where the playhead went (forwards or back).
    #[test]
    fn moving_the_playhead_while_recording_audio_starts_another_clip() {
        use crate::midi_map::Transport;
        use engine::model::Clip;
        for to in [12.0, 0.0, 5.0] {
            let mut app = crate::app::PulseApp::headless(crate::project::Project::demo());
            let (audio, mut engine) = crate::app::Audio::detached();
            app.audio = audio;
            for track in &mut app.project.tracks {
                track.armed = false;
                track.arrangement.clear();
            }
            app.project.tracks.push(crate::project::Track::new_audio("Voz", [0, 0, 0]));
            let voice = app.project.tracks.len() - 1;
            app.project.tracks[voice].monitor = crate::project::Monitor::Off;
            app.project.tempo = 120.0;
            app.project.loop_enabled = false;
            app.sync_all();
            app.sync_loop();
            let (mut samples, mut markers, handle) = engine::detached_input(48_000.0, 1);
            app.capture = Some(crate::capture::InputCapture::with_handle(None, handle));
            app.project.tracks[voice].armed = true;
            app.audio.send(engine::Command::SetArm { track: voice, armed: true });
            app.audio.send(engine::Command::SetPosition(4.0));
            // Each input sample is the time it was captured at.
            let frame = std::cell::Cell::new(0u64);
            let state = app.audio.state().unwrap();
            let mut run = |app: &mut crate::app::PulseApp, beats: f64| {
                let mut buffer = vec![0.0; 1024];
                for _ in 0..((beats * 0.5 * 48_000.0) / 512.0).round() as usize {
                    let beat = state.position();
                    let playing = state.playing.load(Ordering::Relaxed);
                    engine.process(&mut buffer, 2);
                    let _ = markers.push(engine::Marker { frame: frame.get(), beat, playing });
                    for i in 0..512 {
                        let _ = samples.push((frame.get() + i) as f32 / 48_000.0);
                    }
                    frame.set(frame.get() + 512);
                    app.update_recording();
                }
            };
            run(&mut app, 0.25);
            let started = frame.get() as f32 / 48_000.0;
            app.transport(Transport::Record);
            run(&mut app, 2.0);
            let moved = frame.get() as f32 / 48_000.0;
            app.seek(to);
            run(&mut app, 2.0);
            app.transport(Transport::Record);
            run(&mut app, 0.5);
            let lane = app.project.tracks[voice].arrangement.clone();
            assert_eq!(lane.iter().map(|c| (c.start, c.length)).collect::<Vec<_>>(), vec![(4.0, 2.0), (to, 2.0)], "to {to}: {:?}", app.status);
            let mut first = |k: usize| {
                let Clip::Audio(clip) = &lane[k].clip else { panic!() };
                let take = app.samples.get(&clip.sample);
                assert!((take.duration() - 1.0).abs() < 0.01, "{}", take.duration());
                take.read(0.0).0
            };
            assert!((first(0) - started).abs() < 0.03, "to {to}: {} vs {started}", first(0));
            assert!((first(1) - moved).abs() < 0.03, "to {to}: {} vs {moved}", first(1));
        }
    }

    /// The loop going round while the window is not drawn (Pulse hidden): every
    /// pass is still a take. Passes were told from the playhead going back
    /// between two frames, so those nobody saw were not takes, and the ones
    /// kept held other passes' sound.
    #[test]
    fn passes_over_the_loop_with_the_window_hidden_are_takes_too() {
        use crate::midi_map::Transport;
        use engine::model::Clip;
        let mut app = crate::app::PulseApp::headless(crate::project::Project::demo());
        let (audio, mut engine) = crate::app::Audio::detached();
        app.audio = audio;
        for track in &mut app.project.tracks {
            track.armed = false;
            track.arrangement.clear();
        }
        app.project.tracks.push(crate::project::Track::new_audio("Voz", [0, 0, 0]));
        let voice = app.project.tracks.len() - 1;
        app.project.tracks[voice].monitor = crate::project::Monitor::Off;
        app.project.tempo = 120.0;
        (app.project.loop_enabled, app.project.loop_start, app.project.loop_end) = (true, 4.0, 8.0);
        app.sync_all();
        app.sync_loop();
        let (mut samples, mut markers, handle) = engine::detached_input(48_000.0, 1);
        app.capture = Some(crate::capture::InputCapture::with_handle(None, handle));
        app.project.tracks[voice].armed = true;
        app.audio.send(engine::Command::SetArm { track: voice, armed: true });
        app.audio.send(engine::Command::SetPosition(2.0));

        // Each input sample is the time it was captured at.
        let frame = std::cell::Cell::new(0u64);
        let state = app.audio.state().unwrap();
        let mut run = |app: &mut crate::app::PulseApp, beats: f64, drawn: bool| {
            let mut buffer = vec![0.0; 1024];
            for _ in 0..((beats * 0.5 * 48_000.0) / 512.0).round() as usize {
                let beat = state.position();
                let playing = state.playing.load(Ordering::Relaxed);
                engine.process(&mut buffer, 2);
                let _ = markers.push(engine::Marker { frame: frame.get(), beat, playing });
                for i in 0..512 {
                    let _ = samples.push((frame.get() + i) as f32 / 48_000.0);
                }
                frame.set(frame.get() + 512);
                if drawn {
                    app.update_recording();
                }
            }
        };
        run(&mut app, 0.5, true);
        let started = frame.get() as f32 / 48_000.0;
        app.transport(Transport::Record);
        // Into the first pass; hidden until further on in the third (the
        // playhead is then ahead of where it was last seen); the fourth, half.
        run(&mut app, 2.0 + 1.0, true);
        run(&mut app, 4.0 + 4.0 + 2.0, false);
        run(&mut app, 1.0 + 2.0, true);
        app.transport(Transport::Record);
        run(&mut app, 0.5, true);
        assert!(!app.is_arrangement_recording());

        let lane = app.project.tracks[voice].arrangement.clone();
        assert_eq!(lane.iter().map(|c| (c.start, c.length)).collect::<Vec<_>>(), vec![(2.0, 2.0), (4.0, 4.0)]);
        let Clip::Audio(looped) = &lane[1].clip else { panic!() };
        assert_eq!(looped.takes.len(), 4, "three passes and the half one");
        // Pass k began 2 + 4k beats (1 + 2k seconds) after recording started.
        for (k, take) in looped.takes.iter().enumerate() {
            let (first, expected) = (app.samples.get(take).read(0.0).0, started + 1.0 + 2.0 * k as f32);
            assert!((first - expected).abs() < 0.02, "take {k}: {first} vs {expected}");
        }
    }

    /// Recording over the loop on a real engine, with an input fed by hand: every
    /// pass is a take of the loop, what came before it a clip of its own, and MIDI
    /// passes are overdubbed into one clip.
    #[test]
    fn recording_over_the_loop_keeps_a_take_per_pass() {
        use crate::midi_map::Transport;
        use engine::model::Clip;
        let mut app = crate::app::PulseApp::headless(crate::project::Project::demo());
        let (audio, mut engine) = crate::app::Audio::detached();
        app.audio = audio;
        for track in &mut app.project.tracks {
            track.armed = false;
            track.arrangement.clear();
        }
        app.project.tracks.push(crate::project::Track::new_audio("Voz", [0, 0, 0]));
        let voice = app.project.tracks.len() - 1;
        app.project.tracks[voice].monitor = crate::project::Monitor::Off;
        app.project.tempo = 120.0;
        (app.project.loop_enabled, app.project.loop_start, app.project.loop_end) = (true, 4.0, 8.0);
        app.sync_all();
        app.sync_loop();
        let (mut samples, mut markers, handle) = engine::detached_input(48_000.0, 1);
        app.capture = Some(crate::capture::InputCapture::with_handle(None, handle));
        app.project.tracks[voice].armed = true;
        app.project.tracks[1].armed = true;
        app.audio.send(engine::Command::SetArm { track: voice, armed: true });
        app.audio.send(engine::Command::SetArm { track: 1, armed: true });
        app.audio.send(engine::Command::SetPosition(2.0));

        // Each input sample is the time it was captured at, so a take tells which pass it holds.
        let frame = std::cell::Cell::new(0u64);
        let state = app.audio.state().unwrap();
        let mut run = |app: &mut crate::app::PulseApp, beats: f64| {
            let mut buffer = vec![0.0; 1024];
            for _ in 0..((beats * 0.5 * 48_000.0) / 512.0).round() as usize {
                let beat = state.position();
                let playing = state.playing.load(Ordering::Relaxed);
                engine.process(&mut buffer, 2);
                let _ = markers.push(engine::Marker { frame: frame.get(), beat, playing });
                for i in 0..512 {
                    let _ = samples.push((frame.get() + i) as f32 / 48_000.0);
                }
                frame.set(frame.get() + 512);
                app.update_recording();
            }
        };
        run(&mut app, 0.5);
        let started = frame.get() as f32 / 48_000.0;
        app.transport(Transport::Record);
        // Two beats before the loop, three passes and a half; a note in two of them.
        let live = app.audio.live().unwrap();
        run(&mut app, 2.0 + 4.0 + 1.0);
        live.send(engine::LiveNote::note(60, 0.8));
        run(&mut app, 0.5);
        live.send(engine::LiveNote::note(60, 0.0));
        run(&mut app, 4.0);
        live.send(engine::LiveNote::note(64, 0.8));
        run(&mut app, 0.5);
        live.send(engine::LiveNote::note(64, 0.0));
        run(&mut app, 4.0);
        app.transport(Transport::Record);
        run(&mut app, 0.5);
        assert!(!app.is_arrangement_recording());

        let lane = app.project.tracks[voice].arrangement.clone();
        assert_eq!(lane.iter().map(|c| (c.start, c.length)).collect::<Vec<_>>(), vec![(2.0, 2.0), (4.0, 4.0)]);
        let Clip::Audio(before) = &lane[0].clip else { panic!() };
        let Clip::Audio(looped) = &lane[1].clip else { panic!() };
        assert_eq!(looped.takes.len(), 4, "three passes and the half one");
        assert_eq!(looped.sample, looped.takes[3], "the last take plays");
        assert_eq!(looped.name, "Toma 4");
        assert!(app.arrangement.takes.contains(&voice), "its take lanes open");
        let mut first = |path: &str| app.samples.get(path).read(0.0).0;
        // Before the loop: from the moment recording started.
        assert!((first(&before.sample) - started).abs() < 0.02, "{} vs {started}", first(&before.sample));
        // Pass k began 2 + 4k beats (1 + 2k seconds) after that.
        for (k, take) in looped.takes.iter().enumerate() {
            let expected = started + 1.0 + 2.0 * k as f32;
            assert!((first(take) - expected).abs() < 0.02, "take {k}: {} vs {expected}", first(take));
        }
        // The half pass is silent past where it stopped.
        let half = app.samples.get(&looped.takes[3]);
        assert_eq!(half.read(3.5 * 24_000.0).0, 0.0);

        // Choosing another take swaps what plays.
        app.choose_take(voice, 1, 1);
        let Clip::Audio(chosen) = &app.project.tracks[voice].arrangement[1].clip else { panic!() };
        assert_eq!((chosen.sample.as_str(), chosen.name.as_str()), (looped.takes[1].as_str(), "Toma 2"));

        // MIDI: one clip over the loop with the notes of both passes.
        let midi = &app.project.tracks[1].arrangement;
        assert_eq!(midi.len(), 1);
        let Clip::Midi(clip) = &midi[0].clip else { panic!() };
        assert_eq!((midi[0].start, midi[0].length), (2.0, 6.0));
        assert_eq!(clip.notes.iter().map(|n| n.pitch).collect::<Vec<_>>(), vec![60, 64]);
    }

    /// Punch in and out on a real engine, with an input fed by hand: recording
    /// from beat 2 with the loop off, only beats 4 to 8 are kept, and recording
    /// stops by itself at 8 while playback goes on. With the loop on, what was
    /// played before it is dropped.
    #[test]
    fn punch_in_and_out_keep_only_the_loop_span() {
        use crate::midi_map::Transport;
        use engine::model::Clip;
        for looping in [false, true] {
            let mut app = crate::app::PulseApp::headless(crate::project::Project::demo());
            let (audio, mut engine) = crate::app::Audio::detached();
            app.audio = audio;
            for track in &mut app.project.tracks {
                track.armed = false;
                track.arrangement.clear();
            }
            app.project.tracks.push(crate::project::Track::new_audio("Voz", [0, 0, 0]));
            let voice = app.project.tracks.len() - 1;
            app.project.tracks[voice].monitor = crate::project::Monitor::Off;
            app.project.tempo = 120.0;
            (app.project.loop_enabled, app.project.loop_start, app.project.loop_end) = (looping, 4.0, 8.0);
            (app.project.punch_in, app.project.punch_out) = (true, true);
            app.sync_all();
            app.sync_loop();
            let (mut samples, mut markers, handle) = engine::detached_input(48_000.0, 1);
            app.capture = Some(crate::capture::InputCapture::with_handle(None, handle));
            app.project.tracks[voice].armed = true;
            app.project.tracks[1].armed = true;
            app.audio.send(engine::Command::SetArm { track: voice, armed: true });
            app.audio.send(engine::Command::SetArm { track: 1, armed: true });
            app.audio.send(engine::Command::SetPosition(2.0));
            let frame = std::cell::Cell::new(0u64);
            let state = app.audio.state().unwrap();
            let mut run = |app: &mut crate::app::PulseApp, beats: f64| {
                let mut buffer = vec![0.0; 1024];
                for _ in 0..((beats * 0.5 * 48_000.0) / 512.0).round() as usize {
                    let beat = state.position();
                    let playing = state.playing.load(Ordering::Relaxed);
                    engine.process(&mut buffer, 2);
                    let _ = markers.push(engine::Marker { frame: frame.get(), beat, playing });
                    for i in 0..512 {
                        let _ = samples.push((frame.get() + i) as f32 / 48_000.0);
                    }
                    frame.set(frame.get() + 512);
                    app.update_recording();
                }
            };
            run(&mut app, 0.5);
            let started = frame.get() as f32 / 48_000.0;
            app.transport(Transport::Record);
            assert!(app.status.as_deref().unwrap_or("").contains("Punch"), "{:?}", app.status);
            // A note before the punch-in, one inside, one after the punch-out (or,
            // looping, in the second pass).
            let live = app.audio.live().unwrap();
            run(&mut app, 1.0);
            live.send(engine::LiveNote::note(60, 0.8));
            run(&mut app, 0.5);
            live.send(engine::LiveNote::note(60, 0.0));
            run(&mut app, 1.5);
            live.send(engine::LiveNote::note(62, 0.8));
            run(&mut app, 0.5);
            live.send(engine::LiveNote::note(62, 0.0));
            run(&mut app, 3.5);
            live.send(engine::LiveNote::note(64, 0.8));
            run(&mut app, 0.5);
            live.send(engine::LiveNote::note(64, 0.0));
            run(&mut app, 0.5);
            if looping {
                assert!(app.is_arrangement_recording(), "looping, the punch-out never comes");
                app.transport(Transport::Record);
                run(&mut app, 0.5);
            } else {
                assert!(!app.is_arrangement_recording(), "it stopped at the punch-out");
                assert!(state.playing.load(Ordering::Relaxed), "and playback went on");
            }
            assert!(!app.is_arrangement_recording());

            // Audio: one clip from the punch-in, nothing from before.
            let lane = app.project.tracks[voice].arrangement.clone();
            assert_eq!(lane.iter().map(|c| (c.start, c.length)).collect::<Vec<_>>(), vec![(4.0, 4.0)], "looping {looping}");
            let Clip::Audio(clip) = &lane[0].clip else { panic!() };
            // Looping, a take per pass (the second, half, plays); the first holds
            // the first pass.
            assert_eq!(clip.takes.len(), if looping { 2 } else { 0 });
            let first_pass = clip.takes.first().unwrap_or(&clip.sample).clone();
            let first = app.samples.get(&first_pass).read(0.0).0;
            // Beat 4 came 2 beats (a second) after recording started.
            assert!((first - (started + 1.0)).abs() < 0.02, "{first} vs {}", started + 1.0);
            // MIDI: the punched span with the note inside it (looping, the second
            // pass's note too: they are overdubbed).
            let midi = &app.project.tracks[1].arrangement;
            assert_eq!(midi.len(), 1, "looping {looping}");
            assert_eq!((midi[0].start, midi[0].length), (4.0, 4.0));
            let Clip::Midi(notes) = &midi[0].clip else { panic!() };
            let mut pitches: Vec<u8> = notes.notes.iter().map(|n| n.pitch).collect();
            pitches.sort_unstable();
            assert_eq!(pitches, if looping { vec![62, 64] } else { vec![62] });
        }
    }

    /// A Session audio take stopped with the transport (Space, ■) is as long as
    /// what was recorded, not its first bar.
    #[test]
    fn a_session_audio_take_stopped_with_the_transport_is_whole() {
        use engine::model::Clip;
        let mut app = crate::app::PulseApp::headless(crate::project::Project::demo());
        let (audio, mut engine) = crate::app::Audio::detached();
        app.audio = audio;
        for track in &mut app.project.tracks {
            track.armed = false;
        }
        app.project.tracks.push(crate::project::Track::new_audio("Voz", [0, 0, 0]));
        let voice = app.project.tracks.len() - 1;
        app.project.tracks[voice].monitor = crate::project::Monitor::Off;
        app.project.tempo = 120.0;
        app.sync_all();
        let (mut samples, mut markers, handle) = engine::detached_input(48_000.0, 1);
        app.capture = Some(crate::capture::InputCapture::with_handle(None, handle));
        app.project.tracks[voice].armed = true;
        app.audio.send(engine::Command::SetArm { track: voice, armed: true });
        // Each input sample is the time it was captured at.
        let state = app.audio.state().unwrap();
        let mut frame = 0u64;
        let mut run = |app: &mut crate::app::PulseApp, beats: f64| {
            let mut buffer = vec![0.0; 1024];
            for _ in 0..((beats * 0.5 * 48_000.0) / 512.0).round() as usize {
                let beat = state.position();
                let playing = state.playing.load(Ordering::Relaxed);
                engine.process(&mut buffer, 2);
                let _ = markers.push(engine::Marker { frame, beat, playing });
                for i in 0..512 {
                    let _ = samples.push((frame + i) as f32 / 48_000.0);
                }
                frame += 512;
                app.update_recording();
            }
        };
        app.record_slot(voice, 0);
        // Four bars and a bit, and Space.
        run(&mut app, 16.5);
        app.toggle_play();
        run(&mut app, 1.0);
        let Some(Clip::Audio(clip)) = &app.project.tracks[voice].clips[0] else { panic!("a recorded clip: {:?}", app.status) };
        assert_eq!(clip.length, 20.0, "what was played, to the bar");
        let take = app.samples.get(&clip.sample);
        assert!((take.duration() - 10.0).abs() < 0.01, "{}", take.duration());
        // What was played in the fourth bar is there, seven seconds after the first sample.
        let (first, later) = (take.read(0.0).0, take.read(7.0 * 48_000.0).0);
        assert!((later - first - 7.0).abs() < 0.001, "{first} {later}");
    }

    /// A take goes to the disk as it is recorded (so a crash doesn't lose it),
    /// and a track name with characters a file can't have still records.
    #[test]
    fn takes_are_kept_on_disk_while_recording_whatever_the_track_is_called() {
        use crate::midi_map::Transport;
        use engine::model::Clip;
        for (i, name) in ["Voz 1/2", "Bajo: DI*?"].into_iter().enumerate() {
            let mut app = crate::app::PulseApp::headless(crate::project::Project::demo());
            // A project of its own: no other test records into its folder, so
            // none can take the name of the copy once it is gone.
            let dir = std::env::temp_dir().join(format!("pulse-safety-{}-{i}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            app.file = Some(dir.join("toma.pulse"));
            let (audio, mut engine) = crate::app::Audio::detached();
            app.audio = audio;
            for track in &mut app.project.tracks {
                track.armed = false;
                track.arrangement.clear();
            }
            app.project.tracks.push(crate::project::Track::new_audio(name, [0, 0, 0]));
            let voice = app.project.tracks.len() - 1;
            app.project.tracks[voice].monitor = crate::project::Monitor::Off;
            app.project.tempo = 120.0;
            app.sync_all();
            let (mut samples, mut markers, handle) = engine::detached_input(48_000.0, 1);
            app.capture = Some(crate::capture::InputCapture::with_handle(None, handle));
            app.project.tracks[voice].armed = true;
            app.audio.send(engine::Command::SetArm { track: voice, armed: true });
            let state = app.audio.state().unwrap();
            let mut frame = 0u64;
            let mut run = |app: &mut crate::app::PulseApp, beats: f64| {
                let mut buffer = vec![0.0; 1024];
                for _ in 0..((beats * 0.5 * 48_000.0) / 512.0).round() as usize {
                    let beat = state.position();
                    let playing = state.playing.load(Ordering::Relaxed);
                    engine.process(&mut buffer, 2);
                    let _ = markers.push(engine::Marker { frame, beat, playing });
                    for i in 0..512 {
                        let _ = samples.push(((frame + i) as f32 * 0.01).sin() * 0.5);
                    }
                    frame += 512;
                    app.update_recording();
                }
            };
            run(&mut app, 0.5);
            app.transport(Transport::Record);
            run(&mut app, 4.0);
            let safety = app.capture.as_ref().unwrap().safety_path().expect("copied to the disk while recording");
            assert!(safety.file_name().unwrap().to_string_lossy().starts_with(crate::capture::UNFINISHED));
            assert!(safety.starts_with(app.recordings_dir()));
            // What a crash would leave: readable, with the seconds recorded so far
            // (as when a second has gone by since the last time it was brought up to date).
            app.capture.as_mut().unwrap().flush_safety_soon();
            run(&mut app, 0.25);
            let left = engine::Sample::load(&safety).expect("a WAV that reads").frames();
            assert!(left > 48_000, "{left} frames");
            app.transport(Transport::Record);
            run(&mut app, 0.5);
            assert!(app.capture.as_ref().unwrap().safety_path().is_none());
            assert!(!safety.exists(), "the take is written: the copy goes");
            let lane = &app.project.tracks[voice].arrangement;
            assert_eq!(lane.len(), 1, "{name}: {:?}", app.status);
            let Clip::Audio(take) = &lane[0].clip else { panic!() };
            assert!(std::path::Path::new(&take.sample).exists(), "{}", take.sample);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// Pitch bend and the wheel played while recording a session clip, on a real
    /// engine run by hand: they become the clip's lanes, in clip time, thinned,
    /// and the clip plays them back.
    /// A long take played with the window hidden (nothing reads what the engine
    /// captures until it is drawn again) keeps every note: past 4096 the rest
    /// were dropped.
    #[test]
    fn a_long_midi_take_with_the_window_hidden_keeps_every_note() {
        let mut app = crate::app::PulseApp::headless(crate::project::Project::demo());
        let (audio, mut engine) = crate::app::Audio::detached();
        app.audio = audio;
        for track in &mut app.project.tracks {
            track.armed = false;
            track.clips = Default::default();
        }
        app.project.tempo = 120.0;
        app.sync_all();
        let mut buffer = vec![0.0; 1024];
        app.toggle_arm(1);
        app.record_slot(1, 0);
        for _ in 0..94 {
            engine.process(&mut buffer, 2);
            app.update_recording();
        }
        assert!(app.recorder.session.first().and_then(|t| t.start).is_some(), "the take started");
        let live = app.audio.live().unwrap();
        // Out of sight: the engine goes on, the window does not.
        const PLAYED: usize = 6000;
        for i in 0..PLAYED {
            live.send(engine::LiveNote::note(48 + (i % 24) as u8, 0.8));
            engine.process(&mut buffer, 2);
            live.send(engine::LiveNote::note(48 + (i % 24) as u8, 0.0));
            engine.process(&mut buffer, 2);
        }
        let mut run = |app: &mut crate::app::PulseApp, blocks: usize| {
            for _ in 0..blocks {
                engine.process(&mut buffer, 2);
                app.update_recording();
            }
        };
        run(&mut app, 10);
        app.stop_session_recording(1);
        run(&mut app, 600);
        let Some(engine::model::Clip::Midi(clip)) = &app.project.tracks[1].clips[0] else { panic!("a recorded clip") };
        assert_eq!(clip.notes.len(), PLAYED);
    }

    #[test]
    fn the_bend_and_the_wheel_played_while_recording_become_the_clips_lanes() {
        use engine::model::MidiControl;
        use engine::Controller;
        let mut app = crate::app::PulseApp::headless(crate::project::Project::demo());
        let (audio, mut engine) = crate::app::Audio::detached();
        app.audio = audio;
        for track in &mut app.project.tracks {
            track.armed = false;
            track.clips = Default::default();
        }
        app.project.tempo = 120.0;
        app.sync_all();
        let mut run = |app: &mut crate::app::PulseApp, beats: f64| {
            let mut buffer = vec![0.0; 1024];
            for _ in 0..((beats * 0.5 * 48_000.0) / 512.0).ceil() as usize {
                engine.process(&mut buffer, 2);
                app.update_recording();
            }
        };
        app.toggle_arm(1);
        app.record_slot(1, 0);
        run(&mut app, 0.5);
        let start = app.recorder.session.first().and_then(|t| t.start).expect("the take started");
        let live = app.audio.live().unwrap();
        live.send(engine::LiveNote::note(60, 0.8));
        run(&mut app, 1.0);
        // The bend up over a beat, a value every 1/32 of a beat (as a wheel sends them).
        for step in 0..=32 {
            live.send(engine::LiveNote::control(Controller::PitchBend, 0, step as f32 / 32.0));
            run(&mut app, 1.0 / 32.0);
        }
        // The wheel all the way up at once; the pedal (a note length, not a lane).
        live.send(engine::LiveNote::control(Controller::Cc(1), 0, 1.0));
        live.send(engine::LiveNote::control(Controller::Cc(64), 0, 1.0));
        run(&mut app, 0.5);
        live.send(engine::LiveNote::control(Controller::PitchBend, 0, 0.0));
        live.send(engine::LiveNote::note(60, 0.0));
        live.send(engine::LiveNote::control(Controller::Cc(64), 0, 0.0));
        run(&mut app, 0.5);
        app.stop_session_recording(1);
        run(&mut app, 4.5);
        let Some(engine::model::Clip::Midi(clip)) = &app.project.tracks[1].clips[0] else { panic!("a recorded clip") };
        let controls: Vec<MidiControl> = clip.controls.iter().map(|l| l.control).collect();
        assert_eq!(controls, vec![MidiControl::PitchBend, MidiControl::Cc(1)], "no pedal lane");
        let bend = &clip.controls[0];
        assert!(bend.points.len() < 12, "a straight sweep needs few points: {:?}", bend.points);
        // In clip time (the take started at `start`): up from beat 1.5 of the song
        // to 1 by about 2.9 (the steps come every two blocks of 512 frames).
        let local = |beat: f64| bend.value_at(beat - start).unwrap();
        assert!(local(1.45) < 0.05, "{}", local(1.45));
        assert!((local(2.2) - 0.5).abs() < 0.1, "{} (take at {start})", local(2.2));
        assert!(local(2.95) > 0.95);
        assert!(local(3.5).abs() < 1e-6, "back at rest");
        let wheel = &clip.controls[1];
        assert_eq!(wheel.value_at(clip.length - 0.1), Some(1.0));
        assert!(app.status.as_deref().unwrap_or("").contains("pitch bend"), "{:?}", app.status);
        assert_eq!(app.piano_roll.lane.control, Some(MidiControl::PitchBend), "the editor shows the lane");
    }

    /// Over the loop on the Arrangement, a later pass replaces the bend only
    /// where it moved it; what the first pass did elsewhere stays.
    #[test]
    fn a_later_pass_over_the_loop_rewrites_only_where_it_bends() {
        use engine::model::{Clip, MidiControl};
        use engine::Controller;
        use crate::midi_map::Transport;
        let mut app = crate::app::PulseApp::headless(crate::project::Project::demo());
        let (audio, mut engine) = crate::app::Audio::detached();
        app.audio = audio;
        for track in &mut app.project.tracks {
            track.armed = false;
            track.arrangement.clear();
        }
        app.project.tempo = 120.0;
        (app.project.loop_enabled, app.project.loop_start, app.project.loop_end) = (true, 0.0, 4.0);
        app.sync_all();
        app.sync_loop();
        let mut run = |app: &mut crate::app::PulseApp, beats: f64| {
            let mut buffer = vec![0.0; 1024];
            for _ in 0..((beats * 0.5 * 48_000.0) / 512.0).round() as usize {
                engine.process(&mut buffer, 2);
                app.update_recording();
            }
        };
        app.selected_target = engine::Target::Track(1);
        app.transport(Transport::Record);
        let live = app.audio.live().unwrap();
        // Pass 1: bent down all through.
        live.send(engine::LiveNote::control(Controller::PitchBend, 0, -0.5));
        run(&mut app, 4.0);
        // Pass 2: up only from beat 2 to 3.
        run(&mut app, 2.0);
        for step in 0..8 {
            live.send(engine::LiveNote::control(Controller::PitchBend, 0, 0.5 + step as f32 * 0.01));
            run(&mut app, 0.125);
        }
        run(&mut app, 0.5);
        app.transport(Transport::Record);
        run(&mut app, 0.5);
        let lane = &app.project.tracks[1].arrangement;
        assert_eq!(lane.len(), 1, "{:?}", app.status);
        let Clip::Midi(clip) = &lane[0].clip else { panic!() };
        let bend = clip.controls.iter().find(|l| l.control == MidiControl::PitchBend).expect("a bend lane");
        let at = |beat: f64| bend.value_at(beat).unwrap();
        assert!((at(1.0) + 0.5).abs() < 0.01, "the first pass stays before: {:?}", bend.points);
        assert!(at(2.5) > 0.5, "the second pass where it moved: {:?}", bend.points);
        assert!((at(3.7) + 0.5).abs() < 0.01, "and the first after: {:?}", bend.points);
    }

    /// A lead played with bends and the wheel, recorded into a session clip on a
    /// real engine and heard back from the clip alone (two laps), as a WAV:
    /// `PULSE_WAV=dir cargo test --release -p app expression_wav -- --ignored`.
    #[test]
    #[ignore]
    fn expression_wav() {
        use engine::Controller;
        let Some(dir) = std::env::var_os("PULSE_WAV").map(std::path::PathBuf::from) else { return };
        std::fs::create_dir_all(&dir).unwrap();
        let mut app = crate::app::PulseApp::headless(crate::project::Project::demo());
        let (audio, mut engine) = crate::app::Audio::detached();
        app.audio = audio;
        for track in &mut app.project.tracks {
            track.armed = false;
            track.clips = Default::default();
            track.arrangement.clear();
        }
        app.project.tempo = 120.0;
        app.sync_all();
        let lead = engine::model::SuperSawParams::presets().into_iter().next().unwrap().1;
        app.set_instrument(1, engine::model::InstrumentKind::SuperSaw(lead));
        let (mut left, mut right) = (Vec::new(), Vec::new());
        let mut run = |app: &mut crate::app::PulseApp, beats: f64, keep: bool| {
            let mut buffer = vec![0.0; 1024];
            for _ in 0..((beats * 0.5 * 48_000.0) / 512.0).round() as usize {
                engine.process(&mut buffer, 2);
                app.update_recording();
                if keep {
                    left.extend(buffer.iter().step_by(2));
                    right.extend(buffer.iter().skip(1).step_by(2));
                }
            }
        };
        app.toggle_arm(1);
        app.record_slot(1, 0);
        run(&mut app, 0.25, false);
        let live = app.audio.live().unwrap();
        let send = |c: Controller, v: f32| live.send(engine::LiveNote::control(c, 0, v));
        // A phrase: a note bent up into pitch, the wheel brought in on a held
        // note, and a dive at the end.
        live.send(engine::LiveNote::note(57, 0.9));
        send(Controller::PitchBend, -1.0);
        for i in 1..=16 {
            run(&mut app, 1.0 / 32.0, false);
            send(Controller::PitchBend, -1.0 + i as f32 / 16.0);
        }
        run(&mut app, 1.25, false);
        live.send(engine::LiveNote::note(57, 0.0));
        live.send(engine::LiveNote::note(64, 0.9));
        run(&mut app, 0.5, false);
        for i in 0..=40 {
            send(Controller::Cc(1), i as f32 / 40.0);
            run(&mut app, 1.0 / 32.0, false);
        }
        run(&mut app, 0.5, false);
        live.send(engine::LiveNote::note(64, 0.0));
        live.send(engine::LiveNote::note(69, 0.9));
        send(Controller::Cc(1), 0.0);
        run(&mut app, 0.75, false);
        for i in 0..=24 {
            send(Controller::PitchBend, -(i as f32) / 24.0);
            run(&mut app, 1.0 / 48.0, false);
        }
        live.send(engine::LiveNote::note(69, 0.0));
        send(Controller::PitchBend, 0.0);
        app.stop_session_recording(1);
        // Until the clip arrives and loops back to its start.
        let state = app.audio.state().unwrap();
        while state.position() % 4.0 > 0.05 || !matches!(&app.project.tracks[1].clips[0], Some(engine::model::Clip::Midi(_))) {
            run(&mut app, 1.0 / 64.0, false);
        }
        let Some(engine::model::Clip::Midi(clip)) = &app.project.tracks[1].clips[0] else { panic!() };
        assert!(clip.controls.len() == 2, "{:?}", clip.controls);
        let length = clip.length;
        run(&mut app, 2.0 * length, true);
        crate::capture::write_wav(&dir.join("expresion-bend-rueda.wav"), &left, &right, 48_000.0).unwrap();
    }

    /// Recording audio with the tempo automated: the take is as long as its
    /// beats took to play and stays on them (with the tempo moving on the way,
    /// through warp markers). It was cut and placed at the project's base
    /// tempo: played early or late, more and more, with its end cut or silent.
    #[test]
    fn an_audio_take_under_tempo_automation_stays_on_its_beats() {
        use crate::midi_map::Transport;
        use engine::model::{AutomationLane, AutomationPoint, Clip, Param};
        let point = |beat: f64, value: f32| AutomationPoint { beat, value, curve: 0.0 };
        for (points, seconds, moving) in [(vec![], 4.0, false), (vec![point(0.0, 150.0)], 3.2, false), (vec![point(4.0, 100.0), point(12.0, 160.0)], 60.0 * 8.0 / 60.0 * (1.6f64).ln(), true)] {
            let mut app = crate::app::PulseApp::headless(crate::project::Project::demo());
            let (audio, mut engine) = crate::app::Audio::detached();
            app.audio = audio;
            for track in &mut app.project.tracks {
                track.armed = false;
                track.arrangement.clear();
            }
            app.project.tracks.push(crate::project::Track::new_audio("Voz", [0, 0, 0]));
            let voice = app.project.tracks.len() - 1;
            app.project.tracks[voice].monitor = crate::project::Monitor::Off;
            app.project.tempo = 120.0;
            if !points.is_empty() {
                app.project.master.automation = vec![AutomationLane { param: Param::Tempo, points }];
            }
            app.project.loop_enabled = false;
            app.sync_all();
            app.sync_loop();
            let (mut samples, mut markers, handle) = engine::detached_input(48_000.0, 1);
            app.capture = Some(crate::capture::InputCapture::with_handle(None, handle));
            app.project.tracks[voice].armed = true;
            app.audio.send(engine::Command::SetArm { track: voice, armed: true });
            app.audio.send(engine::Command::SetPosition(4.0));
            let frame = std::cell::Cell::new(0u64);
            let state = app.audio.state().unwrap();
            // Each input sample is the beat that was playing when it came in.
            let mut run = |app: &mut crate::app::PulseApp, until: Option<f64>, seconds: f64| {
                let mut buffer = vec![0.0; 1024];
                for _ in 0..(seconds * 48_000.0 / 512.0).round() as usize {
                    let beat = state.position();
                    if until.is_some_and(|b| beat >= b) {
                        break;
                    }
                    let playing = state.playing.load(Ordering::Relaxed);
                    engine.process(&mut buffer, 2);
                    let _ = markers.push(engine::Marker { frame: frame.get(), beat, playing });
                    let next = state.position();
                    for i in 0..512 {
                        let _ = samples.push((beat + (next - beat) * i as f64 / 512.0) as f32);
                    }
                    frame.set(frame.get() + 512);
                    app.update_recording();
                }
            };
            run(&mut app, None, 0.25);
            app.transport(Transport::Record);
            run(&mut app, Some(12.0), 30.0);
            app.transport(Transport::Record);
            run(&mut app, None, 0.5);
            let lane = app.project.tracks[voice].arrangement.clone();
            assert_eq!(lane.len(), 1, "{:?}", app.status);
            let Clip::Audio(clip) = &lane[0].clip else { panic!() };
            assert_eq!((lane[0].start, lane[0].length), (4.0, 8.0));
            let file = app.samples.get(&clip.sample);
            assert!((file.duration() - seconds).abs() < 0.01, "{:.3} s, not {seconds:.3}", file.duration());
            assert_eq!(!clip.warp_markers.is_empty(), moving);
            for beat in [0.0, 1.0, 2.5, 4.0, 6.0, 7.5] {
                let heard = file.read(clip.source_seconds(beat, 120.0) * 48_000.0).0 as f64;
                assert!((heard - (4.0 + beat)).abs() < 0.03, "moving {moving}, {seconds:.1} s: {beat} beats in plays beat {heard:.3}");
            }
        }
    }

    /// A MIDI take over a clip that is already there replaces it over the
    /// take's stretch, as an audio take does: the old clip stayed whole under
    /// the new one, and the notes of both played.
    #[test]
    fn a_midi_take_replaces_what_it_is_recorded_over() {
        use crate::midi_map::Transport;
        use engine::model::{ArrangementClip, Clip, MidiClip, Note};
        let mut app = crate::app::PulseApp::headless(crate::project::Project::demo());
        let (audio, mut engine) = crate::app::Audio::detached();
        app.audio = audio;
        for track in &mut app.project.tracks {
            track.armed = false;
            track.arrangement.clear();
        }
        let old = MidiClip { notes: (0..12).map(|i| Note { start: i as f64, length: 0.5, pitch: 48, velocity: 0.8, chance: 1.0 }).collect(), ..MidiClip::new("antes", 12.0, [0; 3]) };
        app.project.tracks[1].arrangement.push(ArrangementClip { start: 0.0, length: 12.0, clip: Clip::Midi(old) });
        app.project.tempo = 120.0;
        app.project.loop_enabled = false;
        app.sync_all();
        app.sync_loop();
        let mut run = |app: &mut crate::app::PulseApp, beats: f64| {
            let mut buffer = vec![0.0; 1024];
            for _ in 0..((beats * 0.5 * 48_000.0) / 512.0).ceil() as usize {
                engine.process(&mut buffer, 2);
                app.update_recording();
            }
        };
        app.audio.send(engine::Command::SetPosition(4.0));
        run(&mut app, 0.25);
        app.selected_target = engine::Target::Track(1);
        app.transport(Transport::Record);
        run(&mut app, 0.5);
        let live = app.audio.live().unwrap();
        live.send(engine::LiveNote::note(60, 0.8));
        run(&mut app, 1.0);
        live.send(engine::LiveNote::note(60, 0.0));
        run(&mut app, 1.0);
        app.transport(Transport::Record);
        run(&mut app, 0.5);
        let mut lane: Vec<(f64, f64, Vec<u8>)> = app.project.tracks[1].arrangement.iter().map(|c| {
            let Clip::Midi(m) = &c.clip else { panic!("MIDI") };
            let mut pitches: Vec<u8> = m.notes.iter().filter(|n| n.start < c.length).map(|n| n.pitch).collect();
            pitches.dedup();
            (c.start, c.length, pitches)
        }).collect();
        lane.sort_by(|a, b| a.0.total_cmp(&b.0));
        assert_eq!(lane, vec![(0.0, 4.0, vec![48]), (4.0, 4.0, vec![60]), (8.0, 4.0, vec![48])], "{:?}", app.status);
        app.commit_history();
        app.undo();
        assert_eq!(app.project.tracks[1].arrangement.len(), 1, "undo brings back what was there");
    }

    /// Recording audio over a clip that is already there replaces it over the
    /// take's stretch: with punch in and out, a phrase in the middle of a take
    /// is done again and what is around it stays. Both played, one under the
    /// other.
    #[test]
    fn an_audio_take_replaces_what_it_is_recorded_over() {
        use crate::midi_map::Transport;
        let mut app = crate::app::PulseApp::headless(crate::project::Project::demo());
        let (audio, mut engine) = crate::app::Audio::detached();
        app.audio = audio;
        for track in &mut app.project.tracks {
            track.armed = false;
            track.arrangement.clear();
        }
        app.project.tracks.push(crate::project::Track::new_audio("Voz", [0, 0, 0]));
        let voice = app.project.tracks.len() - 1;
        app.project.tracks[voice].monitor = crate::project::Monitor::Off;
        app.project.tempo = 120.0;
        app.project.loop_enabled = false;
        app.sync_all();
        app.sync_loop();
        let (mut samples, mut markers, handle) = engine::detached_input(48_000.0, 1);
        app.capture = Some(crate::capture::InputCapture::with_handle(None, handle));
        app.toggle_arm(voice);
        let frame = std::cell::Cell::new(0u64);
        let state = app.audio.state().unwrap();
        let mut run = |app: &mut crate::app::PulseApp, beats: f64| {
            let mut buffer = vec![0.0; 1024];
            for _ in 0..((beats * 0.5 * 48_000.0) / 512.0).round() as usize {
                let beat = state.position();
                let playing = state.playing.load(Ordering::Relaxed);
                engine.process(&mut buffer, 2);
                let _ = markers.push(engine::Marker { frame: frame.get(), beat, playing });
                for _ in 0..512 {
                    let _ = samples.push(0.25);
                }
                frame.set(frame.get() + 512);
                app.update_recording();
            }
        };
        let mut record = |app: &mut crate::app::PulseApp, from: f64, beats: f64| {
            app.audio.send(engine::Command::SetPosition(from));
            run(app, 0.25);
            app.transport(Transport::Record);
            run(app, beats);
            app.transport(Transport::Record);
            run(app, 0.5);
            if app.audio.is_playing() {
                app.toggle_play();
                run(app, 0.25);
            }
        };
        let lane = |app: &crate::app::PulseApp| -> Vec<(f64, f64)> {
            let mut lane: Vec<(f64, f64)> = app.project.tracks[voice].arrangement.iter().map(|c| (c.start, c.length)).collect();
            lane.sort_by(|a, b| a.0.total_cmp(&b.0));
            lane
        };
        record(&mut app, 4.0, 8.0);
        assert_eq!(lane(&app), [(4.0, 8.0)], "{:?}", app.status);
        // A phrase in the middle, punched in and out.
        (app.project.loop_start, app.project.loop_end) = (6.0, 8.0);
        (app.project.punch_in, app.project.punch_out) = (true, true);
        app.sync_loop();
        record(&mut app, 5.0, 5.0);
        assert_eq!(lane(&app), [(4.0, 2.0), (6.0, 2.0), (8.0, 4.0)], "{:?}", app.status);
        // No two clips of the track sound at once.
        let sounding = lane(&app);
        assert!(sounding.windows(2).all(|w| w[0].0 + w[0].1 <= w[1].0 + 1e-9));
    }

    /// Disarming a MIDI track in the middle of a take keeps the notes played
    /// until then (they were dropped: the end of the take only saw the tracks
    /// still armed). Its clip ends on the bar after its last note.
    #[test]
    fn disarming_a_midi_track_in_the_middle_of_a_take_keeps_its_notes() {
        use crate::midi_map::Transport;
        let mut app = crate::app::PulseApp::headless(crate::project::Project::demo());
        let (audio, mut engine) = crate::app::Audio::detached();
        app.audio = audio;
        for track in &mut app.project.tracks {
            track.armed = false;
            track.arrangement.clear();
        }
        app.project.tempo = 120.0;
        app.project.loop_enabled = false;
        app.sync_all();
        app.sync_loop();
        let mut run = |app: &mut crate::app::PulseApp, beats: f64| {
            let mut buffer = vec![0.0; 1024];
            for _ in 0..((beats * 0.5 * 48_000.0) / 512.0).ceil() as usize {
                engine.process(&mut buffer, 2);
                app.update_recording();
            }
        };
        app.selected_target = engine::Target::Track(1);
        app.transport(Transport::Record);
        assert!(app.project.tracks[1].armed);
        run(&mut app, 0.5);
        let live = app.audio.live().unwrap();
        live.send(engine::LiveNote::note(60, 0.8));
        run(&mut app, 1.0);
        live.send(engine::LiveNote::note(60, 0.0));
        run(&mut app, 0.5);
        app.toggle_arm(1);
        assert!(!app.project.tracks[1].armed);
        run(&mut app, 8.0);
        app.transport(Transport::Record);
        run(&mut app, 0.5);
        assert!(!app.is_arrangement_recording());
        let lane = &app.project.tracks[1].arrangement;
        assert_eq!(lane.len(), 1, "the take is kept: {:?}", app.status);
        let engine::model::Clip::Midi(clip) = &lane[0].clip else { panic!("a MIDI take") };
        assert_eq!(clip.notes.iter().map(|n| n.pitch).collect::<Vec<_>>(), vec![60]);
        assert_eq!((lane[0].start, lane[0].length), (0.0, 4.0), "up to the bar after its last note, not to the end of the take");
    }

    /// Two armed audio tracks listening to different channels of the input
    /// each record their own: one of them in mono (the same on both sides),
    /// the other the pair, as a track always did.
    #[test]
    fn each_audio_track_records_the_input_channels_it_chose() {
        use crate::midi_map::Transport;
        let mut app = crate::app::PulseApp::headless(crate::project::Project::demo());
        let (audio, mut engine) = crate::app::Audio::detached();
        app.audio = audio;
        for track in &mut app.project.tracks {
            track.armed = false;
            track.arrangement.clear();
        }
        for name in ["Voz", "Ambiente"] {
            app.project.tracks.push(crate::project::Track::new_audio(name, [0, 0, 0]));
            app.project.tracks.last_mut().unwrap().monitor = crate::project::Monitor::Off;
        }
        let (voice, room) = (app.project.tracks.len() - 2, app.project.tracks.len() - 1);
        app.project.tempo = 120.0;
        app.project.loop_enabled = false;
        app.sync_all();
        app.sync_loop();
        let (mut samples, mut markers, handle) = engine::detached_input(48_000.0, 2);
        app.capture = Some(crate::capture::InputCapture::with_handle(None, handle));
        app.set_input_channels(voice, engine::InputChannels { first: 1, stereo: false });
        assert_eq!(app.input_choices(voice).iter().map(|c| c.label()).collect::<Vec<_>>(), ["1+2", "1", "2"]);
        app.toggle_arm(voice);
        app.toggle_arm(room);
        let mut frame = 0u64;
        let state = app.audio.state().unwrap();
        let mut run = |app: &mut crate::app::PulseApp, beats: f64| {
            let mut buffer = vec![0.0; 1024];
            for _ in 0..((beats * 0.5 * 48_000.0) / 512.0).round() as usize {
                let beat = state.position();
                let playing = state.playing.load(Ordering::Relaxed);
                engine.process(&mut buffer, 2);
                let _ = markers.push(engine::Marker { frame, beat, playing });
                for _ in 0..512 {
                    let _ = samples.push(0.25);
                    let _ = samples.push(0.5);
                }
                frame += 512;
                app.update_recording();
            }
        };
        app.transport(Transport::Record);
        run(&mut app, 4.0);
        app.transport(Transport::Record);
        run(&mut app, 0.5);
        let mut heard = Vec::new();
        for track in [voice, room] {
            let lane = &app.project.tracks[track].arrangement;
            assert_eq!(lane.len(), 1, "{:?}", app.status);
            let engine::model::Clip::Audio(clip) = &lane[0].clip else { panic!("an audio clip") };
            let file = app.samples.get(&clip.sample);
            heard.push(file.read(24_000.0));
            let _ = std::fs::remove_file(&clip.sample);
        }
        assert_eq!(heard, [(0.5, 0.5), (0.25, 0.5)]);
        // Saved only when chosen, and a project from before listens to the first two.
        let saved = serde_json::to_value(&app.project.tracks[voice]).unwrap();
        assert_eq!(saved["input"]["first"], 1);
        let plain = serde_json::to_value(&app.project.tracks[room]).unwrap();
        assert!(plain.get("input").is_none());
        let loaded: crate::project::Track = serde_json::from_value(plain).unwrap();
        assert_eq!(loaded.input, engine::InputChannels::default());
    }

    /// Disarming an audio track in the middle of a take keeps what it had
    /// recorded until then; the tracks still armed go on to the end. Its take
    /// was lost without a word: the end of the take only saw the armed ones.
    #[test]
    fn disarming_an_audio_track_in_the_middle_of_a_take_keeps_it_so_far() {
        use crate::midi_map::Transport;
        let mut app = crate::app::PulseApp::headless(crate::project::Project::demo());
        let (audio, mut engine) = crate::app::Audio::detached();
        app.audio = audio;
        for track in &mut app.project.tracks {
            track.armed = false;
            track.arrangement.clear();
        }
        for name in ["Voz", "Guitarra"] {
            app.project.tracks.push(crate::project::Track::new_audio(name, [0, 0, 0]));
            app.project.tracks.last_mut().unwrap().monitor = crate::project::Monitor::Off;
        }
        let (voice, guitar) = (app.project.tracks.len() - 2, app.project.tracks.len() - 1);
        app.project.tempo = 120.0;
        app.project.loop_enabled = false;
        app.sync_all();
        app.sync_loop();
        let (mut samples, mut markers, handle) = engine::detached_input(48_000.0, 1);
        app.capture = Some(crate::capture::InputCapture::with_handle(None, handle));
        app.toggle_arm(voice);
        app.toggle_arm(guitar);
        let mut frame = 0u64;
        let state = app.audio.state().unwrap();
        let mut run = |app: &mut crate::app::PulseApp, beats: f64| {
            let mut buffer = vec![0.0; 1024];
            for _ in 0..((beats * 0.5 * 48_000.0) / 512.0).round() as usize {
                let beat = state.position();
                let playing = state.playing.load(Ordering::Relaxed);
                engine.process(&mut buffer, 2);
                let _ = markers.push(engine::Marker { frame, beat, playing });
                for _ in 0..512 {
                    let _ = samples.push(0.25);
                }
                frame += 512;
                app.update_recording();
            }
        };
        app.audio.send(engine::Command::SetPosition(4.0));
        run(&mut app, 0.25);
        app.transport(Transport::Record);
        run(&mut app, 4.0);
        app.toggle_arm(voice);
        assert!(!app.project.tracks[voice].armed);
        run(&mut app, 4.0);
        app.transport(Transport::Record);
        run(&mut app, 0.5);
        let lane = |track: usize| -> Vec<(f64, f64)> { app.project.tracks[track].arrangement.iter().map(|c| (c.start, c.length)).collect() };
        let (kept, whole) = (lane(voice), lane(guitar));
        assert_eq!(kept.len(), 1, "{kept:?} {:?}", app.status);
        assert!(kept[0].0 == 4.0 && (kept[0].1 - 4.0).abs() < 0.1, "{kept:?}");
        assert_eq!(whole.len(), 1, "{whole:?} {:?}", app.status);
        assert!(whole[0].0 == 4.0 && (whole[0].1 - 8.0).abs() < 0.1, "{whole:?}");
        // What it kept is what was played, not silence.
        let engine::model::Clip::Audio(clip) = &app.project.tracks[voice].arrangement[0].clip else { panic!("an audio clip") };
        let file = app.samples.get(&clip.sample);
        assert!((file.duration() - 2.0).abs() < 0.05, "{:.3} s", file.duration());
        assert!((file.read(48_000.0).0 - 0.25).abs() < 1e-3);
        for track in [voice, guitar] {
            if let engine::model::Clip::Audio(clip) = &app.project.tracks[track].arrangement[0].clip {
                let _ = std::fs::remove_file(&clip.sample);
            }
        }
    }

    /// A take holds what was played from Record on, not an earlier pass over
    /// the same beats: listening to the stretch first and recording it right
    /// after, or pressing Record with the loop already going round.
    #[test]
    fn a_take_is_not_cut_from_what_was_heard_before_record() {
        use crate::midi_map::Transport;
        use engine::model::Clip;
        for looping in [false, true] {
            let mut app = crate::app::PulseApp::headless(crate::project::Project::demo());
            let (audio, mut engine) = crate::app::Audio::detached();
            app.audio = audio;
            for track in &mut app.project.tracks {
                track.armed = false;
                track.arrangement.clear();
            }
            app.project.tracks.push(crate::project::Track::new_audio("Voz", [0, 0, 0]));
            let voice = app.project.tracks.len() - 1;
            app.project.tracks[voice].monitor = crate::project::Monitor::Off;
            app.project.tempo = 120.0;
            (app.project.loop_enabled, app.project.loop_start, app.project.loop_end) = (looping, 4.0, 8.0);
            app.sync_all();
            app.sync_loop();
            let (mut samples, mut markers, handle) = engine::detached_input(48_000.0, 1);
            app.capture = Some(crate::capture::InputCapture::with_handle(None, handle));
            app.project.tracks[voice].armed = true;
            app.audio.send(engine::Command::SetArm { track: voice, armed: true });
            app.audio.send(engine::Command::SetPosition(4.0));
            // Each input sample is the time it was captured at.
            let frame = std::cell::Cell::new(0u64);
            let state = app.audio.state().unwrap();
            let mut run = |app: &mut crate::app::PulseApp, beats: f64| {
                let mut buffer = vec![0.0; 1024];
                for _ in 0..((beats * 0.5 * 48_000.0) / 512.0).round() as usize {
                    let beat = state.position();
                    let playing = state.playing.load(Ordering::Relaxed);
                    engine.process(&mut buffer, 2);
                    let _ = markers.push(engine::Marker { frame: frame.get(), beat, playing });
                    for i in 0..512 {
                        let _ = samples.push((frame.get() + i) as f32 / 48_000.0);
                    }
                    frame.set(frame.get() + 512);
                    app.update_recording();
                }
            };
            run(&mut app, 0.25);
            app.toggle_play();
            let now = |frame: &std::cell::Cell<u64>| frame.get() as f32 / 48_000.0;
            let (pressed, expected) = if looping {
                // A lap and a half of the loop, then Record in the middle of it.
                run(&mut app, 6.0);
                let pressed = now(&frame);
                app.transport(Transport::Record);
                run(&mut app, 10.0);
                (pressed, 3)
            } else {
                // Two beats heard, stopped (back at the start), and recorded.
                run(&mut app, 2.0);
                app.toggle_play();
                run(&mut app, 0.25);
                let pressed = now(&frame);
                app.transport(Transport::Record);
                run(&mut app, 4.0);
                (pressed, 0)
            };
            app.transport(Transport::Record);
            run(&mut app, 0.5);
            let lane = app.project.tracks[voice].arrangement.clone();
            assert_eq!(lane.len(), 1, "looping {looping}: {:?}", app.status);
            let Clip::Audio(clip) = &lane[0].clip else { panic!() };
            assert_eq!(clip.takes.len(), expected, "looping {looping}");
            let mut at = |path: &str, seconds: f64| app.samples.get(path).read(seconds * 48_000.0).0;
            if looping {
                // Pressed at beat 6 of the loop (1 s into its file); from there on each take
                // holds its own lap, 2 s after the one before.
                for (k, take) in clip.takes.iter().enumerate() {
                    let expected = pressed + 2.0 * k as f32;
                    assert!((at(take, 1.05) - (expected + 0.05)).abs() < 0.03, "take {k}: {} vs {expected}", at(take, 1.05));
                }
                assert_eq!(at(&clip.takes[0], 0.5), 0.0, "silent before Record was pressed");
            } else {
                assert!((at(&clip.sample, 0.0) - pressed).abs() < 0.03, "{} vs {pressed}", at(&clip.sample, 0.0));
            }
        }
    }

    /// A MIDI take over the Arrangement on track 2 of the demo, with `meanwhile`
    /// done in the middle of it. Returns the app and the id of the track played.
    fn take_with(meanwhile: impl Fn(&mut crate::app::PulseApp)) -> (crate::app::PulseApp, u32) {
        take_after(|_| {}, meanwhile)
    }

    /// [`take_with`], with `prepare` done to the project before recording.
    fn take_after(prepare: impl Fn(&mut crate::app::PulseApp), meanwhile: impl Fn(&mut crate::app::PulseApp)) -> (crate::app::PulseApp, u32) {
        use crate::midi_map::Transport;
        let mut app = crate::app::PulseApp::headless(crate::project::Project::demo());
        let (audio, mut engine) = crate::app::Audio::detached();
        app.audio = audio;
        for track in &mut app.project.tracks {
            track.armed = false;
            track.arrangement.clear();
        }
        app.project.tempo = 120.0;
        app.sync_all();
        prepare(&mut app);
        let mut run = |app: &mut crate::app::PulseApp, beats: f64| {
            let mut buffer = vec![0.0; 1024];
            for _ in 0..((beats * 0.5 * 48_000.0) / 512.0).ceil() as usize {
                engine.process(&mut buffer, 2);
                app.update_recording();
            }
        };
        let played = app.project.tracks[2].id;
        app.selected_target = engine::Target::Track(2);
        app.transport(Transport::Record);
        run(&mut app, 0.5);
        let live = app.audio.live().unwrap();
        live.send(engine::LiveNote::note(60, 0.8));
        run(&mut app, 0.5);
        live.send(engine::LiveNote::note(60, 0.0));
        run(&mut app, 0.5);
        meanwhile(&mut app);
        run(&mut app, 0.5);
        live.send(engine::LiveNote::note(64, 0.8));
        run(&mut app, 0.5);
        live.send(engine::LiveNote::note(64, 0.0));
        run(&mut app, 0.5);
        if app.is_arrangement_recording() {
            app.transport(Transport::Record);
        }
        run(&mut app, 0.5);
        assert!(!app.is_arrangement_recording());
        (app, played)
    }

    /// Deleting or duplicating a track in the middle of a take: the take stays
    /// whole on the track that played it. Takes go by track number, so it
    /// landed on the track that got that number.
    #[test]
    fn a_take_stays_on_its_track_when_tracks_change_meanwhile() {
        let actions: [(&str, fn(&mut crate::app::PulseApp)); 3] = [("delete", |app| app.delete_track(0)), ("duplicate", |app| app.duplicate_track(0)), ("delete it", |app| app.delete_track(2))];
        for (name, action) in actions {
            let (app, played) = take_with(action);
            for track in &app.project.tracks {
                let pitches: Vec<Vec<u8>> = track.arrangement.iter().map(|c| match &c.clip {
                    engine::model::Clip::Midi(m) => m.notes.iter().map(|n| n.pitch).collect(),
                    engine::model::Clip::Audio(_) => Vec::new(),
                }).collect();
                let expected = if track.id == played { vec![vec![60, 64]] } else { Vec::new() };
                assert_eq!(pitches, expected, "{name}: «{}»: {:?}", track.name, app.status);
            }
            assert!(app.project.tracks.iter().any(|t| t.id == played), "{name}: the track recording is still there");
        }
    }

    /// A new project in the middle of a take: the take was the other
    /// project's, and nothing of it lands on this one.
    #[test]
    fn a_take_does_not_land_on_the_project_opened_meanwhile() {
        let (app, _) = take_with(|app| {
            let mut other = crate::project::Project::demo();
            for track in &mut other.tracks {
                track.arrangement.clear();
            }
            app.replace_project(other, None);
        });
        assert!(app.project.tracks.iter().all(|t| t.arrangement.is_empty()), "{:?}", app.status);
        assert!(!app.is_dirty(), "the project opened is untouched");
    }

    /// Undoing in the middle of a take something that takes a track away:
    /// the take stays whole on the track that played it.
    #[test]
    fn a_take_stays_on_its_track_when_an_undo_moves_it() {
        let (app, played) = take_after(
            |app| {
                app.commit_history();
                app.duplicate_track(0);
                app.commit_history();
            },
            |app| app.undo(),
        );
        for track in &app.project.tracks {
            let pitches: Vec<Vec<u8>> = track.arrangement.iter().map(|c| match &c.clip {
                engine::model::Clip::Midi(m) => m.notes.iter().map(|n| n.pitch).collect(),
                engine::model::Clip::Audio(_) => Vec::new(),
            }).collect();
            let expected = if track.id == played { vec![vec![60, 64]] } else { Vec::new() };
            assert_eq!(pitches, expected, "«{}»: {:?}", track.name, app.status);
        }
        assert!(app.project.tracks.iter().any(|t| t.id == played));
    }

    /// A track made in the middle of a take by something that can't be put
    /// off (a rumble here; a bounce ending does the same): the take follows
    /// its track to its new number.
    #[test]
    fn a_take_follows_its_track_when_one_is_made_above_it() {
        let (app, played) = take_with(|app| app.make_rumble(0));
        assert_eq!(app.project.tracks[3].id, played, "the rumble went in above it");
        for track in &app.project.tracks {
            let pitches: Vec<Vec<u8>> = track.arrangement.iter().map(|c| match &c.clip {
                engine::model::Clip::Midi(m) => m.notes.iter().map(|n| n.pitch).collect(),
                engine::model::Clip::Audio(_) => Vec::new(),
            }).collect();
            let expected = if track.id == played { vec![vec![60, 64]] } else { Vec::new() };
            assert_eq!(pitches, expected, "«{}»: {:?}", track.name, app.status);
        }
    }

    /// The same with a Session take: the clip is its track's, not the one's
    /// that got its number.
    #[test]
    fn a_session_take_follows_its_track_when_one_is_made_above_it() {
        let mut app = crate::app::PulseApp::headless(crate::project::Project::demo());
        let (audio, mut engine) = crate::app::Audio::detached();
        app.audio = audio;
        for track in &mut app.project.tracks {
            track.armed = false;
            track.clips = Default::default();
        }
        app.project.tempo = 120.0;
        app.sync_all();
        let mut run = |app: &mut crate::app::PulseApp, beats: f64| {
            let mut buffer = vec![0.0; 1024];
            for _ in 0..((beats * 0.5 * 48_000.0) / 512.0).ceil() as usize {
                engine.process(&mut buffer, 2);
                app.update_recording();
            }
        };
        let played = app.project.tracks[1].id;
        app.toggle_arm(1);
        app.record_slot(1, 0);
        run(&mut app, 0.5);
        let live = app.audio.live().unwrap();
        live.send(engine::LiveNote::note(60, 0.8));
        run(&mut app, 0.5);
        live.send(engine::LiveNote::note(60, 0.0));
        run(&mut app, 0.5);
        app.make_rumble(0);
        run(&mut app, 1.0);
        let track = app.project.tracks.iter().position(|t| t.id == played).unwrap();
        assert_eq!(track, 2, "the rumble went in above it");
        app.stop_session_recording(track);
        run(&mut app, 4.5);
        for (t, track) in app.project.tracks.iter().enumerate() {
            let pitches: Option<Vec<u8>> = match &track.clips[0] {
                Some(engine::model::Clip::Midi(m)) => Some(m.notes.iter().map(|n| n.pitch).collect()),
                _ => None,
            };
            assert_eq!(pitches, (track.id == played).then(|| vec![60]), "track {t} «{}»: {:?}", track.name, app.status);
        }
    }

    /// A clip put in the slot being recorded (pasted, dragged there) before
    /// the take ends: the take is not thrown away.
    #[test]
    fn a_session_take_is_kept_when_its_slot_was_filled_meanwhile() {
        let mut app = crate::app::PulseApp::headless(crate::project::Project::demo());
        let (audio, mut engine) = crate::app::Audio::detached();
        app.audio = audio;
        let other = app.project.tracks[1].clips[0].clone().expect("a clip to put there");
        for track in &mut app.project.tracks {
            track.armed = false;
            track.clips = Default::default();
        }
        app.project.tempo = 120.0;
        app.sync_all();
        let mut run = |app: &mut crate::app::PulseApp, beats: f64| {
            let mut buffer = vec![0.0; 1024];
            for _ in 0..((beats * 0.5 * 48_000.0) / 512.0).ceil() as usize {
                engine.process(&mut buffer, 2);
                app.update_recording();
            }
        };
        app.toggle_arm(1);
        app.record_slot(1, 0);
        run(&mut app, 0.5);
        let live = app.audio.live().unwrap();
        live.send(engine::LiveNote::note(61, 0.8));
        run(&mut app, 0.5);
        live.send(engine::LiveNote::note(61, 0.0));
        run(&mut app, 0.5);
        app.set_clip(1, 0, Some(other));
        run(&mut app, 0.5);
        app.stop_session_recording(1);
        run(&mut app, 4.5);
        let takes: Vec<usize> = app.project.tracks[1].clips.iter().enumerate().filter(|(_, c)| matches!(c, Some(engine::model::Clip::Midi(m)) if m.notes.iter().map(|n| n.pitch).eq([61]))).map(|(slot, _)| slot).collect();
        assert_eq!(takes, vec![1], "the take is in the next slot: {:?}", app.status);
        assert!(app.project.tracks[1].clips[0].is_some(), "and the clip put there stays");
    }
}
