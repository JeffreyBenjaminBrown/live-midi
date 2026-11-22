//! share_bass - a pianist and a drummer share one bass line. The pianist's bass
//! notes choose a small set of pitches (the bass pitch set); each of the drummer's
//! chosen drums plays one of those pitches, lowest drum-rank to lowest pitch, as
//! td1_bass's plucked bass tone. A window shows the drummer how many pitches the set
//! holds, and which.
//!
//! # How to run
//!
//! ```sh
//! pw-jack cargo run --bin share_bass share-bass_between_piano-drums
//! ```
//!
//! The rig (rigs/<name>.org, the argument; that one is the default) says which
//! ports are the piano, the drums and the output, which notes are bass notes and
//! control keys, and which drum plays which pitch; its headlines say how each works.
//! Design: TODO/share-bass-between_piano-drums.org.
//!
//! The piano passes through to the output port (Pianoteq in Reaper), minus the
//! control keys, and minus bass notes while they are toggled silent. While
//! overwriting is on, each bass note joins the set; once the set is full, a new
//! pitch replaces the pitch in the set nearest it, so every drum keeps its rank.
//!
//! Besides the devices it finds, it opens two MIDI inputs of its own, which anything
//! can send to: `aseqsend -p share-bass-piano "90 30 40"` plays a bass note, and
//! `aseqsend -p share-bass-drums "99 76 40"` hits drum 118. For testing:
//! `SHARE_BASS_PIANO_PORT`, `SHARE_BASS_DRUMS_PORT` and `SHARE_BASS_OUTPUT_PORT`
//! replace the rig's port substrings (one each), `MIDI_PULSE_NO_AUDIO=1` runs it
//! silently, and `SHARE_BASS_NO_WINDOW=1` opens no window.

mod bass_tone;

use bass_tone::{hit_tone, kick_drum, note_name, velocity_gain};
use edo_surface::bitmap_font::{draw_text_px, text_width_px};
use edo_surface::drumkit_runtime::audio::{Sampler, Trigger, VoiceId};
use edo_surface::drumkit_runtime::samples::DrumSample;
use midir::os::unix::VirtualInput;
use midir::{Ignore, MidiInput, MidiOutput, MidiOutputConnection};
use serde::Deserialize;
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::{env, thread};

const DEFAULT_RIG: &str = "share-bass_between_piano-drums";
const CLIENT: &str = "share-bass";
const SAMPLE_RATE: u32 = 48_000;
const BUFFER_FRAMES: u32 = 128;
const MASTER_AMPLITUDE: f32 = 1.0;

// ---------------------------------------------------------------- the rig

/// rigs/<name>.org, whose headlines document every field.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Rig {
    piano: PianoRig,
    drums: DrumsRig,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PianoRig {
    port_names: Vec<String>,
    output_port: String,
    highest_bass_note: u8,
    clear_key: u8,
    overwrite_key: u8,
    sounding_key: u8,
    overwriting_at_start: bool,
    sounding_at_start: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DrumsRig {
    port_names: Vec<String>,
    fade_ms: u32,
    kick: bool,
    /// One per pitch of the set, lowest pitch first.
    pitches: Vec<PitchDrums>,
}

/// The drums (MIDI notes) that play one rank of the set.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PitchDrums {
    drum: u8,
    octave_down: Option<u8>,
    octave_up: Option<u8>,
}

impl PitchDrums {
    /// (drum, semitones from the pitch) for each drum given.
    fn drums(&self) -> impl Iterator<Item = (u8, i8)> + '_ {
        [Some((self.drum, 0)), self.octave_down.map(|d| (d, -12)), self.octave_up.map(|d| (d, 12))]
            .into_iter()
            .flatten()
    }
}

fn rig_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../rigs").join(format!("{name}.org"))
}

fn parse_rig(source: &str) -> Result<Rig, String> {
    let table = edo_surface::rig_org::parse_org_table(source)?;
    let rig: Rig = toml::Value::Table(table).try_into().map_err(|e: toml::de::Error| e.to_string())?;
    let piano = &rig.piano;
    let mut notes = vec![
        ("highest_bass_note", piano.highest_bass_note),
        ("clear_key", piano.clear_key),
        ("overwrite_key", piano.overwrite_key),
        ("sounding_key", piano.sounding_key),
    ];
    let keys = [piano.clear_key, piano.overwrite_key, piano.sounding_key];
    if keys.iter().collect::<BTreeSet<_>>().len() < keys.len() {
        return Err("two control keys are the same note".into());
    }
    if rig.drums.pitches.is_empty() {
        return Err("drums: no ELEM pitches, so no drum plays anything".into());
    }
    let mut drums = BTreeSet::new();
    for (rank, pitch) in rig.drums.pitches.iter().enumerate() {
        for (drum, _) in pitch.drums() {
            notes.push(("a drum", drum));
            if !drums.insert(drum) {
                return Err(format!("drum {drum} appears twice (again for pitch {})", rank + 1));
            }
        }
    }
    if let Some((what, note)) = notes.iter().find(|(_, n)| *n > 127) {
        return Err(format!("{what} is {note}, not a MIDI note (0..127)"));
    }
    for (what, list) in [("piano", &piano.port_names), ("drums", &rig.drums.port_names)] {
        if list.is_empty() {
            return Err(format!("{what}: port_names is empty"));
        }
    }
    Ok(rig)
}

fn load_rig(name: &str) -> Result<Rig, String> {
    let path = rig_path(name);
    let source = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    parse_rig(&source).map_err(|e| format!("{}: {e}", path.display()))
}

// ---------------------------------------------------------------- the set

/// The bass pitch set: at most `capacity` distinct MIDI notes.
#[derive(Debug)]
struct BassSet {
    capacity: usize,
    /// (pitch, when it joined), in no order; a larger stamp joined later.
    pitches: Vec<(u8, u64)>,
    clock: u64,
}

/// What adding a pitch did.
#[derive(Debug, PartialEq)]
enum Added {
    /// It was already there.
    Already,
    /// It joined, and the set had room.
    Joined,
    /// It took the place of this pitch, the nearest one (the earlier of two equally
    /// near).
    Replaced(u8),
}

impl BassSet {
    fn new(capacity: usize) -> BassSet {
        BassSet { capacity, pitches: Vec::new(), clock: 0 }
    }

    /// The pitches, lowest first: the order the drum ranks take them in.
    fn sorted(&self) -> Vec<u8> {
        let mut pitches: Vec<u8> = self.pitches.iter().map(|&(p, _)| p).collect();
        pitches.sort_unstable();
        pitches
    }

    fn clear(&mut self) {
        self.pitches.clear();
    }

    /// Add `pitch`. A full set gives up the pitch nearest it, so no other pitch lies
    /// between the two and every other pitch keeps its rank.
    fn add(&mut self, pitch: u8) -> Added {
        if self.pitches.iter().any(|&(p, _)| p == pitch) {
            return Added::Already;
        }
        self.clock += 1;
        if self.pitches.len() < self.capacity {
            self.pitches.push((pitch, self.clock));
            return Added::Joined;
        }
        let nearest = (0..self.pitches.len())
            .min_by_key(|&i| {
                let (p, joined) = self.pitches[i];
                ((p as i16 - pitch as i16).abs(), joined)
            })
            .expect("a full set of capacity >= 1 has a pitch");
        let old = self.pitches[nearest].0;
        self.pitches[nearest] = (pitch, self.clock);
        Added::Replaced(old)
    }
}

// ---------------------------------------------------------------- the piano

/// Everything the pianist controls.
#[derive(Debug)]
struct Piano {
    set: BassSet,
    /// Whether bass notes join the set.
    overwriting: bool,
    /// Whether bass notes sound on the piano.
    sounding: bool,
}

/// What a piano message did.
#[derive(Debug, PartialEq)]
struct PianoEffect {
    /// Pass the message on to the output.
    forward: bool,
    /// What changed, for the terminal; None if nothing did.
    news: Option<String>,
}

impl Piano {
    fn new(rig: &PianoRig, capacity: usize) -> Piano {
        Piano {
            set: BassSet::new(capacity),
            overwriting: rig.overwriting_at_start,
            sounding: rig.sounding_at_start,
        }
    }

    fn on_message(&mut self, message: &[u8], rig: &PianoRig) -> PianoEffect {
        let pass = PianoEffect { forward: true, news: None };
        let [status, note, velocity] = *message else { return pass };
        let kind = status & 0xF0;
        if kind != 0x90 && kind != 0x80 {
            return pass; // the sustain pedal and everything else
        }
        let down = kind == 0x90 && velocity > 0;
        let control = [rig.clear_key, rig.overwrite_key, rig.sounding_key].contains(&note);
        if control {
            let news = down.then(|| {
                if note == rig.clear_key {
                    self.set.clear();
                    "cleared: the set is empty".to_string()
                } else if note == rig.overwrite_key {
                    self.overwriting = !self.overwriting;
                    let verb = if self.overwriting { "now overwrite" } else { "no longer change" };
                    format!("bass notes {verb} the set")
                } else {
                    self.sounding = !self.sounding;
                    let how = if self.sounding { "sounding" } else { "silent" };
                    format!("bass notes are {how} on the piano")
                }
            });
            return PianoEffect { forward: false, news };
        }
        if note > rig.highest_bass_note || !down {
            // A note-off always passes, so nothing hangs when sounding is toggled
            // while a bass note is held.
            return pass;
        }
        let news = match self.overwriting {
            false => None,
            true => match self.set.add(note) {
                Added::Already => None,
                Added::Joined => Some(format!("{} joined", note_name(note))),
                Added::Replaced(old) => Some(format!("{} replaced {}", note_name(note), note_name(old))),
            },
        };
        PianoEffect { forward: self.sounding, news }
    }

    /// "E1 A1 D2 (3 of 4)", lowest first.
    fn describe(&self) -> String {
        let names: Vec<String> = self.set.sorted().into_iter().map(note_name).collect();
        let names = if names.is_empty() { "empty".to_string() } else { names.join(" ") };
        format!("set: {names} ({} of {})", self.set.pitches.len(), self.set.capacity)
    }
}

// ---------------------------------------------------------------- the drums

/// What a drum hit plays.
#[derive(Debug, PartialEq)]
enum Hit {
    /// No ELEM names that note.
    NotADrum,
    /// The drum's rank (counting from 0) has no pitch in the set yet.
    NoPitch { rank: usize },
    /// This MIDI note.
    Plays { rank: usize, note: u8 },
}

fn hit(drums: &[PitchDrums], sorted: &[u8], drum: u8) -> Hit {
    let found = drums.iter().enumerate().find_map(|(rank, d)| {
        d.drums().find(|&(n, _)| n == drum).map(|(_, semitones)| (rank, semitones))
    });
    let Some((rank, semitones)) = found else { return Hit::NotADrum };
    let Some(&pitch) = sorted.get(rank) else { return Hit::NoPitch { rank } };
    match u8::try_from(pitch as i16 + semitones as i16).ok().filter(|&n| n <= 127) {
        Some(note) => Hit::Plays { rank, note },
        None => Hit::NoPitch { rank },
    }
}

/// A drum note-on's (note, velocity). Note-offs mean nothing on the TD-1.
fn drum_note_on(message: &[u8]) -> Option<(u8, u8)> {
    match *message {
        [status, note, velocity] if status & 0xF0 == 0x90 && velocity > 0 => Some((note, velocity)),
        _ => None,
    }
}

// ---------------------------------------------------------------- tones

/// Every bass tone rendered so far, by MIDI note. Rendering one takes up to ~50 ms
/// in a debug build, too long for a hit to wait, so they are rendered in the
/// background at startup, and again for the set's pitches whenever it changes; a
/// hit on a note not ready yet renders it then.
struct Tones {
    rate: u32,
    kick: Option<Arc<Vec<f64>>>,
    ready: Mutex<HashMap<u8, Arc<DrumSample>>>,
}

impl Tones {
    fn get(&self, note: u8) -> Arc<DrumSample> {
        if let Some(tone) = self.ready.lock().unwrap_or_else(|e| e.into_inner()).get(&note) {
            return Arc::clone(tone);
        }
        let tone = hit_tone(note, self.rate, self.kick.as_deref().map(|k| k.as_slice()));
        self.ready.lock().unwrap_or_else(|e| e.into_inner()).insert(note, Arc::clone(&tone));
        tone
    }

    /// Render `notes` on background threads.
    fn prepare(self: &Arc<Self>, notes: Vec<u8>, threads: usize) {
        let queue = Arc::new(Mutex::new(notes));
        for _ in 0..threads {
            let (tones, queue) = (Arc::clone(self), Arc::clone(&queue));
            thread::spawn(move || loop {
                let Some(note) = queue.lock().unwrap_or_else(|e| e.into_inner()).pop() else { return };
                tones.get(note);
            });
        }
    }
}

/// Every note some drum might play from `pitch`.
fn notes_from(pitch: u8, drums: &[PitchDrums]) -> Vec<u8> {
    let shifts: BTreeSet<i8> = drums.iter().flat_map(|d| d.drums().map(|(_, s)| s)).collect();
    let shifted = |s: i8| u8::try_from(pitch as i16 + s as i16).ok().filter(|&n| n <= 127);
    shifts.into_iter().filter_map(shifted).collect()
}

// ---------------------------------------------------------------- running

/// What the MIDI callbacks and the window share.
struct Shared {
    piano: Piano,
    /// The last hit's voice, until the next hit fades it out.
    sounding: Option<VoiceId>,
}

fn lock(shared: &Mutex<Shared>) -> std::sync::MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(|e| e.into_inner())
}

/// The first port whose name contains one of `wanted` (tried in order), ignoring
/// case, skipping any containing one of `avoid`.
fn find_port<'a>(names: &'a [String], wanted: &[String], avoid: &[&str]) -> Option<&'a String> {
    let lower = |s: &str| s.to_lowercase();
    wanted.iter().find_map(|w| {
        names.iter().find(|n| {
            let avoided = avoid.iter().any(|a| !a.is_empty() && lower(n).contains(&lower(a)));
            lower(n).contains(&lower(w)) && !avoided
        })
    })
}

/// `env` if set, else the rig's list.
fn wanted(env_var: &str, rig: &[String]) -> Vec<String> {
    env::var(env_var).map(|v| vec![v]).unwrap_or_else(|_| rig.to_vec())
}

/// Connect `handler` to the first input port matching `wanted` (if any), and to a
/// virtual input of our own, client "share-bass-<what>". Returns the connections, to
/// keep open.
fn listen(
    what: &str,
    wanted: &[String],
    avoid: &[&str],
    handler: Arc<dyn Fn(&[u8]) + Send + Sync>,
) -> Result<Vec<midir::MidiInputConnection<()>>, Box<dyn std::error::Error>> {
    let mut connections = Vec::new();
    let mut virtual_in = MidiInput::new(&format!("{CLIENT}-{what}"))?;
    virtual_in.ignore(Ignore::All);
    let h = Arc::clone(&handler);
    let own = format!("{CLIENT}-{what}");
    connections.push(virtual_in.create_virtual(&own, move |_, m, _| h(m), ()).map_err(|e| e.to_string())?);

    let mut input = MidiInput::new(CLIENT)?;
    input.ignore(Ignore::All);
    let ports = input.ports();
    let names: Vec<String> = ports.iter().map(|p| input.port_name(p).unwrap_or_default()).collect();
    match find_port(&names, wanted, avoid) {
        Some(name) => {
            let port = &ports[names.iter().position(|n| n == name).expect("found among names")];
            println!("{what}: {name:?}");
            let connection = input.connect(port, &own, move |_, m, _| handler(m), ());
            connections.push(connection.map_err(|e| e.to_string())?);
        }
        None => eprintln!(
            "warning: no {what} found (no MIDI input containing any of {wanted:?}); \
             only \"{own}\" listens. Inputs seen: {names:?}"
        ),
    }
    Ok(connections)
}

fn open_output(wanted: &str) -> Result<Option<MidiOutputConnection>, Box<dyn std::error::Error>> {
    let output = MidiOutput::new(CLIENT)?;
    let ports = output.ports();
    let names: Vec<String> = ports.iter().map(|p| output.port_name(p).unwrap_or_default()).collect();
    match find_port(&names, &[wanted.to_string()], &[CLIENT]) {
        Some(name) => {
            let port = &ports[names.iter().position(|n| n == name).expect("found among names")];
            println!("piano output: {name:?}");
            Ok(Some(output.connect(port, "piano-out").map_err(|e| e.to_string())?))
        }
        None => {
            eprintln!(
                "warning: no MIDI output containing {wanted:?}, so the piano sounds nowhere. \
                 Outputs seen: {names:?}"
            );
            Ok(None)
        }
    }
}

fn print_drums(drums: &[PitchDrums]) {
    println!("drums (MIDI notes), by the pitch they play:");
    for (rank, d) in drums.iter().enumerate() {
        let mut parts = vec![format!("{}", d.drum)];
        if let Some(n) = d.octave_down {
            parts.push(format!("{n} an octave down"));
        }
        if let Some(n) = d.octave_up {
            parts.push(format!("{n} an octave up"));
        }
        println!("  pitch {}: {}", rank + 1, parts.join(", "));
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let rig_name = env::args().nth(1).unwrap_or_else(|| DEFAULT_RIG.to_string());
    let rig = Arc::new(load_rig(&rig_name)?);

    let sampler = if env::var_os("MIDI_PULSE_NO_AUDIO").is_some() {
        Sampler::start_null(SAMPLE_RATE, MASTER_AMPLITUDE)
    } else {
        Sampler::start(SAMPLE_RATE, BUFFER_FRAMES, MASTER_AMPLITUDE)?
    };
    let rate = sampler.output_rate() as u32;
    let tones = Arc::new(Tones {
        rate,
        kick: rig.drums.kick.then(|| Arc::new(kick_drum(rate))),
        ready: Mutex::new(HashMap::new()),
    });
    // Every note a drum could play from any bass note, lowest last, since the
    // queue pops from the end and the low notes take longest.
    let mut notes: BTreeSet<u8> = BTreeSet::new();
    for pitch in 0..=rig.piano.highest_bass_note {
        notes.extend(notes_from(pitch, &rig.drums.pitches));
    }
    let workers = thread::available_parallelism().map_or(2, |n| n.get().saturating_sub(2).max(1));
    tones.prepare(notes.into_iter().filter(|&n| n >= 12).collect(), workers);

    let shared = Arc::new(Mutex::new(Shared {
        piano: Piano::new(&rig.piano, rig.drums.pitches.len()),
        sounding: None,
    }));

    let output_port = env::var("SHARE_BASS_OUTPUT_PORT").unwrap_or_else(|_| rig.piano.output_port.clone());
    let output = Mutex::new(open_output(&output_port)?);

    let piano_handler = {
        let (shared, rig, tones) = (Arc::clone(&shared), Arc::clone(&rig), Arc::clone(&tones));
        Arc::new(move |message: &[u8]| {
            let mut s = lock(&shared);
            let effect = s.piano.on_message(message, &rig.piano);
            if effect.forward {
                if let Some(out) = output.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                    let _ = out.send(message);
                }
            }
            if let Some(news) = effect.news {
                println!("{news}; {}", s.piano.describe());
                let set = s.piano.set.sorted();
                let soon: Vec<u8> = set.into_iter().flat_map(|p| notes_from(p, &rig.drums.pitches)).collect();
                drop(s);
                tones.prepare(soon, 1);
            }
        }) as Arc<dyn Fn(&[u8]) + Send + Sync>
    };

    let trigger: Trigger = sampler.trigger();
    let fade_secs = rig.drums.fade_ms as f32 / 1000.0;
    let drums_handler = {
        let (shared, rig, tones) = (Arc::clone(&shared), Arc::clone(&rig), Arc::clone(&tones));
        Arc::new(move |message: &[u8]| {
            let Some((drum, velocity)) = drum_note_on(message) else { return };
            let mut s = lock(&shared);
            match hit(&rig.drums.pitches, &s.piano.set.sorted(), drum) {
                Hit::NotADrum => {}
                Hit::NoPitch { rank } => println!("drum {drum}: the set has no pitch {} yet", rank + 1),
                Hit::Plays { rank, note } => {
                    if let Some(previous) = s.sounding.take() {
                        trigger.fade_out(previous, fade_secs);
                    }
                    s.sounding = Some(trigger.fire(tones.get(note), velocity_gain(velocity)));
                    println!("drum {drum}, velocity {velocity}: {} (pitch {})", note_name(note), rank + 1);
                }
            }
        }) as Arc<dyn Fn(&[u8]) + Send + Sync>
    };

    let piano_wanted = wanted("SHARE_BASS_PIANO_PORT", &rig.piano.port_names);
    let drums_wanted = wanted("SHARE_BASS_DRUMS_PORT", &rig.drums.port_names);
    // The piano is never the output (a loop) nor the drums, nor one of our own ports.
    let mut piano_avoid: Vec<&str> = vec![CLIENT, output_port.as_str()];
    piano_avoid.extend(drums_wanted.iter().map(String::as_str));
    let _piano = listen("piano", &piano_wanted, &piano_avoid, piano_handler)?;
    let _drums = listen("drums", &drums_wanted, &[CLIENT], drums_handler)?;

    print_drums(&rig.drums.pitches);
    let p = &rig.piano;
    println!(
        "share_bass: bass notes are {} and below. Keys: {} clears the set, {} toggles overwriting, \
         {} toggles whether bass notes sound. Overwriting {}, bass {}. Ctrl-C to stop.",
        note_name(p.highest_bass_note),
        note_name(p.clear_key),
        note_name(p.overwrite_key),
        note_name(p.sounding_key),
        if p.overwriting_at_start { "on" } else { "off" },
        if p.sounding_at_start { "sounding" } else { "silent" },
    );
    println!("{}", lock(&shared).piano.describe());

    if env::var_os("SHARE_BASS_NO_WINDOW").is_none() {
        if let Err(e) = run_window(&shared) {
            eprintln!("warning: the drummer's window did not open ({e}); running without it");
        }
    }
    loop {
        thread::park();
    }
}

// ---------------------------------------------------------------- the window

const WIN_W: usize = 640;
const WIN_H: usize = 420;
const BACKGROUND: u32 = 0x10_10_14;
const WHITE: u32 = 0xF0_F0_F0;
const DIM: u32 = 0x70_70_78;
const ON: u32 = 0x60_E0_80;

/// The drummer's display, until the window is closed (which leaves the rest
/// running).
fn run_window(shared: &Mutex<Shared>) -> Result<(), String> {
    use minifb::{Window, WindowOptions};
    if env::var("DISPLAY").is_err() {
        env::set_var("DISPLAY", ":0");
    }
    let options = WindowOptions { resize: false, ..WindowOptions::default() };
    let mut window = Window::new("bass pitches", WIN_W, WIN_H, options).map_err(|e| e.to_string())?;
    let mut buf = vec![BACKGROUND; WIN_W * WIN_H];
    while window.is_open() {
        paint(&mut buf, &lock(shared).piano);
        window.update_with_buffer(&buf, WIN_W, WIN_H).map_err(|e| e.to_string())?;
        thread::sleep(Duration::from_millis(30));
    }
    Ok(())
}

/// Draw the drummer's display of `piano` into `buf` (WIN_W x WIN_H): the count huge,
/// the pitches by rank under it, and the two toggles along the bottom.
fn paint(buf: &mut [u32], piano: &Piano) {
    let (sorted, capacity) = (piano.set.sorted(), piano.set.capacity);
    buf.fill(BACKGROUND);
    let mut centered = |text: &str, y: i32, px: f32, color: u32| {
        let x = (WIN_W as i32 - text_width_px(text, px)) / 2;
        draw_text_px(buf, WIN_W, WIN_H, text, x, y, px, color);
    };
    centered(&sorted.len().to_string(), 10, 220.0, WHITE);
    let names: Vec<String> =
        (0..capacity).map(|rank| sorted.get(rank).map_or("-".to_string(), |&p| note_name(p))).collect();
    centered(&names.join("  "), 270, 44.0, WHITE);
    centered(&format!("of {capacity}"), 330, 24.0, DIM);
    let overwriting = if piano.overwriting { ("overwriting", ON) } else { ("not overwriting", DIM) };
    let sounding = if piano.sounding { ("piano bass sounding", ON) } else { ("piano bass silent", DIM) };
    let y = WIN_H as i32 - 40;
    draw_text_px(buf, WIN_W, WIN_H, overwriting.0, 16, y, 22.0, overwriting.1);
    let w = text_width_px(sounding.0, 22.0);
    draw_text_px(buf, WIN_W, WIN_H, sounding.0, WIN_W as i32 - 16 - w, y, 22.0, sounding.1);
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    fn shipped() -> Rig {
        load_rig(DEFAULT_RIG).unwrap()
    }

    /// The shipped rig with its piano's keys and split as given, so a test does not
    /// depend on what the rig file says.
    fn piano_rig(highest_bass_note: u8, keys: [u8; 3]) -> PianoRig {
        let [clear_key, overwrite_key, sounding_key] = keys;
        PianoRig {
            highest_bass_note,
            clear_key,
            overwrite_key,
            sounding_key,
            overwriting_at_start: true,
            sounding_at_start: true,
            ..shipped().piano
        }
    }

    const KEYS: [u8; 3] = [21, 22, 23];
    const SPLIT: u8 = 52;

    fn on(note: u8) -> [u8; 3] {
        [0x90, note, 100]
    }

    fn off(note: u8) -> [u8; 3] {
        [0x80, note, 0]
    }

    #[test]
    fn the_shipped_rig_loads() {
        shipped();
    }

    #[test]
    fn a_set_with_room_takes_every_new_pitch() {
        let mut set = BassSet::new(3);
        assert_eq!(set.add(40), Added::Joined);
        assert_eq!(set.add(30), Added::Joined);
        assert_eq!(set.add(40), Added::Already);
        assert_eq!(set.add(35), Added::Joined);
        assert_eq!(set.sorted(), [30, 35, 40]);
    }

    #[test]
    fn a_full_set_gives_up_the_nearest_pitch_so_ranks_hold() {
        let mut set = BassSet::new(3);
        for p in [30, 35, 40] {
            set.add(p);
        }
        assert_eq!(set.add(42), Added::Replaced(40));
        assert_eq!(set.sorted(), [30, 35, 42]);
        assert_eq!(set.add(20), Added::Replaced(30));
        assert_eq!(set.add(36), Added::Replaced(35));
        assert_eq!(set.sorted(), [20, 36, 42]);
        // 39 is 3 from both 36 and 42: the one that joined earlier (42) goes.
        assert_eq!(set.add(39), Added::Replaced(42));
        assert_eq!(set.sorted(), [20, 36, 39]);
    }

    #[test]
    fn replacing_the_nearest_never_reorders_the_others() {
        let mut set = BassSet::new(4);
        let mut x = 12345u32;
        for _ in 0..2000 {
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let pitch = 20 + (x >> 16) as u8 % 40;
            let before = set.sorted();
            if let Added::Replaced(old) = set.add(pitch) {
                let rank = before.iter().position(|&p| p == old).unwrap();
                let after = set.sorted();
                assert_eq!(after[rank], pitch, "{before:?} + {pitch} -> {after:?}");
            }
        }
    }

    #[test]
    fn control_keys_act_on_press_and_never_sound() {
        let rig = piano_rig(SPLIT, KEYS);
        let mut piano = Piano::new(&rig, 3);
        piano.on_message(&on(SPLIT - 10), &rig);
        assert_eq!(piano.set.sorted(), [SPLIT - 10]);
        let [clear, overwrite, sounding] = KEYS;
        for key in KEYS {
            assert!(!piano.on_message(&off(key), &rig).forward);
        }
        assert!(piano.overwriting && piano.sounding && !piano.set.sorted().is_empty());
        assert!(!piano.on_message(&on(overwrite), &rig).forward);
        assert!(!piano.overwriting);
        assert!(!piano.on_message(&on(sounding), &rig).forward);
        assert!(!piano.sounding);
        assert!(!piano.on_message(&on(clear), &rig).forward);
        assert!(piano.set.sorted().is_empty());
        assert!(!piano.overwriting && !piano.sounding); // independent of the clear
        piano.on_message(&on(overwrite), &rig);
        assert!(piano.overwriting && !piano.sounding);
    }

    #[test]
    fn only_bass_notes_join_and_only_while_overwriting() {
        let rig = piano_rig(SPLIT, KEYS);
        let mut piano = Piano::new(&rig, 3);
        assert!(piano.on_message(&on(SPLIT + 1), &rig).forward);
        assert!(piano.on_message(&on(SPLIT), &rig).forward);
        assert_eq!(piano.set.sorted(), [SPLIT]);
        piano.on_message(&on(KEYS[1]), &rig); // overwriting off
        assert_eq!(piano.on_message(&on(SPLIT - 5), &rig), PianoEffect { forward: true, news: None });
        assert_eq!(piano.set.sorted(), [SPLIT]);
    }

    #[test]
    fn silent_bass_notes_still_join_and_their_note_offs_still_pass() {
        let rig = piano_rig(SPLIT, KEYS);
        let mut piano = Piano::new(&rig, 3);
        piano.on_message(&on(KEYS[2]), &rig); // silent
        let bass = SPLIT - 3;
        let effect = piano.on_message(&on(bass), &rig);
        assert!(!effect.forward && effect.news.is_some());
        assert_eq!(piano.set.sorted(), [bass]);
        assert!(piano.on_message(&off(bass), &rig).forward);
        assert!(piano.on_message(&[0x90, bass, 0], &rig).forward); // note-on at 0 is a note-off
        assert!(piano.on_message(&on(SPLIT + 1), &rig).forward); // treble always sounds
        assert!(piano.on_message(&[0xB0, 64, 127], &rig).forward); // the sustain pedal
    }

    fn drums(spec: &[(u8, Option<u8>, Option<u8>)]) -> Vec<PitchDrums> {
        let elem = |&(drum, octave_down, octave_up)| PitchDrums { drum, octave_down, octave_up };
        spec.iter().map(elem).collect()
    }

    #[test]
    fn each_drum_plays_its_ranks_pitch_or_an_octave_of_it() {
        let d = drums(&[(100, Some(101), Some(102)), (110, None, None), (120, None, Some(121))]);
        let set = [30, 40];
        assert_eq!(hit(&d, &set, 100), Hit::Plays { rank: 0, note: 30 });
        assert_eq!(hit(&d, &set, 101), Hit::Plays { rank: 0, note: 18 });
        assert_eq!(hit(&d, &set, 102), Hit::Plays { rank: 0, note: 42 });
        assert_eq!(hit(&d, &set, 110), Hit::Plays { rank: 1, note: 40 });
        assert_eq!(hit(&d, &set, 120), Hit::NoPitch { rank: 2 });
        assert_eq!(hit(&d, &set, 121), Hit::NoPitch { rank: 2 });
        assert_eq!(hit(&d, &set, 99), Hit::NotADrum);
        assert_eq!(hit(&d, &[5], 101), Hit::NoPitch { rank: 0 }); // below note 0
    }

    #[test]
    fn only_drum_note_ons_are_hits() {
        assert_eq!(drum_note_on(&[0x99, 118, 40]), Some((118, 40)));
        assert_eq!(drum_note_on(&[0x99, 118, 0]), None);
        assert_eq!(drum_note_on(&[0x89, 118, 64]), None);
        assert_eq!(drum_note_on(&[0xB9, 4, 0]), None);
    }

    /// A minimal rig in the org format, with `extra` headlines added to the last
    /// ELEM pitches and `piano` lines added to the piano table.
    fn fixture(piano: &str, extra: &str) -> String {
        format!(
            "* rig\n** TABLE piano\n*** PARAM port_names = [\"keyb\"]\n\
             *** PARAM output_port = \"out\"\n*** PARAM clear_key = 21\n\
             *** PARAM overwrite_key = 22\n*** PARAM overwriting_at_start = true\n\
             *** PARAM sounding_at_start = true\n{piano}\
             ** TABLE drums\n*** PARAM port_names = [\"TD-1\"]\n*** PARAM fade_ms = 20\n\
             *** PARAM kick = false\n*** ELEM pitches\n**** PARAM drum = 118\n\
             *** ELEM pitches\n**** PARAM drum = 43\n{extra}"
        )
    }

    const GOOD_PIANO: &str = "*** PARAM sounding_key = 23\n*** PARAM highest_bass_note = 52\n";

    #[test]
    fn the_rig_rejects_repeated_drums_and_keys_and_unknown_fields() {
        let rig = parse_rig(&fixture(GOOD_PIANO, "**** PARAM octave_up = 58\n")).unwrap();
        assert_eq!(rig.drums.pitches.len(), 2);
        let err = parse_rig(&fixture(GOOD_PIANO, "**** PARAM octave_down = 118\n")).unwrap_err();
        assert!(err.contains("twice"), "{err}");
        let same_keys = "*** PARAM sounding_key = 21\n*** PARAM highest_bass_note = 52\n";
        assert!(parse_rig(&fixture(same_keys, "")).is_err());
        let past_127 = "*** PARAM sounding_key = 23\n*** PARAM highest_bass_note = 128\n";
        assert!(parse_rig(&fixture(past_127, "")).is_err());
        assert!(parse_rig(&fixture(GOOD_PIANO, "**** PARAM octave = 58\n")).is_err());
        assert!(parse_rig(&fixture("*** PARAM sounding_key = 23\n", "")).is_err()); // a field missing
    }

    #[test]
    fn ports_match_by_substring_in_the_rigs_order_ignoring_case() {
        let names: Vec<String> = [
            "Midi Through:Midi Through Port-0 14:0",
            "TD-1:TD-1 MIDI 1 20:0",
            "Digital Piano:MIDI 1 24:0",
        ]
        .map(String::from)
        .to_vec();
        let want = |w: &[&str]| w.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(find_port(&names, &want(&["keyb", "PIAN"]), &[]), Some(&names[2]));
        assert_eq!(find_port(&names, &want(&["td-1"]), &[]), Some(&names[1]));
        assert_eq!(find_port(&names, &want(&["midi"]), &["Midi Through", "td-1"]), Some(&names[2]));
        assert_eq!(find_port(&names, &want(&["nord"]), &[]), None);
    }

    #[test]
    fn notes_from_a_pitch_cover_every_octave_a_drum_plays() {
        let d = drums(&[(100, None, Some(102)), (110, Some(111), None)]);
        assert_eq!(notes_from(40, &d), [28, 40, 52]);
        assert_eq!(notes_from(5, &d), [5, 17]);
    }

    /// Not a check: writes the display, as raw 0xRRGGBB words, to the file named by
    /// SHARE_BASS_SNAPSHOT, for a look at it without opening a window.
    #[test]
    #[ignore]
    fn snapshot_the_display() {
        let rig = piano_rig(SPLIT, KEYS);
        let mut piano = Piano::new(&rig, 3);
        for note in [28, 33, 38] {
            piano.on_message(&on(note), &rig);
        }
        piano.on_message(&on(KEYS[2]), &rig);
        let mut buf = vec![0; WIN_W * WIN_H];
        paint(&mut buf, &piano);
        let bytes: Vec<u8> = buf.iter().flat_map(|w| w.to_le_bytes()).collect();
        std::fs::write(env::var("SHARE_BASS_SNAPSHOT").unwrap(), bytes).unwrap();
    }
}
