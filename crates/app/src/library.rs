//! Pulse's folder, where everything the user makes lives (~/Music/Pulse by
//! default; Settings can move it):
//!
//! - `Proyectos/<name>/<name>.pulse`, each project in a folder of its own with
//!   every audio file it uses in `Samples/` (imported, recorded, stems, slices,
//!   consolidated, transitions),
//!   so it can be moved or copied to another Mac whole;
//! - `Plantillas/<name>/<name>.pulse`, projects to start new ones from (see
//!   `templates`), with their samples, as projects are;
//! - `Exportaciones/`, `Presets/`, `Wavetables/` and `Samples/` (the user's own);
//! - `Sin guardar/`: what a project not saved yet records or makes; saving moves
//!   it into the project's folder.
//!
//! Settings, caches and models stay in Application Support: they aren't the
//! user's work.

use crate::project::Project;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::RwLock;

pub const PROJECTS: &str = "Proyectos";
pub const EXPORTS: &str = "Exportaciones";
pub const PRESETS: &str = "Presets";
pub const WAVETABLES: &str = "Wavetables";
pub const SAMPLES: &str = "Samples";
pub const UNSAVED: &str = "Sin guardar";
pub const TEMPLATES: &str = "Plantillas";

/// Where a project's media go, inside its `Samples/` folder.
pub const IMPORTED: &str = "Importados";
pub const RECORDINGS: &str = "Grabaciones";
pub const STEMS: &str = "Stems";
pub const SLICES: &str = "Trozos";
pub const CONSOLIDATED: &str = "Consolidados";
pub const FROZEN: &str = "Congelados";
pub const BOUNCED: &str = "Convertidos";
pub const TRANSITIONS: &str = "Transiciones";

/// The folder chosen in Settings, if not the default.
static CHOSEN: RwLock<Option<PathBuf>> = RwLock::new(None);

pub fn set_root(folder: Option<PathBuf>) {
    if let Ok(mut chosen) = CHOSEN.write() {
        *chosen = folder;
    }
}

/// Pulse's folder (a test script keeps its own with its output).
pub fn root() -> PathBuf {
    if let Some(dir) = crate::script::out_dir() {
        return dir.join("Pulse");
    }
    if let Some(folder) = CHOSEN.read().ok().and_then(|c| c.clone()) {
        return folder;
    }
    default_root()
}

pub fn default_root() -> PathBuf {
    // Tests never touch the user's folder.
    if cfg!(test) {
        return std::env::temp_dir().join(format!("pulse-test-library-{}", std::process::id()));
    }
    paths::default_library()
}

/// A folder of Pulse's (created if missing).
pub fn folder(name: &str) -> PathBuf {
    let dir = root().join(name);
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// Creates the folders, and brings in presets and wavetables kept in Application
/// Support by older versions (copied: projects may point at those wavetables).
pub fn prepare() {
    for name in [PROJECTS, TEMPLATES, EXPORTS, PRESETS, WAVETABLES, SAMPLES] {
        folder(name);
    }
    let old = paths::data_dir();
    for name in [PRESETS, WAVETABLES] {
        let _ = copy_missing(&old.join(name), &root().join(name));
    }
}

/// Copies the files of `from` (recursively) that `to` lacks.
fn copy_missing(from: &Path, to: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(from)?.flatten() {
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            std::fs::create_dir_all(&target)?;
            copy_missing(&entry.path(), &target)?;
        } else if !target.exists() {
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

/// Where a project saved at `file` keeps its media of `kind`, or where an unsaved
/// one does until it is saved.
pub fn media_dir(file: Option<&Path>, kind: &str) -> PathBuf {
    // (A lone .pulse from before keeps them next to it, as it did.)
    match file.and_then(Path::parent) {
        Some(dir) => dir.join(SAMPLES).join(kind),
        None => root().join(UNSAVED).join(kind),
    }
}

/// Whether a project file is in a folder of its own name (`Song/Song.pulse`).
pub fn in_own_folder(file: &Path) -> bool {
    let stem = file.file_stem();
    stem.is_some() && file.parent().and_then(Path::file_name) == stem
}

/// Where to save a project the user named `chosen`: in a folder of its name (made
/// next to `chosen`), unless `chosen` already is in one.
pub fn project_file(chosen: &Path) -> PathBuf {
    if in_own_folder(chosen) {
        return chosen.to_path_buf();
    }
    let stem = chosen.file_stem().map_or("Sin título".into(), |s| s.to_string_lossy().into_owned());
    chosen.parent().unwrap_or(Path::new(".")).join(&stem).join(format!("{stem}.pulse"))
}

/// Every audio file a project uses: its audio clips and its tracks' samples.
fn files_mut(project: &mut Project) -> Vec<&mut String> {
    let mut files = Vec::new();
    for track in &mut project.tracks {
        for clip in track.clips.iter_mut().flatten() {
            if let engine::model::Clip::Audio(audio) = clip {
                files.push(&mut audio.sample);
                files.extend(audio.takes.iter_mut());
            }
        }
        for placed in &mut track.arrangement {
            if let engine::model::Clip::Audio(audio) = &mut placed.clip {
                files.push(&mut audio.sample);
                files.extend(audio.takes.iter_mut());
            }
        }
        files.extend(track.samples.iter_mut());
        if let Some(frozen) = &mut track.frozen {
            for placed in &mut frozen.arrangement {
                if let engine::model::Clip::Audio(audio) = &mut placed.clip {
                    files.push(&mut audio.sample);
                }
            }
            files.extend(frozen.clips.iter_mut().flatten().map(|a| &mut a.sample));
        }
    }
    for tuning in &mut project.tunings {
        files.push(&mut tuning.source);
        files.push(&mut tuning.output);
    }
    files.extend(project.lyrics.iter_mut().map(|l| &mut l.sample));
    files.retain(|f| !f.is_empty());
    files
}

/// What saving brought into the project's folder.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Collected {
    pub copied: usize,
    pub moved: usize,
    pub missing: usize,
}

/// Brings every audio file the project uses into `dir/Samples`: files of an unsaved
/// project (in `Sin guardar`) are moved, the rest copied. The project then points
/// at them. Files already in `dir` stay.
#[cfg(test)]
pub fn collect(project: &mut Project, dir: &Path) -> Collected {
    collect_renaming(project, dir).0
}

/// [`collect`], also saying where each file it brought went (old path → new),
/// to point earlier states of the project (undo) at them too.
pub fn collect_renaming(project: &mut Project, dir: &Path) -> (Collected, HashMap<String, String>) {
    gather(project, dir, true)
}

/// [`collect`], copying every file: what the project it came from uses stays
/// where it is (a template is saved from a project that goes on).
pub fn collect_copies(project: &mut Project, dir: &Path) -> Collected {
    gather(project, dir, false).0
}

fn gather(project: &mut Project, dir: &Path, may_move: bool) -> (Collected, HashMap<String, String>) {
    // Without links or `..`: a path that only looks as if it were in «Sin
    // guardar» (`Sin guardar/../../Música/x.wav`) must be copied, never moved.
    let real = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let unsaved = real(&root().join(UNSAVED));
    let mut done: HashMap<String, String> = HashMap::new();
    let mut report = Collected::default();
    let mut emptied: Vec<PathBuf> = Vec::new();
    for file in files_mut(project) {
        if let Some(new) = done.get(file.as_str()) {
            *file = new.clone();
            continue;
        }
        let source = real(Path::new(file.as_str()));
        if source.starts_with(dir) || source.starts_with(real(dir)) {
            continue;
        }
        if !source.is_file() {
            report.missing += 1;
            continue;
        }
        // Unsaved media keep their kind (Grabaciones, Stems…); the rest are imported.
        let (kind, rest) = match source.strip_prefix(&unsaved) {
            Ok(rest) => (None, rest.to_path_buf()),
            Err(_) => (Some(IMPORTED), PathBuf::from(source.file_name().unwrap_or_default())),
        };
        let target = unique(&match kind {
            Some(kind) => dir.join(SAMPLES).join(kind).join(&rest),
            None => dir.join(SAMPLES).join(&rest),
        });
        if let Some(parent) = target.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let moved = may_move && kind.is_none() && std::fs::rename(&source, &target).is_ok();
        if moved {
            report.moved += 1;
            emptied.extend(source.parent().map(Path::to_path_buf));
        } else if std::fs::copy(&source, &target).is_ok() {
            report.copied += 1;
        } else {
            report.missing += 1;
            continue;
        }
        let new = target.to_string_lossy().into_owned();
        done.insert(file.clone(), new.clone());
        *file = new;
    }
    // The folders the moved files leave empty go too.
    for left in emptied {
        let mut dir = left.as_path();
        while dir.starts_with(&unsaved) && dir != unsaved && std::fs::remove_dir(dir).is_ok() {
            dir = dir.parent().unwrap_or(&unsaved);
        }
    }
    (report, done)
}

/// Deletes the files in `dir`'s samples folder that none of `projects` uses,
/// and the folders left empty.
pub fn prune_samples<'a>(projects: impl IntoIterator<Item = &'a Project>, dir: &Path) {
    let real = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let mut used: HashSet<PathBuf> = HashSet::new();
    for project in projects {
        let mut project = project.clone();
        used.extend(files_mut(&mut project).into_iter().map(|f| real(Path::new(f.as_str()))));
    }
    fn walk(dir: &Path, used: &HashSet<PathBuf>, real: &dyn Fn(&Path) -> PathBuf) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, used, real);
                let _ = std::fs::remove_dir(&path);
            } else if !used.contains(&real(&path)) {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
    walk(&dir.join(SAMPLES), &used, &real);
}

/// Points the project's audio files at their new places (`renamed`: old path → new).
pub fn rename_files(project: &mut Project, renamed: &HashMap<String, String>) {
    for file in files_mut(project) {
        if let Some(new) = renamed.get(file.as_str()) {
            *file = new.clone();
        }
    }
}

/// `path`, or `path 2`, `path 3`… if taken.
pub fn unique(path: &Path) -> PathBuf {
    if !path.exists() {
        return path.to_path_buf();
    }
    let stem = path.file_stem().map_or(String::new(), |s| s.to_string_lossy().into_owned());
    let extension = path.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    (2..).map(|n| path.with_file_name(format!("{stem} {n}{extension}"))).find(|p| !p.exists()).expect("a free name")
}

/// Like [`unique`], but the name is taken at once (an empty file is made
/// there): two writers at the same time (a freeze in the background, tests
/// side by side) never get the same name and write over each other.
pub fn claim(path: &Path) -> PathBuf {
    let stem = path.file_stem().map_or(String::new(), |s| s.to_string_lossy().into_owned());
    let extension = path.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    let names = std::iter::once(path.to_path_buf()).chain((2..).map(|n| path.with_file_name(format!("{stem} {n}{extension}"))));
    for candidate in names.take(10_000) {
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&candidate) {
            Ok(_) => return candidate,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            // Not writable at all: whoever writes it says why.
            Err(_) => return candidate,
        }
    }
    unique(path)
}

/// The project as saved in `dir`: files inside it as paths relative to it, so the
/// folder can be moved.
pub fn relative(project: &Project, dir: &Path) -> Project {
    let mut project = project.clone();
    for file in files_mut(&mut project) {
        if let Ok(rest) = Path::new(file.as_str()).strip_prefix(dir) {
            // With "/" whatever the system: the project opens on macOS and Windows alike.
            *file = rest.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/");
        }
    }
    project
}

/// The project as loaded from `dir`: relative paths made whole again, with this
/// system's separators (Windows understands "/", but macOS takes a backslash as
/// part of a name).
pub fn resolve(project: &mut Project, dir: &Path) {
    for file in files_mut(project) {
        if Path::new(file.as_str()).is_relative() && !looks_absolute(file) {
            let relative: PathBuf = file.split(['/', '\\']).filter(|p| !p.is_empty()).collect();
            *file = dir.join(relative).to_string_lossy().into_owned();
        }
    }
}

/// A path that is absolute on some system, if not on this one (a drive or network
/// path on macOS, "/Users/…" on Windows): it stays as it was saved, missing.
fn looks_absolute(file: &str) -> bool {
    let bytes = file.as_bytes();
    file.starts_with('/') || file.starts_with("\\\\") || (bytes.len() > 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && matches!(bytes[2], b'\\' | b'/'))
}

/// The audio files the project uses that aren't where it says (moved, deleted, or
/// on another computer). Their paths stay as they are, so nothing is lost.
pub fn missing_files(project: &Project) -> Vec<String> {
    let mut project = project.clone();
    let mut missing: Vec<String> = files_mut(&mut project).into_iter().filter(|f| !Path::new(f.as_str()).exists()).map(|f| f.clone()).collect();
    missing.sort();
    missing.dedup();
    missing
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Many writers wanting the same name at once each get one of their own.
    #[test]
    fn claimed_names_are_never_shared() {
        let dir = std::env::temp_dir().join(format!("pulse-claim-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let wanted = dir.join("demo (consolidado).wav");
        let threads: Vec<_> = (0..16).map(|_| {
            let wanted = wanted.clone();
            std::thread::spawn(move || claim(&wanted))
        }).collect();
        let mut names: Vec<PathBuf> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        names.sort();
        names.dedup();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(names.len(), 16);
        assert!(names.contains(&wanted));
    }
    use engine::model::{AudioClip, Clip, WarpMode};

    fn audio(path: &Path) -> Clip {
        Clip::Audio(AudioClip { aligned: true, clean: true, hard_start: false, seamless: false, hard_laps: false, fades: Default::default(),
            name: "a".into(),
            color: [0; 3],
            sample: path.to_string_lossy().into_owned(),
            length: 4.0,
            offset: 0.0,
            warp: WarpMode::Off,
            original_bpm: 120.0,
            warp_markers: Vec::new(),
            takes: Vec::new(),
            key: None,
            gain_db: 0.0,
            transpose: 0.0,
            envelopes: Vec::new(), muted: false,
        })
    }

    #[test]
    fn projects_go_in_a_folder_of_their_name() {
        assert_eq!(project_file(Path::new("/m/Proyectos/Canción.pulse")), Path::new("/m/Proyectos/Canción/Canción.pulse"));
        assert_eq!(project_file(Path::new("/m/Proyectos/Canción/Canción.pulse")), Path::new("/m/Proyectos/Canción/Canción.pulse"));
        assert!(in_own_folder(Path::new("/x/Tema/Tema.pulse")));
        assert!(!in_own_folder(Path::new("/x/Documents/Tema.pulse")));
    }

    #[test]
    fn saving_brings_every_file_into_the_project_folder() {
        let base = std::env::temp_dir().join(format!("pulse-library-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let outside = base.join("Descargas");
        std::fs::create_dir_all(&outside).unwrap();
        let (song, kick) = (outside.join("song.wav"), outside.join("kick.wav"));
        std::fs::write(&song, b"song").unwrap();
        std::fs::write(&kick, b"kick").unwrap();
        // A recording made before the project was saved. In a folder of its
        // own: the tests that record side by side leave their takes in
        // `Grabaciones`, and this one checks that its folder empties.
        let own = format!("biblioteca-{}", std::process::id());
        let recording = root().join(UNSAVED).join(&own).join(RECORDINGS).join("toma.wav");
        std::fs::create_dir_all(recording.parent().unwrap()).unwrap();
        std::fs::write(&recording, b"take").unwrap();

        let mut project = Project::empty();
        project.tracks[0].clips[0] = Some(audio(&song));
        project.tracks[0].clips[1] = Some(audio(&song));
        project.tracks[0].clips[2] = Some(audio(&recording));
        project.tracks[1].samples = vec![String::new(), kick.to_string_lossy().into_owned(), "/no/such.wav".into()];

        let dir = base.join("Proyectos").join("Tema");
        let report = collect(&mut project, &dir);
        assert_eq!(report, Collected { copied: 2, moved: 1, missing: 1 });
        let sample = |t: usize, s: usize| match &project.tracks[t].clips[s] {
            Some(Clip::Audio(a)) => a.sample.clone(),
            _ => panic!(),
        };
        let same = |file: String, path: PathBuf| assert_eq!(Path::new(&file), path);
        same(sample(0, 0), dir.join("Samples").join("Importados").join("song.wav"));
        assert_eq!(sample(0, 1), sample(0, 0), "one copy of a file used twice");
        same(sample(0, 2), dir.join("Samples").join(&own).join("Grabaciones").join(recording.file_name().unwrap()));
        assert!(!recording.exists(), "the unsaved take moved in");
        assert!(!recording.parent().unwrap().exists() && !root().join(UNSAVED).join(&own).exists(), "its folders, empty, went too");
        assert!(song.exists(), "imported files are copied, not moved");
        same(project.tracks[1].samples[1].clone(), dir.join("Samples").join("Importados").join("kick.wav"));
        assert_eq!(project.tracks[1].samples[2], "/no/such.wav", "missing files are left as they were");

        // Saved with paths relative to the folder; loaded back from wherever it is.
        let saved = relative(&project, &dir);
        let Some(Clip::Audio(a)) = &saved.tracks[0].clips[0] else { panic!() };
        assert_eq!(a.sample, "Samples/Importados/song.wav");
        assert_eq!(saved.tracks[1].samples[2], "/no/such.wav");
        let mut moved = saved.clone();
        resolve(&mut moved, Path::new("/Volumes/Otro/Tema"));
        let Some(Clip::Audio(a)) = &moved.tracks[0].clips[0] else { panic!() };
        assert_eq!(Path::new(&a.sample), Path::new("/Volumes/Otro/Tema").join("Samples").join("Importados").join("song.wav"));

        // Saved again: nothing to bring in (the missing one is still missing); a new
        // file with a taken name gets another.
        assert_eq!(collect(&mut project, &dir), Collected { missing: 1, ..Default::default() });
        let other = base.join("Otra").join("song.wav");
        std::fs::create_dir_all(other.parent().unwrap()).unwrap();
        std::fs::write(&other, b"other").unwrap();
        project.tracks[0].clips[3] = Some(audio(&other));
        collect(&mut project, &dir);
        let Some(Clip::Audio(a)) = &project.tracks[0].clips[3] else { panic!() };
        same(a.sample.clone(), dir.join("Samples").join("Importados").join("song 2.wav"));
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn projects_travel_between_macos_and_windows() {
        let dir = std::env::temp_dir().join(format!("pulse viaje ñ {}", std::process::id())).join("Mi Tema");
        let file = dir.join("Samples").join("Importados").join("Guitarra acústica.wav");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, b"riff").unwrap();
        let mut project = Project::empty();
        project.tracks[0].clips[0] = Some(audio(&file));
        // Saved here: "/" between folders, on every system.
        let saved = relative(&project, &dir);
        let Some(Clip::Audio(a)) = &saved.tracks[0].clips[0] else { panic!() };
        assert_eq!(a.sample, "Samples/Importados/Guitarra acústica.wav");
        // A project saved on Windows with backslashes, and one from the other
        // system's absolute paths.
        let mut from_windows = saved.clone();
        if let Some(Clip::Audio(a)) = &mut from_windows.tracks[0].clips[0] {
            a.sample = "Samples\\Importados\\Guitarra acústica.wav".into();
        }
        from_windows.tracks[1].samples = vec![r"C:\Users\ana\Music\kick.wav".into(), "/Users/ana/Music/snare.wav".into()];
        resolve(&mut from_windows, &dir);
        let Some(Clip::Audio(a)) = &from_windows.tracks[0].clips[0] else { panic!() };
        assert_eq!(Path::new(&a.sample), file, "the file in its folder is found");
        assert!(Path::new(&a.sample).exists());
        // The other system's paths are kept as they were, and reported missing.
        let missing = missing_files(&from_windows);
        let elsewhere = if cfg!(windows) { "/Users/ana/Music/snare.wav" } else { r"C:\Users\ana\Music\kick.wav" };
        assert!(missing.iter().any(|m| m == elsewhere), "{missing:?}");
        assert!(from_windows.tracks[1].samples.iter().any(|s| s == elsewhere));
        assert!(!missing.iter().any(|m| Path::new(m) == file));
        std::fs::remove_dir_all(dir.parent().unwrap()).ok();
    }
}
