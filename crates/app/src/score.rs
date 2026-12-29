//! A lead sheet of the song. Its chords, sections and the melody of one MIDI
//! track go to a MusicXML file, which notation programs open; its chords bar
//! by bar go to a PDF to print. The melody is written as one voice, to the
//! nearest sixteenth.

use crate::app::PulseApp;
use crate::chord_track::SongChord;
use crate::i18n::{fill, music, tr};
use crate::project::Project;
use engine::meter::TimeSig;
use engine::model::{Clip, Note};
use std::path::Path;
use stems::chord::{Chord, Quality};
use stems::key::Key;

/// Ticks in a beat: a thirty-second note is one.
const TICKS: f64 = 8.0;
const EPS: f64 = 1e-6;
/// More bars than this are not written.
const MAX_BARS: i64 = 4000;

/// A note of the melody inside a bar, in ticks from the bar's start.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tone {
    pub at: u32,
    pub len: u32,
    pub pitch: u8,
    /// It comes tied from the bar before.
    pub tied: bool,
    /// It goes on into the next bar.
    pub ties: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Bar {
    pub sig: TimeSig,
    pub ticks: u32,
    /// The section that starts here (a song marker).
    pub section: Option<String>,
    /// Where the chord changes, in ticks; None is no chord.
    pub chords: Vec<(u32, Option<Chord>)>,
    pub tones: Vec<Tone>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Sheet {
    pub title: String,
    pub tempo: f64,
    pub key: Option<Key>,
    /// The name of the track the melody is from.
    pub melody: Option<String>,
    pub bars: Vec<Bar>,
}

/// One voice out of `notes`, in ticks: each to the nearest sixteenth, the
/// highest of those that start together, each cut where the next starts.
fn single_line(notes: &[Note]) -> Vec<(i64, i64, u8)> {
    let tick = |beat: f64| (beat * 4.0).round() as i64 * 2;
    let mut line: Vec<(i64, i64, u8)> = notes
        .iter()
        .map(|n| {
            let start = tick(n.start).max(0);
            (start, tick(n.start + n.length).max(start + 2), n.pitch)
        })
        .collect();
    line.sort_by_key(|&(start, _, pitch)| (start, std::cmp::Reverse(pitch)));
    line.dedup_by_key(|n| n.0);
    for i in 1..line.len() {
        line[i - 1].1 = line[i - 1].1.min(line[i].0);
    }
    line
}

/// Where the chord changes along the song (beats): a silence of a sixteenth
/// or more between two chords is a change to none.
fn changes(chords: &[SongChord], end: f64) -> Vec<(f64, Option<Chord>)> {
    let mut sorted: Vec<SongChord> = chords.iter().filter(|c| c.length > EPS && c.end() > EPS).copied().collect();
    sorted.sort_by(|a, b| a.start.total_cmp(&b.start));
    let mut out: Vec<(f64, Option<Chord>)> = Vec::new();
    for (i, c) in sorted.iter().enumerate() {
        if out.last().map(|l| l.1) != Some(Some(c.chord)) {
            out.push((c.start.max(0.0), Some(c.chord)));
        }
        let next = sorted.get(i + 1).map_or(end, |n| n.start);
        if next - c.end() >= 0.25 - EPS {
            out.push((c.end(), None));
        }
    }
    out
}

/// The sheet of `project`: its chords and sections, and the melody of track
/// `melody` if it is a MIDI track with notes on the Arrangement. None if the
/// song has neither chords nor melody.
pub fn sheet(project: &Project, title: &str, melody: Option<usize>) -> Option<Sheet> {
    let meter = &project.meter;
    let voice = melody.and_then(|t| project.tracks.get(t)).filter(|t| !t.is_audio() && !t.is_group() && !t.is_drums());
    let line = voice.map(|t| single_line(&crate::midi_file::arranged_notes(t))).unwrap_or_default();
    let melody_end = line.last().map_or(0.0, |n| n.1 as f64 / TICKS);
    let end = crate::chord_track::end(&project.chords).max(melody_end);
    if end <= EPS {
        return None;
    }
    let count = (meter.bar_at(end - EPS).0 + 1).clamp(1, MAX_BARS);
    let changes = changes(&project.chords, end);
    let mut bars = Vec::with_capacity(count as usize);
    for b in 0..count {
        let sig = meter.sig_at_bar(b);
        let from = (meter.bar_start(b) * TICKS).round() as i64;
        let ticks = ((sig.bar() * TICKS).round() as i64).max(1);
        let to = from + ticks;
        let mut chords: Vec<(u32, Option<Chord>)> = Vec::new();
        for &(beat, chord) in &changes {
            let at = (beat * TICKS).round() as i64;
            if at >= from && at < to {
                // Two changes on one tick: the later one stays.
                chords.retain(|c| c.0 != (at - from) as u32);
                chords.push(((at - from) as u32, chord));
            }
        }
        let tones = line
            .iter()
            .filter(|n| n.1 > from && n.0 < to)
            .map(|n| {
                let (a, e) = (n.0.max(from), n.1.min(to));
                Tone { at: (a - from) as u32, len: (e - a) as u32, pitch: n.2, tied: n.0 < from, ties: n.1 > to }
            })
            .collect();
        let names: Vec<&str> = project.markers.iter().filter(|m| meter.bar_at(m.beat.max(0.0) + EPS).0 == b).map(|m| m.name.trim()).filter(|n| !n.is_empty()).collect();
        let section = (!names.is_empty()).then(|| names.join(" / "));
        bars.push(Bar { sig, ticks: ticks as u32, section, chords, tones });
    }
    Some(Sheet { title: title.to_string(), tempo: project.tempo, key: project.key, melody: voice.filter(|_| !line.is_empty()).map(|t| t.name.clone()), bars })
}

// ----- Writing music -------------------------------------------------------------------

/// Note values, longest first: ticks, MusicXML name, dotted.
const VALUES: [(u32, &str, bool); 10] = [
    (32, "whole", false),
    (24, "half", true),
    (16, "half", false),
    (12, "quarter", true),
    (8, "quarter", false),
    (6, "eighth", true),
    (4, "eighth", false),
    (3, "16th", true),
    (2, "16th", false),
    (1, "32nd", false),
];

/// Whether a value of `d` ticks may start `p` ticks into the bar: on a
/// division of its own size, so that the beat stays readable.
fn fits(d: u32, p: u32, compound: bool) -> bool {
    if compound {
        // Dotted beats of twelve ticks.
        return match d {
            32 | 16 => false,
            24 => p % 24 == 0,
            12 => p % 12 == 0,
            8 => p % 12 == 0 || p % 12 == 4,
            6 => p % 6 == 0,
            4 => p % 4 == 0,
            3 | 2 => p % 2 == 0,
            _ => true,
        };
    }
    match d {
        // A bar of 4/4 from its start, and only that.
        32 => p % 32 == 0,
        24 => p % 16 == 0,
        16 => p % 8 == 0,
        12 | 8 => p % 4 == 0,
        // Shorter ones stay inside their beat.
        6 | 4 | 2 => p % 2 == 0 && p % 8 + d <= 8,
        3 => p % 4 == 0,
        _ => true,
    }
}

/// `len` ticks from `at`, as note values to tie: (start, index in `VALUES`).
fn pieces(at: u32, len: u32, compound: bool) -> Vec<(u32, usize)> {
    let (mut p, end) = (at, at + len);
    let mut out = Vec::new();
    while p < end {
        let i = VALUES.iter().position(|&(d, _, _)| d <= end - p && fits(d, p, compound)).unwrap_or(VALUES.len() - 1);
        out.push((p, i));
        p += VALUES[i].0;
    }
    out
}

/// The key's signature in fifths: sharps above zero, flats below.
fn fifths(key: Option<Key>) -> i32 {
    let Some(key) = key else { return 0 };
    let major = if key.minor { (key.tonic + 3) % 12 } else { key.tonic % 12 };
    match major {
        0 => 0,
        7 => 1,
        2 => 2,
        9 => 3,
        4 => 4,
        11 => 5,
        6 => if key.minor { -6 } else { 6 },
        1 => -5,
        8 => -4,
        3 => -3,
        10 => -2,
        _ => -1,
    }
}

/// What the signature makes of each letter (C first… B): 1 sharp, -1 flat.
fn signature(fifths: i32) -> [i32; 7] {
    // Index of C D E F G A B.
    const SHARPS: [usize; 7] = [3, 0, 4, 1, 5, 2, 6];
    const FLATS: [usize; 7] = [6, 2, 5, 1, 4, 0, 3];
    let mut out = [0; 7];
    for &i in SHARPS.iter().take(fifths.max(0) as usize) {
        out[i] = 1;
    }
    for &i in FLATS.iter().take((-fifths).max(0) as usize) {
        out[i] = -1;
    }
    out
}

/// A pitch class as the key writes it: letter and alteration.
fn spell(class: u8, key: Option<Key>) -> (char, i32) {
    let name = stems::key::note_name(class, key);
    let alter = if name.ends_with('#') { 1 } else if name.ends_with('b') { -1 } else { 0 };
    let letter = match name.trim_end_matches(['#', 'b']) {
        "Do" => 'C',
        "Re" => 'D',
        "Mi" => 'E',
        "Fa" => 'F',
        "Sol" => 'G',
        "La" => 'A',
        _ => 'B',
    };
    (letter, alter)
}

fn letter_index(letter: char) -> usize {
    "CDEFGAB".find(letter).unwrap_or(0)
}

fn kind(quality: Quality) -> &'static str {
    match quality {
        Quality::Major => "major",
        Quality::Minor => "minor",
        Quality::Diminished => "diminished",
        Quality::Augmented => "augmented",
        Quality::Sus2 => "suspended-second",
        Quality::Sus4 => "suspended-fourth",
        Quality::Seventh => "dominant",
        Quality::Major7 => "major-seventh",
        Quality::Minor7 => "minor-seventh",
        Quality::HalfDiminished => "half-diminished",
    }
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn harmony(out: &mut String, chord: Option<Chord>, key: Option<Key>, offset: u32) {
    let step = |out: &mut String, tag: &str, class: u8| {
        let (letter, alter) = spell(class, key);
        out.push_str(&format!("<{tag}><{tag}-step>{letter}</{tag}-step>"));
        if alter != 0 {
            out.push_str(&format!("<{tag}-alter>{alter}</{tag}-alter>"));
        }
        out.push_str(&format!("</{tag}>"));
    };
    out.push_str("      <harmony>");
    match chord {
        Some(chord) => {
            step(out, "root", chord.root);
            out.push_str(&format!("<kind text=\"{}\">{}</kind>", escape(chord.quality.suffix()), kind(chord.quality)));
            if let Some(bass) = chord.bass {
                step(out, "bass", bass);
            }
        }
        None => out.push_str("<root><root-step>C</root-step></root><kind text=\"N.C.\">none</kind>"),
    }
    if offset > 0 {
        out.push_str(&format!("<offset>{offset}</offset>"));
    }
    out.push_str("</harmony>\n");
}

/// The sheet as MusicXML 4.0 (one part, one voice).
pub fn musicxml(sheet: &Sheet) -> String {
    let fifths = fifths(sheet.key);
    let signature = signature(fifths);
    let pitches: Vec<u8> = sheet.bars.iter().flat_map(|b| b.tones.iter().map(|t| t.pitch)).collect();
    // A low melody (most of it under the G below middle C) reads in bass clef.
    let low = !pitches.is_empty() && pitches.iter().filter(|&&p| p < 55).count() * 2 > pitches.len();
    let mut out = String::new();
    out.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    out.push_str("<!DOCTYPE score-partwise PUBLIC \"-//Recordare//DTD MusicXML 4.0 Partwise//EN\" \"http://www.musicxml.org/dtds/partwise.dtd\">\n");
    out.push_str("<score-partwise version=\"4.0\">\n");
    out.push_str(&format!("  <work><work-title>{}</work-title></work>\n", escape(&sheet.title)));
    out.push_str("  <identification><encoding><software>Pulse</software></encoding></identification>\n");
    out.push_str(&format!("  <part-list><score-part id=\"P1\"><part-name>{}</part-name></score-part></part-list>\n", escape(sheet.melody.as_deref().unwrap_or(""))));
    out.push_str("  <part id=\"P1\">\n");
    let mut sig_before: Option<TimeSig> = None;
    for (b, bar) in sheet.bars.iter().enumerate() {
        out.push_str(&format!("    <measure number=\"{}\">\n", b + 1));
        if b == 0 || sig_before != Some(bar.sig) {
            out.push_str("      <attributes>");
            if b == 0 {
                out.push_str(&format!("<divisions>{}</divisions><key><fifths>{fifths}</fifths>", TICKS as u32));
                if let Some(key) = sheet.key {
                    out.push_str(if key.minor { "<mode>minor</mode>" } else { "<mode>major</mode>" });
                }
                out.push_str("</key>");
            }
            out.push_str(&format!("<time><beats>{}</beats><beat-type>{}</beat-type></time>", bar.sig.beats, bar.sig.unit));
            if b == 0 {
                out.push_str(if low { "<clef><sign>F</sign><line>4</line></clef>" } else { "<clef><sign>G</sign><line>2</line></clef>" });
            }
            out.push_str("</attributes>\n");
        }
        sig_before = Some(bar.sig);
        if b == 0 {
            let tempo = (sheet.tempo * 100.0).round() / 100.0;
            out.push_str(&format!("      <direction placement=\"above\"><direction-type><metronome><beat-unit>quarter</beat-unit><per-minute>{tempo}</per-minute></metronome></direction-type><sound tempo=\"{tempo}\"/></direction>\n"));
        }
        if let Some(section) = &bar.section {
            out.push_str(&format!("      <direction placement=\"above\"><direction-type><rehearsal>{}</rehearsal></direction-type></direction>\n", escape(section)));
        }
        let chords_in = |out: &mut String, from: u32, to: u32| {
            for &(at, chord) in bar.chords.iter().filter(|c| c.0 >= from && c.0 < to) {
                harmony(out, chord, sheet.key, at - from);
            }
        };
        if bar.tones.is_empty() {
            chords_in(&mut out, 0, bar.ticks);
            out.push_str(&format!("      <note><rest measure=\"yes\"/><duration>{}</duration><voice>1</voice></note>\n", bar.ticks));
        } else {
            // What each letter of each octave is now: a bar keeps its accidentals.
            let mut written: std::collections::HashMap<(char, i32), i32> = std::collections::HashMap::new();
            let compound = bar.sig.compound();
            let mut at = 0;
            let mut spans: Vec<(u32, u32, Option<Tone>)> = Vec::new();
            for tone in &bar.tones {
                if tone.at > at {
                    spans.push((at, tone.at - at, None));
                }
                spans.push((tone.at, tone.len, Some(*tone)));
                at = tone.at + tone.len;
            }
            if at < bar.ticks {
                spans.push((at, bar.ticks - at, None));
            }
            for (start, len, tone) in spans {
                let parts = pieces(start, len, compound);
                for (i, &(p, value)) in parts.iter().enumerate() {
                    let (ticks, name, dotted) = VALUES[value];
                    chords_in(&mut out, p, p + ticks);
                    out.push_str("      <note>");
                    let mut notations = String::new();
                    let mut accidental = None;
                    match tone {
                        Some(tone) => {
                            let (letter, alter) = spell(tone.pitch % 12, sheet.key);
                            let octave = tone.pitch as i32 / 12 - 1;
                            out.push_str(&format!("<pitch><step>{letter}</step>"));
                            if alter != 0 {
                                out.push_str(&format!("<alter>{alter}</alter>"));
                            }
                            out.push_str(&format!("<octave>{octave}</octave></pitch><duration>{ticks}</duration>"));
                            let (stop, start) = (i > 0 || tone.tied, i + 1 < parts.len() || tone.ties);
                            for (on, kind) in [(stop, "stop"), (start, "start")] {
                                if on {
                                    out.push_str(&format!("<tie type=\"{kind}\"/>"));
                                    notations.push_str(&format!("<tied type=\"{kind}\"/>"));
                                }
                            }
                            let now = written.entry((letter, octave)).or_insert(signature[letter_index(letter)]);
                            // A note tied from the bar before keeps its accidental
                            // without it being the new bar's: the next one says it again.
                            let carried = tone.tied && i == 0;
                            if *now != alter && !stop {
                                accidental = Some(match alter {
                                    1 => "sharp",
                                    -1 => "flat",
                                    _ => "natural",
                                });
                            }
                            if !carried {
                                *now = alter;
                            }
                        }
                        None => out.push_str(&format!("<rest/><duration>{ticks}</duration>")),
                    }
                    out.push_str(&format!("<voice>1</voice><type>{name}</type>"));
                    if dotted {
                        out.push_str("<dot/>");
                    }
                    if let Some(accidental) = accidental {
                        out.push_str(&format!("<accidental>{accidental}</accidental>"));
                    }
                    if !notations.is_empty() {
                        out.push_str(&format!("<notations>{notations}</notations>"));
                    }
                    out.push_str("</note>\n");
                }
            }
        }
        if b + 1 == sheet.bars.len() {
            out.push_str("      <barline location=\"right\"><bar-style>light-heavy</bar-style></barline>\n");
        }
        out.push_str("    </measure>\n");
    }
    out.push_str("  </part>\n</score-partwise>\n");
    out
}

// ----- The chords on paper -------------------------------------------------------------

/// A4, in points.
const PAGE: (f32, f32) = (595.0, 842.0);
const MARGIN: f32 = 48.0;
/// Bars on a line.
const PER_LINE: usize = 4;
const LINE_HEIGHT: f32 = 30.0;

/// Text as a PDF string in WinAnsi: what it cannot write becomes «?».
fn pdf_text(text: &str) -> String {
    let mut out = String::from("(");
    for c in text.chars() {
        let byte = match c {
            '(' | ')' | '\\' => {
                out.push('\\');
                c as u32
            }
            ' '..='~' => c as u32,
            '\u{a0}'..='\u{ff}' => c as u32,
            '–' => 0x96,
            '—' => 0x97,
            '‘' => 0x91,
            '’' => 0x92,
            '“' => 0x93,
            '”' => 0x94,
            '…' => 0x85,
            '€' => 0x80,
            '♭' => 'b' as u32,
            '♯' => '#' as u32,
            _ => '?' as u32,
        };
        if byte < 0x80 {
            out.push(byte as u8 as char);
        } else {
            out.push_str(&format!("\\{byte:03o}"));
        }
    }
    out.push(')');
    out
}

/// About how wide `text` is in Helvetica at `size` points.
fn width(text: &str, size: f32, bold: bool) -> f32 {
    let em: f32 = text
        .chars()
        .map(|c| match c {
            'i' | 'j' | 'l' | 'I' | '.' | ',' | ':' | '/' | ' ' | '\'' | '°' => 0.3,
            'm' | 'M' | 'W' | 'w' | '%' => 0.86,
            'A'..='Z' => 0.72,
            _ => 0.56,
        })
        .sum();
    em * size * if bold { 1.06 } else { 1.0 }
}

struct Pen {
    pages: Vec<String>,
}

impl Pen {
    fn text(&mut self, bold: bool, size: f32, gray: f32, x: f32, y: f32, text: &str) {
        let page = self.pages.last_mut().unwrap();
        page.push_str(&format!("BT /F{} {size:.1} Tf {gray:.2} g {x:.1} {y:.1} Td {} Tj ET\n", if bold { 2 } else { 1 }, pdf_text(text)));
    }

    fn line(&mut self, x: f32, from: f32, to: f32, thick: f32) {
        let page = self.pages.last_mut().unwrap();
        page.push_str(&format!("{thick:.1} w 0 G {x:.1} {from:.1} m {x:.1} {to:.1} l S\n"));
    }
}

/// What a chord is called on paper, as the interface names it.
fn chord_label(chord: Option<Chord>, key: Option<Key>) -> String {
    chord.map_or("N.C.".to_string(), |c| music(&c.name_in(key)))
}

/// The sheet's chords bar by bar, four bars a line, as a PDF: its sections
/// start a line and are named over it, and a bar that keeps the chord of the
/// one before says so with «%».
pub fn chord_pdf(sheet: &Sheet) -> Vec<u8> {
    let mut pen = Pen { pages: vec![String::new()] };
    let mut y = PAGE.1 - MARGIN - 20.0;
    pen.text(true, 20.0, 0.0, MARGIN, y, &sheet.title);
    let mut facts = Vec::new();
    if let Some(key) = sheet.key {
        facts.push(music(&key.name()));
    }
    facts.push(format!("{} BPM", (sheet.tempo * 10.0).round() / 10.0));
    if let Some(first) = sheet.bars.first() {
        facts.push(first.sig.label());
    }
    y -= 18.0;
    pen.text(false, 10.0, 0.35, MARGIN, y, &facts.join("  ·  "));
    y -= 14.0;

    // Lines of bars: a section starts one.
    let mut lines: Vec<Vec<usize>> = Vec::new();
    for (b, bar) in sheet.bars.iter().enumerate() {
        match lines.last_mut() {
            Some(line) if line.len() < PER_LINE && bar.section.is_none() => line.push(b),
            _ => lines.push(vec![b]),
        }
    }
    let bar_width = (PAGE.0 - 2.0 * MARGIN) / PER_LINE as f32;
    let mut sounding = false;
    for line in lines {
        let section = sheet.bars[line[0]].section.clone();
        let needs = LINE_HEIGHT + 22.0 + if section.is_some() { 16.0 } else { 0.0 };
        if y - needs < MARGIN {
            pen.pages.push(String::new());
            y = PAGE.1 - MARGIN;
        }
        if let Some(section) = &section {
            y -= 18.0;
            pen.text(true, 11.0, 0.0, MARGIN, y, section);
            y += 2.0;
        }
        y -= 22.0 + LINE_HEIGHT;
        for (i, &b) in line.iter().enumerate() {
            let bar = &sheet.bars[b];
            let x = MARGIN + i as f32 * bar_width;
            pen.line(x, y, y + LINE_HEIGHT, 0.8);
            let changed = b > 0 && sheet.bars[b - 1].sig != bar.sig;
            if i == 0 || changed {
                let label = if changed { format!("{}  ·  {}", b + 1, bar.sig.label()) } else { (b + 1).to_string() };
                pen.text(false, 7.0, 0.45, x + 2.0, y + LINE_HEIGHT + 3.0, &label);
            }
            if bar.chords.is_empty() {
                if sounding {
                    pen.text(false, 13.0, 0.45, x + bar_width / 2.0 - 5.0, y + 9.0, "%");
                }
                continue;
            }
            // Each chord where it falls in the bar, moved as little as it takes
            // not to run into the next or out of the bar; smaller if they don't fit.
            let labels: Vec<String> = bar.chords.iter().map(|&(_, chord)| chord_label(chord, sheet.key)).collect();
            let mut size: f32 = 15.0;
            let places = loop {
                let widths: Vec<f32> = labels.iter().map(|l| width(l, size, true)).collect();
                let mut places: Vec<f32> = Vec::with_capacity(labels.len());
                let mut free = x + 6.0;
                for (i, &(at, _)) in bar.chords.iter().enumerate() {
                    let wanted = x + 6.0 + at as f32 / bar.ticks.max(1) as f32 * (bar_width - 8.0);
                    places.push(wanted.max(free));
                    free = places[i] + widths[i] + 5.0;
                }
                let mut limit = x + bar_width - 4.0;
                for i in (0..places.len()).rev() {
                    places[i] = places[i].min(limit - widths[i]);
                    limit = places[i] - 5.0;
                }
                if places[0] >= x + 4.0 || size <= 7.0 {
                    break places;
                }
                size -= 1.0;
            };
            for (i, &(_, chord)) in bar.chords.iter().enumerate() {
                pen.text(chord.is_some(), size, if chord.is_some() { 0.0 } else { 0.45 }, places[i], y + 9.0, &labels[i]);
                sounding = chord.is_some();
            }
        }
        let last = *line.last().unwrap() + 1 == sheet.bars.len();
        let right = MARGIN + line.len() as f32 * bar_width;
        pen.line(right, y, y + LINE_HEIGHT, if last { 2.2 } else { 0.8 });
        if last {
            pen.line(right - 3.5, y, y + LINE_HEIGHT, 0.8);
        }
    }
    let count = pen.pages.len();
    if count > 1 {
        for (i, page) in pen.pages.iter_mut().enumerate() {
            page.push_str(&format!("BT /F1 8.0 Tf 0.45 g {:.1} {:.1} Td {} Tj ET\n", PAGE.0 / 2.0 - 8.0, MARGIN / 2.0, pdf_text(&format!("{} / {count}", i + 1))));
        }
    }
    pdf(&pen.pages)
}

/// A PDF of `pages` (each its drawing commands), with Helvetica as F1 and
/// Helvetica-Bold as F2.
fn pdf(pages: &[String]) -> Vec<u8> {
    let mut objects: Vec<String> = Vec::new();
    let kids: Vec<String> = (0..pages.len()).map(|i| format!("{} 0 R", 5 + 2 * i)).collect();
    objects.push("<< /Type /Catalog /Pages 2 0 R >>".into());
    objects.push(format!("<< /Type /Pages /Kids [{}] /Count {} >>", kids.join(" "), pages.len()));
    objects.push("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>".into());
    objects.push("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica-Bold /Encoding /WinAnsiEncoding >>".into());
    for (i, page) in pages.iter().enumerate() {
        objects.push(format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {} {}] /Resources << /Font << /F1 3 0 R /F2 4 0 R >> >> /Contents {} 0 R >>", PAGE.0, PAGE.1, 6 + 2 * i));
        objects.push(format!("<< /Length {} >>\nstream\n{page}endstream", page.len()));
    }
    let mut out = String::from("%PDF-1.4\n");
    let mut offsets = Vec::with_capacity(objects.len());
    for (i, object) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.push_str(&format!("{} 0 obj\n{object}\nendobj\n", i + 1));
    }
    let xref = out.len();
    out.push_str(&format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1));
    for offset in offsets {
        out.push_str(&format!("{offset:010} 00000 n \n"));
    }
    out.push_str(&format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objects.len() + 1));
    out.into_bytes()
}

// ----- From the app --------------------------------------------------------------------

impl PulseApp {
    /// The track whose melody the score takes: the selected one, if it is a
    /// MIDI track (not drums) with notes on the Arrangement.
    fn melody_track(&self) -> Option<usize> {
        let engine::Target::Track(t) = self.selected_target else { return None };
        let track = self.project.tracks.get(t)?;
        let plays = track.arrangement.iter().any(|p| matches!(&p.clip, Clip::Midi(m) if !m.muted && !m.notes.is_empty()));
        (!track.is_audio() && !track.is_group() && !track.is_drums() && plays).then_some(t)
    }

    /// Writes the song's score (the selected track's melody, the chords and
    /// the sections) to `path` as MusicXML.
    pub fn write_score(&mut self, path: &Path) {
        let Some(sheet) = sheet(&self.project, &self.file_name(), self.melody_track()) else {
            self.status = Some(tr("No hay acordes ni melodía que escribir: pon acordes en la pista de acordes o selecciona una pista MIDI con notas en el Arrangement").into());
            return;
        };
        let file = path.file_name().map_or(String::new(), |n| n.to_string_lossy().into_owned());
        self.status = Some(match crate::store::write_atomic(path, musicxml(&sheet).as_bytes()) {
            Ok(()) => match &sheet.melody {
                Some(track) => fill(tr("Partitura guardada en «{}», con la melodía de «{}»"), &[&file, track]),
                None => fill(tr("Partitura guardada en «{}», solo con los acordes: selecciona una pista MIDI para llevar su melodía"), &[&file]),
            },
            Err(e) => fill(tr("No se pudo guardar la partitura: {}"), &[&e]),
        });
    }

    /// Asks where, and writes the score there.
    pub fn export_score(&mut self) {
        if sheet(&self.project, "", self.melody_track()).is_none() {
            self.status = Some(tr("No hay acordes ni melodía que escribir: pon acordes en la pista de acordes o selecciona una pista MIDI con notas en el Arrangement").into());
            return;
        }
        let dialog = rfd::FileDialog::new().add_filter("MusicXML", &["musicxml"]).set_file_name(format!("{}.musicxml", self.file_name()));
        let Some(path) = crate::files::save_file(dialog) else { return };
        self.write_score(&path);
    }

    /// Writes the song's chords, bar by bar, to `path` as a PDF.
    pub fn write_chord_sheet(&mut self, path: &Path) {
        let Some(sheet) = sheet(&self.project, &self.file_name(), None).filter(|_| !self.project.chords.is_empty()) else {
            self.status = Some(tr("La canción no tiene acordes: ponlos en la pista de acordes").into());
            return;
        };
        let file = path.file_name().map_or(String::new(), |n| n.to_string_lossy().into_owned());
        self.status = Some(match crate::store::write_atomic(path, &chord_pdf(&sheet)) {
            Ok(()) => fill(tr("Hoja de acordes guardada en «{}»"), &[&file]),
            Err(e) => fill(tr("No se pudo guardar la hoja de acordes: {}"), &[&e]),
        });
    }

    /// Asks where, and writes the chord sheet there.
    pub fn export_chord_sheet(&mut self) {
        if self.project.chords.is_empty() {
            self.status = Some(tr("La canción no tiene acordes: ponlos en la pista de acordes").into());
            return;
        }
        let dialog = rfd::FileDialog::new().add_filter("PDF", &["pdf"]).set_file_name(format!("{}.pdf", self.file_name()));
        let Some(path) = crate::files::save_file(dialog) else { return };
        self.write_chord_sheet(&path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::{SongMarker, Track};
    use engine::model::{ArrangementClip, InstrumentKind, MidiClip};

    fn note(start: f64, length: f64, pitch: u8) -> Note {
        Note { start, length, pitch, velocity: 0.8, chance: 1.0 }
    }

    fn chord(start: f64, length: f64, root: u8, quality: Quality) -> SongChord {
        SongChord { start, length, chord: Chord::new(root, quality) }
    }

    /// A song with `notes` on its first track and `chords` on the chord track.
    fn song(notes: Vec<Note>, chords: Vec<SongChord>) -> Project {
        let mut project = Project::empty();
        project.tracks.clear();
        let mut track = Track::new("Voz", [200, 200, 200], InstrumentKind::Synth(Default::default()));
        if !notes.is_empty() {
            let length = notes.iter().map(|n| n.start + n.length).fold(4.0, f64::max).ceil();
            let mut clip = MidiClip::new("Melodía", length, [200, 200, 200]);
            clip.notes = notes;
            track.arrangement.push(ArrangementClip { start: 0.0, length, clip: Clip::Midi(clip) });
        }
        project.tracks.push(track);
        project.chords = chords;
        project
    }

    fn count(text: &str, what: &str) -> usize {
        text.matches(what).count()
    }

    #[test]
    fn a_song_with_nothing_has_no_sheet() {
        assert!(sheet(&song(vec![], vec![]), "x", Some(0)).is_none());
    }

    #[test]
    fn chords_fall_on_their_bars_and_a_gap_is_no_chord() {
        let project = song(vec![], vec![chord(0.0, 4.0, 0, Quality::Major), chord(4.0, 2.0, 9, Quality::Minor), chord(6.0, 2.0, 5, Quality::Major), chord(12.0, 4.0, 7, Quality::Seventh)]);
        let sheet = sheet(&project, "Canción", None).unwrap();
        assert_eq!(sheet.bars.len(), 4);
        assert_eq!(sheet.bars[0].chords, vec![(0, Some(Chord::new(0, Quality::Major)))]);
        assert_eq!(sheet.bars[1].chords, vec![(0, Some(Chord::new(9, Quality::Minor))), (16, Some(Chord::new(5, Quality::Major)))]);
        // Nothing sounds over the third bar.
        assert_eq!(sheet.bars[2].chords, vec![(0, None)]);
        assert_eq!(sheet.bars[3].chords, vec![(0, Some(Chord::new(7, Quality::Seventh)))]);
        assert!(sheet.melody.is_none());
    }

    #[test]
    fn the_same_chord_twice_in_a_row_is_written_once() {
        let project = song(vec![], vec![chord(0.0, 4.0, 0, Quality::Major), chord(4.0, 4.0, 0, Quality::Major)]);
        let sheet = sheet(&project, "x", None).unwrap();
        assert!(sheet.bars[1].chords.is_empty());
    }

    #[test]
    fn the_melody_is_one_voice_to_the_sixteenth() {
        // A chord of two notes, the top one late by a hair, then a note that
        // starts before the first ends.
        let project = song(vec![note(0.0, 2.0, 60), note(0.02, 2.0, 67), note(1.0, 1.0, 69)], vec![]);
        let sheet = sheet(&project, "x", Some(0)).unwrap();
        assert_eq!(sheet.melody.as_deref(), Some("Voz"));
        let tones = &sheet.bars[0].tones;
        assert_eq!(tones.len(), 2);
        assert_eq!((tones[0].at, tones[0].len, tones[0].pitch), (0, 8, 67));
        assert_eq!((tones[1].at, tones[1].len, tones[1].pitch), (8, 8, 69));
    }

    #[test]
    fn a_note_across_the_bar_line_is_tied() {
        let project = song(vec![note(3.0, 2.0, 64)], vec![]);
        let sheet = sheet(&project, "x", Some(0)).unwrap();
        assert_eq!(sheet.bars.len(), 2);
        assert_eq!(sheet.bars[0].tones, vec![Tone { at: 24, len: 8, pitch: 64, tied: false, ties: true }]);
        assert_eq!(sheet.bars[1].tones, vec![Tone { at: 0, len: 8, pitch: 64, tied: true, ties: false }]);
        let xml = musicxml(&sheet);
        assert_eq!(count(&xml, "<tie type=\"start\"/>"), 1);
        assert_eq!(count(&xml, "<tie type=\"stop\"/>"), 1);
    }

    #[test]
    fn drums_and_audio_give_no_melody() {
        let mut project = song(vec![note(0.0, 1.0, 36)], vec![chord(0.0, 4.0, 0, Quality::Major)]);
        project.tracks[0].instrument = InstrumentKind::DrumMachine(Default::default());
        let sheet = sheet(&project, "x", Some(0)).unwrap();
        assert!(sheet.melody.is_none());
        assert!(sheet.bars[0].tones.is_empty());
    }

    #[test]
    fn every_bar_of_the_score_is_full() {
        // Awkward lengths and starts: every bar's values must add up to it.
        let notes = vec![note(0.25, 0.5, 60), note(1.0, 1.75, 62), note(3.5, 3.25, 64), note(7.75, 0.25, 65), note(9.0, 5.0, 67)];
        let mut project = song(notes, vec![chord(0.0, 16.0, 0, Quality::Major)]);
        for sig in [TimeSig::COMMON, TimeSig { beats: 3, unit: 4 }, TimeSig { beats: 6, unit: 8 }, TimeSig { beats: 7, unit: 8 }] {
            project.meter = engine::meter::Meter::new(sig);
            let sheet = sheet(&project, "x", Some(0)).unwrap();
            let xml = musicxml(&sheet);
            for (b, measure) in xml.split("<measure ").skip(1).enumerate() {
                let total: u32 = measure.split("<duration>").skip(1).map(|d| d.split('<').next().unwrap().parse::<u32>().unwrap()).sum();
                assert_eq!(total, sheet.bars[b].ticks, "{} bar {}", sig.label(), b + 1);
            }
        }
    }

    #[test]
    fn values_start_where_they_read_well() {
        // A half note from the second beat of 4/4, a dotted quarter in 6/8.
        assert_eq!(pieces(8, 16, false), vec![(8, 2)]);
        assert_eq!(pieces(12, 12, true), vec![(12, 3)]);
        // Three beats and a half from an off sixteenth: no value fits whole.
        let split = pieces(2, 28, false);
        assert_eq!(split.iter().map(|&(_, i)| VALUES[i].0).sum::<u32>(), 28);
        assert!(split.len() > 1);
    }

    #[test]
    fn the_key_signs_the_score_and_spells_its_notes() {
        // E flat major: three flats; its B flat needs no accidental, a B natural does.
        let mut project = song(vec![note(0.0, 1.0, 70), note(1.0, 1.0, 71), note(2.0, 1.0, 71), note(3.0, 1.0, 70)], vec![chord(0.0, 4.0, 3, Quality::Major), chord(4.0, 4.0, 10, Quality::Seventh)]);
        project.key = Some(Key { tonic: 3, minor: false });
        let xml = musicxml(&sheet(&project, "x", Some(0)).unwrap());
        assert!(xml.contains("<fifths>-3</fifths><mode>major</mode>"));
        assert!(xml.contains("<root><root-step>E</root-step><root-alter>-1</root-alter></root><kind text=\"\">major</kind>"));
        assert!(xml.contains("<root><root-step>B</root-step><root-alter>-1</root-alter></root><kind text=\"7\">dominant</kind>"));
        assert!(xml.contains("<pitch><step>B</step><alter>-1</alter><octave>4</octave></pitch>"));
        // Natural once (the bar keeps it), then flat again.
        assert_eq!(count(&xml, "<accidental>natural</accidental>"), 1);
        assert_eq!(count(&xml, "<accidental>flat</accidental>"), 1);
        assert_eq!(fifths(Some(Key { tonic: 9, minor: true })), 0);
        assert_eq!(fifths(Some(Key { tonic: 4, minor: false })), 4);
        assert_eq!(signature(2), [1, 0, 0, 1, 0, 0, 0]);
        assert_eq!(signature(-2), [0, 0, -1, 0, 0, 0, -1]);
    }

    /// An F sharp tied over the bar line, then another F sharp in the new
    /// bar: the tie carries the first, the second has to say it again.
    #[test]
    fn an_accidental_carried_by_a_tie_is_said_again_after_it() {
        let project = song(vec![note(3.0, 2.0, 66), note(5.0, 1.0, 66), note(6.0, 1.0, 66)], vec![]);
        let xml = musicxml(&sheet(&project, "x", Some(0)).unwrap());
        // One in the first bar, one on the first untied note of the second.
        assert_eq!(count(&xml, "<accidental>sharp</accidental>"), 2);
        let second = xml.split("<measure ").nth(2).unwrap();
        let tied = second.split("</note>").next().unwrap();
        assert!(tied.contains("<tie type=\"stop\"/>") && !tied.contains("<accidental>"));
    }

    #[test]
    fn sections_tempo_and_meter_changes_are_written() {
        let mut project = song(vec![], vec![chord(0.0, 4.0, 0, Quality::Major), chord(4.0, 3.0, 7, Quality::Major)]);
        project.tempo = 96.0;
        project.meter = project.meter.with_change(1, TimeSig { beats: 3, unit: 4 });
        project.markers = vec![SongMarker { beat: 4.0, name: "Estribillo & más".into() }];
        let sheet = sheet(&project, "Mi <canción>", None).unwrap();
        assert_eq!(sheet.bars[1].section.as_deref(), Some("Estribillo & más"));
        assert_eq!(sheet.bars[1].ticks, 24);
        let xml = musicxml(&sheet);
        assert!(xml.contains("<work-title>Mi &lt;canción&gt;</work-title>"));
        assert!(xml.contains("<rehearsal>Estribillo &amp; más</rehearsal>"));
        assert!(xml.contains("<per-minute>96</per-minute>"));
        assert_eq!(count(&xml, "<time>"), 2);
        assert!(xml.contains("<time><beats>3</beats><beat-type>4</beat-type></time>"));
        assert_eq!(count(&xml, "<rest measure=\"yes\"/>"), 2);
    }

    #[test]
    fn a_chord_inside_a_long_note_is_placed_by_its_offset() {
        let project = song(vec![note(0.0, 4.0, 60)], vec![chord(0.0, 2.0, 0, Quality::Major), chord(2.0, 2.0, 5, Quality::Major)]);
        let xml = musicxml(&sheet(&project, "x", Some(0)).unwrap());
        assert!(xml.contains("<kind text=\"\">major</kind><offset>16</offset></harmony>"));
    }

    #[test]
    fn the_chord_sheet_is_a_pdf_with_every_chord() {
        let mut chords = Vec::new();
        for bar in 0..60 {
            chords.push(chord(bar as f64 * 4.0, 4.0, [0, 9, 5, 7][bar % 4], if bar % 4 == 1 { Quality::Minor } else { Quality::Major }));
        }
        let mut project = song(vec![], chords);
        project.markers = vec![SongMarker { beat: 0.0, name: "Intro".into() }, SongMarker { beat: 32.0, name: "Canción (final)".into() }];
        let bytes = chord_pdf(&sheet(&project, "Prueba", None).unwrap());
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.starts_with("%PDF-1.4"));
        assert!(text.trim_end().ends_with("%%EOF"));
        assert_eq!(count(&text, "(Lam) Tj"), 15);
        assert!(text.contains("(Intro) Tj"));
        // Accents and brackets in what WinAnsi and PDF strings ask for.
        assert!(text.contains("(Canci\\363n \\(final\\)) Tj"));
        // Sixty bars do not fit a page.
        assert!(count(&text, "/Type /Page ") >= 2);
        // Each object is where the table says.
        let xref = text.rfind("startxref\n").unwrap();
        let table: usize = text[xref + 10..].lines().next().unwrap().parse().unwrap();
        assert!(text[table..].starts_with("xref\n"));
        for (i, row) in text[table..].lines().skip(3).take_while(|l| l.ends_with(" n ")).enumerate() {
            let offset: usize = row[..10].parse().unwrap();
            assert!(text[offset..].starts_with(&format!("{} 0 obj", i + 1)), "object {}", i + 1);
        }
    }

    #[test]
    fn a_bar_that_keeps_its_chord_says_so() {
        let project = song(vec![], vec![chord(0.0, 8.0, 0, Quality::Major)]);
        let text = String::from_utf8(chord_pdf(&sheet(&project, "x", None).unwrap())).unwrap();
        assert_eq!(count(&text, "(%) Tj"), 1);
    }

    #[test]
    fn the_app_writes_both_files() {
        let dir = std::env::temp_dir().join(format!("pulse-score-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let project = song(vec![note(0.0, 1.0, 60), note(1.0, 1.0, 62)], vec![chord(0.0, 4.0, 0, Quality::Major)]);
        let mut app = PulseApp::headless(project);
        app.selected_target = engine::Target::Track(0);
        app.write_score(&dir.join("a.musicxml"));
        assert!(app.status.as_deref().unwrap().contains("Voz"), "{:?}", app.status);
        assert!(std::fs::read_to_string(dir.join("a.musicxml")).unwrap().contains("<step>D</step>"));
        app.write_chord_sheet(&dir.join("a.pdf"));
        assert!(std::fs::read(dir.join("a.pdf")).unwrap().starts_with(b"%PDF"));
        // Without chords there is no chord sheet, and it says why.
        app.project.chords.clear();
        app.write_chord_sheet(&dir.join("b.pdf"));
        assert!(!dir.join("b.pdf").exists());
        assert!(app.status.as_deref().unwrap().contains("acordes"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
