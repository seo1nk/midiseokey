//! Names for held keys and for the chord they form with the notes that the pedal
//! keeps. A chord name depends only on the notes around one
//! moment, never on earlier frames, so seeking, a second window and a video all
//! read the same name.
use std::fmt;

/// A set of keys gets its name once it has lasted this long. The fingers of one
/// strike never land or leave together.
pub(crate) const SETTLE_US: i64 = 50_000;
/// A name stays this long after its keys, to bridge the move to the next chord.
pub(crate) const LINGER_US: i64 = 500_000;
/// Notes released longer ago than this no longer matter.
pub const CHORD_PAST_US: u64 = (SETTLE_US + LINGER_US) as u64;
/// The pedal keeps a released note in the chord for this long at most. By then
/// it has faded on a piano.
pub const CHORD_RING_US: u64 = 10_000_000;
/// How far ahead a song has to be known. Its broken chords are named from their
/// first note.
pub const CHORD_FUTURE_US: u64 = 4_000_000;
/// Two chords overlap for up to this long, as the pedal changes after the bass.
const OVERLAP_US: i64 = 200_000;
/// Only a note below middle C starts a new chord on its own.
const BASS_BELOW: u8 = 60;

/// A note as a letter with at most one sharp or flat.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Spelling {
    /// Steps above C, `0..7`.
    letter: u8,
    accidental: i8,
}

const NATURAL: [i8; 7] = [0, 2, 4, 5, 7, 9, 11];

const fn spell(letter: u8, accidental: i8) -> Spelling {
    Spelling { letter, accidental }
}

/// The usual names of the black keys, which mix sharps and flats.
const MAJOR: [Spelling; 12] = [
    spell(0, 0),
    spell(1, -1),
    spell(1, 0),
    spell(2, -1),
    spell(2, 0),
    spell(3, 0),
    spell(3, 1),
    spell(4, 0),
    spell(5, -1),
    spell(5, 0),
    spell(6, -1),
    spell(6, 0),
];

/// Minor chords are rarely called D♭m or A♭m.
fn minor(pitch_class: u8) -> Spelling {
    match pitch_class {
        1 => spell(0, 1),
        8 => spell(4, 1),
        other => MAJOR[usize::from(other % 12)],
    }
}

/// Without a chord.
fn plain(pitch_class: u8) -> Spelling {
    match pitch_class {
        1 => spell(0, 1),
        other => MAJOR[usize::from(other % 12)],
    }
}

impl fmt::Display for Spelling {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let letter = ["C", "D", "E", "F", "G", "A", "B"][usize::from(self.letter % 7)];
        let accidental = match self.accidental {
            1 => "♯",
            -1 => "♭",
            _ => "",
        };
        write!(f, "{letter}{accidental}")
    }
}

/// A key's name with its octave. Middle C is C4.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NoteName {
    spelling: Spelling,
    octave: i8,
}

impl NoteName {
    /// Spells the key as part of `chord`, or by its usual name.
    #[must_use]
    pub fn new(pitch: u8, chord: Option<&Chord>) -> Self {
        let spelling = chord.map_or_else(|| plain(pitch % 12), |chord| chord.spell(pitch % 12));
        // C♭4 is the key below C4, and B♯3 is C4.
        let natural = i16::from(pitch) - i16::from(spelling.accidental);
        Self {
            spelling,
            octave: (natural.div_euclid(12) - 1) as i8,
        }
    }
}

impl fmt::Display for NoteName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}", self.spelling, self.octave)
    }
}

const fn tones(intervals: &[u8]) -> u16 {
    let mut mask = 1;
    let mut i = 0;
    while i < intervals.len() {
        mask |= 1 << intervals[i];
        i += 1;
    }
    mask
}

struct Kind {
    /// Bit `n` is the note `n` half steps above the root.
    tones: u16,
    suffix: &'static str,
}

const fn kind(intervals: &[u8], suffix: &'static str) -> Kind {
    Kind {
        tones: tones(intervals),
        suffix,
    }
}

/// Plain triads and sevenths. Only these may stand on a foreign bass note or
/// lack their fifth while inverted. More remote readings would only confuse.
const COMMON: usize = 5;

/// Where inversions are ambiguous, the first one wins.
const KINDS: &[Kind] = &[
    kind(&[4, 7], ""),
    kind(&[3, 7], "m"),
    kind(&[4, 7, 10], "7"),
    kind(&[3, 7, 10], "m7"),
    kind(&[4, 7, 11], "maj7"),
    kind(&[3, 6, 10], "m7♭5"),
    kind(&[3, 6], "dim"),
    kind(&[3, 6, 9], "dim7"),
    kind(&[4, 8], "aug"),
    kind(&[3, 7, 11], "mMaj7"),
    kind(&[4, 7, 9], "6"),
    kind(&[3, 7, 9], "m6"),
    kind(&[5, 7], "sus4"),
    kind(&[2, 7], "sus2"),
    kind(&[5, 7, 10], "7sus4"),
    kind(&[2, 4, 7], "add9"),
    kind(&[2, 3, 7], "madd9"),
    kind(&[2, 4, 7, 10], "9"),
    kind(&[2, 3, 7, 10], "m9"),
    kind(&[2, 4, 7, 11], "maj9"),
    kind(&[2, 3, 7, 11], "mMaj9"),
    kind(&[2, 4, 7, 9], "69"),
    kind(&[2, 3, 7, 9], "m69"),
    kind(&[1, 4, 7, 10], "7♭9"),
    kind(&[3, 4, 7, 10], "7♯9"),
    kind(&[2, 5, 7, 10], "9sus4"),
    kind(&[1, 5, 7, 10], "7sus4♭9"),
    kind(&[4, 6, 10], "7♭5"),
    kind(&[4, 8, 10], "7♯5"),
    kind(&[4, 8, 11], "maj7♯5"),
    kind(&[4, 6, 7, 10], "7♯11"),
    kind(&[4, 6, 7, 11], "maj7♯11"),
    kind(&[2, 4, 6, 7, 10], "9♯11"),
    kind(&[2, 4, 6, 7, 11], "maj9♯11"),
    kind(&[2, 4, 5, 7, 10], "11"),
    kind(&[3, 5, 7, 10], "m11"),
    kind(&[2, 3, 5, 7, 10], "m11"),
    kind(&[4, 7, 9, 10], "13"),
    kind(&[2, 4, 7, 9, 10], "13"),
    kind(&[3, 7, 9, 10], "m13"),
    kind(&[2, 3, 7, 9, 10], "m13"),
    kind(&[4, 7, 9, 11], "maj13"),
    kind(&[2, 4, 7, 9, 11], "maj13"),
    kind(&[4, 7, 8, 10], "7♭13"),
    kind(&[1, 4, 7, 8, 10], "7♭9♭13"),
    kind(&[1, 4, 7, 9, 10], "13♭9"),
];

/// A new bass note whose chord is still to come, such as `D…`.
static BASS: Kind = kind(&[], "…");

impl Kind {
    const fn has(&self, interval: u8) -> bool {
        self.tones & (1 << interval) != 0
    }

    /// Without its fifth, the note that players leave out most often. The rest
    /// has to stay a seventh chord to be recognized.
    fn open(&self) -> Option<u16> {
        (self.has(7) && (self.has(10) || self.has(11))).then_some(self.tones & !(1 << 7))
    }

    /// Whether an inversion may rest on this note. A ninth or higher is heard
    /// as a separate bass instead.
    const fn rests_on(&self, interval: u8) -> bool {
        match interval {
            3 => !self.has(4),
            6 | 8 => !self.has(7),
            4 | 7 | 10 | 11 => true,
            _ => false,
        }
    }

    /// Letters between the root and this note.
    const fn steps(&self, interval: u8) -> u8 {
        match interval {
            0 => 0,
            1 | 2 => 1,
            3 if self.has(4) => 1,
            3 | 4 => 2,
            5 => 3,
            6 if self.has(7) => 3,
            6 | 7 => 4,
            8 if self.has(7) => 5,
            8 => 4,
            9 => 5,
            _ => 6,
        }
    }
}

/// A named chord, such as `Cmaj7` or `Fm9/C`.
#[derive(Clone, Copy)]
pub struct Chord {
    root: u8,
    bass: u8,
    kind: &'static Kind,
}

impl PartialEq for Chord {
    fn eq(&self, other: &Self) -> bool {
        (self.root, self.bass, self.kind.tones) == (other.root, other.bass, other.kind.tones)
    }
}

impl fmt::Debug for Chord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Chord({self})")
    }
}

/// The notes as heard from `root`.
fn above(notes: u16, root: u8) -> u16 {
    ((notes >> root) | (notes << (12 - root))) & 0xfff
}

impl Chord {
    /// Names the notes, if they have a common name. Fewer than three
    /// different notes have none: `D5` for D and A would read as a single key.
    #[must_use]
    pub fn of(pitches: impl IntoIterator<Item = u8>) -> Option<Self> {
        let mut lowest = None;
        let mut notes = 0_u16;
        for pitch in pitches {
            lowest = Some(lowest.map_or(pitch, |low: u8| low.min(pitch)));
            notes |= 1 << (pitch % 12);
        }
        let bass = lowest? % 12;
        let on_bass = above(notes, bass);
        let named = |root, kind| Some(Self { root, bass, kind });
        if notes.count_ones() < 3 {
            return None;
        }
        // From the plainest reading to the least likely one.
        if let Some(kind) = KINDS.iter().find(|kind| kind.tones == on_bass) {
            return named(bass, kind);
        }
        let inverted = |kinds: &'static [Kind], tones: fn(&Kind) -> Option<u16>| {
            kinds.iter().find_map(|kind| {
                let tones = tones(kind)?;
                (0..12)
                    .find(|&root| {
                        above(notes, root) == tones && kind.rests_on((bass + 12 - root) % 12)
                    })
                    .and_then(|root| named(root, kind))
            })
        };
        if let Some(chord) = inverted(KINDS, |kind| Some(kind.tones)) {
            return Some(chord);
        }
        let upper = notes & !(1 << bass);
        let over = KINDS[..COMMON].iter().find_map(|kind| {
            (0..12)
                .find(|&root| above(upper, root) == kind.tones)
                .and_then(|root| named(root, kind))
        });
        if over.is_some() {
            return over;
        }
        if let Some(kind) = KINDS.iter().find(|kind| kind.open() == Some(on_bass)) {
            return named(bass, kind);
        }
        inverted(&KINDS[..COMMON], Kind::open)
    }

    /// Reads keys held together as one chord, others from the lowest up.
    fn read(pitches: u128, broken: bool) -> Option<Self> {
        if broken {
            Self::from_below(pitches)
        } else {
            Self::of((0..128).filter(|pitch| pitches & (1 << pitch) != 0))
        }
    }

    /// Names as many notes as possible, counted from the lowest, and leaves out
    /// those above. With the pedal, a melody adds notes that are not in the chord.
    fn from_below(mut pitches: u128) -> Option<Self> {
        let mut tried = 0;
        while pitches != 0 {
            let notes = (0..11).fold(0, |notes, octave| {
                notes | (pitches >> (12 * octave)) & 0xfff
            });
            // Octaves of the same notes read the same.
            if notes != tried {
                tried = notes;
                let keys = (0..128).filter(|pitch| pitches & (1 << pitch) != 0);
                if let Some(chord) = Self::of(keys) {
                    return Some(chord);
                }
            }
            pitches &= !(1 << pitches.ilog2());
        }
        None
    }

    const fn bass(pitch: u8) -> Self {
        Self {
            root: pitch % 12,
            bass: pitch % 12,
            kind: &BASS,
        }
    }

    fn root(&self) -> Spelling {
        if self.kind.tones == BASS.tones {
            plain(self.root)
        } else if self.kind.has(3) && !self.kind.has(4) {
            minor(self.root)
        } else {
            MAJOR[usize::from(self.root % 12)]
        }
    }

    /// The third of B7 is D♯, not E♭.
    fn spell(&self, pitch_class: u8) -> Spelling {
        if self.kind.tones == BASS.tones {
            return plain(pitch_class);
        }
        let interval = (pitch_class + 12 - self.root) % 12;
        let letter = (self.root().letter + self.kind.steps(interval)) % 7;
        let accidental = (pitch_class as i8 - NATURAL[usize::from(letter)] + 6).rem_euclid(12) - 6;
        if accidental.abs() > 1 {
            return plain(pitch_class);
        }
        spell(letter, accidental)
    }
}

impl fmt::Display for Chord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}", self.root(), self.kind.suffix)?;
        if self.bass != self.root {
            write!(f, "/{}", self.spell(self.bass))?;
        }
        Ok(())
    }
}

/// A key's stroke in microseconds from the drawn moment, negative in the past.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Stroke {
    pitch: u8,
    on: i64,
    /// When the key goes up, `i64::MAX` while a player holds it.
    up: i64,
    /// When the note ends. The pedal can keep it after the key.
    off: i64,
    live: bool,
}

impl Stroke {
    /// What a player strikes has to settle first.
    fn sounds(&self, at: i64) -> bool {
        self.on <= if self.live { at.min(-SETTLE_US) } else { at } && self.off > at
    }
}

/// The strokes around one moment. Reused, so that drawing never allocates.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Strokes {
    strokes: Vec<Stroke>,
    /// When notes began or ended. A song also knows its near future.
    moments: Vec<Moment>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Moment {
    at: i64,
    live: bool,
}

impl Strokes {
    pub fn clear(&mut self) {
        self.strokes.clear();
        self.moments.clear();
    }

    /// `end` is when the key went up and when the pedal let go of the note.
    /// `speed` is the playback speed of the song that the times belong to.
    pub fn add(
        &mut self,
        pitch: u8,
        on: u64,
        end: Option<(u64, u64)>,
        now: u64,
        speed: f64,
        live: bool,
    ) {
        let from_now = |time: u64| {
            let distance = i128::from(time) - i128::from(now);
            (distance as f64 / speed.max(0.01)) as i64
        };
        let (up, off) = end.map_or((i64::MAX, i64::MAX), |(up, off)| {
            let up = from_now(up);
            (up, from_now(off).min(up + CHORD_RING_US as i64))
        });
        let stroke = Stroke {
            pitch,
            on: from_now(on),
            up,
            off,
            live,
        };
        // A song's bass may outlast the notes of its broken chord.
        let (past, known, future) = if live {
            (CHORD_PAST_US, 0, 0)
        } else {
            (CHORD_RING_US, CHORD_FUTURE_US as i64, SETTLE_US)
        };
        if stroke.off <= stroke.on || stroke.off < -(past as i64) || stroke.on > known {
            return;
        }
        self.strokes.push(stroke);
        if stroke.off < -(CHORD_PAST_US as i64) {
            return;
        }
        for at in [stroke.on, stroke.off] {
            if at <= future {
                // What began long ago counts from the edge of what matters.
                let at = at.max(-(CHORD_PAST_US as i64));
                self.moments.push(Moment { at, live });
            }
        }
    }

    /// The chord of a song from the moment its bass sounds, or else the newest
    /// chord that lasted, unless its notes are long gone.
    pub fn chord(&mut self) -> Option<Chord> {
        if let Some(chord) = self.song_chord(0) {
            return Some(chord);
        }
        self.moments.sort_unstable();
        self.moments.dedup();
        // The bass of notes that have no name yet.
        let mut fresh = None;
        // Nothing is known beyond the edge of what the song tells.
        let mut until = SETTLE_US + 1;
        for i in (0..self.moments.len()).rev() {
            let Moment { at, live } = self.moments[i];
            if at > 0 {
                until = at;
                continue;
            }
            if until < -LINGER_US {
                break;
            }
            // What a player does next is unknown, so wait for it.
            let lasted = if live { until.min(0) } else { until } - at;
            until = at;
            if lasted < SETTLE_US {
                continue;
            }
            let Some(bass) = self.bass(at).filter(|bass| !self.left_over(bass, at)) else {
                continue;
            };
            let chord = if bass.live {
                self.held_chord(at)
            } else {
                self.song_chord(at)
            };
            if let Some(chord) = chord {
                let new = fresh.filter(|&new| new != bass.pitch).map(Chord::bass);
                return Some(new.unwrap_or(chord));
            }
            if bass.pitch < BASS_BELOW {
                fresh.get_or_insert(bass.pitch);
            }
        }
        // A player gathers a broken chord with the pedal.
        self.bass(0)
            .filter(|bass| bass.live && bass.pitch < BASS_BELOW && bass.up <= 0)
            .filter(|bass| self.sounding(0).any(|s| s.pitch % 12 != bass.pitch % 12))
            .map(|bass| Chord::bass(bass.pitch))
    }

    fn sounding(&self, at: i64) -> impl Iterator<Item = &Stroke> {
        self.strokes.iter().filter(move |s| s.sounds(at))
    }

    fn bass(&self, at: i64) -> Option<&Stroke> {
        self.sounding(at).min_by_key(|s| (s.pitch, s.on))
    }

    /// Whether this note only became the lowest as the bass below it ended, and
    /// ends soon too. Fingers and the pedal never let go of all notes at once.
    fn left_over(&self, bass: &Stroke, at: i64) -> bool {
        self.strokes
            .iter()
            .filter(|s| s.pitch < bass.pitch && s.off <= at)
            .map(|s| s.off)
            .max()
            .is_some_and(|gone| gone > bass.on && bass.off.saturating_sub(gone) < OVERLAP_US)
    }

    /// Reads the notes that sound together. Nobody knows what a player adds.
    fn held_chord(&self, at: i64) -> Option<Chord> {
        let mut pitches = 0_u128;
        let mut pedal = false;
        for stroke in self.sounding(at) {
            pitches |= 1 << (stroke.pitch & 127);
            pedal |= stroke.up <= at;
        }
        Chord::read(pitches, pedal)
    }

    /// Reads a song's chord from all notes that will join its bass.
    fn song_chord(&self, at: i64) -> Option<Chord> {
        let old = self.bass(at)?;
        // The old bass may ring on until the pedal changes. The new one outlasts
        // it, unlike the notes between.
        let follows = |new: &Stroke, old: &Stroke| {
            old.off.saturating_sub(at) <= OVERLAP_US
                && old.off.saturating_sub(new.on) <= OVERLAP_US
                && new.off.saturating_sub(old.off) > OVERLAP_US
        };
        let new = self
            .sounding(at)
            .filter(|s| s.pitch < BASS_BELOW && s.on > old.on + SETTLE_US)
            .filter(|s| {
                self.sounding(at)
                    .all(|o| o.pitch >= s.pitch || follows(s, o))
            })
            .min_by_key(|s| (s.pitch, s.on));
        new.and_then(|bass| self.over(bass, at))
            .or_else(|| self.over(old, at))
    }

    /// The chord over a song's bass, up to its end or to the next lower note.
    fn over(&self, bass: &Stroke, at: i64) -> Option<Chord> {
        if bass.live || self.left_over(bass, at) {
            return None;
        }
        // The same key may sound twice with the pedal.
        let end = self
            .sounding(at)
            .filter(|s| s.pitch == bass.pitch)
            .map(|s| s.off)
            .max()?;
        let end = self
            .strokes
            .iter()
            .filter(|s| !s.live && s.pitch < bass.pitch && s.on > bass.on)
            .map(|s| s.on)
            .fold(end, i64::min);
        let mut pitches = 0_u128;
        let (mut first_up, mut last_on) = (i64::MAX, i64::MIN);
        for stroke in self.strokes.iter().filter(|s| s.pitch >= bass.pitch) {
            let joins = if stroke.live {
                stroke.sounds(at)
            } else {
                let before = stroke.on < bass.on - SETTLE_US;
                let together = stroke.on <= bass.on + SETTLE_US;
                stroke.off > bass.on + if before { OVERLAP_US } else { 0 }
                    && (together || stroke.on < end - OVERLAP_US)
            };
            if joins {
                pitches |= 1 << (stroke.pitch & 127);
                first_up = first_up.min(stroke.up);
                last_on = last_on.max(stroke.on);
            }
        }
        Chord::read(pitches, first_up <= last_on)
    }
}

#[cfg(test)]
mod tests;
