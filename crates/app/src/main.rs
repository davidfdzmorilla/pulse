// A published Windows build opens without a console window (see `attach_console`).
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod about;
mod accompany;
mod als;
mod arrange;
mod app;
mod arrangement;
mod beatbox;
mod automation_rec;
mod browser;
mod chains;
mod chord_track;
mod capture;
mod clip_envelope;
mod expression;
mod expression_ui;
mod clip_select;
mod clip_split;
mod comping;
mod commands;
mod consolidate;
mod curves;
mod detail;
mod devices;
mod drum_gen;
mod drum_split;
mod editor;
mod example;
mod eq_ui;
mod export;
mod factory_recipes;
mod factory_sounds;
#[cfg(test)]
mod factory_sounds_tests;
mod files;
#[cfg(test)]
mod cut_tests;
#[cfg(test)]
mod count_tests;
#[cfg(test)]
mod fidelity_tests;
#[cfg(test)]
mod freeze_tests;
#[cfg(test)]
mod genre_tests;
mod finite;
mod follow_ui;
mod grid;
mod grid_io;
mod groups;
mod i18n;
mod en;
mod guide;
#[cfg(test)]
mod offscreen;
mod clean_take;
mod harmonize;
mod harmony;
mod freeze;
mod history;
mod groove_audio;
mod hum_song;
mod input;
mod keys_ui;
mod kick_ui;
mod kits;
mod lessons;
mod library;
mod logs;
mod macros;
mod loop_key;
mod lyrics;
mod lyrics_ui;
mod melody;
mod midi_file;
mod score;
mod midi_capture;
mod bounce;
mod midi_transform;
mod midi_fx_ui;
mod midi_map;
mod mix_assist;
mod multisample;
mod modular_ui;
mod native_menu;
mod note_edit;
mod open_files;
mod piano_roll;
#[cfg(test)]
mod stem_key_tests;
#[cfg(test)]
mod persist_tests;
#[cfg(test)]
mod tuner_tests;
#[cfg(test)]
mod voice_fx_tests;
#[cfg(test)]
mod transition_tests;
#[cfg(test)]
mod tuning_tests;
#[cfg(test)]
mod structure_tests;
#[cfg(test)]
mod export_identity_tests;
mod plugins;
mod plugin_guard;
mod cpu_meter;
mod poly_ui;
mod presets;
mod sampler_presets;
#[cfg(test)]
mod produccion;
#[cfg(test)]
mod produccion2;
#[cfg(test)]
mod produccion3;
#[cfg(test)]
mod interfaz_tests;
#[cfg(test)]
mod editor_space_tests;
#[cfg(test)]
mod browser_tests;
#[cfg(test)]
mod scroll_tests;
#[cfg(test)]
mod random_edits_tests;
#[cfg(test)]
mod readme_shots;
#[cfg(test)]
mod english_review;
mod project;
mod recording;
mod recovery;
mod returns;
mod rumble;
mod sample_editor;
mod session;
mod sidechain;
mod session_rec;
mod scene;
mod search;
mod script;
mod settings;
mod stems_ui;
mod shape_edit;
mod slicing;
mod store;
mod sync;
mod table_editor;
mod tempo_ui;
mod templates;
mod theme;
#[cfg(test)]
mod test_audio;
mod to_midi;
mod tracks;
mod tuning;
mod tuning_ui;
mod updates;
mod voice_play;
mod versions;
mod transitions;
mod transport;
mod wave_ui;
mod welcome;
mod widgets;

/// The window's size: 1440×900, or PULSE_SIZE=WxH (for screenshots).
fn window_size() -> [f32; 2] {
    std::env::var("PULSE_SIZE")
        .ok()
        .and_then(|s| s.split_once('x').and_then(|(w, h)| Some([w.parse().ok()?, h.parse().ok()?])))
        .unwrap_or([1440.0, 900.0])
}

/// Windows: a program without a console window of its own writes nowhere, so the
/// command line's options (`--render`, `--check-editors`…) borrow the console of
/// the terminal they were typed in.
#[cfg(windows)]
fn attach_console() {
    use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
    unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
}

fn main() -> eframe::Result {
    let args: Vec<String> = std::env::args().collect();
    // What this build is (scripts/bundle.sh checks it is the one just built):
    // nothing else runs, not even the logs.
    if args.get(1).map(String::as_str) == Some("--version") {
        #[cfg(windows)]
        attach_console();
        println!("{}", updates::VERSION);
        return Ok(());
    }
    logs::install();
    #[cfg(windows)]
    if args.get(1).is_some_and(|a| a.starts_with("--")) {
        attach_console();
    }
    // One plugin loaded on its own, for a search (see `plugins::scan_apart`).
    if args.get(1).map(String::as_str) == Some("--scan-plugin") {
        if let Some(bundle) = args.get(2) {
            plugins::scan_command(std::path::Path::new(bundle));
        }
        return Ok(());
    }
    if args.get(1).map(String::as_str) == Some("--render") {
        let Some(output) = args.get(2) else {
            eprintln!("Uso: pulse --render <salida.wav> [proyecto.pulse]");
            std::process::exit(2);
        };
        let project = args.get(3).map(std::path::Path::new);
        match export::render_from_command_line(std::path::Path::new(output), project) {
            Ok(summary) => println!("{summary}"),
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(1);
            }
        }
        return Ok(());
    }

    #[cfg(target_os = "macos")]
    if args.get(1).map(String::as_str) == Some("--check-menus") {
        // As for a fresh project: nothing to undo, revert or paste, no clip selected.
        // `--check-menus en`: in English.
        if args.get(2).map(String::as_str) == Some("en") {
            i18n::set(i18n::Language::English);
        }
        use commands::Command as C;
        let fresh = |c: C| !matches!(c, C::Undo | C::Redo | C::Revert | C::Cut | C::Copy | C::Paste | C::Duplicate | C::Delete | C::SelectAll);
        for line in native_menu::describe(fresh) {
            println!("{line}");
        }
        return Ok(());
    }

    if args.get(1).map(String::as_str) == Some("--check-editors") {
        for line in editor::check_installed() {
            println!("{line}");
        }
        return Ok(());
    }

    #[allow(unused_mut)]
    let mut viewport = eframe::egui::ViewportBuilder::default()
        .with_title("Pulse")
        .with_inner_size(window_size())
        .with_min_inner_size([1000.0, 640.0]);
    // macOS takes the icon from Pulse.app; elsewhere the window carries it (or
    // shows egui's).
    #[cfg(not(target_os = "macos"))]
    if let Ok(icon) = eframe::icon_data::from_png_bytes(include_bytes!("../../../packaging/windows/icon-256.png")) {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions { viewport, ..Default::default() };
    open_files::listen();
    eframe::run_native(
        "Pulse",
        options,
        Box::new(|cc| Ok(Box::new(app::PulseApp::new(cc)))),
    )
}
