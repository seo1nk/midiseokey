//! MIDI engine for `midiseokey`.
//!
//! Provides:
//! - Standard MIDI File (Format 0 / Format 1) parsing and `960 PPQN` writing ([`smf`])
//! - O(log N) MIDI State Chase and active-voice tracking for click-free Seek & A-B Loop ([`chase`])
//! - Seek-bar note density & velocity minimap calculation ([`minimap`])
//! - Expressive built-in polyphonic piano demo SMF generator ([`demo`])
//! - Fixed `262,144`-element (`4.0 MiB`) always-on retrospective MIDI ring buffer ([`retrospective`])
//! - Crash-resilient append-only WAL journal & recovery ([`wal`])
//! - `midir` hardware MIDI input wrapper with shared `std::time::Instant` stamping ([`hardware`])

pub mod chase;
pub mod demo;
pub mod error;
pub mod hardware;
pub mod minimap;
mod playback_parts;
pub mod recording;
pub mod retrospective;
mod session;
pub mod smf;
pub mod wal;

pub use chase::{
    AbLoopRange, ActiveVoiceBitset, ChaseTransition, ChasedMidiState, MidiStateChaseIndex,
    PITCH_BEND_CENTER,
};
pub use demo::{generate_expressive_piano_demo, generate_expressive_piano_demo_smf};
pub use error::MidiError;
pub use hardware::{
    HardwareMidiFanout, HardwareMidiInput, HeldMidi, MidiPortInfo, MonotonicClock,
    VisualMidiReceiver, list_input_ports, stamp_raw_midi_message,
};
pub use minimap::{DensityBucket, NoteDensityMinimap, compute_note_density_minimap};
pub use playback_parts::{PlaybackPart, PlaybackParts};
pub use retrospective::{
    DEFAULT_TAKE_SILENCE_GAP_US, ExtractedTake, RETROSPECTIVE_CAPACITY, RetrospectiveMidiBuffer,
    RetrospectiveTakeRange, SILENCE_PEDAL_THRESHOLD,
};
pub use smf::{
    EXPORT_PPQN, LoadedSmf, SmfFormat, SmfNoteIndex, SmfTimelineEvent, SmfWriteEvent,
    load_smf_bytes, load_smf_file, write_smf_960_from_events, write_smf_960_multitrack,
    write_smf_file,
};
pub use wal::{MidiWalWriter, WalAssignment, WalRecoveryReport, recover_wal_bytes, recover_wal_file, recover_wal_to_smf_960};
