//! Top control bar and bottom status bar.

use crate::app::{PulseApp, View};
use crate::i18n::{fill, tr};
use crate::midi_map::{Control, Transport};
use crate::theme::{self, ACCENT, PLAY, TEXT, TEXT_DIM};
use crate::widgets;
use eframe::egui::{self, vec2, Align2, Color32, RichText, Sense};
use engine::meter::{Meter, TimeSig};
use engine::Command;

fn quantize_options() -> [(f64, &'static str); 7] {
    [(0.0, tr("Ninguna")), (0.25, "1/16"), (0.5, "1/8"), (1.0, "1/4"), (2.0, "1/2"), (4.0, tr("1 Compás")), (8.0, tr("2 Compases"))]
}

/// Formats a beat position as bar.count.sixteenth, 1-based like most DAWs, in the
/// song's time signatures (a count is a beat of 4/4, a dotted quarter of 6/8…).
pub fn format_position(meter: &Meter, beats: f64) -> String {
    let (bar, count, sixteenth) = meter.position(beats);
    format!("{bar}. {count}. {sixteenth}")
}

/// Bars from `from` to `to`, as a whole number when they are whole.
pub fn bars_between(meter: &Meter, from: f64, to: f64) -> f64 {
    let at = |beat: f64| {
        let (bar, into) = meter.bar_at(beat);
        bar as f64 + into / meter.sig_at_bar(bar).bar()
    };
    at(to) - at(from)
}

/// «4 c.», «2,5 c.».
pub fn bars_label(bars: f64) -> String {
    let rounded = (bars * 100.0).round() / 100.0;
    if rounded.fract().abs() < 1e-9 { format!("{rounded:.0} c.") } else { format!("{} c.", rounded.to_string().replace('.', ",")) }
}

/// The song's first time signature, to choose (changes along the song are made on
/// the Arrangement's ruler).
fn meter_menu(app: &mut PulseApp, ui: &mut egui::Ui) {
    let first = app.project.meter.first();
    let changes = app.project.meter.changes().len() > 1;
    let mut chosen = None;
    let response = egui::ComboBox::from_id_salt("meter")
        .selected_text(if changes { format!("{} …", first.label()) } else { first.label() })
        .width(62.0)
        .show_ui(ui, |ui| {
            for sig in TimeSig::PRESETS {
                if ui.selectable_label(sig == first, sig.label()).clicked() {
                    chosen = Some(sig);
                }
            }
            ui.separator();
            // Any other: beats and note.
            let (mut beats, mut unit) = (first.beats as u32, first.unit as u32);
            ui.horizontal(|ui| {
                ui.label(RichText::new(tr("Otro")).color(TEXT_DIM).size(10.5));
                let a = ui.add(egui::DragValue::new(&mut beats).range(1..=32).speed(0.1));
                ui.label("/");
                let b = ui.add(egui::DragValue::new(&mut unit).range(1..=32).speed(0.05));
                if a.changed() || b.changed() {
                    chosen = Some(TimeSig::new(beats, unit));
                }
            });
        })
        .response;
    let hint = if changes {
        tr("Compás del principio de la canción. Cambia más adelante: clic derecho en la regla del Arrangement para ver o quitar los cambios")
    } else {
        tr("Compás de la canción (clic derecho en la regla del Arrangement para cambiarlo a partir de un compás)")
    };
    response.on_hover_text(hint);
    if let Some(sig) = chosen.filter(|&s| s != first) {
        app.set_meter(app.project.meter.with_change(0, sig));
    }
}

/// A boxed numeric readout like the tempo and position fields.
fn readout(ui: &mut egui::Ui, text: &str, width: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(width, 22.0), Sense::hover());
    ui.painter().rect_filled(rect, 2.0, theme::BG);
    ui.painter().text(rect.center(), Align2::CENTER_CENTER, text, egui::FontId::monospace(12.5), TEXT);
}

fn icon_button(ui: &mut egui::Ui, icon: &str, active: bool, active_color: Color32, hint: &str) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(vec2(28.0, 22.0), Sense::click());
    crate::widgets::name(&response, egui::WidgetType::Button, hint.split(" (").next().unwrap_or(hint));
    let fill = if active {
        active_color
    } else if response.hovered() {
        theme::CONTROL_HOVER
    } else {
        theme::CONTROL
    };
    ui.painter().rect_filled(rect, 2.0, fill);
    let color = if active { theme::text_on(active_color) } else { TEXT };
    match icon {
        "play" => widgets::play_triangle(ui.painter(), rect.center(), 10.0, color),
        "stop" => {
            ui.painter().rect_filled(egui::Rect::from_center_size(rect.center(), vec2(9.0, 9.0)), 1.0, color);
        }
        // A bar where recording starts (in) or stops (out), the recorded span beside it.
        "punch in" | "punch out" => {
            let c = rect.center();
            let x = if icon == "punch in" { c.x - 5.0 } else { c.x + 5.0 };
            ui.painter().line_segment([egui::pos2(x, c.y - 6.0), egui::pos2(x, c.y + 6.0)], egui::Stroke::new(2.0, color));
            let span = if icon == "punch in" { egui::Rect::from_min_max(egui::pos2(x + 3.0, c.y - 3.0), egui::pos2(x + 10.0, c.y + 3.0)) } else { egui::Rect::from_min_max(egui::pos2(x - 10.0, c.y - 3.0), egui::pos2(x - 3.0, c.y + 3.0)) };
            ui.painter().rect_filled(span, 1.0, color);
        }
        // A clip with notes in it.
        "capture" => {
            let c = rect.center();
            let clip = egui::Rect::from_center_size(c, vec2(14.0, 11.0));
            ui.painter().rect_stroke(clip, 1.5, egui::Stroke::new(1.2, color), egui::StrokeKind::Inside);
            for (x, y, w) in [(-4.5, -2.5, 4.0), (0.0, 0.5, 4.0), (2.0, 2.8, 3.0)] {
                ui.painter().line_segment([egui::pos2(c.x + x, c.y + y), egui::pos2(c.x + x + w, c.y + y)], egui::Stroke::new(1.6, color));
            }
        }
        other => {
            ui.painter().text(rect.center(), Align2::CENTER_CENTER, other, theme::body(), color);
        }
    }
    response.on_hover_text(hint)
}

pub fn show(app: &mut PulseApp, ui: &mut egui::Ui) {
    let playing = app.audio.is_playing();
    let position = app.audio.position();

    // Wraps onto a second row when the window is too narrow for everything.
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;

        // Tempo and launch settings.
        // With tempo automation, what plays now; moved by hand, it overrides it
        // (until «► Arrangement»), as any automated control.
        let automated = app.automation_state(engine::Target::Master, engine::model::Param::Tempo);
        let mut bpm = app.display_value(engine::Target::Master, engine::model::Param::Tempo) as f64;
        let hint = match automated {
            Some(false) => tr("Tempo: lo marca la automatización del Master. Moverlo a mano la anula hasta «► Arrangement»"),
            Some(true) => tr("Tempo puesto a mano: la automatización está anulada («► Arrangement» la reactiva)"),
            None => tr("Tempo (arrastra o escribe)"),
        };
        let tempo = ui
            .add_sized([74.0, 22.0], egui::DragValue::new(&mut bpm).range(20.0..=999.0).speed(0.2).fixed_decimals(2))
            .on_hover_text(hint);
        if tempo.changed() {
            app.set_param(engine::Target::Master, engine::model::Param::Tempo, bpm as f32);
        }
        if automated == Some(false) {
            crate::widgets::outline(ui.painter(), tempo.rect, theme::METER_RED);
        }
        ui.label(RichText::new("BPM").color(TEXT_DIM).size(10.5));
        meter_menu(app, ui);
        if icon_button(ui, "●", app.project.metronome, ACCENT, tr("Metrónomo")).clicked() {
            press(app, Transport::Metronome);
        }
        let options = quantize_options();
        let current = options
            .iter()
            .find(|(v, _)| *v == app.project.quantize)
            .map_or("?", |(_, l)| *l);
        let mut quantize = app.project.quantize;
        egui::ComboBox::from_id_salt("quantize")
            .selected_text(current)
            .width(82.0)
            .show_ui(ui, |ui| {
                for (value, label) in options {
                    ui.selectable_value(&mut quantize, value, label);
                }
            })
            .response
            .on_hover_text(tr("Cuantización de lanzamiento"));
        if quantize != app.project.quantize {
            app.project.quantize = quantize;
            app.audio.send(Command::SetQuantize(quantize));
        }

        ui.add_space(16.0);

        // Transport.
        // While counting in, the beats left instead of the position.
        let count_in = app.audio.state().map_or(0.0, |s| s.count_in());
        let count = app.project.meter.sig_at(position).count();
        let shown = if count_in > 0.0 { fill(tr("Cuenta {}"), &[&((count_in / count - 1e-9).ceil().max(1.0) as u32)]) } else { format_position(&app.project.meter, position) };
        readout(ui, &shown, 84.0);
        if icon_button(ui, "play", playing, PLAY, tr("Reproducir (Espacio)")).clicked() {
            if app.learn.on {
                app.touched(Control::Transport(Transport::Play));
            } else {
                app.audio.send(Command::Play);
            }
        }
        if icon_button(ui, "stop", false, ACCENT, tr("Parar (Espacio)")).clicked() {
            press(app, Transport::Stop);
        }
        let recording = app.is_arrangement_recording();
        if icon_button(ui, "●", recording, theme::METER_RED, tr("Grabar en el Arrangement las pistas armadas (si no hay ninguna, arma las seleccionadas) y, con «A» encendido, los controles que muevas como automatización (F9)")).clicked() {
            press(app, Transport::Record);
        }
        // Lit while there is something played to capture.
        let can = app.can_capture();
        let hint = if can { tr("Capturar MIDI: un clip con lo último que has tocado en la pista armada o seleccionada, aunque no grabaras (⇧⌘C)") } else { tr("Capturar MIDI: toca algo en la pista armada o seleccionada y luego pulsa aquí para quedártelo en un clip, aunque no grabaras (⇧⌘C)") };
        if icon_button(ui, "capture", can, theme::ACCENT, hint).clicked() {
            app.capture_midi();
        }
        let bars = app.settings.count_in_bars;
        let label = |b: u32| match b {
            0 => tr("Sin cuenta").to_string(),
            1 => tr("Cuenta 1 c.").to_string(),
            b => fill(tr("Cuenta {} c."), &[&b]),
        };
        let mut chosen = bars;
        let mut voice = app.settings.count_in_voice;
        egui::ComboBox::from_id_salt("count_in")
            .selected_text(label(bars))
            .width(84.0)
            .show_ui(ui, |ui| {
                for b in [0, 1, 2, 4] {
                    ui.selectable_value(&mut chosen, b, label(b));
                }
                ui.separator();
                ui.checkbox(&mut voice, tr("Con voz")).on_hover_text(tr("Una voz dice el número de cada tiempo durante la cuenta atrás, además del metrónomo"));
            })
            .response
            .on_hover_text(tr("Cuenta atrás: compases que suena el metrónomo antes de empezar a grabar"));
        if chosen != bars || voice != app.settings.count_in_voice {
            let mut next = app.settings.clone();
            next.count_in_bars = chosen;
            next.count_in_voice = voice;
            app.set_settings(next);
        }
        let armed = app.settings.automation_arm;
        let hint = if armed {
            tr("Armar automatización: encendido, al grabar se graban los controles que muevas. Clic para apagarlo")
        } else {
            tr("Armar automatización: apagado, al grabar no se graban los controles. Clic para encenderlo")
        };
        if icon_button(ui, "A", armed, theme::METER_RED, hint).clicked() {
            press(app, Transport::AutomationArm);
        }
        if icon_button(ui, "⟲", app.project.loop_enabled, ACCENT, tr("Loop del Arrangement")).clicked() {
            press(app, Transport::Loop);
        }
        readout(ui, &format_position(&app.project.meter, app.project.loop_start), 84.0);
        let loop_bars = bars_label(bars_between(&app.project.meter, app.project.loop_start, app.project.loop_end));
        let bars = loop_bars.trim_end_matches(" c.");
        readout(ui, &if bars == "1" { tr("1 c.").to_string() } else { fill(tr("{} c."), &[&bars]) }, 54.0);
        if icon_button(ui, "punch in", app.project.punch_in, theme::METER_RED, tr("Punch in: al grabar en el Arrangement, empieza a grabar en el inicio del loop (lo de antes solo suena)")).clicked() {
            app.project.punch_in = !app.project.punch_in;
        }
        if icon_button(ui, "punch out", app.project.punch_out, theme::METER_RED, tr("Punch out: al grabar en el Arrangement, deja de grabar en el final del loop (y sigue sonando)")).clicked() {
            app.project.punch_out = !app.project.punch_out;
        }

        ui.add_space(12.0);
        groove(app, ui);
        scale(app, ui);

        ui.add_space(12.0);
        let needed = app.back_to_arrangement_needed();
        if widgets::flat_button(ui, "► Arrangement", needed, vec2(104.0, 22.0))
            .on_hover_text(tr("Volver al Arrangement: las pistas dejan los clips de sesión y la automatización que hayas\nmovido a mano vuelve a funcionar"))
            .clicked()
        {
            app.back_to_arrangement();
        }

        ui.add_space(12.0);
        let keyboard = &app.keyboard;
        let label = if keyboard.enabled {
            fill(tr("Teclado {} · {}"), &[&crate::project::note_name(keyboard.base_note()), &keyboard.velocity])
        } else {
            tr("Teclado").to_string()
        };
        if widgets::flat_button(ui, &label, keyboard.enabled, vec2(if keyboard.enabled { 118.0 } else { 64.0 }, 22.0))
            .on_hover_text(tr("Teclado del ordenador como teclado MIDI (M)\nA S D F G H J K L: teclas blancas · W E T Y U O P: negras\nZ / X: octava · C / V: velocidad"))
            .clicked()
        {
            app.toggle_keyboard();
        }
        let voice_label = match (app.voice.enabled, app.voice.drums, app.voice.playing()) {
            (false, _, _) => tr("Voz").to_string(),
            (true, true, _) => match app.voice.last_hit() {
                Some(drum) => fill(tr("Voz · {}"), &[&drum.name()]),
                None => tr("Voz · …").to_string(),
            },
            (true, false, Some(pitch)) => fill(tr("Voz · {}"), &[&crate::project::note_name(pitch)]),
            (true, false, None) => tr("Voz · …").to_string(),
        };
        let voice = widgets::flat_button(ui, &voice_label, app.voice.enabled, vec2(if app.voice.enabled { 84.0 } else { 40.0 }, 22.0))
            .on_hover_text(tr("Tocar con la voz: canta, tararea o silba al micrófono y suena la pista seleccionada (o las armadas), nota a nota; graba como un teclado MIDI. Con escala en el proyecto, las notas desafinadas van a la escala. O haz beatbox y toca una batería. Usa auriculares.\nClic derecho: notas o batería, octava, acordes, seguir el tono y enseñar tus sonidos"));
        if voice.clicked() {
            app.toggle_voice();
        }
        voice.context_menu(|ui| {
            if ui.radio(!app.voice.drums, tr("Notas (cantar)")).clicked() {
                app.voice.drums = false;
                ui.close();
            }
            if ui.radio(app.voice.drums, tr("Batería (beatbox)")).on_hover_text(tr("«pum»: bombo · «pf» o «ka»: caja · «ts»: charles, en la pista seleccionada (una Drum Machine)")).clicked() {
                app.voice.drums = true;
                ui.close();
            }
            ui.separator();
            if app.voice.drums {
                use crate::beatbox::{Drum, TEACH};
                ui.label(tr("Enseñar tus sonidos"));
                for drum in Drum::ALL {
                    let taught = app.settings.beatbox.count(drum);
                    let label = format!("{} {}{}", drum.name(), drum.sound(), if taught > 0 { " ✓" } else { "" });
                    if ui.button(label).on_hover_text(fill(tr("Haz el sonido {} veces: desde entonces, ese sonido tuyo toca el {}"), &[&TEACH, &drum.name().to_lowercase()])).clicked() {
                        app.teach_drum(drum);
                        ui.close();
                    }
                }
                if !app.settings.beatbox.is_empty() && ui.button(tr("Olvidar lo enseñado")).clicked() {
                    app.forget_drums();
                    ui.close();
                }
                return;
            }
            ui.label(tr("Octava"));
            for (octave, label) in [(-2, tr("−2 (voz aguda → bajo)")), (-1, "−1"), (0, tr("Como suena")), (1, "+1"), (2, tr("+2 (voz grave → agudo)"))] {
                if ui.radio(app.voice.octave == octave, label).clicked() {
                    app.voice.octave = octave;
                    ui.close();
                }
            }
            ui.separator();
            ui.label(tr("Acordes"));
            use crate::voice_play::Chords;
            for (chords, label) in [(Chords::Off, tr("No (una nota)")), (Chords::Triads, tr("Tríadas")), (Chords::Sevenths, tr("Con séptima"))] {
                if ui.radio(app.voice.chords == chords, label).on_hover_text(tr("La nota que cantas es la raíz de su acorde en la escala del proyecto (sin escala, o fuera de ella, un acorde mayor)")).clicked() {
                    app.voice.chords = chords;
                    ui.close();
                }
            }
            ui.separator();
            ui.checkbox(&mut app.voice.bend, tr("Seguir el tono")).on_hover_text(tr("El vibrato y los deslizamientos de la voz mueven el pitch bend de la nota (hasta ±2 semitonos). Se oye en vivo; lo que se graba son las notas"));
        });
        let devices = app.midi.names.len();
        let midi_hint = if devices == 0 {
            tr("Ningún dispositivo MIDI conectado. Clic para volver a buscar.").to_string()
        } else {
            fill(tr("Entradas MIDI:\n{}\nClic para volver a buscar."), &[&app.midi.names.join("\n")])
        };
        if widgets::toggle(ui, devices > 0, "MIDI", theme::PLAY, vec2(40.0, 22.0)).on_hover_text(midi_hint).clicked() {
            app.rescan_midi();
        }
        let learn_hint = tr("Asignar controles MIDI: toca un control de Pulse y mueve un knob o pulsa un botón del teclado MIDI");
        if widgets::toggle(ui, app.learn.on, tr("Asignar"), ACCENT, vec2(60.0, 22.0)).on_hover_text(learn_hint).clicked() {
            app.toggle_learn();
        }

        // The view switch and meter at the right edge, if they fit after the rest
        // of the row; otherwise they follow on the next one.
        let right = 530.0 + if app.has_menu_bar() { 0.0 } else { 320.0 };
        // (In a wrapping row, what is left is up to the row's right edge.)
        if ui.max_rect().right() - ui.cursor().min.x < right {
            ui.end_row();
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            master_meter(ui, &mut app.meters);
            ui.add_space(8.0);
            crate::cpu_meter::show(app, ui);
            ui.add_space(8.0);
            let arrangement = app.view == View::Arrangement;
            if widgets::flat_button(ui, "Arrangement", arrangement, vec2(92.0, 22.0)).on_hover_text("Tab").clicked() {
                app.view = View::Arrangement;
            }
            if widgets::flat_button(ui, "Session", !arrangement, vec2(68.0, 22.0)).on_hover_text("Tab").clicked() {
                app.view = View::Session;
            }
            ui.add_space(8.0);
            // Without a system menu bar, the same menus inside the window.
            if !app.has_menu_bar() {
                in_app_menus(app, ui);
            }
            if widgets::toggle(ui, app.show_browser, "☰", theme::CONTROL_HOVER, vec2(24.0, 22.0))
                .on_hover_text(tr("Mostrar u ocultar el navegador"))
                .clicked()
            {
                app.show_browser = !app.show_browser;
            }
        });
    });
}

/// The master's meter: its level with the highest peak held (red, and held,
/// once it goes over 0 dBFS: the song clips), the peak in dB, and the song's
/// short-term loudness. A click clears the peak.
pub fn master_meter(ui: &mut egui::Ui, meters: &mut crate::app::Meters) {
    let hold = meters.master_hold;
    let over = hold > 1.0;
    let hold_db = 20.0 * hold.max(1e-6).log10();
    let lufs = match meters.master_lufs {
        Some(l) => format!("{} LUFS", crate::i18n::decimal(format!("{l:.1}"))),
        None => "— LUFS".to_string(),
    };
    // Right to left: the loudness, the peak, the meter.
    ui.label(RichText::new(lufs.clone()).size(10.5).color(TEXT)).on_hover_text(tr("Sonoridad a corto plazo: los últimos 3 s del master, en LUFS (como la mide el Asistente de mezcla y master)"));
    let peak_text = if hold <= 1e-6 { "—".to_string() } else { crate::i18n::decimal(format!("{hold_db:+.1}")) };
    let peak = ui.add(egui::Label::new(RichText::new(peak_text.clone()).size(10.5).strong().color(if over { theme::METER_RED } else { TEXT_DIM })).sense(Sense::click()));
    let (rect, meter) = ui.allocate_exact_size(vec2(70.0, 8.0), Sense::click());
    widgets::paint_horizontal_meter(ui.painter(), rect, meters.master);
    // The held peak: a tick, red over 0 dBFS (and the end of the meter lit).
    if hold > 1e-6 {
        let x = rect.left() + rect.width() * widgets::meter_position(hold);
        let color = if over { theme::METER_RED } else { TEXT };
        ui.painter().line_segment([egui::pos2(x - 1.0, rect.top()), egui::pos2(x - 1.0, rect.bottom())], egui::Stroke::new(2.0, color));
        if over {
            let clip = egui::Rect::from_min_max(egui::pos2(rect.right() - 4.0, rect.top() - 2.0), egui::pos2(rect.right(), rect.bottom() + 2.0));
            ui.painter().rect_filled(clip, 1.0, theme::METER_RED);
        }
    }
    let hint = if over {
        fill(tr("Pico del master: {} dBFS. ¡Ha pasado de 0 dB: la mezcla satura! Baja los faders o pon un limitador en el master. Clic para limpiarlo"), &[&peak_text])
    } else if hold > 1e-6 {
        fill(tr("Pico del master: {} dBFS (el más alto desde que lo limpiaste). Clic para limpiarlo"), &[&peak_text])
    } else {
        tr("Pico del master: se queda marcado el más alto, en rojo si pasa de 0 dBFS").to_string()
    };
    let label = format!("Medidor del master · pico {peak_text} dBFS · {lufs}");
    meter.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::ProgressIndicator, true, label.clone()));
    let clicked = meter.on_hover_text(hint.clone()).clicked() | peak.on_hover_text(hint).clicked();
    if clicked {
        meters.master_hold = 0.0;
    }
}

/// Record quantization and playback swing.
fn groove(app: &mut PulseApp, ui: &mut egui::Ui) {
    const RECORD_GRIDS: [(Option<f64>, &str); 7] = [
        (None, "Rec Q: Off"),
        (Some(1.0), "Rec Q: 1/4"),
        (Some(0.5), "Rec Q: 1/8"),
        (Some(1.0 / 3.0), "Rec Q: 1/8T"),
        (Some(0.25), "Rec Q: 1/16"),
        (Some(1.0 / 6.0), "Rec Q: 1/16T"),
        (Some(0.125), "Rec Q: 1/32"),
    ];
    let current = RECORD_GRIDS
        .iter()
        .find(|(g, _)| *g == app.project.record_quantize)
        .map_or("Rec Q", |(_, l)| *l);
    egui::ComboBox::from_id_salt("record_quantize")
        .selected_text(current)
        .width(92.0)
        .show_ui(ui, |ui| {
            for (grid, text) in RECORD_GRIDS {
                ui.selectable_value(&mut app.project.record_quantize, grid, text);
            }
        })
        .response
        .on_hover_text(tr("Cuantización al grabar: ajusta el inicio de las notas grabadas a esta rejilla"));

    let mut percent = app.project.swing * 100.0;
    let swing = ui
        .add_sized([62.0, 22.0], egui::DragValue::new(&mut percent).range(0.0..=100.0).speed(0.5).prefix("Swing ").suffix("%").fixed_decimals(0))
        .on_hover_text(tr("Swing al reproducir: retrasa los contratiempos. 100 % = shuffle de tresillo. No cambia las notas."));
    let mut grid = app.project.swing_grid;
    egui::ComboBox::from_id_salt("swing_grid")
        .selected_text(if grid == 0.5 { "1/8" } else { "1/16" })
        .width(48.0)
        .show_ui(ui, |ui| {
            ui.selectable_value(&mut grid, 0.5, "1/8");
            ui.selectable_value(&mut grid, 0.25, "1/16");
        });
    if swing.changed() || grid != app.project.swing_grid {
        app.project.swing = percent / 100.0;
        app.project.swing_grid = grid;
        app.audio.send(Command::SetSwing { amount: app.project.swing, grid });
    }
}

/// The project's key: chosen by hand, detected from its clips, or none.
fn scale(app: &mut PulseApp, ui: &mut egui::Ui) {
    use stems::key::Key;
    let label = app.project.key.map_or(tr("Escala").to_string(), |k| crate::i18n::music(&k.name()));
    widgets::field_menu_button(ui, &label, |ui| {
        ui.set_min_width(230.0);
        if ui.button(tr("Detectar en la canción")).on_hover_text(tr("Escucha las notas MIDI y el audio con una tonalidad clara")).clicked() {
            app.detect_key();
            ui.close();
        }
        let mut follow = app.settings.loops_follow_key;
        if ui
            .checkbox(&mut follow, tr("Ajustar los loops nuevos a la escala"))
            .on_hover_text(tr("Los audios que añadas se transponen a la escala del proyecto (su tonalidad sale del nombre, como «Pad_Am», o del sonido); las baterías no. Si el proyecto no tiene escala, toma la del primero"))
            .changed()
        {
            let settings = crate::settings::Settings { loops_follow_key: follow, ..app.settings.clone() };
            app.set_settings(settings);
        }
        ui.separator();
        if ui.selectable_label(app.project.key.is_none(), tr("Sin escala")).clicked() {
            app.set_key(None);
            ui.close();
        }
        ui.separator();
        for minor in [false, true] {
            ui.label(RichText::new(if minor { tr("Menores") } else { tr("Mayores") }).color(TEXT_DIM).size(10.5));
            egui::Grid::new(("keys", minor)).spacing(vec2(2.0, 2.0)).show(ui, |ui| {
                for (i, key) in Key::all().filter(|k| k.minor == minor).enumerate() {
                    let name = crate::i18n::music(&key.name());
                    let short = name.split(' ').next().unwrap_or(&name);
                    if ui.selectable_label(app.project.key == Some(key), short).on_hover_text(&name).clicked() {
                        app.set_key(Some(key));
                        ui.close();
                    }
                    if i % 6 == 5 {
                        ui.end_row();
                    }
                }
            });
        }
    });
}

pub fn status_bar(app: &mut PulseApp, ui: &mut egui::Ui) {
    ui.horizontal(|ui| {
        let text = match (&app.audio.error, &app.status) {
            (Some(error), _) => RichText::new(fill(tr("Sin audio: {}"), &[error])).color(theme::METER_RED),
            (None, Some(status)) => RichText::new(status).color(TEXT),
            (None, None) => RichText::new(crate::theme::keys(
                tr("Espacio: play/stop · Tab: Session/Arrangement · ⇧Tab: Clip/Dispositivos · M: teclado MIDI · F9: grabar · ⌘Z: deshacer · ⌘D: duplicar · Supr: borrar"),
            ))
            .color(TEXT_DIM),
        };
        ui.label(text.size(10.5));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| app.update_badge(ui));
    });
}

/// A transport button: picked for MIDI learn while assigning, otherwise pressed.
fn press(app: &mut PulseApp, action: Transport) {
    if app.learn.on {
        app.touched(Control::Transport(action));
    } else {
        app.transport(action);
    }
}

/// The menu bar's menus as buttons, where there is no system menu bar.
fn in_app_menus(app: &mut PulseApp, ui: &mut egui::Ui) {
    use crate::native_menu::{Item, MENUS};
    let ctx = ui.ctx().clone();
    let mut chosen = None;
    for (title, items) in MENUS.iter() {
        crate::widgets::menu_button(ui, crate::i18n::tr(*title), |ui| {
            for item in *items {
                match *item {
                    Item::Run(command, label, shortcut) => {
                        let label = crate::i18n::tr(label);
                        let label = if shortcut.is_empty() { label.to_string() } else { crate::theme::keys(&format!("{label}   ⌘{}", shortcut.to_uppercase().replace('⌃', "⌃⌘"))) };
                        if ui.add_enabled(app.command_enabled(command), egui::Button::new(label)).clicked() {
                            chosen = Some(command);
                            ui.close();
                        }
                    }
                    Item::Separator => {
                        ui.separator();
                    }
                    Item::Recent => {
                        crate::widgets::menu_button(ui, crate::i18n::tr("Abrir recientes"), |ui| {
                            for (i, path) in app.recent.iter().enumerate() {
                                let name = path.file_stem().map_or_else(|| path.display().to_string(), |s| s.to_string_lossy().into_owned());
                                if ui.button(name).on_hover_text(path.display().to_string()).clicked() {
                                    chosen = Some(crate::commands::Command::OpenRecent(i));
                                    ui.close();
                                }
                            }
                            if app.recent.is_empty() {
                                ui.label(crate::i18n::tr("Ningún proyecto reciente"));
                            }
                        });
                    }
                    Item::Templates => {
                        crate::widgets::menu_button(ui, crate::i18n::tr("Nuevo desde plantilla"), |ui| {
                            for (i, template) in app.templates.iter().enumerate() {
                                if i == crate::templates::BUILT_IN.len() {
                                    ui.separator();
                                }
                                if ui.button(template.shown()).clicked() {
                                    chosen = Some(crate::commands::Command::NewFromTemplate(i));
                                    ui.close();
                                }
                            }
                        });
                    }
                    Item::System(..) => {}
                }
            }
        });
    }
    if let Some(command) = chosen {
        app.run(command, &ctx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_and_lengths_count_the_song_s_bars() {
        let meter = Meter::new(TimeSig::new(6, 8)).with_change(2, TimeSig::COMMON);
        assert_eq!(format_position(&meter, 0.0), "1. 1. 1");
        assert_eq!(format_position(&meter, 1.75), "1. 2. 2", "6/8 counts dotted quarters");
        assert_eq!(format_position(&meter, 7.0), "3. 2. 1");
        assert_eq!(bars_label(bars_between(&meter, 0.0, 10.0)), "3 c.");
        assert_eq!(bars_label(bars_between(&meter, 0.0, 1.5)), "0,5 c.");
        assert_eq!(format_position(&Meter::COMMON, 5.5), "2. 2. 3");
    }

    /// The master's meter, with a mix that clips: its peak held in red with
    /// its dB, and the song's loudness next to it, until a click clears it.
    /// Pictures (`PULSE_SHOTS=dir`) of it clipping and after.
    #[test]
    fn the_master_meter_holds_what_clips_until_clicked() {
        let out = std::env::var_os("PULSE_SHOTS").map(std::path::PathBuf::from).unwrap_or_else(|| std::env::temp_dir().join("pulse-medidor"));
        std::fs::create_dir_all(&out).unwrap();
        let mut app = PulseApp::headless(crate::project::Project::empty());
        // The drop of the audit: +2.7 dBFS, -8.3 LUFS.
        app.meters.master = 10f32.powf(1.5 / 20.0);
        app.meters.master_hold = 10f32.powf(2.7 / 20.0);
        app.meters.master_lufs = Some(-8.3);
        let mut s = crate::produccion::Studio::new(app, out.clone());
        let meter = s.find("Medidor del master").expect("the master's meter");
        let label = s.seen.iter().find(|w| w.rect == meter).map(|w| w.text.clone()).unwrap();
        assert!(label.contains("pico +2,7 dBFS") && label.contains("-8,3 LUFS"), "{label}");
        assert!(s.has("+2,7") && s.has("-8,3 LUFS"));
        let around = egui::Rect::from_min_max(egui::pos2(meter.left() - 70.0, meter.top() - 10.0), egui::pos2(meter.right() + 90.0, meter.bottom() + 10.0));
        s.shot_of("medidor-satura", around);
        // The level falls; the peak stays.
        s.app.meters.master = 0.1;
        s.frames(30);
        assert!(s.app.meters.master_hold > 1.0);
        s.click_at(meter.center());
        assert_eq!(s.app.meters.master_hold, 0.0, "a click clears it");
        // A mix with headroom: -4.2 dBFS held, -10.1 LUFS.
        s.app.meters.master = 10f32.powf(-6.0 / 20.0);
        s.app.meters.master_hold = 10f32.powf(-4.2 / 20.0);
        s.app.meters.master_lufs = Some(-10.1);
        s.frames(3);
        assert!(s.has("-4,2") && s.has("-10,1 LUFS"));
        s.shot_of("medidor-con-margen", around);
    }

    /// «Con voz», in the count-in's menu, turns the spoken count on and off
    /// without changing the bars, and is kept with the preferences.
    #[test]
    fn the_count_in_menu_turns_its_voice_on() {
        let app = PulseApp::headless(crate::project::Project::empty());
        assert!(app.spoken_count().is_none());
        let mut s = crate::produccion::Studio::new(app, std::env::temp_dir().join("pulse-cuenta"));
        s.click("Sin cuenta");
        s.click("Cuenta 2 c.");
        assert_eq!((s.app.settings.count_in_bars, s.app.settings.count_in_voice), (2, false));
        s.click("Cuenta 2 c.");
        s.click("Con voz");
        assert_eq!((s.app.settings.count_in_bars, s.app.settings.count_in_voice), (2, true));
        let count = s.app.spoken_count().expect("the voice");
        assert_eq!(count.tongue(), engine::count::Tongue::Spanish);
        assert!(!count.word(4).is_empty());
        let saved = serde_json::to_string(&s.app.settings).unwrap();
        assert!(serde_json::from_str::<crate::settings::Settings>(&saved).unwrap().count_in_voice);
        if !s.has("Con voz") {
            s.click("Cuenta 2 c.");
        }
        s.click("Con voz");
        assert!(!s.app.settings.count_in_voice && s.app.spoken_count().is_none());
    }

    /// The transport and an Arrangement with a waltz that turns 7/8, to PNG:
    /// `PULSE_SHOTS=dir cargo test --release -p app meter_shots -- --ignored`.
    #[test]
    #[ignore]
    fn meter_shots() {
        let Some(dir) = std::env::var_os("PULSE_SHOTS").map(std::path::PathBuf::from) else { return };
        std::fs::create_dir_all(&dir).unwrap();
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let mut project = crate::project::Project::empty();
        project.meter = Meter::new(TimeSig::new(3, 4)).with_change(4, TimeSig::new(7, 8)).with_change(8, TimeSig::COMMON);
        project.loop_enabled = true;
        project.loop_end = 12.0;
        let mut app = PulseApp::headless(project);
        app.view = View::Arrangement;
        app.arrangement.pixels_per_beat = 30.0;
        let mut canvas = crate::offscreen::Canvas::default();
        let size = vec2(1400.0, 420.0);
        let input = || egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)), ..Default::default() };
        let mut output = None;
        for frame in 0..4 {
            ctx.set_pixels_per_point(2.0);
            output = Some(ctx.run_ui(input(), |ui| {
                egui::Panel::top("t").show(ui, |ui| show(&mut app, ui));
                egui::CentralPanel::default().show(ui, |ui| crate::arrangement::show(&mut app, ui));
            }));
            if frame < 3 {
                canvas.draw(&ctx, output.take().unwrap(), size, 2.0);
            }
        }
        canvas.draw(&ctx, output.unwrap(), size, 2.0).save_png(&dir.join("compases.png")).unwrap();
    }
}
