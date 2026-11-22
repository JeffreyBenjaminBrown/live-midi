//! The bass tone td1_bass and share_bass play: a plucked string heard through a
//! magnetic pickup, optionally with a kick drum under its start. Shared by both
//! binaries (each declares `mod bass_tone;`), so each uses only part of it.
#![allow(dead_code)]

use edo_surface::drumkit_runtime::samples::DrumSample;
use std::f64::consts::{PI, TAU};
use std::sync::Arc;

/// Velocity 127 plays at full level, velocity 0 would be this many dB quieter.
pub const VELOCITY_RANGE_DB: f32 = 24.0;

// The tone is a plucked string heard through a magnetic pickup, built from its
// harmonics. A string plucked at fraction p of its length (from the bridge) and heard
// by a pickup at q has harmonic k at sin(k pi p) * sin(k pi q) / k: the plucked
// shape gives 1/k^2, the pickup hears the string's velocity, which gives back a k,
// and each position notches the spectrum. A tone control rolls off the top, and
// higher harmonics die away faster, which is what makes the start sound plucked.
// (The first version was a sawtooth-like stack with a kick-drum pitch drop and heavy
// clipping, which sounded farty.)

pub const TONE_SECS: f64 = 2.5;
pub const ATTACK_SECS: f64 = 0.003;
pub const FADE_OUT_SECS: f64 = 0.05;
/// Where the string is plucked, as a fraction of its length from the bridge. Nearer
/// the bridge (smaller) is brighter and thinner.
pub const PLUCK_POSITION: f64 = 0.2;
/// Where the pickup sits, likewise.
pub const PICKUP_POSITION: f64 = 0.15;
/// The tone control: harmonics above this roll off by 6 dB per octave.
pub const TONE_CUTOFF_HZ: f64 = 1000.0;
/// Harmonics above this are left out; after the roll-off they are inaudible.
pub const MAX_HARMONIC_HZ: f64 = 3000.0;
/// How long a harmonic would take to fall by a factor of e if its frequency were 0.
/// The decay time halves at DECAY_HALVING_HZ, thirds at twice that, and so on.
pub const SUSTAIN_SECS: f64 = 1.2;
pub const DECAY_HALVING_HZ: f64 = 150.0;
/// Soft-clipping drive (tanh): 0 is clean. More is louder and grittier.
pub const DRIVE: f64 = 0.0;

// The kick drum, part of every hit's tone when td1_bass.toml says `kick = true`: a
// sine whose pitch falls fast from KICK_START_HZ to KICK_END_HZ (the drum head's
// thump), plus a short burst of noise (the beater's click). It is over within
// KICK_SECS, so it does not sustain like the bass. It does not follow the frets.
pub const KICK_SECS: f64 = 0.5;
pub const KICK_START_HZ: f64 = 160.0;
pub const KICK_END_HZ: f64 = 50.0;
/// The pitch covers all but 1/e of its fall in this long.
pub const KICK_PITCH_SECS: f64 = 0.035;
/// The thump falls by a factor of e in this long.
pub const KICK_DECAY_SECS: f64 = 0.12;
pub const KICK_CLICK_LEVEL: f64 = 0.3;
pub const KICK_CLICK_SECS: f64 = 0.004;
/// The kick's peak, relative to the bass's.
pub const KICK_LEVEL: f64 = 1.0;
/// Bass plus kick can peak well above full scale (up to ~1.75), so while the kick
/// sounds the sum is soft-limited: untouched below this level, squeezed smoothly
/// toward 1 above it. The bass alone is never limited.
pub const LIMIT_KNEE: f64 = 0.7;

/// Render one hit of the bass tone at `hz`, peak-normalized to 1.
pub fn bass_tone(hz: f64, sample_rate: u32) -> DrumSample {
    let rate = sample_rate as f64;
    let len = (TONE_SECS * rate) as usize;
    let mut sum = vec![0.0f64; len];
    for k in (1..).take_while(|&k| k as f64 * hz < MAX_HARMONIC_HZ) {
        let (k, f) = (k as f64, k as f64 * hz);
        let amplitude = (k * PI * PLUCK_POSITION).sin() * (k * PI * PICKUP_POSITION).sin() / k
            / (1.0 + (f / TONE_CUTOFF_HZ).powi(2)).sqrt();
        let decay_secs = SUSTAIN_SECS / (1.0 + f / DECAY_HALVING_HZ);
        // A phasor that turns by this harmonic's frequency and shrinks by its decay
        // every frame; its imaginary part is the decaying sine.
        let shrink = (-1.0 / (decay_secs * rate)).exp();
        let (turn_cos, turn_sin) = ((TAU * f / rate).cos(), (TAU * f / rate).sin());
        let (mut re, mut im) = (amplitude, 0.0);
        for s in sum.iter_mut() {
            *s += im;
            (re, im) = (shrink * (re * turn_cos - im * turn_sin), shrink * (re * turn_sin + im * turn_cos));
        }
    }
    let mut frames: Vec<f32> = sum
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let attack = (i as f64 / (ATTACK_SECS * rate)).min(1.0);
            let fade_out = ((len - i) as f64 / (FADE_OUT_SECS * rate)).min(1.0);
            (s * attack * fade_out) as f32
        })
        .collect();
    let peak = frames.iter().fold(0.0f32, |m, s| m.max(s.abs())).max(1e-9);
    for s in frames.iter_mut() {
        let x = (*s / peak) as f64;
        *s = if DRIVE > 0.0 { (DRIVE * x).tanh() / DRIVE.tanh() } else { x } as f32;
    }
    DrumSample { frames, sample_rate }
}

/// The kick drum alone, peak-normalized to 1.
pub fn kick_drum(sample_rate: u32) -> Vec<f64> {
    let rate = sample_rate as f64;
    let len = (KICK_SECS * rate) as usize;
    let mut noise = 0x9E37_79B9_7F4A_7C15u64; // xorshift state, any nonzero seed
    let mut phase = 0.0f64; // in cycles
    let mut frames: Vec<f64> = (0..len)
        .map(|i| {
            let t = i as f64 / rate;
            phase += (KICK_END_HZ + (KICK_START_HZ - KICK_END_HZ) * (-t / KICK_PITCH_SECS).exp()) / rate;
            noise ^= noise << 13;
            noise ^= noise >> 7;
            noise ^= noise << 17;
            let white = noise as f64 / u64::MAX as f64 * 2.0 - 1.0;
            let thump = (TAU * phase).sin() * (-t / KICK_DECAY_SECS).exp();
            let click = KICK_CLICK_LEVEL * white * (-t / KICK_CLICK_SECS).exp();
            let fade_out = ((len - i) as f64 / (FADE_OUT_SECS * rate)).min(1.0);
            (thump + click) * fade_out
        })
        .collect();
    let peak = frames.iter().fold(0.0f64, |m, s| m.max(s.abs())).max(1e-9);
    for s in frames.iter_mut() {
        *s /= peak;
    }
    frames
}

/// Identity below LIMIT_KNEE; above it, a tanh curve that meets it smoothly and
/// approaches 1.
pub fn soft_limit(x: f64) -> f64 {
    let over = x.abs() - LIMIT_KNEE;
    if over <= 0.0 {
        return x;
    }
    let room = 1.0 - LIMIT_KNEE;
    x.signum() * (LIMIT_KNEE + room * (over / room).tanh())
}

/// `bass` with `kick` under its start, soft-limited while the kick lasts.
pub fn add_kick(bass: DrumSample, kick: &[f64]) -> DrumSample {
    let mut frames = bass.frames;
    for (s, k) in frames.iter_mut().zip(kick) {
        *s = soft_limit(*s as f64 + KICK_LEVEL * k) as f32;
    }
    DrumSample { frames, sample_rate: bass.sample_rate }
}

pub fn velocity_gain(velocity: u8) -> f32 {
    let db = -VELOCITY_RANGE_DB * (1.0 - velocity as f32 / 127.0);
    10f32.powf(db / 20.0)
}

pub fn midi_hz(note: u8) -> f64 {
    440.0 * 2f64.powf((note as f64 - 69.0) / 12.0)
}

pub fn note_name(note: u8) -> String {
    const NAMES: [&str; 12] = ["C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B"];
    format!("{}{}", NAMES[note as usize % 12], note as i32 / 12 - 1)
}

/// One hit's tone at MIDI `note`: the bass, with `kick` under it if given.
pub fn hit_tone(note: u8, sample_rate: u32, kick: Option<&[f64]>) -> Arc<DrumSample> {
    let bass = bass_tone(midi_hz(note), sample_rate);
    Arc::new(match kick {
        Some(kick) => add_kick(bass, kick),
        None => bass,
    })
}

/// The period with the strongest autocorrelation, searched between 0.4 and 1.4
/// times the expected one (so a tone an octave too high would be caught), over a
/// stretch after the attack's pitch drop.
#[cfg(test)]
pub fn measured_hz(tone: &DrumSample, expected_hz: f64) -> f64 {
    let rate = tone.sample_rate as f64;
    let x = &tone.frames[(0.15 * rate) as usize..(0.55 * rate) as usize];
    let expected = rate / expected_hz;
    let lags = (0.4 * expected) as usize..(1.4 * expected) as usize;
    let score = |lag: usize| -> f64 {
        x.iter().zip(&x[lag..]).map(|(a, b)| (a * b) as f64).sum::<f64>() / (x.len() - lag) as f64
    };
    let best = lags.max_by(|&a, &b| score(a).total_cmp(&score(b))).unwrap();
    rate / best as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_RATE: u32 = 48_000;
    /// E1, the lowest bass string.
    const LOW_E: u8 = 28;

    #[test]
    fn midi_notes_name_and_tune_like_a_piano() {
        assert_eq!(midi_hz(69), 440.0);
        assert!((midi_hz(57) - 220.0).abs() < 1e-9);
        assert_eq!(note_name(69), "A4");
        assert_eq!(note_name(60), "C4");
        assert_eq!(note_name(28), "E1");
    }

    #[test]
    fn the_soft_limit_leaves_quiet_samples_alone_and_keeps_loud_ones_under_1() {
        for x in [0.0, 0.3, -0.5, LIMIT_KNEE, -LIMIT_KNEE] {
            assert_eq!(soft_limit(x), x);
        }
        let mut last = LIMIT_KNEE;
        for x in [0.71, 0.8, 1.0, 1.5, 2.0] {
            let y = soft_limit(x);
            assert!(last < y && y < 1.0, "{x} -> {y}");
            assert_eq!(soft_limit(-x), -y);
            last = y;
        }
        assert!(soft_limit(10.0) <= 1.0);
    }

    #[test]
    fn the_kick_thumps_at_the_start_and_leaves_the_rest_of_the_bass_alone() {
        let bass = bass_tone(midi_hz(LOW_E), SAMPLE_RATE);
        let kick = kick_drum(SAMPLE_RATE);
        let both = add_kick(bass.clone(), &kick);
        let end = kick.len();
        assert!(end < bass.frames.len());
        assert_eq!(both.frames[end..], bass.frames[end..]);
        let energy = |f: &[f32]| f.iter().map(|&s| (s * s) as f64).sum::<f64>();
        let thump = end / 8; // the kick's first ~60 ms, while it is about as strong as the bass
        assert!(energy(&both.frames[..thump]) > 1.4 * energy(&bass.frames[..thump]));
        assert!(both.frames.iter().all(|s| s.abs() < 1.0));
    }
}
