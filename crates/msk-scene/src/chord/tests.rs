use super::*;

/// Pitches from names such as `C3 Eb3`.
fn pitches(names: &str) -> Vec<u8> {
    names
        .split_whitespace()
        .map(|name| {
            let bytes = name.as_bytes();
            let step = b"C D EF G A B".iter().position(|b| *b == bytes[0]);
            let shift = match bytes[1] {
                b'#' => 1,
                b'b' => -1,
                _ => 0,
            };
            let octave = i32::from(bytes[bytes.len() - 1] - b'0');
            ((octave + 1) * 12 + step.unwrap_or(99) as i32 + shift) as u8
        })
        .collect()
}

fn name(keys: &str) -> String {
    Chord::of(pitches(keys)).map_or_else(|| "-".into(), |chord| chord.to_string())
}

#[test]
fn chords_get_their_usual_names() {
    for (keys, expected) in [
        ("C4 E4 G4", "C"),
        ("A2 E3 C4", "Am"),
        ("C3 E3 G3 B3", "Cmaj7"),
        ("D3 F3 A3 C4", "Dm7"),
        ("G2 F3 B3 D4", "G7"),
        ("B2 D3 F3 A3", "Bm7♭5"),
        ("B2 D3 F3 Ab3", "Bdim7"),
        ("C3 E3 G#3", "Caug"),
        ("C3 F3 G3", "Csus4"),
        ("C3 D3 G3", "Csus2"),
        ("C3 E3 G3 A3", "C6"),
        ("C3 E3 G3 D4", "Cadd9"),
        ("F2 Ab3 C4 Eb4 G4", "Fm9"),
        ("C3 E3 G3 A3 D4", "C69"),
        ("G2 F3 B3 E4", "G13"),
        ("C3 E3 Bb3 D#4 G3", "C7♯9"),
        ("D3 C4 F4 G4 A3", "Dm11"),
        ("C3 E3 G3 B3 F#4", "Cmaj7♯11"),
    ] {
        assert_eq!(name(keys), expected, "{keys}");
    }
}

#[test]
fn a_missing_fifth_does_not_hide_a_seventh_chord() {
    for (keys, expected) in [
        ("C3 E3 B3", "Cmaj7"),
        ("C3 E3 Bb3", "C7"),
        ("D3 C4 F4", "Dm7"),
        ("C3 E3 Bb3 D4", "C9"),
        ("E3 Bb3 C4", "C7/E"),
    ] {
        assert_eq!(name(keys), expected, "{keys}");
    }
}

#[test]
fn another_lowest_note_follows_a_slash() {
    for (keys, expected) in [
        ("C3 F3 Ab3 Eb4 G4", "Fm9/C"),
        ("E3 G3 C4", "C/E"),
        ("Bb2 C3 E3 G3", "C7/B♭"),
        ("G2 F3 A3 C4", "F/G"),
        ("C3 Bb3 D4 F4", "B♭/C"),
        ("D3 C4 E4 G4", "C/D"),
        ("F#3 A3 D4", "D/F♯"),
        ("D#3 G#3 B3", "G♯m/D♯"),
    ] {
        assert_eq!(name(keys), expected, "{keys}");
    }
}

#[test]
fn nothing_is_named_without_a_chord() {
    for keys in [
        "",
        "C4",
        "C3 C4",
        "C3 E3",
        "C2 G2 C3",
        "C3 C#3 D3",
        "C3 D3 E3 F3 G3 A3 B3",
    ] {
        assert_eq!(name(keys), "-", "{keys}");
    }
    assert_eq!(Chord::of(0..=127), None);
}

#[test]
fn a_chord_keeps_its_name_in_every_key() {
    for kind in KINDS {
        for root in 0..12 {
            let keys = (0..12).filter(|n| kind.has(*n)).map(|n| 36 + root + n);
            let chord = Chord::of(keys);
            assert_eq!(
                chord.map(|c| (c.root, c.bass, c.kind.suffix)),
                Some((root, root, kind.suffix))
            );
        }
    }
}

#[test]
fn notes_are_spelled_as_their_chord_is() {
    let names = |keys: &str| {
        let keys = pitches(keys);
        let chord = Chord::of(keys.iter().copied());
        let names: Vec<_> = keys
            .iter()
            .map(|&key| NoteName::new(key, chord.as_ref()).to_string())
            .collect();
        names.join(" ")
    };
    assert_eq!(names("B2 Eb3 F#3 A3"), "B2 D♯3 F♯3 A3");
    assert_eq!(names("F3 Ab3 C4 Eb4 G4"), "F3 A♭3 C4 E♭4 G4");
    // One key can lie on either side of an octave's edge.
    assert_eq!(names("Ab3 B3 D#4"), "G♯3 B3 D♯4");
    assert_eq!(names("C#3 F3 Ab3 B3"), "D♭3 F3 A♭3 C♭4");
    assert_eq!(names("C#4 F4 G#4 C5 D#5"), "D♭4 F4 A♭4 C5 E♭5");
    // Alone, by their usual names.
    assert_eq!(names("Db4"), "C♯4");
    assert_eq!(names("Eb4 Bb4"), "E♭4 B♭4");
    assert_eq!(NoteName::new(21, None).to_string(), "A0");
    assert_eq!(NoteName::new(60, None).to_string(), "C4");
    assert_eq!(NoteName::new(108, None).to_string(), "C8");
}

#[test]
fn every_key_keeps_its_pitch_in_every_chord() {
    for kind in KINDS {
        for root in 0..12 {
            let chord = Chord {
                root,
                bass: root,
                kind,
            };
            for pitch in 21..=108 {
                let name = NoteName::new(pitch, Some(&chord));
                let natural = NATURAL[usize::from(name.spelling.letter)];
                let sounding = (i16::from(name.octave) + 1) * 12
                    + i16::from(natural)
                    + i16::from(name.spelling.accidental);
                assert_eq!(sounding, i16::from(pitch));
            }
        }
    }
}

const MS: u64 = 1_000;

/// Strokes as `(pitch, on, off)` in milliseconds, seen at `now`.
fn seen(notes: &[(u8, u64, Option<u64>)], now: u64, live: bool) -> String {
    let mut strokes = Strokes::default();
    for &(pitch, on, off) in notes {
        // A live key that is still down has no end yet.
        let off = off.filter(|off| !live || *off <= now);
        if !live || on <= now {
            let off = off.map(|t| t * MS);
            strokes.add(pitch, on * MS, off, now * MS, 1., live);
        }
    }
    strokes
        .chord()
        .map_or_else(|| "-".into(), |chord| chord.to_string())
}

/// C for a second, then F after a short gap. No finger lands or leaves with
/// another.
const TWO_CHORDS: [(u8, u64, Option<u64>); 7] = [
    (48, 1_000, Some(2_000)),
    (52, 1_012, Some(2_015)),
    (55, 1_025, Some(1_980)),
    (59, 1_030, Some(1_990)),
    (53, 2_200, Some(3_000)),
    (57, 2_210, Some(3_010)),
    (60, 2_220, Some(3_005)),
];

#[test]
fn a_live_name_waits_for_the_last_finger_and_never_flashes_a_part() {
    let mut names = vec![(0, "-".to_owned())];
    for now in 900..3_600 {
        let name = seen(&TWO_CHORDS, now, true);
        if names.last().is_some_and(|(_, last)| *last != name) {
            names.push((now, name));
        }
    }
    let expected = [(0, "-"), (1_080, "Cmaj7"), (2_270, "F"), (3_401, "-")];
    assert_eq!(names, expected.map(|(at, name)| (at, name.to_owned())));
}

#[test]
fn a_song_names_a_chord_as_soon_as_it_is_complete() {
    assert_eq!(seen(&TWO_CHORDS, 1_020, false), "-");
    assert_eq!(seen(&TWO_CHORDS, 1_030, false), "Cmaj7");
    assert_eq!(seen(&TWO_CHORDS, 2_219, false), "Cmaj7");
    assert_eq!(seen(&TWO_CHORDS, 2_220, false), "F");
    // Struck exactly together, and joined to the next chord without a gap.
    let joined = [
        (48, 0, Some(500)),
        (52, 0, Some(500)),
        (55, 0, Some(500)),
        (50, 500, Some(900)),
        (53, 500, Some(900)),
        (57, 500, Some(900)),
    ];
    assert_eq!(seen(&joined, 0, false), "C");
    assert_eq!(seen(&joined, 499, false), "C");
    assert_eq!(seen(&joined, 500, false), "Dm");
}

#[test]
fn playing_along_joins_the_song() {
    let mut strokes = Strokes::default();
    for pitch in [48, 52, 55] {
        strokes.add(pitch, 0, Some(4_000_000), 2_000_000, 1., false);
    }
    // The live clock is another one.
    strokes.add(71, 90_000_000, None, 90_060_000, 1., true);
    assert_eq!(strokes.chord().map(|c| c.to_string()), Some("Cmaj7".into()));
}

#[test]
fn times_are_heard_times_at_any_speed() {
    let at = |now, speed| {
        let mut strokes = Strokes::default();
        for pitch in [48, 52, 55] {
            strokes.add(pitch, 0, Some(1_000_000), now, speed, false);
        }
        strokes.chord().is_some()
    };
    assert!(at(1_390_000, 1.) && !at(1_410_000, 1.));
    assert!(at(1_190_000, 0.5) && !at(1_210_000, 0.5));
    assert!(at(1_790_000, 2.) && !at(1_810_000, 2.));
}
