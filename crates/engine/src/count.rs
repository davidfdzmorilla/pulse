//! The spoken count-in: a small formant voice says the number of each beat
//! ("uno, dos, tres…", "one, two, three…"). The words are made once, off the
//! audio thread, which only plays them.
//!
//! The voice is a Klatt-style one: a glottal pulse train through a cascade of
//! resonators (the formants), and noise through a resonator of its own for
//! the consonants that hiss.

use std::f32::consts::PI;

/// The numbers the voice knows: beyond them, the count-in only clicks.
pub const NUMBERS: usize = 12;

/// The language the numbers are said in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tongue {
    Spanish,
    English,
}

impl Tongue {
    /// How each number is said, a symbol a sound (see `sound`).
    fn words(self) -> [&'static str; NUMBERS] {
        match self {
            Tongue::Spanish => ["uno", "dos", "tRes", "kwatRo", "sinko", "seis", "sjete", "oCo", "nweBe", "djes", "onse", "dose"],
            Tongue::English => ["wAn", "tU", "TrY", "fOr", "faIv", "sIks", "sEv@n", "eIt", "naIn", "tEn", "IlEv@n", "twElv"],
        }
    }
}

/// The numbers of a bar, said: what the count-in plays.
pub struct SpokenCount {
    tongue: Tongue,
    words: Vec<Vec<f32>>,
}

impl SpokenCount {
    pub fn new(tongue: Tongue, sample_rate: f32) -> Self {
        let mut words: Vec<Vec<f32>> = tongue.words().iter().map(|w| say(w, tongue, sample_rate)).collect();
        // As loud as each other as they were made, and none over half scale.
        let peak = words.iter().flatten().fold(0f32, |m, s| m.max(s.abs()));
        if peak > 0.0 {
            words.iter_mut().flatten().for_each(|s| *s *= LEVEL / peak);
        }
        Self { tongue, words }
    }

    pub fn tongue(&self) -> Tongue {
        self.tongue
    }

    /// Number `number` (from 1), or nothing beyond those it knows.
    pub fn word(&self, number: usize) -> &[f32] {
        number.checked_sub(1).and_then(|i| self.words.get(i)).map_or(&[], |w| w.as_slice())
    }
}

/// The loudest sample of the loudest word.
const LEVEL: f32 = 0.5;
/// Frames a word cut short by the next one fades out in.
const CUT: usize = 256;

/// Plays the words on the audio thread: one at a time, the one before fading
/// out if it was still sounding.
#[derive(Default)]
pub struct Speaker {
    /// The word sounding (from 1), the frame of it to play next, and the
    /// frames to wait first.
    now: Option<(usize, usize, usize)>,
    /// The word cut short, where in it, and the frames of fade left.
    before: Option<(usize, usize, usize)>,
}

impl Speaker {
    /// Says `number` `delay` frames into the next rendered block.
    pub fn say(&mut self, number: usize, delay: usize) {
        if let Some((word, at, 0)) = self.now {
            self.before = Some((word, at, CUT));
        }
        self.now = Some((number, 0, delay));
    }

    pub fn stop(&mut self) {
        self.say(0, 0);
    }

    pub fn render(&mut self, count: &SpokenCount, out: &mut [f32]) {
        if let Some((word, at, left)) = self.before.take() {
            let samples = count.word(word);
            let n = out.len().min(left).min(samples.len().saturating_sub(at));
            for (i, sample) in out[..n].iter_mut().enumerate() {
                *sample += samples[at + i] * (left - i) as f32 / CUT as f32;
            }
            if n > 0 && left > n {
                self.before = Some((word, at + n, left - n));
            }
        }
        if let Some((word, at, delay)) = self.now.take() {
            let samples = count.word(word);
            let start = delay.min(out.len());
            let n = (out.len() - start).min(samples.len().saturating_sub(at));
            for (i, sample) in out[start..start + n].iter_mut().enumerate() {
                *sample += samples[at + i];
            }
            if at + n < samples.len() {
                self.now = Some((word, at + n, delay - start));
            }
        }
    }
}

/// A stretch of a word that sounds one way.
#[derive(Clone, Copy)]
struct Stretch {
    ms: f32,
    /// The formants it moves to; none: those of the sound after it.
    formants: Option<[f32; 3]>,
    /// How loud the vocal cords sound.
    voice: f32,
    /// Noise through the formants (a breath).
    breath: f32,
    /// Noise of its own (a hiss), with its centre and width in Hz.
    hiss: f32,
    band: (f32, f32),
}

const fn voiced(ms: f32, formants: [f32; 3], voice: f32) -> Stretch {
    Stretch { ms, formants: Some(formants), voice, breath: 0.0, hiss: 0.0, band: (4000.0, 2000.0) }
}

const fn hiss(ms: f32, level: f32, centre: f32, width: f32) -> Stretch {
    Stretch { ms, formants: None, voice: 0.0, breath: 0.0, hiss: level, band: (centre, width) }
}

const fn silence(ms: f32) -> Stretch {
    hiss(ms, 0.0, 4000.0, 2000.0)
}

const fn breath(ms: f32, level: f32) -> Stretch {
    Stretch { ms, formants: None, voice: 0.0, breath: level, hiss: 0.0, band: (4000.0, 2000.0) }
}

/// The stretches of sound `symbol`. Lower case: Spanish vowels and the
/// consonants both languages share; upper case and `@`: the rest.
fn sound(symbol: char, tongue: Tongue, last: bool, out: &mut Vec<Stretch>) {
    // English stops are breathed out; Spanish ones are not.
    let puff = if tongue == Tongue::English { 32.0 } else { 6.0 };
    let long = if last { 1.35 } else { 1.0 };
    let vowel = |f: [f32; 3], ms: f32| voiced(ms * long, f, 1.0);
    match symbol {
        'a' => out.push(vowel([730.0, 1250.0, 2500.0], 125.0)),
        'e' => out.push(vowel([480.0, 1900.0, 2550.0], 115.0)),
        'i' => out.push(vowel([290.0, 2250.0, 2950.0], 105.0)),
        'o' => out.push(vowel([500.0, 900.0, 2500.0], 120.0)),
        'u' => out.push(vowel([320.0, 800.0, 2300.0], 110.0)),
        'A' => out.push(vowel([640.0, 1190.0, 2390.0], 120.0)),
        'O' => out.push(vowel([570.0, 840.0, 2410.0], 170.0)),
        'I' => out.push(vowel([390.0, 1990.0, 2550.0], 85.0)),
        'E' => out.push(vowel([530.0, 1840.0, 2480.0], 110.0)),
        '@' => out.push(vowel([500.0, 1500.0, 2500.0], 60.0)),
        'U' => out.push(vowel([300.0, 870.0, 2240.0], 190.0)),
        'Y' => out.push(vowel([270.0, 2290.0, 3010.0], 190.0)),
        'w' => out.push(voiced(55.0, [300.0, 650.0, 2200.0], 0.7)),
        'j' => out.push(voiced(45.0, [280.0, 2200.0, 2950.0], 0.7)),
        'n' => out.push(voiced(75.0 * long, [250.0, 1400.0, 2500.0], 0.45)),
        'l' => out.push(voiced(65.0, [350.0, 1100.0, 2800.0], 0.7)),
        'r' => out.push(voiced(70.0 * long, [350.0, 1150.0, 1550.0], 0.75)),
        'R' => out.push(voiced(24.0, [400.0, 1500.0, 2500.0], 0.2)),
        'B' => out.push(voiced(50.0, [350.0, 1100.0, 2300.0], 0.4)),
        'v' => out.push(Stretch { hiss: 0.008, band: (5000.0, 5000.0), ..voiced(60.0 * long, [300.0, 1200.0, 2300.0], 0.45) }),
        's' => out.push(hiss(95.0 * long, 0.055, 5600.0, 2600.0)),
        'f' => out.push(hiss(90.0, 0.02, 5000.0, 6000.0)),
        'T' => out.push(hiss(90.0, 0.016, 6500.0, 6000.0)),
        't' => out.extend([silence(45.0), hiss(12.0, 0.1, 4500.0, 2500.0), breath(puff, 0.5)]),
        'k' => out.extend([silence(50.0), hiss(16.0, 0.1, 1900.0, 900.0), breath(puff, 0.5)]),
        'd' => out.extend([voiced(45.0, [200.0, 1700.0, 2600.0], 0.5), hiss(6.0, 0.04, 3500.0, 2500.0)]),
        'C' => out.extend([silence(45.0), hiss(85.0, 0.07, 3000.0, 1600.0)]),
        _ => {}
    }
}

/// A two-pole resonator at `hz`, `width` Hz wide, with no gain at 0 Hz.
#[derive(Default)]
struct Resonator {
    y1: f32,
    y2: f32,
}

impl Resonator {
    fn run(&mut self, x: f32, hz: f32, width: f32, rate: f32) -> f32 {
        let c = -(-2.0 * PI * width / rate).exp();
        let b = 2.0 * (-PI * width / rate).exp() * (2.0 * PI * hz / rate).cos();
        let y = (1.0 - b - c) * x + b * self.y1 + c * self.y2;
        self.y2 = self.y1;
        self.y1 = y;
        y
    }
}

/// How loud white noise comes out of a resonator (its RMS, for noise of RMS 1).
fn ringing(hz: f32, width: f32, rate: f32) -> f32 {
    let mut resonator = Resonator::default();
    let frames = (rate * 0.02) as usize;
    let energy: f32 = (0..frames).map(|i| resonator.run(if i == 0 { 1.0 } else { 0.0 }, hz, width, rate).powi(2)).sum();
    energy.sqrt().max(1e-6)
}

/// White noise that is the same every time.
struct Noise(u32);

impl Noise {
    fn next(&mut self) -> f32 {
        self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (self.0 >> 8) as f32 / (1 << 23) as f32 - 1.0
    }
}

/// The word written `word`, at `rate`.
fn say(word: &str, tongue: Tongue, rate: f32) -> Vec<f32> {
    let mut stretches = Vec::new();
    let symbols = word.chars().count();
    for (i, symbol) in word.chars().enumerate() {
        sound(symbol, tongue, i + 1 == symbols, &mut stretches);
    }
    // A stretch with no formants of its own is said with the mouth already
    // where the next sound needs it.
    let mut next = [500.0, 1500.0, 2500.0];
    let formants: Vec<[f32; 3]> = stretches
        .iter()
        .rev()
        .map(|s| {
            next = s.formants.unwrap_or(next);
            next
        })
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let total: f32 = stretches.iter().map(|s| s.ms).sum();
    let frames = (total * rate / 1000.0) as usize;
    let mut out = Vec::with_capacity(frames);

    // What moves smoothly from a stretch to the next: the mouth slower than
    // the loudness.
    let glide = |ms: f32| 1.0 - (-1000.0 / (ms * rate)).exp();
    let (mouth, loud) = (glide(14.0), glide(4.0));
    let mut f = formants.first().copied().unwrap_or(next);
    let (mut voice, mut air, mut hissing) = (0f32, 0f32, 0f32);
    let mut cascade: [Resonator; 5] = Default::default();
    let mut source = Resonator::default();
    let mut band = Resonator::default();
    let mut noise = Noise(0x9E37_79B9);
    let (mut phase, mut pulse_before, mut glottis_before) = (0f32, 0f32, 0f32);

    let mut at = 0usize;
    for (stretch, target) in stretches.iter().zip(&formants) {
        let end = at + (stretch.ms * rate / 1000.0) as usize;
        let centre = stretch.band.0.min(0.4 * rate);
        let level = 1.0 / ringing(centre, stretch.band.1, rate);
        while at < end.min(frames) {
            for k in 0..3 {
                f[k] += (target[k] - f[k]) * mouth;
            }
            voice += (stretch.voice - voice) * loud;
            air += (stretch.breath - air) * loud;
            hissing += (stretch.hiss - hissing) * loud;

            // The pitch falls through the word, as when counting.
            let pitch = 122.0 - 24.0 * at as f32 / frames.max(1) as f32;
            phase += pitch / rate;
            // One pulse a period, between two frames if it falls there.
            let mut pulse = std::mem::take(&mut pulse_before);
            if phase >= 1.0 {
                phase -= 1.0;
                let late = phase / (pitch / rate);
                pulse += late;
                pulse_before = 1.0 - late;
            }
            // Rounded as the glottis does, then as the lips radiate it.
            let glottis = source.run(pulse * rate / pitch, 0.0, 110.0, rate);
            let radiated = (glottis - glottis_before) * rate / 48_000.0;
            glottis_before = glottis;

            // As much noise in each band whatever the rate.
            let hush = noise.next();
            let mut y = radiated * voice * 12.0 + hush * (rate / 48_000.0).sqrt() * air * 0.08;
            let widths = [80.0, 100.0, 150.0, 250.0, 300.0];
            let centres = [f[0], f[1], f[2], 3500.0, 4500.0];
            for (k, resonator) in cascade.iter_mut().enumerate() {
                // No formant above what the rate can carry.
                if centres[k] < 0.45 * rate {
                    y = resonator.run(y, centres[k], widths[k], rate);
                }
            }
            y += band.run(hush, centre, stretch.band.1, rate) * level * hissing;
            out.push(y);
            at += 1;
        }
    }
    // No click at either end.
    let edge = ((0.004 * rate) as usize).min(out.len() / 2);
    for i in 0..edge {
        let g = i as f32 / edge as f32;
        out[i] *= g;
        let last = out.len() - 1 - i;
        out[last] *= g;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rms(samples: &[f32]) -> f32 {
        (samples.iter().map(|s| s * s).sum::<f32>() / samples.len().max(1) as f32).sqrt()
    }

    #[test]
    fn every_number_is_a_short_word_that_fits_the_output() {
        for tongue in [Tongue::Spanish, Tongue::English] {
            for rate in [44_100.0, 48_000.0, 96_000.0] {
                let count = SpokenCount::new(tongue, rate);
                for number in 1..=NUMBERS {
                    let word = count.word(number);
                    let seconds = word.len() as f32 / rate;
                    assert!((0.15..0.7).contains(&seconds), "{tongue:?} {number}: {seconds} s");
                    assert!(word.iter().all(|s| s.is_finite() && s.abs() <= LEVEL + 1e-6), "{tongue:?} {number}");
                    assert!(rms(word) > 0.02, "{tongue:?} {number}: {}", rms(word));
                    assert!(word[0].abs() < 0.01 && word[word.len() - 1].abs() < 0.01, "{tongue:?} {number} starts and ends quiet");
                }
                assert!(count.word(0).is_empty() && count.word(NUMBERS + 1).is_empty());
            }
        }
    }

    /// The same word is the same sound at any rate: as long, and as loud.
    #[test]
    fn the_voice_does_not_depend_on_the_sample_rate() {
        let (low, high) = (SpokenCount::new(Tongue::Spanish, 44_100.0), SpokenCount::new(Tongue::Spanish, 96_000.0));
        for number in 1..=NUMBERS {
            let (a, b) = (low.word(number), high.word(number));
            assert!((a.len() as f32 / 44_100.0 - b.len() as f32 / 96_000.0).abs() < 0.002);
            let ratio = rms(a) / rms(b);
            assert!((0.7..1.4).contains(&ratio), "{number}: {ratio}");
        }
    }

    #[test]
    fn a_word_cut_short_by_the_next_fades_out() {
        let count = SpokenCount::new(Tongue::Spanish, 48_000.0);
        let mut speaker = Speaker::default();
        let mut out = vec![0f32; 4800];
        speaker.say(4, 100);
        speaker.render(&count, &mut out);
        assert!(out[..100].iter().all(|s| *s == 0.0), "it waits for its beat");
        assert_eq!(&out[100..], &count.word(4)[..4700]);
        // The next number, while «cuatro» still sounds.
        speaker.say(1, 0);
        let mut out = vec![0f32; 4800];
        speaker.render(&count, &mut out);
        let one = count.word(1);
        let jump = (out[0] - one[0] - count.word(4)[4700]).abs();
        assert!(jump < 1e-6, "it goes on from where it was: {jump}");
        assert_eq!(&out[CUT..], &one[CUT..4800], "and is gone in a few milliseconds");
        // A word ends on its own, and nothing plays beyond those it knows.
        let mut out = vec![0f32; 48_000];
        speaker.render(&count, &mut out);
        let mut out = vec![0f32; 480];
        speaker.say(NUMBERS + 1, 0);
        speaker.render(&count, &mut out);
        speaker.render(&count, &mut out);
        assert!(out.iter().all(|s| *s == 0.0));
    }
}
