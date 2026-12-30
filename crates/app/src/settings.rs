//! Preferences (⌘,): the interface's language, the audio devices, sample rate and
//! buffer, the MIDI inputs, extra plugin folders, and whether to reopen the last
//! project at start. Kept for
//! the next time Pulse starts (Application Support/Pulse/settings.json).

use crate::app::PulseApp;
use crate::i18n::{fill, tr};
use crate::theme::TEXT_DIM;
use eframe::egui;
use engine::{AudioSettings, DeviceInfo};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default)]
    pub audio: AudioSettings,
    #[serde(default = "yes")]
    pub reopen_last: bool,
    /// «¿Qué quieres hacer?» when Pulse starts without a project (see `welcome`).
    #[serde(default = "yes")]
    pub welcome_at_start: bool,
    /// The lessons finished (see `lessons`), by their ids.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lessons_done: Vec<String>,
    /// Folders to look for plugins in, besides the system's.
    #[serde(default)]
    pub plugin_folders: Vec<PathBuf>,
    /// Look for a new version when Pulse starts (see `updates`).
    #[serde(default = "yes")]
    pub check_updates: bool,
    /// A version the user chose not to hear about.
    #[serde(default)]
    pub skipped_version: Option<String>,
    /// The version that ran last (its notes show on the first start of a new one).
    #[serde(default)]
    pub last_version: Option<String>,
    /// Record the controls moved while recording as automation ("Automation Arm").
    #[serde(default = "yes")]
    pub automation_arm: bool,
    /// The user's own folders in the browser.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub browser_folders: Vec<PathBuf>,
    /// Pulse's folder, if not ~/Music/Pulse (see `library`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library: Option<PathBuf>,
    /// Bars the metronome counts before recording starts the transport.
    #[serde(default)]
    pub count_in_bars: u32,
    /// A voice says each beat's number during the count-in.
    #[serde(default)]
    pub count_in_voice: bool,
    /// Milliseconds recorded audio is moved earlier, on top of the latency the
    /// devices report (negative: later).
    #[serde(default)]
    pub record_offset_ms: f32,
    /// New loops are transposed to the project's key (see `loop_key`).
    #[serde(default = "yes")]
    pub loops_follow_key: bool,
    /// The browser plays loops at the project's tempo, looping (see `browser`).
    #[serde(default = "yes")]
    pub preview_in_tempo: bool,
    /// The template ⌘N starts from (see `templates`); none: an empty project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_from: Option<String>,
    /// The export dialog's last choices.
    #[serde(default)]
    pub export: crate::export::Settings,
    /// The beatbox sounds the user taught (see `beatbox`).
    #[serde(default, skip_serializing_if = "crate::beatbox::Examples::is_empty")]
    pub beatbox: crate::beatbox::Examples,
    /// Tracks wait for those whose effects sound late (see `Engine::compensate`).
    #[serde(default = "yes")]
    pub compensate: bool,
    /// Bars a new MIDI clip lasts (double click in the Session or the Arrangement).
    #[serde(default = "four")]
    pub new_clip_bars: u32,
    /// The share of the window the detail panel (the clip editor, the devices)
    /// was left at by dragging its edge; none: as tall as two octaves need.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail_share: Option<f32>,
    /// Plugins that don't load (one closed Pulse, see `plugin_guard`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_plugins: Vec<crate::plugin_guard::PluginKey>,
    /// The interface's language; none: the system's (see `i18n`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<crate::i18n::Language>,
    /// Settings this Pulse doesn't know (a newer one wrote them): kept, so going
    /// back to an older version and forward again loses none.
    #[serde(flatten)]
    pub unknown: serde_json::Map<String, serde_json::Value>,
}

fn yes() -> bool {
    true
}

fn four() -> u32 {
    4
}

impl Default for Settings {
    fn default() -> Self {
        Self { audio: AudioSettings::default(), reopen_last: true, welcome_at_start: true, lessons_done: Vec::new(), plugin_folders: Vec::new(), check_updates: true, skipped_version: None, last_version: None, automation_arm: true, browser_folders: Vec::new(), library: None, count_in_bars: 0, count_in_voice: false, record_offset_ms: 0.0, loops_follow_key: true, preview_in_tempo: true, new_from: None, export: Default::default(), beatbox: Default::default(), compensate: true, new_clip_bars: 4, detail_share: None, blocked_plugins: Vec::new(), language: None, unknown: Default::default() }
    }
}

fn path() -> PathBuf {
    paths::config_dir().join("settings.json")
}

impl Settings {
    pub fn load() -> Settings {
        crate::store::read_json(&path())
    }

    pub(crate) fn save(&self) {
        if let Err(e) = crate::store::write_json(&path(), self) {
            crate::logs::note(&e);
        }
    }
}

/// The devices shown in the window, read when it opens (listing them takes a moment).
#[derive(Default)]
pub struct Devices {
    pub outputs: Vec<DeviceInfo>,
    pub inputs: Vec<DeviceInfo>,
}

impl PulseApp {
    /// Where plugins are searched for: the system's folders and the user's own.
    pub fn plugin_folders(&self) -> Vec<PathBuf> {
        let mut folders = engine::plugin::default_folders();
        folders.extend(self.settings.plugin_folders.iter().cloned());
        folders
    }

    pub fn open_settings(&mut self) {
        self.open_panel(crate::app::Panel::Settings);
        self.devices = Devices { outputs: engine::output_devices(), inputs: engine::input_devices() };
    }

    /// Saves changed settings now (they wait a second, see `set_settings`).
    pub(crate) fn save_settings_now(&mut self) {
        if self.settings_changed.take().is_some() {
            self.settings.save();
        }
    }

    /// Changes the settings: saves them and restarts the audio if it changed.
    pub fn set_settings(&mut self, settings: Settings) {
        let audio_changed = settings.audio != self.settings.audio;
        if settings.library != self.settings.library {
            crate::library::set_root(settings.library.clone());
            crate::library::prepare();
        }
        let count_in = settings.count_in_bars != self.settings.count_in_bars;
        let voice = settings.count_in_voice != self.settings.count_in_voice;
        let compensate = settings.compensate != self.settings.compensate;
        let plugin_folders = settings.plugin_folders != self.settings.plugin_folders;
        let blocked = settings.blocked_plugins != self.settings.blocked_plugins;
        let language = settings.language != self.settings.language;
        self.settings = settings;
        if language && self.interactive {
            crate::i18n::set(crate::i18n::resolve(self.settings.language));
            // The menu bar's titles are set when it's built.
            if self.menu_bar.is_some() {
                self.menu_bar = crate::native_menu::MenuBar::install();
            }
        }
        if blocked {
            self.samples.blocked = self.settings.blocked_plugins.clone();
            // Unblocked: it may load now; blocked: it goes.
            self.sync_all();
        }
        if plugin_folders {
            crate::plugins::set_trusted(&self.settings.plugin_folders);
            // Plugins left out for being elsewhere may load now.
            if self.project.plugins.iter().any(|p| !self.samples.plugins.contains_key(&p.id)) {
                self.sync_all();
            }
        }
        if count_in {
            self.audio.send(engine::Command::SetCountIn(self.settings.count_in_bars as f64));
        }
        // In the language Pulse is in.
        if voice || (language && self.settings.count_in_voice) {
            self.audio.send(engine::Command::SetSpokenCount(self.spoken_count()));
        }
        if compensate {
            self.audio.send(engine::Command::SetCompensation(self.settings.compensate));
        }
        if self.interactive {
            // A second after the last change (a drag changes them every frame,
            // and each save waits for the disk), or on quitting.
            self.settings_changed = Some(std::time::Instant::now());
        }
        if audio_changed {
            self.restart_audio();
        }
    }

    /// The count-in's voice, if it is on: in Pulse's language, at the engine's rate.
    pub fn spoken_count(&self) -> Option<std::sync::Arc<engine::count::SpokenCount>> {
        let tongue = match crate::i18n::current() {
            crate::i18n::Language::Spanish => engine::count::Tongue::Spanish,
            crate::i18n::Language::English => engine::count::Tongue::English,
        };
        self.settings.count_in_voice.then(|| std::sync::Arc::new(engine::count::SpokenCount::new(tongue, self.audio.sample_rate())))
    }

    /// Restarts the engine with the audio settings, and everything that hangs on it.
    pub fn restart_audio(&mut self) {
        if !self.interactive {
            return;
        }
        // The old stream goes first, so the device is free.
        self.capture_plugins();
        self.audio = crate::app::Audio::none();
        self.audio = crate::app::Audio::start(&self.settings.audio);
        self.capture = None;
        self.capture_failed = false;
        self.sync_all();
        self.rescan_midi();
        self.status = Some(match &self.audio.error {
            Some(error) => fill(tr("Audio: {}"), &[error]),
            None => self.audio_summary(),
        });
    }

    /// The device, rate and buffer in use, e.g. "Altavoces · 48 kHz · 256 (5,3 ms)".
    pub fn audio_summary(&self) -> String {
        let (device, rate, buffer) = self.audio.info();
        let buffer = buffer.map_or_else(|| tr("búfer por defecto").to_string(), |b| fill(tr("{} muestras ({} ms)"), &[&b, &format!("{:.1}", b as f32 / rate * 1000.0)]));
        format!("{device} · {:.1} kHz · {buffer}", rate / 1000.0)
    }
}

/// The preferences window.
pub fn window(app: &mut PulseApp, ctx: &egui::Context) {
    if !app.show_settings {
        return;
    }
    let mut open = true;
    let mut next = app.settings.clone();
    let mut rescan_midi = false;
    let mut refresh = false;
    let mut search_plugins = false;
    let mut show_folder = false;
    let mut unblock = None;
    egui::Window::new(tr("Ajustes")).id(egui::Id::new("ajustes")).open(&mut open).resizable(false).collapsible(false).default_width(460.0).pivot(egui::Align2::CENTER_CENTER).default_pos(ctx.content_rect().center()).show(ctx, |ui| {
        // In both languages, so it can be found in whichever is showing.
        ui.heading("Idioma · Language");
        ui.horizontal(|ui| {
            let system = crate::i18n::system();
            let shown = |l: Option<crate::i18n::Language>| match l {
                Some(l) => l.name().to_string(),
                None => fill(tr("Como el sistema ({})"), &[&system.name()]),
            };
            egui::ComboBox::from_id_salt("language").selected_text(shown(next.language)).width(200.0).show_ui(ui, |ui| {
                ui.selectable_value(&mut next.language, None, shown(None));
                for language in crate::i18n::Language::ALL {
                    ui.selectable_value(&mut next.language, Some(language), language.name());
                }
            });
        });
        ui.label(egui::RichText::new(tr("Tus proyectos se abren igual en los dos idiomas: lo que Pulse crea se nombra en el idioma de ese momento.")).color(TEXT_DIM).size(10.5));

        ui.separator();
        ui.heading("Audio");
        ui.label(egui::RichText::new(fill(tr("En uso: {}"), &[&app.audio_summary()])).color(TEXT_DIM).size(10.5));
        if let Some(error) = &app.audio.error {
            ui.colored_label(egui::Color32::LIGHT_RED, error);
        }
        let default = tr("Predeterminado del sistema");
        egui::Grid::new("audio_settings").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
            ui.label(tr("Salida"));
            device_combo(ui, "audio_output", &mut next.audio.output, &app.devices.outputs, default);
            ui.end_row();
            ui.label(tr("Entrada (grabar audio)"));
            device_combo(ui, "audio_input", &mut next.audio.input, &app.devices.inputs, default);
            ui.end_row();
            let output = app.devices.outputs.iter().find(|d| Some(&d.name) == next.audio.output.as_ref()).or(app.devices.outputs.first());
            let rates = output.map(|d| d.rates.clone()).unwrap_or_default();
            let buffers = output.map(|d| d.buffers.clone()).unwrap_or_default();
            ui.label(tr("Frecuencia de muestreo"));
            let label = |r: Option<u32>| r.map_or(tr("Predeterminada").to_string(), |r| format!("{:.1} kHz", r as f32 / 1000.0));
            egui::ComboBox::from_id_salt("audio_rate").selected_text(label(next.audio.sample_rate)).width(200.0).show_ui(ui, |ui| {
                ui.selectable_value(&mut next.audio.sample_rate, None, label(None));
                for r in &rates {
                    ui.selectable_value(&mut next.audio.sample_rate, Some(*r), label(Some(*r)));
                }
            });
            ui.end_row();
            ui.label(tr("Tamaño del búfer"));
            let rate = next.audio.sample_rate.unwrap_or(48_000) as f32;
            let label = |b: Option<u32>| b.map_or(tr("Predeterminado").to_string(), |b| fill(tr("{} muestras · {} ms"), &[&b, &format!("{:.1}", b as f32 / rate * 1000.0)]));
            egui::ComboBox::from_id_salt("audio_buffer").selected_text(label(next.audio.buffer)).width(200.0).show_ui(ui, |ui| {
                ui.selectable_value(&mut next.audio.buffer, None, label(None));
                for b in &buffers {
                    ui.selectable_value(&mut next.audio.buffer, Some(*b), label(Some(*b)));
                }
            });
            ui.end_row();
            ui.label(tr("Núcleos para el audio")).on_hover_text(tr("Cuando el proyecto pesa, Pulse reparte las pistas entre estos núcleos. Suena igual con cualquier número; con más caben más pistas, y quedan menos para el resto del ordenador"));
            let label = |t: Option<usize>| match t {
                None => fill(tr("Automático ({})"), &[&engine::default_threads()]),
                Some(1) => tr("1 (solo el del audio)").to_string(),
                Some(t) => t.to_string(),
            };
            let cores = std::thread::available_parallelism().map_or(1, |n| n.get()).min(engine::MAX_THREADS);
            egui::ComboBox::from_id_salt("audio_threads").selected_text(label(next.audio.threads)).width(200.0).height(400.0).show_ui(ui, |ui| {
                ui.selectable_value(&mut next.audio.threads, None, label(None));
                for t in 1..=cores {
                    ui.selectable_value(&mut next.audio.threads, Some(t), label(Some(t)));
                }
            });
            ui.end_row();
        });
        ui.label(egui::RichText::new(tr("Un búfer menor responde antes al tocar; si oyes cortes, súbelo.")).color(TEXT_DIM).size(10.5));
        ui.add_space(4.0);
        let (input, output, effects) = app.latencies();
        ui.label(fill(
            tr("Latencia: entrada {} · salida {} ms{}. Pulse la descuenta al grabar para que las tomas caigan a tempo."),
            &[
                &input.map_or(tr("— (sin abrir)").to_string(), |s| format!("{:.1} ms", s * 1000.0)),
                &format!("{:.1}", output * 1000.0),
                &if effects > 0.0 { fill(tr(" · efectos {} ms"), &[&format!("{:.1}", effects * 1000.0)]) } else { String::new() },
            ],
        ));
        ui.checkbox(&mut next.compensate, tr("Compensar la latencia de los efectos")).on_hover_text(tr(
            "Algunos efectos sacan el sonido un poco tarde: el Limiter (1,5 ms), el Saturator con sobremuestreo, el Tuner y muchos plugins. Con esto, las demás pistas los esperan y todo suena a la vez, y el metrónomo con ellas. Quítalo para tocar o cantar en directo a través de un efecto así sin que el resto se retrase",
        ));
        ui.horizontal(|ui| {
            ui.label(tr("Ajuste fino de la grabación"));
            ui.add(egui::DragValue::new(&mut next.record_offset_ms).range(-200.0..=200.0).speed(0.2).fixed_decimals(1).suffix(" ms"))
                .on_hover_text(tr("Si las tomas de audio quedan tarde, súbelo (las adelanta); si quedan pronto, bájalo"));
        });
        refresh = ui.small_button(tr("Volver a buscar dispositivos")).clicked();

        ui.separator();
        ui.heading("MIDI");
        if app.midi.names.is_empty() {
            ui.label(egui::RichText::new(tr("Ningún dispositivo MIDI conectado")).color(TEXT_DIM));
        }
        for name in &app.midi.names {
            ui.label(format!("● {name}"));
        }
        rescan_midi = ui.small_button(tr("Volver a buscar dispositivos MIDI")).clicked();
        crate::grid_io::settings(app, ui);

        ui.separator();
        ui.heading("Plugins");
        for folder in engine::plugin::default_folders() {
            ui.label(egui::RichText::new(folder.display().to_string()).color(TEXT_DIM).size(10.5));
        }
        let mut remove = None;
        for (i, folder) in next.plugin_folders.iter().enumerate() {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(folder.display().to_string()).size(10.5));
                if ui.small_button("×").on_hover_text(tr("Quitar")).clicked() {
                    remove = Some(i);
                }
            });
        }
        if let Some(i) = remove {
            next.plugin_folders.remove(i);
        }
        ui.horizontal(|ui| {
            if ui.button(tr("Añadir carpeta…")).clicked() {
                if let Some(folder) = crate::files::pick_folder(rfd::FileDialog::new()) {
                    next.plugin_folders.push(folder);
                }
            }
            search_plugins = ui.button(tr("Buscar plugins")).clicked();
        });
        if !next.blocked_plugins.is_empty() {
            ui.label(egui::RichText::new(tr("Bloqueados: no se cargan (cerraron Pulse). Sus pistas quedan en silencio, con sus ajustes guardados")).color(TEXT_DIM).size(10.5));
            for (i, plugin) in next.blocked_plugins.iter().enumerate() {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new(format!("⊘ {}", plugin.name)).size(10.5)).on_hover_text(&plugin.path);
                    if ui.small_button(tr("Desbloquear")).on_hover_text(tr("Vuelve a cargarse en los proyectos que lo usan. Si cierra Pulse otra vez, Pulse te lo volverá a preguntar")).clicked() {
                        unblock = Some(i);
                    }
                });
            }
        }

        ui.separator();
        ui.heading(tr("Carpeta de Pulse"));
        ui.label(egui::RichText::new(tr("Proyectos (cada uno en su carpeta, con sus audios), exportaciones, presets, wavetables y muestras")).color(TEXT_DIM).size(10.5));
        // ~ for the home folder, and cut with "…" if long (the tooltip has it all).
        let root = crate::library::root().display().to_string();
        let shown = paths::shorten(&crate::library::root());
        ui.add(egui::Label::new(shown).truncate()).on_hover_text(root);
        ui.horizontal(|ui| {
            if ui.button(tr("Cambiar…")).on_hover_text(tr("Lo que ya hay no se mueve: los proyectos se abren desde donde estén")).clicked() {
                if let Some(folder) = crate::files::pick_folder(rfd::FileDialog::new().set_directory(crate::library::root())) {
                    next.library = (folder != crate::library::default_root()).then_some(folder);
                }
            }
            if next.library.is_some() && ui.button(tr("Volver a Música/Pulse")).clicked() {
                next.library = None;
            }
            if ui.button(if cfg!(windows) { tr("Mostrar en el Explorador") } else { tr("Mostrar en Finder") }).clicked() {
                show_folder = true;
            }
        });

        ui.separator();
        ui.heading(tr("Proyectos"));
        ui.checkbox(&mut next.reopen_last, tr("Abrir el último proyecto al arrancar"));
        ui.checkbox(&mut next.welcome_at_start, tr("Mostrar «¿Qué quieres hacer?» al arrancar sin proyecto")).on_hover_text(tr("La ventana con la canción de ejemplo, las plantillas, las lecciones y los recientes. Siempre está en Archivo › ¿Qué quieres hacer?…"));
        ui.horizontal(|ui| {
            ui.label(tr("Proyecto nuevo (⌘N)"));
            let shown = next.new_from.as_deref().map_or(tr(crate::templates::EMPTY), crate::templates::shown).to_string();
            egui::ComboBox::from_id_salt("new_from").selected_text(shown).show_ui(ui, |ui| {
                ui.selectable_value(&mut next.new_from, None, tr(crate::templates::EMPTY));
                for template in &app.templates {
                    ui.selectable_value(&mut next.new_from, Some(template.name.clone()), template.shown());
                }
            });
        });
        ui.horizontal(|ui| {
            ui.label(tr("Clips MIDI nuevos"));
            for bars in [1, 2, 4, 8] {
                ui.selectable_value(&mut next.new_clip_bars, bars, if bars == 1 { tr("1 compás").to_string() } else { fill(tr("{} compases"), &[&bars]) })
                    .on_hover_text(tr("Lo que mide un clip MIDI al crearlo con doble clic (en la Session o en el Arrangement) o con «Nuevo clip MIDI aquí». Luego cambias el de cada uno en «Loop», en el editor"));
            }
        });
        ui.checkbox(&mut next.check_updates, tr("Buscar actualizaciones al arrancar"));
    });
    if let Some(i) = unblock {
        let plugin = next.blocked_plugins.remove(i);
        app.unblock_plugin(&plugin);
        next.blocked_plugins = app.settings.blocked_plugins.clone();
    }
    if next != app.settings {
        app.set_settings(next);
    }
    if refresh {
        app.open_settings();
    }
    if rescan_midi {
        app.rescan_midi();
    }
    if show_folder {
        app.run(crate::commands::Command::ShowFolder, ctx);
    }
    if search_plugins {
        let folders = app.plugin_folders();
        app.plugin_library.search(&folders);
        app.plugin_library.remember();
        app.status = Some(fill(tr("{} plugins encontrados"), &[&app.plugin_library.found.len()]));
    }
    if !open {
        app.show_settings = false;
    }
}

fn device_combo(ui: &mut egui::Ui, id: &str, value: &mut Option<String>, devices: &[DeviceInfo], default: &str) {
    egui::ComboBox::from_id_salt(id).selected_text(value.clone().unwrap_or_else(|| default.into())).width(200.0).show_ui(ui, |ui| {
        ui.selectable_value(value, None, default);
        for d in devices {
            ui.selectable_value(value, Some(d.name.clone()), &d.name);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_load_from_older_files_and_round_trip() {
        let settings: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(settings, Settings::default());
        assert!(settings.reopen_last);
        let custom = Settings { audio: AudioSettings { output: Some("Altavoces".into()), input: None, sample_rate: Some(44_100), buffer: Some(128), threads: Some(3) }, reopen_last: false, welcome_at_start: false, lessons_done: vec!["ritmo".into()], plugin_folders: vec![PathBuf::from("/x")], check_updates: false, skipped_version: Some("0.2.0".into()), last_version: Some("0.1.2".into()), automation_arm: false, browser_folders: vec![PathBuf::from("/Volumes/Muestras")], library: Some("/Volumes/Musica/Pulse".into()), count_in_bars: 2, count_in_voice: true, record_offset_ms: -3.5, loops_follow_key: false, preview_in_tempo: false, new_from: Some("Beat".into()), export: Default::default(), beatbox: crate::beatbox::Examples(vec![(crate::beatbox::Drum::Hat, [-30.0, -20.5, -10.0, -3.0, -1.0])]), compensate: false, new_clip_bars: 2, detail_share: Some(0.55), blocked_plugins: vec![crate::plugin_guard::PluginKey { name: "Roto".into(), path: "/x/Roto.vst3".into(), cid: "AB".into() }], language: Some(crate::i18n::Language::English), unknown: Default::default() };
        let text = serde_json::to_string(&custom).unwrap();
        assert_eq!(serde_json::from_str::<Settings>(&text).unwrap(), custom);
    }

    /// Settings a newer Pulse wrote survive this one saving them.
    #[test]
    fn settings_this_pulse_does_not_know_are_kept() {
        let newer = r#"{"reopen_last":false,"a_new_setting":{"x":1},"another":[1,2]}"#;
        let settings: Settings = serde_json::from_str(newer).unwrap();
        assert!(!settings.reopen_last);
        let again: serde_json::Value = serde_json::to_value(&settings).unwrap();
        assert_eq!(again["a_new_setting"]["x"], 1);
        assert_eq!(again["another"][1], 2);
    }

    #[test]
    fn the_window_draws_and_changes_apply() {
        let mut app = PulseApp::headless(crate::project::Project::demo());
        app.show_settings = true;
        app.devices = Devices { outputs: vec![DeviceInfo { name: "Altavoces".into(), rates: vec![44_100, 48_000], buffers: vec![128, 256] }], inputs: Vec::new() };
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |ui| window(&mut app, ui.ctx()));
        assert!(app.show_settings);
        assert_eq!(app.settings, Settings::default(), "drawing changes nothing");
        // Headless apps neither save nor restart the audio.
        app.set_settings(Settings { reopen_last: false, ..Settings::default() });
        assert!(!app.settings.reopen_last);
        assert!(app.plugin_folders().len() >= 2);
        assert!(app.audio_summary().contains("kHz"));
    }

    fn app_with_settings_open() -> PulseApp {
        let mut app = PulseApp::headless(crate::project::Project::demo());
        app.show_settings = true;
        app.devices = Devices { outputs: vec![DeviceInfo { name: "Altavoces".into(), rates: vec![44_100, 48_000], buffers: vec![128, 256] }], inputs: Vec::new() };
        app
    }

    fn input(events: Vec<egui::Event>) -> egui::RawInput {
        egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1600.0, 1400.0))), events, ..Default::default() }
    }

    /// Every text drawn, with where.
    fn texts(output: &egui::FullOutput) -> Vec<(String, egui::Rect)> {
        fn collect(shape: &egui::Shape, texts: &mut Vec<(String, egui::Rect)>) {
            match shape {
                egui::Shape::Text(t) => texts.push((t.galley.text().to_string(), t.galley.rect.translate(t.pos.to_vec2()))),
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| collect(s, texts)),
                _ => {}
            }
        }
        let mut out = Vec::new();
        output.shapes.iter().for_each(|s| collect(&s.shape, &mut out));
        out
    }

    fn click(at: egui::Pos2) -> Vec<egui::Event> {
        vec![
            egui::Event::PointerMoved(at),
            egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed: true, modifiers: Default::default() },
            egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed: false, modifiers: Default::default() },
        ]
    }

    /// Opens the combo showing `shown` in the row labelled `row`: what its
    /// open list draws (only what fits; the rest would need scrolling).
    fn open_combo(app: &mut PulseApp, ctx: &egui::Context, row: &str, shown: &str) -> Vec<(String, egui::Rect)> {
        let frame = |app: &mut PulseApp, events| ctx.run_ui(input(events), |ui| window(app, ui.ctx()));
        let _ = frame(app, Vec::new());
        let drawn = texts(&frame(app, Vec::new()));
        let row = drawn.iter().find(|(t, _)| t == row).unwrap_or_else(|| panic!("no «{row}» in {drawn:?}")).1;
        let combo = drawn.iter().find(|(t, r)| t == shown && (r.center().y - row.center().y).abs() < 8.0).unwrap_or_else(|| panic!("no «{shown}» next to the row")).1;
        let _ = frame(app, click(combo.center()));
        texts(&frame(app, Vec::new())).into_iter().filter(|(_, r)| r.min.y > combo.max.y - 1.0 && (r.min.x - combo.min.x).abs() < 40.0).collect()
    }

    /// What the cores combo should list on this computer.
    fn core_choices(auto: &str, only: &str) -> Vec<String> {
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get()).min(engine::MAX_THREADS);
        let mut want = vec![auto.replace("{}", &engine::default_threads().to_string()), only.to_string()];
        want.extend((2..=cores).map(|t| t.to_string()));
        want
    }

    /// Every choice fits without scrolling (with 10 cores the last one used to
    /// hide), and picking one changes the setting.
    #[test]
    fn the_cores_combo_shows_every_choice_and_picks() {
        let ctx = egui::Context::default();
        let mut app = app_with_settings_open();
        let row = "Núcleos para el audio";
        let auto = format!("Automático ({})", engine::default_threads());
        let want = core_choices("Automático ({})", "1 (solo el del audio)");
        let list = open_combo(&mut app, &ctx, row, &auto);
        let shown: Vec<String> = list.iter().map(|(t, _)| t.clone()).filter(|t| want.contains(t)).collect();
        assert_eq!(shown, want);
        let at = |list: &[(String, egui::Rect)], pick: &str| list.iter().find(|(t, _)| t == pick).unwrap_or_else(|| panic!("no «{pick}»")).1.center();
        if want.len() > 2 {
            let _ = ctx.run_ui(input(click(at(&list, "2"))), |ui| window(&mut app, ui.ctx()));
            assert_eq!(app.settings.audio.threads, Some(2));
            let list = open_combo(&mut app, &ctx, row, "2");
            let _ = ctx.run_ui(input(click(at(&list, "1 (solo el del audio)"))), |ui| window(&mut app, ui.ctx()));
        } else {
            let _ = ctx.run_ui(input(click(at(&list, "1 (solo el del audio)"))), |ui| window(&mut app, ui.ctx()));
        }
        assert_eq!(app.settings.audio.threads, Some(1));
        let list = open_combo(&mut app, &ctx, row, "1 (solo el del audio)");
        let _ = ctx.run_ui(input(click(at(&list, &auto))), |ui| window(&mut app, ui.ctx()));
        assert_eq!(app.settings.audio.threads, None);
    }

    #[test]
    fn the_cores_combo_in_english() {
        crate::i18n::with(crate::i18n::Language::English, || {
            let ctx = egui::Context::default();
            let mut app = app_with_settings_open();
            let auto = format!("Automatic ({})", engine::default_threads());
            let want = core_choices("Automatic ({})", "1 (the audio one only)");
            let shown: Vec<String> = open_combo(&mut app, &ctx, "Cores for audio", &auto).into_iter().map(|(t, _)| t).filter(|t| want.contains(t)).collect();
            assert_eq!(shown, want);
        });
    }
}
