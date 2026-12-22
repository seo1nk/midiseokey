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
            strokes.add(pitch, on * MS, off.map(|t| (t, t)), now * MS, 1., live);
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
    let expected = [(0, "-"), (1_080, "Cmaj7"), (2_270, "F"), (3_501, "-")];
    assert_eq!(names, expected.map(|(at, name)| (at, name.to_owned())));
}

#[test]
fn a_song_names_a_chord_with_its_first_note() {
    assert_eq!(seen(&TWO_CHORDS, 999, false), "-");
    assert_eq!(seen(&TWO_CHORDS, 1_000, false), "Cmaj7");
    assert_eq!(seen(&TWO_CHORDS, 2_199, false), "Cmaj7");
    assert_eq!(seen(&TWO_CHORDS, 2_200, false), "F");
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
        strokes.add(pitch, 0, Some((4_000_000, 4_000_000)), 2_000_000, 1., false);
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
            strokes.add(pitch, 0, Some((1_000_000, 1_000_000)), now, speed, false);
        }
        strokes.chord().is_some()
    };
    assert!(at(1_490_000, 1.) && !at(1_510_000, 1.));
    assert!(at(1_240_000, 0.5) && !at(1_260_000, 0.5));
    assert!(at(1_990_000, 2.) && !at(2_010_000, 2.));
}

/// Notes as `(pitch, on, up)` and the pedal as `(at, depth)`, in milliseconds,
/// through the pedal history that the pictures use.
fn pedalled(notes: &[(u8, u64, u64)], pedal: &[(u64, u8)], now: u64, live: bool) -> String {
    use msk_core::TimestampedMidiEvent;
    // Nobody knows what a player does next.
    let known = |at: u64| !live || at <= now;
    let mut controls = crate::StringControls::default();
    for &(at, depth) in pedal.iter().filter(|(at, _)| known(*at)) {
        let event = TimestampedMidiEvent::control_change(at * MS, 3, 64, depth, 0, 0);
        controls.push(at * MS, event);
    }
    let mut strokes = Strokes::default();
    for &(pitch, on, up) in notes.iter().filter(|(_, on, _)| known(*on)) {
        let end = known(up).then(|| (up * MS, controls.rings_until(3, up * MS)));
        strokes.add(pitch, on * MS, end, now * MS, 1., live);
    }
    strokes
        .chord()
        .map_or_else(|| "-".into(), |chord| chord.to_string())
}

/// Every name in turn and when it appears.
fn names(notes: &[(u8, u64, u64)], pedal: &[(u64, u8)], live: bool) -> Vec<(u64, String)> {
    let mut names: Vec<(u64, String)> = Vec::new();
    for now in 0..5_000 {
        let name = pedalled(notes, pedal, now, live);
        if names.last().is_none_or(|(_, last)| *last != name) {
            names.push((now, name));
        }
    }
    names
}

fn expect(names: &[(u64, String)], expected: &[(u64, &str)]) {
    let names: Vec<_> = names.iter().map(|(at, name)| (*at, &**name)).collect();
    assert_eq!(names, expected);
}

/// C7 and D minor as broken chords, each under its own pedal.
const BROKEN: [(u8, u64, u64); 8] = [
    (48, 0, 200),
    (55, 300, 500),
    (64, 600, 800),
    (70, 900, 1_100),
    (50, 2_000, 2_200),
    (57, 2_300, 2_500),
    (65, 2_600, 2_800),
    (57, 2_900, 3_100),
];
/// Lifted just before the second bass.
const BETWEEN: [(u64, u8); 4] = [(100, 127), (1_960, 30), (2_100, 127), (4_000, 0)];
/// Changed after the second bass, as pianists do to bind the chords.
const BOUND: [(u64, u8); 4] = [(100, 127), (2_120, 0), (2_180, 127), (4_000, 0)];

#[test]
fn a_broken_chord_of_a_song_changes_with_its_bass() {
    for pedal in [BETWEEN, BOUND] {
        let expected = [(0, "C7"), (2_000, "Dm"), (4_501, "-")];
        expect(&names(&BROKEN, &pedal, false), &expected);
    }
}

#[test]
fn a_player_sees_the_new_bass_until_the_chord_is_known() {
    let expected = [
        (0, "-"),
        (350, "C…"),
        (650, "C"),
        (950, "C7"),
        (2_050, "D…"),
        (2_650, "Dm"),
        (4_501, "-"),
    ];
    expect(&names(&BROKEN, &BETWEEN, true), &expected);
}

#[test]
fn the_pedal_keeps_only_what_it_catches() {
    // Without it there is only one key at a time.
    assert_eq!(pedalled(&BROKEN[..4], &[], 1_000, true), "-");
    let late = [(250, 127)];
    assert_eq!(pedalled(&BROKEN[..4], &late, 1_000, true), "Edim/G");
    // A note leaves once it has faded.
    let long = [(100, 127)];
    assert_eq!(pedalled(&BROKEN[..4], &long, 10_100, true), "C7");
    assert_eq!(pedalled(&BROKEN[..4], &long, 12_000, true), "-");
}

#[test]
fn a_melody_over_the_pedal_leaves_the_chord_below() {
    let notes = [
        (48, 0, 200),
        (52, 0, 200),
        (55, 0, 200),
        (77, 500, 700),
        (85, 800, 1_000),
    ];
    for live in [false, true] {
        assert_eq!(pedalled(&notes, &[(100, 127)], 900, live), "C");
        // Fingers that hold the same keys mean all of them.
        let held = notes.map(|(pitch, _, _)| (pitch, 0, 4_000));
        assert_eq!(pedalled(&held, &[], 900, live), "-");
    }
}
