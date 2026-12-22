//! Names for held keys. A chord name depends only on the notes around one
//! moment, never on earlier frames, so seeking, a second window and a video all
//! read the same name.
use std::fmt;

/// A set of keys gets its name once it has lasted this long. The fingers of one
/// strike never land or leave together.
pub(crate) const SETTLE_US: i64 = 50_000;
/// A name stays this long after its keys, to bridge the move to the next chord.
pub(crate) const LINGER_US: i64 = 400_000;
/// Notes released longer ago than this no longer matter.
pub const CHORD_PAST_US: u64 = (SETTLE_US + LINGER_US) as u64;
/// How far ahead a song has to be known.
pub const CHORD_FUTURE_US: u64 = SETTLE_US as u64;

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
    /// Names the held keys, if they have a common name. Fewer than three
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

    fn root(&self) -> Spelling {
        if self.kind.has(3) && !self.kind.has(4) {
            minor(self.root)
        } else {
            MAJOR[usize::from(self.root % 12)]
        }
    }

    /// The third of B7 is D♯, not E♭.
    fn spell(&self, pitch_class: u8) -> Spelling {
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
    /// `i64::MAX` while a player holds the key.
    off: i64,
}

/// The strokes around one moment. Reused, so that drawing never allocates.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Strokes {
    strokes: Vec<Stroke>,
    /// When keys went down or up. A song also knows its near future.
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

    /// `speed` is the playback speed of the song that the times belong to.
    pub fn add(&mut self, pitch: u8, on: u64, off: Option<u64>, now: u64, speed: f64, live: bool) {
        let from_now = |time: u64| {
            let distance = i128::from(time) - i128::from(now);
            (distance as f64 / speed.max(0.01)) as i64
        };
        let stroke = Stroke {
            pitch,
            on: from_now(on),
            off: off.map_or(i64::MAX, from_now),
        };
        let future = if live { 0 } else { SETTLE_US };
        if stroke.off <= stroke.on || stroke.off < -(CHORD_PAST_US as i64) || stroke.on > future {
            return;
        }
        self.strokes.push(stroke);
        for at in [stroke.on, stroke.off] {
            if at <= future {
                self.moments.push(Moment { at, live });
            }
        }
    }

    /// The newest chord that lasted, unless its keys are long gone.
    pub fn chord(&mut self) -> Option<Chord> {
        self.moments.sort_unstable();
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
            if lasted >= SETTLE_US {
                let held = self.strokes.iter().filter(|s| s.on <= at && at < s.off);
                if let Some(chord) = Chord::of(held.map(|s| s.pitch)) {
                    return Some(chord);
                }
            }
            until = at;
        }
        None
    }
}

#[cfg(test)]
mod tests;
