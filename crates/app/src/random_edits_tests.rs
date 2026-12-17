//! Random sequences of edits on the demo project: none may panic or leave
//! the project in a state the rest of the app does not expect. A failure
//! names its seed and its last steps, which is enough to replay it.
use crate::app::{ClipRef, PulseApp};
use crate::project::Project;

struct Rng(u64);
impl Rng {
    fn next(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((self.0 >> 33) as usize) % n.max(1)
    }
}

fn clips(app: &PulseApp) -> Vec<ClipRef> {
    let mut all = Vec::new();
    for (t, track) in app.project.tracks.iter().enumerate() {
        for (slot, clip) in track.clips.iter().enumerate() {
            if clip.is_some() {
                all.push(ClipRef::Session { track: t, slot });
            }
        }
        for index in 0..track.arrangement.len() {
            all.push(ClipRef::Arrangement { track: t, index });
        }
    }
    all
}

fn step(app: &mut PulseApp, rng: &mut Rng) -> String {
    let tracks = app.project.tracks.len();
    let op = rng.next(40);
    let name = match op {
        0 | 1 | 2 => {
            let all = clips(app);
            let mut picked = Vec::new();
            if !all.is_empty() {
                for _ in 0..1 + rng.next(3) {
                    let c = all[rng.next(all.len())];
                    if !picked.contains(&c) {
                        picked.push(c);
                    }
                }
            }
            app.set_clip_selection(picked.clone());
            format!("select {picked:?}")
        }
        3 => { app.copy_clips(); "copy".into() }
        4 => { app.paste_clips(); "paste".into() }
        5 => { let (t, s) = (rng.next(tracks), rng.next(32) as f64 * 0.5); app.paste_clips_at(t, s); format!("paste_at {t} {s}") }
        6 => { app.duplicate_selected_clip(); "duplicate clip".into() }
        7 => { app.split_selected(); "split".into() }
        8 => { app.join_selected(); "join".into() }
        9 => { app.delete_selected_clip(); "delete clip".into() }
        10 => { let c = app.selected_clips.clone(); app.consolidate(c); "consolidate".into() }
        11 => { let c = app.selected_clips.clone(); app.reverse_clips(c); "reverse".into() }
        12 => { app.toggle_clips_muted(); "mute clips".into() }
        13 => {
            let moving: Vec<(usize, usize)> = app.selected_clips.iter().filter_map(|c| match *c { ClipRef::Session { track, slot } => Some((track, slot)), _ => None }).collect();
            let (dt, ds, copy) = (rng.next(5) as isize - 2, rng.next(5) as isize - 2, rng.next(2) == 0);
            app.move_session_clips(&moving, dt, ds, copy);
            format!("move session {moving:?} {dt} {ds} {copy}")
        }
        14 => { let t = rng.next(tracks); app.selected_tracks = vec![t]; app.selected_target = engine::Target::Track(t); format!("select track {t}") }
        15 => { let (a, b) = (rng.next(tracks), rng.next(tracks)); app.selected_tracks = vec![a, b]; app.selected_target = engine::Target::Track(a); format!("select tracks {a} {b}") }
        16 => { app.add_track(); "add track".into() }
        17 => { app.add_audio_track(); "add audio".into() }
        18 => { app.duplicate_selected_tracks(); "duplicate tracks".into() }
        19 => { app.delete_selected_tracks(); "delete tracks".into() }
        20 => { app.group_selected(); "group".into() }
        21 => { let t = rng.next(tracks); app.ungroup(t); format!("ungroup {t}") }
        22 => { let (t, gap) = (app.track_selection(), rng.next(tracks + 1)); app.move_tracks(&t, gap); format!("move tracks {t:?} {gap}") }
        23 => { app.add_return(); "add return".into() }
        24 => { let r = rng.next(app.project.returns.len() + 1); if r < app.project.returns.len() { app.delete_return(r); } format!("delete return {r}") }
        25 => {
            let t = rng.next(tracks);
            let device = engine::model::Device::new(engine::model::Effect::Eq3(Default::default()));
            app.add_device(engine::Target::Track(t), device);
            format!("add device {t}")
        }
        26 => {
            let t = rng.next(tracks);
            let n = app.project.tracks[t].devices.len();
            let i = rng.next(n + 1);
            app.remove_device(engine::Target::Track(t), i);
            format!("remove device {t} {i}")
        }
        27 => {
            let t = rng.next(tracks);
            let n = app.project.tracks[t].devices.len();
            let (a, b) = (rng.next(n + 1), rng.next(n + 1));
            if a < n && b < n { app.move_device(engine::Target::Track(t), a, b); }
            format!("move device {t} {a} {b}")
        }
        28 => { let t = rng.next(tracks); app.leave_group(t); format!("leave group {t}") }
        29 => { let t = rng.next(tracks); app.toggle_arm(t); format!("arm {t}") }
        30 => { app.toggle_play(); "play".into() }
        31 => { let b = rng.next(64) as f64 * 0.5; app.seek(b); format!("seek {b}") }
        32 => { app.transport(crate::midi_map::Transport::Record); "record".into() }
        33 => {
            let t = rng.next(tracks);
            let n = app.project.tracks[t].arrangement.len();
            let (i, beat) = (rng.next(n + 1), rng.next(128) as f64 * 0.25);
            if i < n { app.split_clip_at(t, i, beat); }
            format!("split_at {t} {i} {beat}")
        }
        34 => { let every = [0.25, 0.5, 1.0, 4.0][rng.next(4)]; app.slice_selected(every); format!("slice {every}") }
        35 => {
            let (t, slot) = (rng.next(tracks), rng.next(engine::NUM_SCENES));
            if !app.project.tracks[t].is_group() && !app.project.tracks[t].is_audio() && app.project.tracks[t].clips[slot].is_none() { app.record_slot(t, slot); }
            format!("record slot {t} {slot}")
        }
        36 => { let t = rng.next(tracks); app.stop_session_recording(t); format!("stop rec {t}") }
        37 => {
            let t = rng.next(tracks);
            if !app.project.tracks[t].is_group() && !app.project.tracks[t].is_audio() {
                let kind = if rng.next(2) == 0 { engine::model::InstrumentKind::Synth(Default::default()) } else { engine::model::InstrumentKind::DrumMachine(Default::default()) };
                app.set_instrument(t, kind);
            }
            format!("instrument {t}")
        }
        38 => { let t = rng.next(tracks); if let Some(g) = Some(t).filter(|&t| app.project.tracks[t].is_group()) { app.launch_group(g, rng.next(engine::NUM_SCENES)); } format!("launch group {t}") }
        _ => { if rng.next(2) == 0 { app.undo(); "undo".into() } else { app.redo(); "redo".into() } }
    };
    app.commit_history();
    name
}

#[test]
fn random_edits_leave_a_sound_project() {
    let mut failures = Vec::new();
    for seed in 0..60u64 {
        let trace = std::sync::Mutex::new(Vec::new());
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut app = PulseApp::headless(Project::demo());
            let (audio, mut engine) = crate::app::Audio::detached();
            app.audio = audio;
            app.sync_all();
            let mut buffer = vec![0.0; 1024];
            let mut rng = Rng(seed * 7919 + 1);
            for _ in 0..120 {
                for _ in 0..1 + rng.next(8) {
                    engine.process(&mut buffer, 2);
                    app.update_recording();
                }
                // Named before it runs: the one that panics is the last.
                let before = format!("{} tracks", app.project.tracks.len());
                trace.lock().unwrap().push(before);
                let done = step(&mut app, &mut rng);
                *trace.lock().unwrap().last_mut().unwrap() = done;
                for c in app.selected_clips.clone() {
                    assert!(app.clip(c).is_some(), "selected clip gone: {c:?}");
                }
                let p = &app.project;
                for (t, track) in p.tracks.iter().enumerate() {
                    for c in &track.arrangement {
                        assert!(c.length > 0.0 && c.start >= 0.0 && c.length.is_finite(), "track {t}: clip {} {}", c.start, c.length);
                        assert_eq!(matches!(c.clip, engine::model::Clip::Audio(_)), track.is_audio(), "track {t}: a clip of the other kind");
                    }
                    for c in track.clips.iter().flatten() {
                        assert_eq!(matches!(c, engine::model::Clip::Audio(_)), track.is_audio(), "track {t}: a session clip of the other kind");
                    }
                    assert!(!track.is_group() || (track.arrangement.is_empty() && track.clips.iter().all(|c| c.is_none())), "group {t} with clips");
                }
                if let engine::Target::Track(t) = app.selected_target { assert!(t < p.tracks.len(), "selected track {t}"); }
                let text = serde_json::to_string(p).unwrap();
                serde_json::from_str::<Project>(&text).expect("the project opens again");
            }
        }));
        if result.is_err() {
            let trace = trace.into_inner().unwrap();
            failures.push(format!("seed {seed}: {:?}", &trace[trace.len().saturating_sub(6)..]));
            if failures.len() >= 6 { break; }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
