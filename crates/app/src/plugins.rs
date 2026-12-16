//! VST3 plugins in the app: finding them on the computer, putting them on tracks
//! and chains, their parameter window and keeping their state in the project.

use crate::app::{Detail, PulseApp};
use crate::devices::Action;
use crate::i18n::{fill, tr};
use crate::project::PluginRef;
use crate::theme::{self, TEXT_DIM};
use eframe::egui;
use engine::model::{Device, Effect, InstrumentKind, Param, PluginId};
use engine::plugin::PluginInfo;
use engine::{ChainSlot, Command, Target};
use std::path::PathBuf;

/// What the app knows about the plugins on this computer.
#[derive(Default)]
pub struct Library {
    pub found: Vec<PluginInfo>,
    /// Bundles that failed to load in the last search, with why.
    pub failed: Vec<String>,
    /// Bundles that crashed or hung a search, and when they were last changed:
    /// left out of the next ones until they change (updated, reinstalled).
    pub crashed: Vec<Crashed>,
    pub searched: bool,
    /// Instance whose parameter window is open.
    pub window: Option<PluginId>,
    pub filter: String,
}

fn cache_path() -> PathBuf {
    paths::config_dir().join("plugins.json")
}

/// A bundle that brought a search down (see [`Library::crashed`]).
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Crashed {
    pub path: String,
    /// Its modification time, in seconds.
    pub modified: u64,
}

fn crashed_path() -> PathBuf {
    paths::config_dir().join("plugins-fallidos.json")
}

fn modified(bundle: &std::path::Path) -> u64 {
    std::fs::metadata(bundle).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs())
}

fn bundle_name(bundle: &std::path::Path) -> String {
    bundle.file_stem().map_or_else(|| bundle.display().to_string(), |s| s.to_string_lossy().into_owned())
}

/// How long a bundle may take to load in a search before it is taken for hung.
const SCAN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// What `pulse --scan-plugin` writes before its answer (a plugin may print
/// to the same output while it loads).
const SCAN_MARK: &str = "PULSE-SCAN ";

/// `pulse --scan-plugin <bundle>`: loads it here, in a process of its own, and
/// writes what it has (or why not) as one line of JSON. A plugin that crashes
/// or hangs takes this process down, not Pulse.
pub fn scan_command(bundle: &std::path::Path) {
    let answer = match engine::plugin::scan(bundle) {
        Ok(list) => serde_json::json!({ "found": list.into_iter().map(|p| Cached::of(&p)).collect::<Vec<_>>() }),
        Err(error) => serde_json::json!({ "error": error }),
    };
    println!("{SCAN_MARK}{answer}");
}

/// What a search learns of one bundle.
#[derive(Debug, PartialEq)]
pub enum Scanned {
    Found(Vec<PluginInfo>),
    /// It doesn't load, and says why.
    Failed(String),
    /// It crashed or hung the process that loaded it.
    Crashed(String),
}

/// Loads `bundle` in a process of its own (`exe --scan-plugin <bundle>`),
/// waiting `timeout` at most.
pub fn scan_apart(exe: &std::path::Path, bundle: &std::path::Path, timeout: std::time::Duration) -> Scanned {
    use std::io::Read;
    let name = bundle_name(bundle);
    let child = std::process::Command::new(exe).arg("--scan-plugin").arg(bundle).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null()).spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(e) => return Scanned::Failed(format!("«{name}»: no se pudo buscar en él ({e})")),
    };
    // Its output read meanwhile, so a chatty plugin can't fill the pipe and stall.
    let mut stdout = child.stdout.take().expect("piped");
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stdout.read_to_string(&mut text);
        text
    });
    let started = std::time::Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if started.elapsed() < timeout => std::thread::sleep(std::time::Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let Some(status) = status else {
        return Scanned::Crashed(format!("«{name}» se quedó colgado al cargarse: se deja fuera"));
    };
    let text = reader.join().unwrap_or_default();
    let answer = text.lines().rev().find_map(|l| l.strip_prefix(SCAN_MARK)).and_then(|l| serde_json::from_str::<serde_json::Value>(l).ok());
    match answer {
        Some(answer) if status.success() => match answer.get("found").and_then(|f| serde_json::from_value::<Vec<Cached>>(f.clone()).ok()) {
            Some(found) => Scanned::Found(found.into_iter().map(Cached::info).collect()),
            None => Scanned::Failed(answer.get("error").and_then(|e| e.as_str()).unwrap_or("no se pudo cargar").to_string()),
        },
        _ => Scanned::Crashed(format!("«{name}» cerró Pulse al cargarse: se deja fuera")),
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Cached {
    path: String,
    cid: String,
    name: String,
    vendor: String,
    category: String,
    instrument: bool,
}

impl Cached {
    fn of(p: &PluginInfo) -> Self {
        Cached { path: p.path.to_string_lossy().into_owned(), cid: p.cid.clone(), name: p.name.clone(), vendor: p.vendor.clone(), category: p.category.clone(), instrument: p.instrument }
    }

    fn info(self) -> PluginInfo {
        PluginInfo { path: PathBuf::from(self.path), cid: self.cid, name: self.name, vendor: self.vendor, category: self.category, instrument: self.instrument }
    }
}

impl Library {
    /// The list from the last search, if one was saved.
    pub fn load_cache() -> Library {
        let found: Vec<Cached> = crate::store::read_json(&cache_path());
        Library { searched: !found.is_empty(), found: found.into_iter().map(Cached::info).collect(), crashed: crate::store::read_json(&crashed_path()), ..Default::default() }
    }

    /// Looks through `folders` for plugins, each bundle loaded in a process of
    /// its own (`pulse --scan-plugin`): one that crashes or hangs only takes
    /// that one down, is said, and is left out of later searches until it
    /// changes. See [`Library::remember`].
    pub fn search(&mut self, folders: &[PathBuf]) {
        // (The tests' binary is no Pulse to run: they load in theirs.)
        let exe = if cfg!(test) { None } else { std::env::current_exe().ok() };
        self.search_with(folders, exe.as_deref(), SCAN_TIMEOUT);
    }

    /// [`Library::search`], loading with `exe` (none: in this process).
    pub fn search_with(&mut self, folders: &[PathBuf], exe: Option<&std::path::Path>, timeout: std::time::Duration) {
        // Searched for plugins: their plugins may load.
        trust(folders);
        self.found.clear();
        self.failed.clear();
        for folder in folders {
            for bundle in engine::plugin::bundles(folder) {
                let path = bundle.to_string_lossy().into_owned();
                let changed = modified(&bundle);
                if self.crashed.iter().any(|c| c.path == path && c.modified == changed) {
                    self.failed.push(format!("«{}» se deja fuera: cerró la búsqueda la última vez (si lo actualizas, se vuelve a probar)", bundle_name(&bundle)));
                    continue;
                }
                self.crashed.retain(|c| c.path != path);
                let scanned = match exe {
                    Some(exe) => scan_apart(exe, &bundle, timeout),
                    None => engine::plugin::scan(&bundle).map_or_else(Scanned::Failed, Scanned::Found),
                };
                match scanned {
                    Scanned::Found(list) => self.found.extend(list),
                    Scanned::Failed(error) => self.failed.push(error),
                    Scanned::Crashed(why) => {
                        self.failed.push(why);
                        self.crashed.push(Crashed { path, modified: changed });
                    }
                }
            }
        }
        self.found.sort_by_key(|p| (!p.instrument, p.name.to_lowercase()));
        self.searched = true;
    }

    /// Saves the list for the next time Pulse starts (only for the system's folders:
    /// a search anywhere else, as in tests, must not replace it).
    pub fn remember(&self) {
        let cached: Vec<Cached> = self.found.iter().map(Cached::of).collect();
        for result in [crate::store::write_json(&cache_path(), &cached), crate::store::write_json(&crashed_path(), &self.crashed)] {
            if let Err(e) = result {
                crate::logs::note(&e);
            }
        }
    }
}

// ----- State in the project, as base64 -------------------------------------------------

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn encode(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (chunk[0] as u32) << 16 | (*chunk.get(1).unwrap_or(&0) as u32) << 8 | *chunk.get(2).unwrap_or(&0) as u32;
        for k in 0..4 {
            if k <= chunk.len() {
                text.push(ALPHABET[(n >> (18 - 6 * k)) as usize & 63] as char);
            } else {
                text.push('=');
            }
        }
    }
    text
}

/// The folders a project may load plugins from: the system's, the ones in
/// Ajustes and the ones searched. A plugin is code that runs inside Pulse, so a
/// project (maybe someone else's) can't name one anywhere else.
static TRUSTED: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

/// Makes `folders` (with the system's) the ones plugins load from.
pub fn set_trusted(folders: &[PathBuf]) {
    if let Ok(mut trusted) = TRUSTED.lock() {
        trusted.clear();
    }
    trust(&engine::plugin::default_folders());
    trust(folders);
}

/// Adds `folders` to the ones plugins load from.
pub fn trust(folders: &[PathBuf]) {
    let Ok(mut trusted) = TRUSTED.lock() else { return };
    for folder in folders.iter().filter_map(|f| f.canonicalize().ok()) {
        if !trusted.contains(&folder) {
            trusted.push(folder);
        }
    }
}

/// Whether a project may load the plugin at `path`: it is in one of the
/// trusted folders, with links and `..` followed. One that isn't there at all
/// fails to load anyway, saying so.
pub fn trusted(path: &std::path::Path) -> bool {
    let Ok(path) = path.canonicalize() else { return true };
    let system = engine::plugin::default_folders().into_iter().filter_map(|f| f.canonicalize().ok());
    let trusted = TRUSTED.lock().map(|t| t.clone()).unwrap_or_default();
    trusted.into_iter().chain(system).any(|folder| path.starts_with(folder))
}

pub fn decode(text: &str) -> Option<Vec<u8>> {
    let mut bytes = Vec::with_capacity(text.len() / 4 * 3);
    let (mut bits, mut count) = (0u32, 0);
    for c in text.bytes().filter(|c| !c.is_ascii_whitespace()) {
        if c == b'=' {
            break;
        }
        bits = bits << 6 | ALPHABET.iter().position(|&a| a == c)? as u32;
        count += 6;
        if count >= 8 {
            count -= 8;
            bytes.push((bits >> count) as u8);
        }
    }
    Some(bytes)
}

// ----- Putting plugins on tracks and chains --------------------------------------------

impl PulseApp {
    /// Adds a plugin instance to the project and starts it.
    fn new_plugin(&mut self, info: &PluginInfo) -> Option<(PluginId, engine::plugin::PluginProcessor)> {
        let id = self.project.new_plugin_id();
        self.project.plugins.push(PluginRef {
            id,
            path: info.path.to_string_lossy().into_owned(),
            cid: info.cid.clone(),
            name: info.name.clone(),
            vendor: info.vendor.clone(),
            state: String::new(),
            sidechain: None,
        });
        let sample_rate = self.audio.sample_rate();
        let processor = crate::sync::load_plugin(&self.project, id, &mut self.samples, sample_rate);
        if processor.is_none() {
            self.project.plugins.retain(|p| p.id != id);
            self.status = self.samples.errors.pop();
            self.samples.errors.clear();
        }
        processor.map(|p| (id, p))
    }

    /// Makes plugin `info` the instrument of track `track`.
    pub fn set_plugin_instrument(&mut self, track: usize, info: &PluginInfo) {
        let Some((id, processor)) = self.new_plugin(info) else { return };
        self.capture_plugins();
        let previous = std::mem::replace(&mut self.project.tracks[track].instrument, InstrumentKind::Plugin(id));
        if let InstrumentKind::Plugin(old) = previous {
            self.samples.plugins.remove(&old);
        }
        self.audio.send(Command::set_plugin(track, id, processor));
        self.status = Some(fill(tr("{} en {}"), &[&info.name, &self.project.tracks[track].name]));
        self.detail = Detail::Devices;
    }

    /// Adds plugin effect `info` at the end of a chain.
    pub fn add_plugin_effect(&mut self, target: Target, info: &PluginInfo) {
        let Some((id, processor)) = self.new_plugin(info) else { return };
        let device = Device::new(Effect::Plugin(id));
        let index = self.devices(target).len();
        self.devices_mut(target).push(device);
        self.audio.send(Command::InsertDevice { target, index, slot: ChainSlot::plugin(&device, processor) });
        self.detail = Detail::Devices;
    }

    /// Copies every loaded plugin's current state into the project (before saving,
    /// rendering or rebuilding the engine's instruments).
    pub fn capture_plugins(&mut self) {
        for plugin in &mut self.project.plugins {
            if let Some(handle) = self.samples.plugins.get(&plugin.id) {
                plugin.state = encode(&handle.state());
            }
        }
    }

    /// While playing, shows automated plugin parameters moving in the plugins' own
    /// editors (the engine sends the values to the processors).
    pub fn show_plugin_automation(&self) {
        if !self.audio.is_playing() {
            return;
        }
        let position = self.audio.position();
        let targets = (0..self.project.tracks.len()).map(Target::Track).chain((0..self.project.returns.len()).map(Target::Return)).chain([Target::Master]);
        for target in targets {
            for lane in self.automation(target).iter().filter(|l| !l.points.is_empty()) {
                if self.overridden.contains(&(target, lane.param)) {
                    continue;
                }
                let (Some((id, param)), Some(value)) = (self.plugin_param(target, lane.param), lane.value_at(position)) else { continue };
                if let Some(handle) = self.samples.plugins.get(&id) {
                    handle.show(param, value as f64);
                }
            }
        }
    }

    /// Points plugin `id`'s sidechain input at the track whose id is `source`
    /// (None: it hears silence). One step to undo.
    pub fn set_plugin_sidechain(&mut self, id: PluginId, source: Option<u32>) {
        let Some(plugin) = self.project.plugins.iter_mut().find(|p| p.id == id) else { return };
        plugin.sidechain = source;
        self.audio.send(Command::SetPluginSidechain { id, source: source.unwrap_or(0) });
    }

    /// The plugin instance's name, for titles.
    pub fn plugin_name(&self, id: PluginId) -> String {
        self.project.plugin(id).map_or_else(|| "Plugin".into(), |p| p.name.clone())
    }
}

/// A window a plugin device asks to open.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PluginWindow {
    /// The plugin's own interface.
    Editor(PluginId),
    /// The list of all its parameters.
    Params(PluginId),
}

/// The body of a plugin's device: buttons for its editor and its parameter list, and
/// its first parameters as knobs. The knobs are the channel's parameters `as_param`
/// gives (instrument or device ones), so they show and override automation and can be
/// linked to MIDI controllers like any other.
pub fn device_body(app: &PulseApp, ui: &mut egui::Ui, target: Target, as_param: &dyn Fn(u32) -> Param, id: PluginId, knobs: usize, actions: &mut Vec<Action>) {
    let Some(handle) = app.samples.plugins.get(&id) else {
        ui.label(egui::RichText::new(tr("No se pudo cargar el plugin.\nComprueba que sigue instalado.")).color(TEXT_DIM).size(10.5));
        return;
    };
    ui.vertical(|ui| {
        if let Some(plugin) = app.project.plugin(id) {
            ui.label(egui::RichText::new(&plugin.vendor).color(TEXT_DIM).size(10.5));
        }
        let editor = if app.editors.is_open(id) { "Editor ✓" } else { "Editor" };
        if ui.button(editor).on_hover_text(tr("La ventana del propio plugin")).clicked() {
            actions.push(Action::OpenPlugin(PluginWindow::Editor(id)));
        }
        if ui.button(tr("Parámetros…")).on_hover_text(tr("Todos los parámetros del plugin, en una lista")).clicked() {
            actions.push(Action::OpenPlugin(PluginWindow::Params(id)));
        }
    });
    ui.spacing_mut().item_spacing.x = 4.0;
    // Automated parameters first, then the plugin's first ones.
    let automated: Vec<u32> = app.automation(target).iter().filter(|l| !l.points.is_empty()).filter_map(|l| app.plugin_param(target, l.param)).filter(|&(p, _)| p == id).map(|(_, param)| param).collect();
    let first = handle.params().iter().filter(|p| p.automatable).map(|p| p.id);
    let mut shown: Vec<u32> = Vec::new();
    for param in automated.into_iter().chain(first) {
        if shown.len() == knobs {
            break;
        }
        if !shown.contains(&param) {
            shown.push(param);
        }
    }
    for param_id in shown {
        let Some(param) = handle.param(param_id) else { continue };
        let channel_param = as_param(param_id);
        let mut value = app.display_value(target, channel_param);
        let label = short(&param.name, 8);
        let knob = crate::widgets::Knob::new(&mut value, 0.0..=1.0, param.default as f32, &label).diameter(30.0).format(|x| short_value(&handle.display(param_id, x as f64)));
        let response = knob.show(ui).on_hover_text(&param.name);
        crate::widgets::automation_dot(ui.painter(), response.rect.right_top() + egui::vec2(-4.0, 6.0), app.automation_state(target, channel_param));
        if response.changed() {
            actions.push(Action::Param(channel_param, value));
        }
    }
}

/// `text` in at most `max` characters, with "…" when cut (plugin names are long;
/// the knob's tooltip has the whole of it).
fn short(text: &str, max: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= max {
        text.to_string()
    } else {
        format!("{}…", text.chars().take(max - 1).collect::<String>().trim_end())
    }
}

/// A plugin's value text made to fit under a knob: numbers with many decimals
/// keep two ("0.000000" → "0.00"), and long texts are cut.
fn short_value(text: &str) -> String {
    let text = text.trim();
    let number_end = text.find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-' || c == '+')).unwrap_or(text.len());
    let (number, rest) = text.split_at(number_end);
    let text = match (number.parse::<f64>(), number.split_once('.')) {
        (Ok(value), Some((_, decimals))) if decimals.len() > 2 => format!("{value:.2}{rest}"),
        _ => text.to_string(),
    };
    // Units after a space stay ("250.00 ms"); a note in brackets goes ("0.00 % (Stereo)").
    let text = match text.find(" (") {
        Some(i) => text[..i].to_string(),
        None => text,
    };
    short(&text, 10)
}

/// The window with every parameter of the plugin it was opened for.
pub fn window(app: &mut PulseApp, ctx: &egui::Context) {
    let Some(id) = app.plugin_library.window else { return };
    if !app.samples.plugins.contains_key(&id) {
        app.plugin_library.window = None;
        return;
    }
    let mut open = true;
    let title = fill(tr("{} · parámetros"), &[&app.plugin_name(id)]);
    let mut filter = app.plugin_library.filter.clone();
    egui::Window::new(title).id(egui::Id::new(("plugin_window", id.0))).open(&mut open).default_size([420.0, 520.0]).show(ctx, |ui| {
        ui.horizontal(|ui| {
            ui.label(tr("Buscar"));
            ui.text_edit_singleline(&mut filter);
        });
        ui.separator();
        let handle = &app.samples.plugins[&id];
        let wanted = filter.to_lowercase();
        let params: Vec<_> = handle.params().into_iter().filter(|p| wanted.is_empty() || p.name.to_lowercase().contains(&wanted)).collect();
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            egui::Grid::new(("plugin_params", id.0)).num_columns(3).striped(true).show(ui, |ui| {
                for param in &params {
                    ui.label(&param.name);
                    let mut value = handle.value(param.id);
                    let slider = egui::Slider::new(&mut value, 0.0..=1.0).show_value(false);
                    let slider = if param.steps > 0 { slider.step_by(1.0 / param.steps as f64) } else { slider };
                    if ui.add(slider).changed() {
                        handle.set(param.id, value);
                        app.touched(crate::midi_map::Control::Plugin { id, param: param.id });
                    }
                    ui.label(egui::RichText::new(handle.display(param.id, value)).color(theme::TEXT));
                    ui.end_row();
                }
            });
            if params.is_empty() {
                ui.label(egui::RichText::new(tr("Ningún parámetro")).color(TEXT_DIM));
            }
        });
    });
    app.plugin_library.filter = filter;
    if !open {
        app.plugin_library.window = None;
    }
}

/// The browser section: the plugins found, and a button to look for them.
pub fn browser(app: &mut PulseApp, ui: &mut egui::Ui, item: impl Fn(&mut egui::Ui, &str, &str, &str, &str) -> bool) {
    let target = app.selected_target;
    let track = match target {
        Target::Track(t) if !app.project.tracks[t].is_audio() => Some(t),
        _ => None,
    };
    let folders = app.plugin_folders();
    let hint = fill(tr("Busca plugins VST3 en {}"), &[&folders.iter().map(|f| f.display().to_string()).collect::<Vec<_>>().join(", ")]);
    let search = if app.plugin_library.searched { tr("Volver a buscar plugins") } else { tr("Buscar plugins VST3") };
    if item(ui, "plugins:buscar", "⟳", search, &hint) {
        app.plugin_library.search(&folders);
        app.plugin_library.remember();
        let (found, failed) = (app.plugin_library.found.len(), app.plugin_library.failed.len());
        app.status = Some(match (found, failed) {
            (0, 0) => tr("No hay plugins VST3 instalados").to_string(),
            (1, 0) => tr("1 plugin encontrado").to_string(),
            (n, 0) => fill(tr("{} plugins encontrados"), &[&n]),
            (n, f) => fill(tr("{} plugins encontrados; {} no se pudieron cargar"), &[&n, &f]),
        });
    }
    let found = app.plugin_library.found.clone();
    for info in &found {
        let mut label = if info.vendor.is_empty() { info.name.clone() } else { format!("{} · {}", info.name, info.vendor) };
        if engine::plugin::is_clap(&info.path) {
            label.push_str(" (CLAP)");
        }
        if info.instrument {
            let hint = if track.is_some() { tr("Clic: será el instrumento de la pista seleccionada") } else { tr("Selecciona una pista MIDI") };
            if item(ui, &format!("plugin:{}", info.cid), "♫", &label, hint) {
                if let Some(t) = track {
                    app.set_plugin_instrument(t, info);
                }
            }
        } else if item(ui, &format!("plugin:{}", info.cid), "≈", &label, tr("Clic: añade el efecto al final de la cadena seleccionada")) {
            app.add_plugin_effect(target, info);
        }
    }
    if app.plugin_library.searched && found.is_empty() {
        ui.label(egui::RichText::new(tr("No hay plugins VST3 instalados")).color(TEXT_DIM).size(10.5));
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The test plugin from crates/testplug, built and bundled.
    /// A stand-in for `pulse --scan-plugin`: a shell script doing `body`.
    #[cfg(unix)]
    fn scanner(dir: &std::path::Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// A bundle that crashes or hangs the process loading it is said, and only
    /// that one; the answer of one that loads comes through whatever the
    /// plugin printed before it.
    #[cfg(unix)]
    #[test]
    fn a_plugin_that_crashes_or_hangs_only_takes_its_own_process() {
        let dir = std::env::temp_dir().join(format!("pulse-scan-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bundle = dir.join("Roto.vst3");
        // Only the one that hangs gets the short time out; the others a long
        // one, as a busy machine may be slow to start even a shell.
        let (quick, patient) = (std::time::Duration::from_millis(500), std::time::Duration::from_secs(60));
        let crash = scanner(&dir, "crash", "kill -SEGV $$");
        assert!(matches!(scan_apart(&crash, &bundle, patient), Scanned::Crashed(w) if w.contains("«Roto» cerró Pulse")));
        let hang = scanner(&dir, "hang", "exec sleep 30");
        let started = std::time::Instant::now();
        assert!(matches!(scan_apart(&hang, &bundle, quick), Scanned::Crashed(w) if w.contains("colgado")));
        assert!(started.elapsed() < std::time::Duration::from_secs(15), "it waits only so long, not the 30 s it hangs");
        let found = r#"{"found":[{"path":"/x/Roto.vst3","cid":"AB","name":"Roto","vendor":"Pulse","category":"Fx","instrument":false}]}"#;
        let fine = scanner(&dir, "fine", &format!("echo 'el plugin habla'; echo '{SCAN_MARK}{found}'"));
        assert!(matches!(scan_apart(&fine, &bundle, patient), Scanned::Found(list) if list.len() == 1 && list[0].name == "Roto"));
        let refused = scanner(&dir, "refused", &format!("echo '{SCAN_MARK}{{\"error\":\"no es un VST3\"}}'"));
        assert_eq!(scan_apart(&refused, &bundle, patient), Scanned::Failed("no es un VST3".into()));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// One that brought a search down is left out of the next ones, until it changes.
    #[cfg(unix)]
    #[test]
    fn a_plugin_that_crashed_a_search_waits_until_it_changes() {
        let dir = std::env::temp_dir().join(format!("pulse-scan-skip-{}", std::process::id()));
        let plugins = dir.join("plugins");
        std::fs::create_dir_all(plugins.join("Roto.vst3")).unwrap();
        let crash = scanner(&dir, "crash", "kill -SEGV $$");
        // Long enough for a busy machine: a crash ends the scan at once anyway.
        let patient = std::time::Duration::from_secs(60);
        let mut library = Library::default();
        library.search_with(std::slice::from_ref(&plugins), Some(&crash), patient);
        assert_eq!(library.crashed.len(), 1);
        assert!(library.failed[0].contains("cerró Pulse"), "{:?}", library.failed);
        // Next time it isn't loaded at all (a scanner that would hang never runs).
        let hang = scanner(&dir, "hang", "exec sleep 30");
        let started = std::time::Instant::now();
        library.search_with(std::slice::from_ref(&plugins), Some(&hang), std::time::Duration::from_secs(20));
        assert!(started.elapsed() < std::time::Duration::from_secs(15), "the scanner that hangs 30 s never ran");
        assert!(library.failed[0].contains("se deja fuera: cerró la búsqueda la última vez"), "{:?}", library.failed);
        // Updated, it is tried again.
        library.crashed[0].modified += 1;
        library.search_with(std::slice::from_ref(&plugins), Some(&crash), patient);
        assert!(library.failed[0].contains("cerró Pulse"), "{:?}", library.failed);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Puts a plugin's library in `bundle`, where this system looks for it.
    pub(crate) fn put(library: &std::path::Path, bundle: &std::path::Path) {
        let binary = engine::plugin::binary(bundle);
        std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
        std::fs::copy(library, &binary).unwrap();
    }

    pub(crate) fn test_bundle() -> PathBuf {
        static BUNDLE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        BUNDLE
            .get_or_init(|| {
                let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
                let target = root.join("target/testplug");
                let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
                let status = std::process::Command::new(cargo).args(["build", "--release", "-p", "pulse-testplug", "--target-dir"]).arg(&target).current_dir(&root).status().expect("cargo build");
                assert!(status.success());
                let library = target.join("release").join(if cfg!(target_os = "macos") { "libpulse_testplug.dylib" } else if cfg!(target_os = "windows") { "pulse_testplug.dll" } else { "libpulse_testplug.so" });
                // A folder of its own, as a plugins folder would be.
                let bundle = target.join("app-plugins/PulseTest.vst3");
                put(&library, &bundle);
                bundle
            })
            .clone()
    }

    /// Renders `project` offline from its start, as an export would (fresh
    /// plugin instances from the saved state): the left channel.
    fn render_project(project: &crate::project::Project, frames: usize) -> Vec<f32> {
        let mut renderer = engine::OfflineRenderer::new(48_000.0);
        for command in crate::sync::project_commands(project, &mut crate::sync::SampleCache::default(), 48_000.0, &Default::default()) {
            renderer.send(command);
        }
        renderer.send(Command::SetOutputLimit(false));
        renderer.send(Command::Play);
        let (mut l, mut r) = (Vec::new(), Vec::new());
        renderer.render(frames, &mut l, &mut r);
        l
    }

    /// Two tracks: one playing an A (the test synth, a plugin) and one, quiet
    /// on its own, with the test gain on it at 0× (it adds what its
    /// sidechain hears).
    fn sidechained() -> (PulseApp, PluginId) {
        let mut app = app();
        let (synth, gain) = (app.plugin_library.found[0].clone(), app.plugin_library.found[1].clone());
        app.project.tracks.truncate(2);
        for track in &mut app.project.tracks {
            track.clips = Default::default();
            track.arrangement.clear();
            track.devices.clear();
        }
        app.sync_all();
        app.set_plugin_instrument(0, &synth);
        let mut clip = engine::model::MidiClip::new("A", 4.0, [0, 0, 0]);
        clip.notes.push(engine::model::Note { start: 0.0, length: 4.0, pitch: 69, velocity: 1.0, chance: 1.0 });
        app.project.tracks[0].arrangement = vec![engine::model::ArrangementClip { start: 0.0, length: 4.0, clip: engine::model::Clip::Midi(clip) }];
        app.project.tracks[0].mixer.active = false;
        app.project.tracks[1].instrument = InstrumentKind::Synth(Default::default());
        app.add_plugin_effect(Target::Track(1), &gain);
        let Effect::Plugin(id) = app.project.tracks[1].devices[0].effect else { panic!() };
        app.samples.plugins[&id].set(0, 0.0);
        app.capture_plugins();
        (app, id)
    }

    /// A plugin with a sidechain input (a compressor, Trackspacer) hears the
    /// track chosen for it, as Pulse's own effects do: offline as live, saved
    /// with the project (a format an older Pulse refuses), undone with ⌘Z.
    #[test]
    fn a_plugins_sidechain_listens_to_the_track_chosen() {
        let (mut app, id) = sidechained();
        assert!(app.samples.plugins[&id].io.sidechain, "the test gain has a sidechain input");
        assert!(rms(&render_project(&app.project, 24_000)[2400..]) < 1e-6, "nothing heard: the source is muted, the gain at 0×");
        app.commit_history();
        let source = app.project.tracks[0].id;
        app.set_plugin_sidechain(id, Some(source));
        app.commit_history();
        assert_eq!(app.project.plugin(id).unwrap().sidechain, Some(source));
        // (At the track's fader, the source's level: the test synth's A at 50 %.)
        let heard = rms(&render_project(&app.project, 24_000)[2400..]);
        assert!(heard > 0.15, "the source, by the sidechain: {heard}");
        // Saved and opened again.
        let file = std::env::temp_dir().join(format!("pulse-plugin-sidechain-{}.pulse", std::process::id()));
        app.save_to_path(&file);
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains(&format!("\"format\": {}", crate::project::FORMAT)), "a format older Pulses refuse");
        let loaded = crate::project::Project::load(&file).unwrap();
        let _ = std::fs::remove_file(&file);
        assert_eq!(loaded.plugin(id).unwrap().sidechain, Some(source));
        assert!((rms(&render_project(&loaded, 24_000)[2400..]) - heard).abs() < 1e-3);
        // Live: the engine hears it too (a detached engine, run by hand).
        let (audio, mut engine) = crate::app::Audio::detached();
        app.audio = audio;
        app.sync_all();
        app.audio.send(Command::Play);
        let mut out = vec![0f32; 512 * 2];
        let state = app.audio.state().unwrap();
        for _ in 0..20 {
            engine.process(&mut out, 2);
            app.audio.collect_garbage();
        }
        state.tracks[1].peak.take();
        for _ in 0..10 {
            engine.process(&mut out, 2);
        }
        assert!(state.tracks[1].peak.take() > 0.1, "live, the track hears it");
        // Undone: none, and silence again.
        app.undo();
        assert_eq!(app.project.plugin(id).unwrap().sidechain, None);
        for _ in 0..4 {
            engine.process(&mut out, 2);
            app.audio.collect_garbage();
        }
        state.tracks[1].peak.take();
        for _ in 0..10 {
            engine.process(&mut out, 2);
        }
        assert_eq!(state.tracks[1].peak.take(), 0.0, "undone live too");
        // The device shows the choice (and draws).
        app.selected_target = Target::Track(1);
        let ctx = egui::Context::default();
        let input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1400.0, 900.0))), ..Default::default() };
        let _ = ctx.run_ui(input, |ui| crate::devices::show(&mut app, ui));
        // A loop: track 0 listening to track 1 through a plugin, and track 1 to track 0.
        app.set_plugin_sidechain(id, Some(source));
        assert!(crate::sidechain::closes_loop_with(&app.project.tracks, &app.project.plugins, 0, app.project.tracks[1].id));
        assert!(!crate::sidechain::closes_loop(&app.project.tracks, 0, app.project.tracks[1].id), "without the plugins' sidechains, no loop");
    }

    /// A duplicated track's plugin is an instance of its own that hears what
    /// the original's heard.
    #[test]
    fn a_duplicated_plugin_keeps_its_sidechain() {
        let (mut app, id) = sidechained();
        let source = app.project.tracks[0].id;
        app.set_plugin_sidechain(id, Some(source));
        app.duplicate_track(1);
        assert_eq!(app.project.tracks.len(), 3, "{:?}", app.status);
        let Effect::Plugin(copy) = app.project.tracks[2].devices[0].effect else { panic!() };
        assert_ne!(copy, id);
        assert_eq!(app.project.plugin(copy).unwrap().sidechain, Some(source));
        assert_eq!(app.project.plugin(id).unwrap().sidechain, Some(source));
    }

    /// A drum plugin's outputs: «Sacar a su pista» puts one on a track of its
    /// own (named after it), which plays what the plugin sends there; saved
    /// and undone as a drum sound is.
    #[test]
    fn a_plugin_output_goes_out_on_its_own_track() {
        let mut app = app();
        let synth = app.plugin_library.found[0].clone();
        app.project.tracks.truncate(1);
        app.project.tracks[0].clips = Default::default();
        app.project.tracks[0].devices.clear();
        app.project.tracks[0].name = "Batería".into();
        app.sync_all();
        app.set_plugin_instrument(0, &synth);
        assert_eq!(app.plugin_outputs(0).map(|o| o.to_vec()), Some(vec!["Output".to_string(), "Aux 1".into(), "Aux 2".into()]));
        // E2 plays on Aux 1.
        let mut clip = engine::model::MidiClip::new("E", 4.0, [0, 0, 0]);
        clip.notes.push(engine::model::Note { start: 0.0, length: 4.0, pitch: 40, velocity: 1.0, chance: 1.0 });
        app.project.tracks[0].arrangement = vec![engine::model::ArrangementClip { start: 0.0, length: 4.0, clip: engine::model::Clip::Midi(clip) }];
        app.capture_plugins();
        assert!(rms(&render_project(&app.project, 24_000)) < 1e-6, "an output no track takes isn't heard");
        app.commit_history();
        app.sound_apart(0, 1);
        app.commit_history();
        assert_eq!(app.project.tracks.len(), 2, "{:?}", app.status);
        let taker = &app.project.tracks[1];
        assert_eq!(taker.name, "Batería Aux 1");
        assert_eq!((taker.audio_from, taker.sounds_from), (Some(app.project.tracks[0].id), 1 << 1));
        assert!(app.follows_hint(1).unwrap().contains("«Aux 1»"), "{:?}", app.follows_hint(1));
        assert!(app.status.as_deref().unwrap().contains("«Aux 1»"), "{:?}", app.status);
        let heard = rms(&render_project(&app.project, 24_000)[2400..]);
        assert!(heard > 0.15, "{heard}");
        // Once only; the main output isn't offered.
        app.sound_apart(0, 1);
        app.sound_apart(0, 0);
        assert_eq!(app.project.tracks.len(), 2);
        let json = app.project.to_json().unwrap();
        assert!(json.contains(&format!("\"format\": {}", crate::project::FORMAT)));
        app.undo();
        assert_eq!(app.project.tracks.len(), 1);
        // The menu offers the outputs after the main one (and draws).
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| crate::session::sound_items(&app, ui, |_| {}, 0));
    }

    #[test]
    fn plugin_names_and_values_fit_under_a_knob() {
        assert_eq!(short("Delay Time", 8), "Delay T…");
        assert_eq!(short("Gain", 8), "Gain");
        assert_eq!(short("Feedback/EQ", 8), "Feedbac…");
        assert_eq!(short_value("0.000000"), "0.00");
        assert_eq!(short_value("-2.0312 dB"), "-2.03 dB");
        assert_eq!(short_value("250.00 ms"), "250.00 ms");
        assert_eq!(short_value("0.00 % (Stereo)"), "0.00 %");
        assert_eq!(short_value("C4"), "C4");
        assert_eq!(short_value("Single"), "Single");
        assert_eq!(short_value("A very long value text"), "A very lo…");
    }

    #[test]
    fn base64_round_trips() {
        for bytes in [&b""[..], b"a", b"ab", b"abc", b"abcd", &[0, 255, 128, 7, 9]] {
            assert_eq!(decode(&encode(bytes)).unwrap(), bytes);
        }
        assert_eq!(encode(b"Pulse"), "UHVsc2U=");
        assert!(decode("no válido").is_none());
    }

    fn copy_dir(from: &std::path::Path, to: &std::path::Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                copy_dir(&path, &to.join(entry.file_name()));
            } else {
                std::fs::copy(&path, to.join(entry.file_name())).unwrap();
            }
        }
    }

    /// A project names its plugins by path: one outside the plugin folders (a
    /// project from someone else, say) is not loaded until its folder is added.
    #[test]
    fn projects_load_plugins_only_from_trusted_folders() {
        let app = app();
        let info = app.plugin_library.found[0].clone();
        let folders = test_bundle().parent().unwrap().parent().unwrap().to_path_buf();
        let elsewhere = folders.join(format!("untrusted-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&elsewhere);
        copy_dir(&test_bundle(), &elsewhere.join("PulseTest.vst3"));
        let load = |path: PathBuf| {
            let mut project = crate::project::Project::demo();
            let id = PluginId(77);
            project.plugins.push(PluginRef { id, path: path.to_string_lossy().into_owned(), cid: info.cid.clone(), name: "Raro".into(), vendor: String::new(), state: String::new(), sidechain: None });
            let mut samples = crate::sync::SampleCache::default();
            let loaded = crate::sync::load_plugin(&project, id, &mut samples, 48_000.0).is_some();
            (loaded, samples.errors)
        };

        let (loaded, errors) = load(elsewhere.join("PulseTest.vst3"));
        assert!(!loaded);
        assert!(errors[0].contains("«Raro» no se carga") && errors[0].contains("Ajustes → Plugins"), "{errors:?}");
        // Nor by going up from a trusted folder.
        let sneaky = test_bundle().parent().unwrap().join("..").join(elsewhere.file_name().unwrap()).join("PulseTest.vst3");
        assert!(!load(sneaky).0);
        // The ones in the plugin folders load, as before.
        assert!(load(test_bundle()).0);
        // A missing one fails as missing.
        let (loaded, errors) = load(elsewhere.join("Falta.vst3"));
        assert!(!loaded && !errors[0].contains("Ajustes"));

        // Added as a plugin folder (in Ajustes, or searched): it loads.
        trust(&[elsewhere.clone()]);
        assert!(load(elsewhere.join("PulseTest.vst3")).0);
        let _ = std::fs::remove_dir_all(&elsewhere);
    }

    fn app() -> PulseApp {
        let mut app = PulseApp::headless(crate::project::Project::demo());
        app.plugin_library.search(&[test_bundle().parent().unwrap().to_path_buf()]);
        app
    }

    fn rms(x: &[f32]) -> f32 {
        (x.iter().map(|s| s * s).sum::<f32>() / x.len().max(1) as f32).sqrt()
    }

    /// Renders track 3's first clip offline, as an export would (fresh plugin instances
    /// from the saved state).
    fn render(app: &mut PulseApp) -> Vec<f32> {
        app.capture_plugins();
        let mut project = app.project.clone();
        let mut clip = engine::model::MidiClip::new("A", 4.0, [0, 0, 0]);
        clip.notes.push(engine::model::Note { start: 0.0, length: 4.0, pitch: 69, velocity: 1.0, chance: 1.0 });
        project.tracks[3].clips[0] = Some(engine::model::Clip::Midi(clip));
        let mut renderer = engine::OfflineRenderer::new(48_000.0);
        let mut samples = crate::sync::SampleCache::default();
        for command in crate::sync::project_commands(&project, &mut samples, 48_000.0, &Default::default()) {
            renderer.send(command);
        }
        renderer.send(Command::LaunchClip { track: 3, slot: 0 });
        let (mut l, mut r) = (Vec::new(), Vec::new());
        renderer.render(96_000, &mut l, &mut r);
        l
    }

    #[test]
    fn a_plugin_instrument_plays_the_track_and_keeps_its_settings() {
        let mut app = app();
        let names: Vec<&str> = app.plugin_library.found.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["Pulse Test Synth", "Pulse Test Gain"], "instruments first");
        // The lead track (3) plays notes in scene 1; only it is heard.
        for (t, track) in app.project.tracks.iter_mut().enumerate() {
            track.mixer.gain = if t == 3 { 1.0 } else { 0.0 };
        }
        let synth = app.plugin_library.found[0].clone();
        app.set_plugin_instrument(3, &synth);
        let InstrumentKind::Plugin(id) = app.project.tracks[3].instrument else { panic!("the track has the plugin") };
        let loud = rms(&render(&mut app));
        assert!(loud > 0.01, "the plugin plays the clip: {loud}");

        // Turn its level down, save, load: the plugin comes back with it.
        let handle = &app.samples.plugins[&id];
        let level = handle.params().iter().find(|p| p.name == "Level").unwrap().id;
        handle.set(level, 0.125);
        let quiet = rms(&render(&mut app));
        assert!((quiet / loud - 0.25).abs() < 0.02, "{quiet} / {loud}");
        let file = std::env::temp_dir().join(format!("pulse-plugin-test-{}.pulse", std::process::id()));
        app.save_to_path(&file);
        let loaded = crate::project::Project::load(&file).unwrap();
        let _ = std::fs::remove_file(&file);
        let mut reopened = PulseApp::headless(loaded);
        assert!((rms(&render(&mut reopened)) / loud - 0.25).abs() < 0.02, "the saved state");
        reopened.sync_all();
        assert_eq!(reopened.samples.plugins[&id].value(level), 0.125, "the live instance too");
    }

    /// A knob linked to a plugin's parameter, turned while recording: automation.
    #[test]
    fn a_linked_plugin_knob_turned_while_recording_becomes_automation() {
        let mut app = app();
        let synth = app.plugin_library.found[0].clone();
        app.set_plugin_instrument(3, &synth);
        let InstrumentKind::Plugin(id) = app.project.tracks[3].instrument else { panic!("a plugin instrument") };
        let level = app.samples.plugins.get(&id).unwrap().params()[0].id;
        app.project.midi_map.push(crate::midi_map::Mapping::new(71, crate::midi_map::Control::Plugin { id, param: level }));
        app.start_automation_take();
        app.record_automation(1.0);
        for (beat, value) in [(2.0, 100), (3.0, 20)] {
            app.apply_cc(71, value);
            app.record_automation(beat);
        }
        assert_eq!(app.finish_automation_take(), 1);
        let param = engine::model::Param::Instrument(level as usize);
        let lane = app.automation(Target::Track(3)).iter().find(|l| l.param == param).expect("a lane for the plugin's parameter");
        let values: Vec<(f64, f32)> = lane.points.iter().map(|p| (p.beat, (p.value * 127.0).round())).collect();
        assert_eq!(values.last(), Some(&(3.0, 20.0)), "{values:?}");
        assert!(values.contains(&(2.0, 100.0)), "{values:?}");
    }

    #[test]
    fn a_plugin_effect_works_in_a_chain_and_survives_undo() {
        let mut app = app();
        for (t, track) in app.project.tracks.iter_mut().enumerate() {
            track.mixer.gain = if t == 3 { 1.0 } else { 0.0 };
        }
        let plain = rms(&render(&mut app));
        let gain = app.plugin_library.found[1].clone();
        app.add_plugin_effect(Target::Track(3), &gain);
        let Effect::Plugin(id) = app.project.tracks[3].devices.last().unwrap().effect else { panic!() };
        app.samples.plugins[&id].set(0, 0.25);
        let halved = rms(&render(&mut app));
        assert!((halved / plain - 0.5).abs() < 0.02, "{halved} / {plain}");
        // An undo rebuilds the engine; the plugin keeps its setting.
        app.commit_history();
        app.project.tempo = 100.0;
        app.commit_history();
        app.undo();
        assert_eq!(app.samples.plugins[&id].value(0), 0.25);
        assert_eq!(app.project.tracks[3].devices.last().unwrap().effect, Effect::Plugin(id));
    }

    /// A plugin set up in its editor, removed and brought back with ⌘Z (its
    /// device, its track, or the instrument put in its place): it comes back
    /// as it was left, not as it was when it was last saved.
    #[test]
    fn a_removed_plugin_comes_back_with_its_settings() {
        let removals: [(&str, fn(&mut PulseApp)); 3] = [
            ("device", |app| app.remove_device(Target::Track(3), app.project.tracks[3].devices.len() - 1)),
            ("track", |app| app.delete_track(3)),
            ("redo", |app| {
                app.remove_device(Target::Track(3), app.project.tracks[3].devices.len() - 1);
                app.commit_history();
                app.undo();
                app.undo();
                app.redo();
                app.redo();
            }),
        ];
        for (name, remove) in removals {
            let mut app = app();
            let gain = app.plugin_library.found[1].clone();
            app.commit_history();
            app.add_plugin_effect(Target::Track(3), &gain);
            let Effect::Plugin(id) = app.project.tracks[3].devices.last().unwrap().effect else { panic!() };
            app.commit_history();
            app.samples.plugins[&id].set(0, 0.25);
            app.commit_history();
            remove(&mut app);
            app.commit_history();
            app.undo();
            assert_eq!(app.project.tracks[3].devices.last().unwrap().effect, Effect::Plugin(id), "{name}");
            assert_eq!(app.samples.plugins[&id].value(0), 0.25, "{name}");
        }
    }

    /// A plugin effect goes into a saved chain with its state, and comes back
    /// from it as a new instance with that state; ⌘Z takes it away.
    #[test]
    fn a_chain_keeps_its_plugins_state() {
        let mut app = app();
        let gain = app.plugin_library.found[1].clone();
        app.add_plugin_effect(Target::Track(3), &gain);
        let Effect::Plugin(id) = app.project.tracks[3].devices.last().unwrap().effect else { panic!() };
        app.samples.plugins[&id].set(0, 0.25);
        let (chain, left_out) = app.chain_of(Target::Track(3), "Con plugin", false);
        assert!(left_out.is_empty(), "{left_out:?}");
        let text = serde_json::to_string(&chain).unwrap();
        let chain: crate::chains::Chain = serde_json::from_str(&text).unwrap();
        app.commit_history();
        app.load_chain(Target::Track(1), &chain, true);
        let Some(&Device { effect: Effect::Plugin(copy), .. }) = app.project.tracks[1].devices.last() else { panic!("{:?}", app.status) };
        assert_ne!(copy, id, "an instance of its own");
        assert_eq!(app.samples.plugins[&copy].value(0), 0.25);
        app.commit_history();
        app.undo();
        assert!(app.project.tracks[1].devices.iter().all(|d| d.effect != Effect::Plugin(copy)));
        assert!(app.project.plugin(copy).is_none());
    }

    /// The first instrument installed on this computer, through the whole app: found,
    /// put on a track, changed, saved, opened again and rendered.
    #[test]
    #[ignore = "diagnostic: uses the plugins installed on this computer"]
    fn an_installed_instrument_in_a_project() {
        let mut app = PulseApp::headless(crate::project::Project::demo());
        app.plugin_library.search(&engine::plugin::default_folders());
        let Some(info) = app.plugin_library.found.iter().find(|p| p.instrument).cloned() else {
            println!("no hay instrumentos instalados");
            return;
        };
        for (t, track) in app.project.tracks.iter_mut().enumerate() {
            track.mixer.gain = if t == 3 { 1.0 } else { 0.0 };
        }
        app.set_plugin_instrument(3, &info);
        let InstrumentKind::Plugin(id) = app.project.tracks[3].instrument else { panic!("{:?}", app.status) };
        let before = rms(&render(&mut app));
        // Half the volume, if it has a parameter called that.
        let handle = &app.samples.plugins[&id];
        let volume = handle.params().iter().find(|p| p.name.to_lowercase().contains("volume")).cloned();
        if let Some(v) = &volume {
            println!("{}: {} = {} → {}", info.name, v.name, handle.display(v.id, handle.value(v.id)), handle.display(v.id, handle.value(v.id) * 0.5));
            handle.set(v.id, handle.value(v.id) * 0.5);
        }
        let file = std::env::temp_dir().join(format!("pulse-installed-{}.pulse", std::process::id()));
        app.save_to_path(&file);
        let mut reopened = PulseApp::headless(crate::project::Project::load(&file).unwrap());
        let _ = std::fs::remove_file(&file);
        let after = rms(&render(&mut reopened));
        println!("{}: nivel {before:.4} → {after:.4} tras guardar y abrir", info.name);
        assert!(before > 0.001 && after > 0.0);
        if volume.is_some() {
            assert!(after < before * 0.9, "the saved volume came back");
        }
    }

    #[test]
    fn plugin_parameters_are_automated_like_any_other() {
        use engine::model::{AutomationLane, AutomationPoint};
        let mut app = app();
        for (t, track) in app.project.tracks.iter_mut().enumerate() {
            track.mixer.gain = if t == 3 { 1.0 } else { 0.0 };
        }
        let (synth, gain) = (app.plugin_library.found[0].clone(), app.plugin_library.found[1].clone());
        app.set_plugin_instrument(3, &synth);
        app.add_plugin_effect(Target::Track(3), &gain);
        let target = Target::Track(3);
        let device = app.project.tracks[3].devices.len() - 1;

        // Both plugins' parameters can be automated, by name.
        let params = app.automatable(target);
        let level = Param::Instrument(0);
        let gain_param = Param::Device { device, param: 0 };
        assert!(params.contains(&level) && params.contains(&gain_param));
        assert_eq!(app.param_name(target, level), "Pulse Test Synth: Level");
        assert_eq!(app.param_name(target, gain_param), "Pulse Test Gain: Gain");
        assert_eq!(app.param_info(target, level).map(|i| (i.min, i.max, i.default)), Some((0.0, 1.0, 0.5)));

        // The synth's level falls from full to nothing over the bar.
        let ramp = |from: f32, to: f32, param: Param| AutomationLane { param, points: vec![AutomationPoint { beat: 0.0, value: from, curve: 0.0 }, AutomationPoint { beat: 4.0, value: to, curve: 0.0 }] };
        app.project.tracks[3].automation = vec![ramp(1.0, 0.0, level)];
        let out = render(&mut app);
        let (start, end) = (rms(&out[2400..24_000]), rms(&out[72_000..93_600]));
        assert!(start > end * 3.0, "the level follows its automation: {start} → {end}");

        // The effect's gain: held at 0.25 (0.5×) by a flat lane.
        app.project.tracks[3].automation = vec![ramp(0.25, 0.25, gain_param)];
        let halved = rms(&render(&mut app)[2400..]);
        app.project.tracks[3].automation.clear();
        let plain = rms(&render(&mut app)[2400..]);
        assert!((halved / plain - 0.5).abs() < 0.03, "{halved} / {plain}");

        // The device knob shows the automation and moving it overrides it.
        app.project.tracks[3].automation = vec![ramp(0.25, 0.25, gain_param)];
        app.sync_automation(target);
        assert_eq!(app.automation_state(target, gain_param), Some(false));
        app.set_param(target, gain_param, 0.75);
        assert_eq!(app.automation_state(target, gain_param), Some(true), "overridden by hand");
        let Effect::Plugin(id) = app.project.tracks[3].devices[device].effect else { panic!() };
        assert_eq!(app.samples.plugins[&id].value(0), 0.75);
    }

    #[test]
    fn a_controller_learns_a_plugin_parameter() {
        let mut app = app();
        let synth = app.plugin_library.found[0].clone();
        app.set_plugin_instrument(3, &synth);
        let InstrumentKind::Plugin(id) = app.project.tracks[3].instrument else { panic!() };
        app.selected_target = Target::Track(3);
        app.toggle_learn();
        // Turning the Level knob on the device arms it…
        app.touched(crate::midi_map::Control::Plugin { id, param: 0 });
        app.poll_midi_map();
        // …and knob CC 71 takes it.
        assert!(app.learn.shared.take(71, 0));
        app.poll_midi_map();
        app.toggle_learn();
        assert!(app.learn.shared.take(71, 127));
        app.poll_midi_map();
        assert_eq!(app.samples.plugins[&id].value(0), 1.0);
        assert!(app.control_name(app.project.midi_map[0].control).contains("Level"));
    }

    #[test]
    fn editors_explain_why_they_do_not_open() {
        let mut app = app();
        let synth = app.plugin_library.found[0].clone();
        app.set_plugin_instrument(3, &synth);
        let InstrumentKind::Plugin(id) = app.project.tracks[3].instrument else { panic!() };
        app.open_editor(id);
        assert!(!app.editors.is_open(id));
        let status = app.status.clone().unwrap_or_default();
        // Tests do not run on the main thread; the test plugin has no editor anyway.
        assert!(status.contains("ventana principal") || status.contains("no tiene editor"), "{status}");
        app.open_editor(PluginId(999));
        assert!(app.status.as_deref().is_some_and(|s| s.contains("no está cargado")));
        // Rebuilding the engine forgets nothing it should not.
        app.sync_all();
        app.poll_editors();
        assert!(!app.editors.is_open(id));
    }

    #[test]
    fn clap_plugins_work_like_vst3_ones() {
        // The test plugin as a .clap, in a folder of its own.
        let folder = test_bundle().parent().unwrap().with_file_name("app-clap");
        let bundle = folder.join("PulseTest.clap");
        put(&engine::plugin::binary(&test_bundle()), &bundle);
        let mut app = PulseApp::headless(crate::project::Project::demo());
        app.plugin_library.search(&[folder]);
        let names: Vec<&str> = app.plugin_library.found.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["Pulse Test Synth", "Pulse Test Gain"]);
        for (t, track) in app.project.tracks.iter_mut().enumerate() {
            track.mixer.gain = if t == 3 { 1.0 } else { 0.0 };
        }
        let (synth, gain) = (app.plugin_library.found[0].clone(), app.plugin_library.found[1].clone());
        app.set_plugin_instrument(3, &synth);
        let InstrumentKind::Plugin(id) = app.project.tracks[3].instrument else { panic!("{:?}", app.status) };
        assert_eq!(app.project.plugin(id).unwrap().cid, "org.pulse.test-synth");
        let loud = rms(&render(&mut app));
        assert!(loud > 0.01, "{loud}");
        // A plugin effect, automated, and the instrument's level set by hand: saved and loaded.
        app.add_plugin_effect(Target::Track(3), &gain);
        let device = app.project.tracks[3].devices.len() - 1;
        app.set_param(Target::Track(3), Param::Instrument(0), 0.25);
        let quiet = rms(&render(&mut app));
        assert!((quiet / loud - 0.5).abs() < 0.03, "{quiet} / {loud}");
        let file = std::env::temp_dir().join(format!("pulse-clap-test-{}.pulse", std::process::id()));
        app.save_to_path(&file);
        let mut reopened = PulseApp::headless(crate::project::Project::load(&file).unwrap());
        let _ = std::fs::remove_file(&file);
        assert!((rms(&render(&mut reopened)) / loud - 0.5).abs() < 0.03, "the saved state");
        assert_eq!(reopened.param_name(Target::Track(3), Param::Device { device, param: 0 }), "Pulse Test Gain: Gain");
    }

    #[test]
    fn missing_plugins_leave_a_silent_slot_and_say_so() {
        let mut project = crate::project::Project::demo();
        project.plugins.push(PluginRef { id: PluginId(1), path: "/nowhere/Gone.vst3".into(), cid: "00".repeat(16), name: "Gone".into(), vendor: String::new(), state: String::new(), sidechain: None });
        project.tracks[3].instrument = InstrumentKind::Plugin(PluginId(1));
        let mut app = PulseApp::headless(project);
        app.sync_all();
        assert!(app.status.as_deref().is_some_and(|s| s.contains("Gone")), "{:?}", app.status);
        assert!(!app.samples.plugins.contains_key(&PluginId(1)));
        // The device view says what happened instead of failing.
        app.selected_target = Target::Track(3);
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| crate::devices::show(&mut app, ui));
    }

    #[test]
    fn the_device_view_and_the_parameter_window_draw() {
        let mut app = app();
        let synth = app.plugin_library.found[0].clone();
        let gain = app.plugin_library.found[1].clone();
        app.set_plugin_instrument(3, &synth);
        app.add_plugin_effect(Target::Track(3), &gain);
        app.selected_target = Target::Track(3);
        let InstrumentKind::Plugin(id) = app.project.tracks[3].instrument else { panic!() };
        app.plugin_library.window = Some(id);
        app.plugin_library.filter = "lev".into();
        let ctx = egui::Context::default();
        for n in 0..3 {
            let input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1400.0, 900.0))), time: Some(n as f64 * 0.05), ..Default::default() };
            let _ = ctx.run_ui(input, |ui| {
                crate::devices::show(&mut app, ui);
                crate::browser::show(&mut app, ui);
                window(&mut app, &ui.ctx().clone());
            });
        }
        assert_eq!(app.plugin_library.window, Some(id));
        assert_eq!(app.samples.plugins[&id].value(0), 0.5, "drawing changes nothing");
    }

    /// Changes made inside a plugin (its editor, a controller, its parameter
    /// window) are unsaved changes: closing asks, and they are what gets saved.
    #[test]
    fn plugin_edits_are_unsaved_changes() {
        let clap = test_bundle().parent().unwrap().with_file_name("app-clap-edits");
        put(&engine::plugin::binary(&test_bundle()), &clap.join("PulseTest.clap"));
        for folder in [test_bundle().parent().unwrap().to_path_buf(), clap] {
            let mut app = PulseApp::headless(crate::project::Project::demo());
            app.plugin_library.search(&[folder.clone()]);
            let synth = app.plugin_library.found[0].clone();
            app.set_plugin_instrument(3, &synth);
            let InstrumentKind::Plugin(id) = app.project.tracks[3].instrument else { panic!("{:?}", app.status) };
            let file = std::env::temp_dir().join(format!("pulse-plugin-edits-{}/P/P.pulse", std::process::id()));
            app.save_to_path(&file);
            app.poll_plugin_edits();
            assert!(!app.is_dirty(), "{folder:?}: saved");
            app.samples.plugins[&id].set(0, 0.1);
            app.poll_plugin_edits();
            assert!(app.is_dirty(), "{folder:?}: a plugin edit is a change");
            app.save_to_path(&file);
            app.poll_plugin_edits();
            assert!(!app.is_dirty(), "{folder:?}: saving keeps it");
            let mut reopened = PulseApp::headless(crate::project::Project::load(&file).unwrap());
            reopened.sync_all();
            reopened.poll_plugin_edits();
            assert!(!reopened.is_dirty(), "{folder:?}: loading its state is not an edit");
            assert!((reopened.samples.plugins[&id].value(0) - 0.1).abs() < 1e-6, "{folder:?}: the edit was saved");
            let _ = std::fs::remove_dir_all(file.parent().unwrap().parent().unwrap());
        }
    }

    /// A plugin instrument playing, then what undo or adding a track do (the
    /// project is synced again and the plugin reloaded from its state): its
    /// knobs and its editor still drive what is heard.
    #[test]
    fn after_a_resync_the_plugin_knobs_still_reach_the_sound() {
        let mut app = PulseApp::headless(crate::project::Project::demo());
        app.plugin_library.search(&[test_bundle().parent().unwrap().to_path_buf()]);
        let (audio, mut engine) = crate::app::Audio::detached();
        app.audio = audio;
        for (t, track) in app.project.tracks.iter_mut().enumerate() {
            track.mixer.gain = if t == 3 { 1.0 } else { 0.0 };
        }
        let mut clip = engine::model::MidiClip::new("A", 4.0, [0, 0, 0]);
        clip.notes.push(engine::model::Note { start: 0.0, length: 4.0, pitch: 69, velocity: 1.0, chance: 1.0 });
        app.project.tracks[3].clips[0] = Some(engine::model::Clip::Midi(clip));
        app.sync_all();
        let synth = app.plugin_library.found[0].clone();
        app.set_plugin_instrument(3, &synth);
        let InstrumentKind::Plugin(id) = app.project.tracks[3].instrument else { panic!() };
        app.audio.send(engine::Command::LaunchClip { track: 3, slot: 0 });
        let state = app.audio.state().unwrap();
        let mut out = vec![0f32; 512 * 2];
        let mut level = |app: &mut PulseApp| {
            for _ in 0..20 {
                engine.process(&mut out, 2);
                app.audio.collect_garbage();
            }
            state.tracks[3].peak.take();
            for _ in 0..20 {
                engine.process(&mut out, 2);
                app.audio.collect_garbage();
            }
            state.tracks[3].peak.take()
        };
        let knob = |app: &PulseApp, value: f64| {
            let handle = &app.samples.plugins[&id];
            let param = handle.params().iter().find(|p| p.name == "Level").unwrap().id;
            handle.set(param, value);
        };
        knob(&app, 0.5);
        let loud = level(&mut app);
        assert!(loud > 0.05, "{loud}");
        app.add_track();
        // (A resync starts the instruments again: the clip is launched again.)
        app.audio.send(engine::Command::SetQuantize(0.0));
        app.audio.send(engine::Command::LaunchClip { track: 3, slot: 0 });
        level(&mut app);
        let resynced = level(&mut app);
        assert!((resynced - loud).abs() < loud * 0.1, "the state came through the resync: {resynced} vs {loud}");
        knob(&app, 0.125);
        let after = level(&mut app);
        assert!(after < loud * 0.5, "the knob still changes the sound: {after} vs {loud}");
    }
}
