//! Cleaning a recorded take: the mains hum taken out with narrow notches, and
//! the steady noise under it (hiss, a fan, the room) turned down wherever it
//! is all there is.
//!
//! The noise is heard from the take itself, with no stretch of silence to
//! point at: in each band, the level it is at or under a tenth of the time is
//! the noise's (what is played comes and goes, the noise stays). Each short
//! frame is then split in bands, and those that rise clear of the noise go
//! through as they are; the rest are turned down, never off, so the take
//! keeps its air.

use rustfft::num_complex::Complex32;
use rustfft::FftPlanner;

/// Frames this quiet (peak) are digital silence: they say nothing of the noise.
const SILENCE: f32 = 3e-5;
/// A band's noise level is the one it is under this much of the time.
const QUIET: f32 = 0.1;
/// The mean of a noise band over its [`QUIET`] level (a Rayleigh's:
/// 1.2533 / sqrt(-2 ln 0.9)).
const MEAN_OVER_QUIET: f32 = 2.73;
/// A band (with the two each side of it) is all noise up to this many times
/// the noise's power, and all signal from this many.
const NOISE_UNTIL: f32 = 2.5;
const SIGNAL_FROM: f32 = 6.0;
/// What a band that closes keeps of its opening each frame (its tail).
const RELEASE: f32 = 0.75;
/// Noise under this (dBFS) is not worth cleaning.
const CLEAN_ENOUGH: f32 = -78.0;
/// A take whose loud parts are not this far (dB) over its quietest has no
/// pauses to hear its noise in: what is quietest there is still what is played.
const PAUSES: f32 = 10.0;
/// A stretch within this much (dB) of the noise's level is noise: how much
/// those went down is how much the noise did.
const NOISE_WITHIN: f32 = 6.0;
/// The mains hums looked for (Hz) and how many harmonics of each.
const MAINS: [f32; 2] = [50.0, 60.0];
const HARMONICS: usize = 16;
/// How far over its surroundings (dB) a harmonic is a hum's.
const HUM_OVER: f32 = 12.0;
/// The width of each notch (Hz).
const NOTCH_HZ: f32 = 2.5;

/// What was found in a take and done to it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Report {
    /// The mains hum taken out (Hz), if there was one.
    pub hum: Option<f32>,
    /// The level of the noise found (dBFS), after the hum.
    pub noise_db: f32,
    /// How much the noise went down where it was all there was (dB, measured;
    /// 0 if it was left alone).
    pub reduced_db: f32,
    /// The take sounds all the time: its noise can't be told from it, and it
    /// was left alone.
    pub steady: bool,
}

impl Report {
    /// Whether anything was done.
    pub fn changed(&self) -> bool {
        self.hum.is_some() || self.reduced_db > 0.0
    }
}

fn hann(n: usize) -> Vec<f32> {
    (0..n).map(|i| 0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / n as f32).cos()).collect()
}

fn db(x: f32) -> f32 {
    20.0 * x.max(1e-10).log10()
}

/// The level each frequency of `mono` up to `top` bins is at half the time,
/// and a tenth of the time, over frames of `size`: a hum is at both, a note
/// that comes and goes is not.
fn steady_spectrum(mono: &[f32], size: usize, top: usize) -> Vec<(f32, f32)> {
    let fft = FftPlanner::<f32>::new().plan_fft_forward(size);
    let window = hann(size);
    let mut levels: Vec<Vec<f32>> = vec![Vec::new(); top];
    let mut buffer = vec![Complex32::default(); size];
    let mut at = 0;
    while at + size <= mono.len() {
        let chunk = &mono[at..at + size];
        at += size / 2;
        if chunk.iter().all(|s| s.abs() < SILENCE) {
            continue;
        }
        for (i, b) in buffer.iter_mut().enumerate() {
            *b = Complex32::new(chunk[i] * window[i], 0.0);
        }
        fft.process(&mut buffer);
        for (l, b) in levels.iter_mut().zip(&buffer) {
            l.push(b.norm());
        }
    }
    levels
        .iter_mut()
        .map(|l| {
            l.sort_by(f32::total_cmp);
            (l.get(l.len() / 2).copied().unwrap_or(0.0), l.get(l.len() / 10).copied().unwrap_or(0.0))
        })
        .collect()
}

/// The mains hum in `mono`: its frequency and which of its harmonics stand out.
pub fn hum(mono: &[f32], rate: f32) -> Option<(f32, Vec<usize>)> {
    // About 1.5 Hz a bin: a hum is a line, a bass note is not for long.
    let size = ((rate / 1.5) as usize).next_power_of_two();
    if mono.len() < size * 2 {
        return None;
    }
    let bin = |hz: f32| (hz * size as f32 / rate).round() as usize;
    let spectrum = steady_spectrum(mono, size, (bin(MAINS[1] * HARMONICS as f32 + 20.0)).min(size / 2));
    if spectrum.iter().all(|s| s.0 == 0.0) {
        return None;
    }
    let found = MAINS.iter().filter_map(|&mains| {
        let mut over = 0f32;
        let harmonics: Vec<usize> = (1..=HARMONICS)
            .filter(|&k| {
                let (centre, reach) = (bin(mains * k as f32), bin(12.0).max(4));
                if centre + reach >= spectrum.len() || centre < reach {
                    return false;
                }
                let (peak, low) = spectrum[centre - 1..=centre + 1].iter().fold((0f32, 0f32), |a, b| if b.0 > a.0 { *b } else { a });
                // Always there, as loud: within 6 dB a tenth of the time.
                if low < 0.5 * peak {
                    return false;
                }
                // The level around it, the line itself left out.
                let mut around: Vec<f32> = spectrum[centre - reach..centre - 2].iter().chain(&spectrum[centre + 3..=centre + reach]).map(|s| s.0).collect();
                around.sort_by(f32::total_cmp);
                let by = db(peak) - db(around[around.len() / 2]);
                if by >= HUM_OVER {
                    over += by;
                }
                by >= HUM_OVER
            })
            .collect();
        // A hum has its fundamental or its octave, and more than one line.
        (harmonics.len() >= 2 && harmonics[0] <= 2).then_some((mains, harmonics, over))
    });
    found.max_by(|a, b| a.2.total_cmp(&b.2)).map(|(mains, harmonics, _)| (mains, harmonics))
}

/// `samples` with a notch [`NOTCH_HZ`] wide at `hz`.
fn notch(samples: &mut [f32], rate: f32, hz: f32) {
    let w = std::f64::consts::TAU * hz as f64 / rate as f64;
    let alpha = w.sin() / (2.0 * (hz / NOTCH_HZ) as f64);
    let a0 = 1.0 + alpha;
    let (b0, b1, a1, a2) = (1.0 / a0, -2.0 * w.cos() / a0, -2.0 * w.cos() / a0, (1.0 - alpha) / a0);
    let (mut x1, mut x2, mut y1, mut y2) = (0f64, 0f64, 0f64, 0f64);
    for s in samples {
        let x = *s as f64;
        let y = b0 * x + b1 * x1 + b0 * x2 - a1 * y1 - a2 * y2;
        (x2, x1, y2, y1) = (x1, x, y1, y);
        *s = y as f32;
    }
}

/// The frame the noise is worked in: 43 ms at 48 kHz.
fn frame(rate: f32) -> usize {
    if rate > 50_000.0 { 4096 } else { 2048 }
}

/// The noise in `mono`: its mean level in each band of frames of `size`
/// (None if it is all silence), and its level over all of them (dBFS).
fn noise(mono: &[f32], size: usize) -> Option<(Vec<f32>, f32)> {
    let fft = FftPlanner::<f32>::new().plan_fft_forward(size);
    let window: Vec<f32> = hann(size).iter().map(|w| w.sqrt()).collect();
    let bins = size / 2 + 1;
    let mut levels: Vec<Vec<f32>> = vec![Vec::new(); bins];
    let mut buffer = vec![Complex32::default(); size];
    let mut at = 0;
    while at + size <= mono.len() {
        let chunk = &mono[at..at + size];
        at += size;
        if chunk.iter().all(|s| s.abs() < SILENCE) {
            continue;
        }
        for (i, b) in buffer.iter_mut().enumerate() {
            *b = Complex32::new(chunk[i] * window[i], 0.0);
        }
        fft.process(&mut buffer);
        for (l, b) in levels.iter_mut().zip(&buffer) {
            l.push(b.norm());
        }
    }
    if levels[0].len() < 8 {
        return None;
    }
    let profile: Vec<f32> = levels
        .iter_mut()
        .map(|l| {
            l.sort_by(f32::total_cmp);
            l[(l.len() as f32 * QUIET) as usize] * MEAN_OVER_QUIET
        })
        .collect();
    // Over the bands one hears (not a recording's DC offset). Parseval, with
    // the window's energy (Σw² = N/2) and a Rayleigh's mean square over its
    // mean's (4/π).
    let power: f32 = profile.iter().skip(2).map(|m| m * m).sum::<f32>() * 2.0 * (4.0 / std::f32::consts::PI) / (size as f32 * size as f32 / 2.0);
    Some((profile, db(power.sqrt())))
}

/// `channels` (at `rate`) cleaned: the hum out, and the noise turned down by
/// up to `reduce_db`. The same length.
pub fn clean(channels: &[&[f32]], rate: f32, reduce_db: f32) -> (Vec<Vec<f32>>, Report) {
    let mut out: Vec<Vec<f32>> = channels.iter().map(|c| c.to_vec()).collect();
    let len = out.iter().map(Vec::len).min().unwrap_or(0);
    let mix = |out: &[Vec<f32>]| -> Vec<f32> { (0..len).map(|i| out.iter().map(|c| c[i]).sum::<f32>() / out.len().max(1) as f32).collect() };
    let mut mono = mix(&out);
    let found = hum(&mono, rate);
    if let Some((mains, harmonics)) = &found {
        for channel in &mut out {
            for &k in harmonics {
                notch(channel, rate, mains * k as f32);
            }
        }
        mono = mix(&out);
    }
    let size = frame(rate);
    let mut report = Report { hum: found.map(|f| f.0), noise_db: f32::NEG_INFINITY, reduced_db: 0.0, steady: false };
    let Some((profile, noise_db)) = noise(&mono, size) else { return (out, report) };
    report.noise_db = noise_db;
    if noise_db < CLEAN_ENOUGH || reduce_db <= 0.0 {
        return (out, report);
    }
    // The power of each stretch of the take, as it came.
    let power = |signal: &[f32]| -> Vec<f32> { signal.chunks_exact(size).map(|c| c.iter().map(|s| s * s).sum::<f32>() / size as f32).collect() };
    let before = power(&mono);
    let mut sorted: Vec<f32> = before.iter().copied().filter(|p| *p > SILENCE * SILENCE).collect();
    sorted.sort_by(f32::total_cmp);
    let loud = sorted.get(sorted.len() * 9 / 10).map_or(f32::NEG_INFINITY, |p| db(p.sqrt()));
    if loud - noise_db < PAUSES {
        report.steady = true;
        return (out, report);
    }
    let floor = 10f32.powf(-reduce_db / 20.0);
    let (hop, bins) = (size / 4, size / 2 + 1);
    let window: Vec<f32> = hann(size).iter().map(|w| w.sqrt()).collect();
    let mut planner = FftPlanner::<f32>::new();
    let (forward, inverse) = (planner.plan_fft_forward(size), planner.plan_fft_inverse(size));
    // A frame's worth of silence each side: every sample under four frames.
    let padded: Vec<Vec<f32>> = std::iter::once(&mono).chain(out.iter()).map(|c| [vec![0.0; size].as_slice(), &c[..len], vec![0.0; size].as_slice()].concat()).collect();
    let frames = (padded[0].len() - size) / hop + 1;
    let spectrum = |signal: &[f32], t: usize, buffer: &mut [Complex32]| {
        for (i, b) in buffer.iter_mut().enumerate() {
            *b = Complex32::new(signal[t * hop + i] * window[i], 0.0);
        }
        forward.process(buffer);
    };
    // How open each band of frame `t` is by itself (0: noise, 1: signal): a
    // lone band over the noise is noise.
    let mut buffer = vec![Complex32::default(); size];
    let mut opening = |t: usize| -> Vec<f32> {
        spectrum(&padded[0], t, &mut buffer);
        // Each band's power over the noise's (its mean square: 4/π its mean's).
        let over: Vec<f32> = (0..bins).map(|k| buffer[k].norm_sqr() / (profile[k] * profile[k] * 4.0 / std::f32::consts::PI).max(1e-24)).collect();
        (0..bins)
            .map(|k| {
                let around = &over[k.saturating_sub(2)..(k + 3).min(bins)];
                ((around.iter().sum::<f32>() / around.len() as f32 - NOISE_UNTIL) / (SIGNAL_FROM - NOISE_UNTIL)).clamp(0.0, 1.0)
            })
            .collect()
    };
    let mut cleaned: Vec<Vec<f32>> = vec![vec![0.0; padded[0].len()]; out.len()];
    let mut work = vec![Complex32::default(); size];
    let mut held = vec![0f32; bins];
    let mut now = opening(0);
    for t in 0..frames {
        let next = if t + 1 < frames { opening(t + 1) } else { vec![0.0; bins] };
        // Open a frame early (a note's attack whole), closing slowly.
        for k in 0..bins {
            held[k] = now[k].max(next[k]).max(held[k] * RELEASE);
        }
        for (c, channel) in cleaned.iter_mut().enumerate() {
            spectrum(&padded[c + 1], t, &mut work);
            for k in 0..bins {
                let gain = floor + (1.0 - floor) * held[k];
                work[k] *= gain;
                if k > 0 && k < size - k {
                    work[size - k] *= gain;
                }
            }
            inverse.process(&mut work);
            // Σw² over the four frames on each sample is 2, and the inverse
            // is not scaled.
            for i in 0..size {
                channel[t * hop + i] += work[i].re * window[i] / (2.0 * size as f32);
            }
        }
        now = next;
    }
    let dry = out.clone();
    for (o, c) in out.iter_mut().zip(&cleaned) {
        o[..len].copy_from_slice(&c[size..size + len]);
    }
    // How much the stretches that were noise went down.
    let limit = 10f32.powf((noise_db + NOISE_WITHIN) / 10.0);
    let (mut was, mut is) = (0f32, 0f32);
    for (a, b) in before.iter().zip(power(&mix(&out))) {
        if *a > SILENCE * SILENCE && *a <= limit {
            was += a;
            is += b;
        }
    }
    report.reduced_db = if was > 0.0 { (db(was.sqrt()) - db(is.sqrt())).max(0.0) } else { 0.0 };
    // Under a decibel nobody hears: the take is left as it was.
    if report.reduced_db < 1.0 {
        report.reduced_db = 0.0;
        return (dry, report);
    }
    (out, report)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: f32 = 48_000.0;

    /// White noise at `rms`, the same each time.
    fn hiss(len: usize, rms: f32, seed: u64) -> Vec<f32> {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        (0..len)
            .map(|_| {
                // Twelve uniforms: a normal.
                let mut sum = 0f32;
                for _ in 0..12 {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    sum += (state >> 40) as f32 / (1u64 << 24) as f32;
                }
                (sum - 6.0) * rms
            })
            .collect()
    }

    /// A voice-like note (harmonics of `hz`) from `from` to `to` seconds.
    fn sing(out: &mut [f32], hz: f32, from: f32, to: f32) {
        for i in (from * SR) as usize..(to * SR) as usize {
            let t = i as f32 / SR;
            // 20 ms in and out.
            let fade = ((t - from) / 0.02).min((to - t) / 0.02).clamp(0.0, 1.0);
            out[i] += fade * 0.2 * (1..8).map(|k| (std::f32::consts::TAU * hz * k as f32 * t).sin() / k as f32).sum::<f32>();
        }
    }

    fn rms(x: &[f32]) -> f32 {
        (x.iter().map(|s| s * s).sum::<f32>() / x.len() as f32).sqrt()
    }

    fn at(seconds: f32) -> usize {
        (seconds * SR) as usize
    }

    /// Four seconds: two notes with pauses around them.
    fn take(noise_rms: f32) -> (Vec<f32>, Vec<f32>) {
        let mut voice = vec![0f32; at(4.0)];
        sing(&mut voice, 220.0, 0.8, 1.6);
        sing(&mut voice, 330.0, 2.2, 3.0);
        let noisy: Vec<f32> = voice.iter().zip(hiss(voice.len(), noise_rms, 7)).map(|(v, n)| v + n).collect();
        (voice, noisy)
    }

    #[test]
    fn the_noise_between_phrases_goes_down_and_the_voice_stays() {
        let (voice, noisy) = take(0.004);
        let (out, report) = clean(&[&noisy, &noisy], SR, 18.0);
        assert_eq!(out[0].len(), noisy.len());
        assert!((report.noise_db - db(0.004)).abs() < 2.5, "{report:?}");
        assert!(report.hum.is_none() && report.reduced_db > 15.0 && report.reduced_db <= 18.5, "{report:?}");
        // In the pauses: nearly the 18 dB asked.
        let down = db(rms(&noisy[at(0.1)..at(0.6)])) - db(rms(&out[0][at(0.1)..at(0.6)]));
        assert!(down > 15.0 && down < 18.5, "{down}");
        // In the notes: the voice as it was, and closer to the clean voice
        // than the noisy take is.
        for (from, to) in [(0.9, 1.5), (2.3, 2.9)] {
            let (a, b) = (at(from), at(to));
            let level = db(rms(&out[0][a..b])) - db(rms(&voice[a..b]));
            assert!(level.abs() < 0.3, "{level}");
            let error = |x: &[f32]| rms(&x[a..b].iter().zip(&voice[a..b]).map(|(x, v)| x - v).collect::<Vec<f32>>());
            assert!(error(&out[0]) < error(&noisy) * 0.8, "{} {}", error(&out[0]), error(&noisy));
        }
    }

    /// A sound with no pauses (an arpeggio, a drone): its quietest is still
    /// what is played, and taking that for noise turned the music down.
    #[test]
    fn a_sound_without_pauses_is_left_alone() {
        let mut arp = vec![0f32; at(4.0)];
        for step in 0..32 {
            let from = step as f32 * 0.125;
            sing(&mut arp, [110.0, 165.0, 220.0, 165.0][step % 4], from, from + 0.125);
        }
        let noisy: Vec<f32> = arp.iter().zip(hiss(arp.len(), 0.004, 3)).map(|(v, n)| v + n).collect();
        for reduce in [9.0, 26.0] {
            let (out, report) = clean(&[&noisy, &noisy], SR, reduce);
            assert!(report.steady && !report.changed(), "{report:?}");
            assert_eq!(out[0], noisy);
        }
    }

    /// What it says the noise went down is what it did, not what was asked.
    #[test]
    fn the_reduction_reported_is_the_one_measured() {
        let (_, noisy) = take(0.004);
        for reduce in [9.0f32, 16.0, 26.0] {
            let (out, report) = clean(&[&noisy], SR, reduce);
            let down = db(rms(&noisy[at(0.1)..at(0.6)])) - db(rms(&out[0][at(0.1)..at(0.6)]));
            assert!((report.reduced_db - down).abs() < 1.5, "{reduce}: {report:?} {down}");
            assert!(report.reduced_db <= reduce + 0.5 && report.reduced_db > reduce * 0.75, "{reduce}: {report:?}");
        }
    }

    #[test]
    fn a_notes_attack_is_not_cut() {
        let (voice, noisy) = take(0.004);
        let (out, _) = clean(&[&noisy], SR, 24.0);
        let (a, b) = (at(0.8), at(0.84));
        let level = db(rms(&out[0][a..b])) - db(rms(&voice[a..b]));
        assert!(level.abs() < 1.0, "{level}");
    }

    #[test]
    fn a_clean_take_is_left_as_it_is() {
        let (_, quiet) = take(0.00003);
        let (out, report) = clean(&[&quiet], SR, 18.0);
        assert!(!report.changed(), "{report:?}");
        assert_eq!(out[0], quiet);
        // All silence: nothing to hear the noise from.
        let (out, report) = clean(&[&vec![0.0; at(2.0)]], SR, 18.0);
        assert!(!report.changed() && out[0].iter().all(|s| *s == 0.0));
    }

    #[test]
    fn a_mains_hum_is_taken_out() {
        for mains in [50.0f32, 60.0] {
            let (voice, mut noisy) = take(0.001);
            for (i, s) in noisy.iter_mut().enumerate() {
                let t = i as f32 / SR;
                *s += 0.02 * (std::f32::consts::TAU * mains * t).sin() + 0.01 * (std::f32::consts::TAU * mains * 3.0 * t).sin();
            }
            let (out, report) = clean(&[&noisy], SR, 0.0);
            assert_eq!(report.hum, Some(mains), "{report:?}");
            // In a pause (past the notches settling): the hum 30 dB down.
            let down = db(rms(&noisy[at(3.2)..at(3.9)])) - db(rms(&out[0][at(3.2)..at(3.9)]));
            assert!(down > 20.0, "{mains}: {down}");
            let (a, b) = (at(2.3), at(2.9));
            let level = db(rms(&out[0][a..b])) - db(rms(&voice[a..b]));
            assert!(level.abs() < 0.3, "{level}");
        }
    }

    #[test]
    fn a_bass_note_is_not_taken_for_a_hum() {
        // A bass on a G1 (49 Hz) and its notes: it moves, a hum does not.
        let mut bass = vec![0f32; at(6.0)];
        for (i, hz) in [49.0, 65.4, 55.0, 73.4, 49.0, 61.7].into_iter().enumerate() {
            sing(&mut bass, hz, i as f32, i as f32 + 0.9);
        }
        let noisy: Vec<f32> = bass.iter().zip(hiss(bass.len(), 0.0005, 3)).map(|(v, n)| v + n).collect();
        assert_eq!(hum(&noisy, SR), None);
    }

    #[test]
    fn stereo_keeps_its_sides() {
        let (voice, noisy) = take(0.004);
        let right: Vec<f32> = voice.iter().zip(hiss(voice.len(), 0.004, 11)).map(|(v, n)| 0.5 * v + n).collect();
        let (out, _) = clean(&[&noisy, &right], SR, 18.0);
        let (a, b) = (at(0.9), at(1.5));
        let side = db(rms(&out[0][a..b])) - db(rms(&out[1][a..b]));
        assert!((side - 6.0).abs() < 0.5, "{side}");
    }
}
