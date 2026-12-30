//! The spoken count-in's voice, heard by the lyrics model.

use engine::count::{SpokenCount, Tongue, NUMBERS};

/// Out of order and a few at a time: counting in order, the model guesses
/// what comes next instead of listening.
const GROUPS: [[usize; 4]; 3] = [[7, 2, 11, 4], [9, 12, 5, 3], [10, 6, 8, 1]];

/// `numbers` one after another, a beat apart at 100 BPM.
fn counted(count: &SpokenCount, numbers: &[usize], rate: f32) -> Vec<f32> {
    let beat = (0.6 * rate) as usize;
    let mut audio = vec![0f32; beat * (numbers.len() + 1)];
    for (at, &number) in numbers.iter().enumerate() {
        for (i, sample) in count.word(number).iter().enumerate() {
            audio[at * beat + beat / 2 + i] += sample;
        }
    }
    audio
}

/// With the model downloaded (PULSE_LYRICS_MODEL, or Pulse's own folder), it
/// understands most of the numbers the voice says. PULSE_COUNT_WAV keeps what it heard.
#[test]
#[ignore = "needs the lyrics model"]
fn the_lyrics_model_understands_the_spoken_count() {
    let dir = std::env::var_os("PULSE_LYRICS_MODEL").map(std::path::PathBuf::from).unwrap_or_else(|| {
        std::path::PathBuf::from(std::env::var_os("HOME").unwrap()).join("Library/Application Support/Pulse/Models/whisper-small")
    });
    let mut whisper = stems::whisper::Whisper::load(&dir).unwrap();
    let rate = 48_000.0;
    for (tongue, code, names) in [
        (Tongue::Spanish, "es", ["uno", "dos", "tres", "cuatro", "cinco", "seis", "siete", "ocho", "nueve", "diez", "once", "doce"]),
        (Tongue::English, "en", ["one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven", "twelve"]),
    ] {
        let count = SpokenCount::new(tongue, rate);
        let mut understood = 0;
        for (g, group) in GROUPS.iter().enumerate() {
            let audio = counted(&count, group, rate);
            if let Some(folder) = std::env::var_os("PULSE_COUNT_WAV") {
                let spec = hound::WavSpec { channels: 1, sample_rate: rate as u32, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
                let mut writer = hound::WavWriter::create(std::path::Path::new(&folder).join(format!("cuenta-{code}-{g}.wav")), spec).unwrap();
                audio.iter().for_each(|s| writer.write_sample((s * 32767.0) as i16).unwrap());
                writer.finalize().unwrap();
            }
            let transcript = whisper.transcribe(&audio, rate, Some(code), |_| true).unwrap();
            let heard: String = transcript.segments.iter().map(|s| s.text.as_str()).collect::<Vec<_>>().join(" ").to_lowercase();
            let words: Vec<&str> = heard.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
            // Each number where it was said, written out or in figures.
            let right = group.iter().zip(&words).filter(|(n, word)| **word == names[**n - 1] || **word == n.to_string()).count();
            println!("{code} {group:?}: {right} in «{heard}»");
            understood += right;
        }
        // The model is unsure of loose words, a person's too: most is enough.
        assert!(understood >= 9, "{code}: {understood} of {NUMBERS}");
    }
}
