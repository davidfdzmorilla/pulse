//! Cleaning a recorded take (see `stems::clean`): its mains hum out and its
//! background noise down, into a file of its own that the clip plays from
//! then on. The file as recorded stays where it was: undo puts the clip back
//! on it.

use crate::app::{ClipRef, PulseApp};
use crate::i18n::{fill, tr};
use engine::model::Clip;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use stems::clean::Report;

/// The folder (in the project's media) the cleaned files go to.
pub const CLEANED: &str = "Limpiados";

/// How far the noise is turned down.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Strength {
    Light,
    Normal,
    Strong,
}

impl Strength {
    pub const ALL: [Strength; 3] = [Strength::Light, Strength::Normal, Strength::Strong];

    /// How much the noise goes down (dB).
    pub fn reduce_db(self) -> f32 {
        match self {
            Strength::Light => 9.0,
            Strength::Normal => 16.0,
            Strength::Strong => 26.0,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Strength::Light => tr("Suave"),
            Strength::Normal => tr("Normal"),
            Strength::Strong => tr("Fuerte"),
        }
    }

    pub fn hint(self) -> &'static str {
        match self {
            Strength::Light => tr("Baja el ruido hasta 9 dB: apenas se nota que se ha tocado"),
            Strength::Normal => tr("Baja el ruido hasta 16 dB: para casi todas las tomas"),
            Strength::Strong => tr("Baja el ruido hasta 26 dB: para tomas muy sucias; puede comerse el final de las notas más flojas"),
        }
    }
}

type Cleaned = (Arc<engine::Sample>, Report);

/// The take being cleaned, on a thread.
pub struct Job {
    clip: ClipRef,
    name: String,
    source: String,
    path: PathBuf,
    result: Arc<Mutex<Option<Cleaned>>>,
}

#[derive(Default)]
pub struct Cleaner {
    pub job: Option<Job>,
}

fn fingerprint(text: &str) -> u32 {
    // FNV-1a: two files of the same name don't share their cleaned one.
    text.bytes().fold(0x811c_9dc5, |hash, byte| (hash ^ byte as u32).wrapping_mul(0x0100_0193))
}

impl PulseApp {
    /// Starts cleaning the take the audio clip `clip` plays (see
    /// `follow_cleaning`).
    pub fn clean_take(&mut self, clip: ClipRef, strength: Strength) {
        if self.cleaner.job.is_some() {
            self.status = Some(tr("Ya se está limpiando una toma: espera a que termine").into());
            return;
        }
        let Some(Clip::Audio(audio)) = self.clip(clip).cloned() else { return };
        let sample = self.sample(&audio.sample);
        if sample.frames() == 0 {
            self.status = Some(tr("No se encuentra el audio de este clip").into());
            return;
        }
        let stem = std::path::Path::new(&audio.sample).file_stem().map_or("toma".into(), |s| s.to_string_lossy().into_owned());
        let path = self.media_dir(CLEANED).join(format!("{} (limpio {:.0} dB {:08x}).wav", crate::files::safe_name(&stem), strength.reduce_db(), fingerprint(&audio.sample)));
        let result = Arc::new(Mutex::new(None));
        let (out, reduce_db) = (result.clone(), strength.reduce_db());
        std::thread::spawn(move || {
            let (mut cleaned, report) = stems::clean::clean(&[&sample.left, &sample.right], sample.sample_rate, reduce_db);
            let (right, left) = (cleaned.pop().unwrap_or_default(), cleaned.pop().unwrap_or_default());
            let cleaned = Arc::new(engine::Sample::from_channels(left, right, sample.sample_rate));
            *out.lock().unwrap_or_else(|e| e.into_inner()) = Some((cleaned, report));
        });
        self.status = Some(fill(tr("Limpiando «{}»: buscando su ruido y su zumbido…"), &[&audio.name]));
        self.cleaner.job = Some(Job { clip, name: audio.name, source: audio.sample, path, result });
    }

    /// Every frame: the take that finished cleaning, onto its clip.
    pub fn follow_cleaning(&mut self, ctx: &eframe::egui::Context) {
        let Some(job) = &self.cleaner.job else { return };
        ctx.request_repaint_after(std::time::Duration::from_millis(100));
        let Some((cleaned, report)) = job.result.lock().unwrap_or_else(|e| e.into_inner()).take() else { return };
        let job = self.cleaner.job.take().expect("checked above");
        if report.steady && report.hum.is_none() {
            self.status = Some(fill(tr("«{}» suena sin pausas: no se distingue su ruido de fondo, y se queda como está"), &[&job.name]));
            return;
        }
        if !report.changed() {
            self.status = Some(fill(tr("«{}» ya está limpia: no se oye ruido de fondo ni zumbido que quitar"), &[&job.name]));
            return;
        }
        // Still the clip it was asked of (the tracks may have changed).
        if !matches!(self.clip(job.clip), Some(Clip::Audio(a)) if a.sample == job.source) {
            self.status = Some(tr("El clip ha cambiado mientras se limpiaba: límpialo otra vez").into());
            return;
        }
        if let Some(dir) = job.path.parent() {
            if let Err(e) = std::fs::create_dir_all(dir) {
                self.status = Some(fill(tr("No se pudo crear {}: {}"), &[&dir.display(), &e]));
                return;
            }
        }
        let file = job.path.to_string_lossy().into_owned();
        self.samples.insert(file.clone(), cleaned.clone());
        let path = job.path.clone();
        self.tuner.writing(std::thread::spawn(move || {
            if let Err(e) = crate::export::write(&path, &cleaned.left, &cleaned.right, cleaned.sample_rate as u32, crate::export::BitDepth::Float32, 1.0) {
                crate::logs::note(&e);
            }
        }));
        // What is sung is the same: its lyrics go with it.
        if let (Some(lyrics), None) = (self.lyrics_of(&job.source).cloned(), self.lyrics_of(&file)) {
            self.project.lyrics.push(crate::lyrics::Lyrics { sample: file.clone(), ..lyrics });
        }
        if let Some(Clip::Audio(audio)) = self.clip_mut(job.clip) {
            audio.sample = file;
        }
        self.sync_all();
        let down = format!("{:.0}", report.reduced_db);
        self.status = Some(match (report.hum, report.reduced_db > 0.0) {
            (Some(hz), true) => fill(tr("«{}» limpia: zumbido de {} Hz quitado y ruido de fondo {} dB más bajo"), &[&job.name, &format!("{hz:.0}"), &down]),
            (Some(hz), false) => fill(tr("«{}» limpia: zumbido de {} Hz quitado (el ruido de fondo ya era muy bajo)"), &[&job.name, &format!("{hz:.0}")]),
            (None, _) => fill(tr("«{}» limpia: ruido de fondo {} dB más bajo"), &[&job.name, &down]),
        });
    }

    /// Waits for the take being cleaned (tests).
    #[cfg(test)]
    pub fn wait_cleaning(&mut self) {
        let ctx = eframe::egui::Context::default();
        let started = std::time::Instant::now();
        while self.cleaner.job.is_some() {
            self.follow_cleaning(&ctx);
            std::thread::sleep(std::time::Duration::from_millis(5));
            assert!(started.elapsed().as_secs() < 600, "the cleaning never finished");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::{Project, Track};
    use engine::model::{ArrangementClip, AudioClip, Fades, WarpMode};

    const SR: f32 = 48_000.0;

    fn dir(name: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/test-media").join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Four seconds: a note from 1 s to 3 s over a hiss at `noise` (rms) and,
    /// with `hum`, a 50 Hz hum.
    fn take(dir: &std::path::Path, noise: f32, hum: bool) -> String {
        let path = dir.join("toma.wav");
        let mut state = 0x2545_F491_4F6C_DD1Du64;
        let l: Vec<f32> = (0..(4.0 * SR) as usize)
            .map(|i| {
                let t = i as f32 / SR;
                let mut sum = 0f32;
                for _ in 0..12 {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    sum += (state >> 40) as f32 / (1u64 << 24) as f32;
                }
                let fade = ((t - 1.0) / 0.02).min((3.0 - t) / 0.02).clamp(0.0, 1.0);
                let note = fade * 0.2 * (1..8).map(|k| (std::f32::consts::TAU * 220.0 * k as f32 * t).sin() / k as f32).sum::<f32>();
                let mains = if hum { 0.02 * (std::f32::consts::TAU * 50.0 * t).sin() + 0.01 * (std::f32::consts::TAU * 150.0 * t).sin() } else { 0.0 };
                note + mains + (sum - 6.0) * noise
            })
            .collect();
        crate::export::write(&path, &l, &l, SR as u32, crate::export::BitDepth::Float32, 1.0).unwrap();
        path.to_string_lossy().into_owned()
    }

    fn clip(sample: &str) -> AudioClip {
        AudioClip { aligned: true, clean: true, hard_start: false, seamless: false, hard_laps: false, fades: Fades::new(0.0, 0.0), name: "toma".into(), color: [200, 80, 80], sample: sample.into(), length: 8.0, offset: 0.0, warp: WarpMode::Off, original_bpm: 120.0, gain_db: 0.0, transpose: 0.0, envelopes: Vec::new(), warp_markers: Vec::new(), takes: Vec::new(), key: None, muted: false }
    }

    /// An app with the take on a track, and a copy of its clip later on.
    fn app(name: &str, noise: f32, hum: bool) -> (PulseApp, String) {
        let dir = dir(name);
        let sample = take(&dir, noise, hum);
        let mut p = Project::empty();
        let mut t = Track::new_audio("Voz", [0; 3]);
        t.id = 1;
        t.arrangement = vec![ArrangementClip { start: 0.0, length: 8.0, clip: Clip::Audio(clip(&sample)) }, ArrangementClip { start: 16.0, length: 8.0, clip: Clip::Audio(clip(&sample)) }];
        p.tracks = vec![t];
        let mut app = PulseApp::headless(p);
        app.file = Some(dir.join("toma.pulse"));
        (app, sample)
    }

    const TAKE: ClipRef = ClipRef::Arrangement { track: 0, index: 0 };

    fn playing(app: &PulseApp, index: usize) -> String {
        match &app.project.tracks[0].arrangement[index].clip {
            Clip::Audio(a) => a.sample.clone(),
            _ => unreachable!(),
        }
    }

    /// The level (dB) of the file `path` between `from` and `to` s.
    fn level(app: &mut PulseApp, path: &str, from: f32, to: f32) -> f32 {
        let sample = app.sample(path);
        let part = &sample.left[(from * SR) as usize..(to * SR) as usize];
        10.0 * (part.iter().map(|s| s * s).sum::<f32>() / part.len() as f32).max(1e-20).log10()
    }

    #[test]
    fn a_noisy_take_plays_its_cleaned_file_and_undo_brings_it_back() {
        let (mut app, source) = app("clean-noise", 0.004, false);
        app.commit_history();
        app.clean_take(TAKE, Strength::Normal);
        app.wait_cleaning();
        let file = playing(&app, 0);
        assert!(file.contains(CLEANED) && file.contains("(limpio 16 dB "), "{file}: {:?}", app.status);
        assert_eq!(playing(&app, 1), source, "the other clip of the file, as it was");
        // The pause quieter, the note as loud.
        let down = level(&mut app, &source, 0.2, 0.8) - level(&mut app, &file, 0.2, 0.8);
        assert!(down > 12.0, "{down}");
        let note = level(&mut app, &source, 1.2, 2.8) - level(&mut app, &file, 1.2, 2.8);
        assert!(note.abs() < 0.3, "{note}");
        // It says what the noise went down, measured: near the 16 dB asked.
        assert!(app.status.as_deref().is_some_and(|s| ["14 dB", "15 dB", "16 dB"].iter().any(|d| s.contains(d))), "{:?}", app.status);
        // On the disk once written, and the take as recorded still there.
        app.finish_tuning_writes();
        assert!(std::path::Path::new(&file).exists() && std::path::Path::new(&source).exists());
        app.commit_history();
        app.undo();
        assert_eq!(playing(&app, 0), source);
        app.redo();
        assert_eq!(playing(&app, 0), file);
    }

    #[test]
    fn a_hum_is_told_and_taken_out() {
        let (mut app, source) = app("clean-hum", 0.001, true);
        app.clean_take(TAKE, Strength::Light);
        app.wait_cleaning();
        let file = playing(&app, 0);
        assert!(app.status.as_deref().is_some_and(|s| s.contains("50 Hz")), "{:?}", app.status);
        let down = level(&mut app, &source, 3.3, 3.9) - level(&mut app, &file, 3.3, 3.9);
        assert!(down > 20.0, "{down}");
    }

    #[test]
    fn a_clean_take_stays_on_its_file() {
        let (mut app, source) = app("clean-clean", 0.00002, false);
        app.clean_take(TAKE, Strength::Strong);
        app.wait_cleaning();
        assert_eq!(playing(&app, 0), source);
        assert!(app.status.as_deref().is_some_and(|s| s.contains("ya está limpia")), "{:?}", app.status);
        assert!(!app.media_dir(CLEANED).exists(), "no file made");
    }

    #[test]
    fn the_lyrics_go_with_the_cleaned_take() {
        let (mut app, source) = app("clean-lyrics", 0.004, false);
        app.project.lyrics.push(crate::lyrics::Lyrics { sample: source.clone(), language: String::new(), lines: Vec::new() });
        app.clean_take(TAKE, Strength::Normal);
        app.wait_cleaning();
        assert!(app.clip_lyrics(TAKE).is_some(), "the cleaned clip has them");
        assert!(app.lyrics_of(&source).is_some(), "and the take as recorded, for its other clips");
    }

    #[test]
    fn a_clip_that_changed_meanwhile_is_left() {
        let (mut app, source) = app("clean-changed", 0.004, false);
        app.clean_take(TAKE, Strength::Normal);
        app.project.tracks[0].arrangement.remove(0);
        app.wait_cleaning();
        // What is now there is the copy, of the same file: it is cleaned.
        assert_ne!(playing(&app, 0), source);
        app.clean_take(TAKE, Strength::Normal);
        app.project.tracks[0].arrangement.clear();
        app.wait_cleaning();
        assert!(app.status.as_deref().is_some_and(|s| s.contains("ha cambiado")), "{:?}", app.status);
    }
}
