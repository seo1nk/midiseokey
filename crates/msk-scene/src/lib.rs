//! Resolution-independent visualizer scene engine for `midiseokey`.
//!
//! Provides:
//! - Accurate standard 88-key (`A0`..=`C8`) acoustic piano geometry ([`keyboard`])
//! - Asymmetric live A/V sync delay queue & live physical note tracker ([`delay_queue`])
//! - Names for held notes and chords ([`chord`])
//! - Unified Falling / Rising [`VisualizerProjector`] supporting `Dark`, `Transparent`
//!   (horizon glow), and `ChromaKey` (spill-suppressed) background modes ([`projector`])

pub mod chord;
pub mod delay_queue;
pub mod error;
pub mod keyboard;
pub mod projector;
pub mod strings;

pub use strings::{NoteStyle, Response, StringControls, StringTiming, StringTrace, TAIL_US};

pub use chord::{CHORD_FUTURE_US, CHORD_PAST_US, CHORD_RING_US, Chord, NoteName};
pub use delay_queue::{
    DEFAULT_DELAY_QUEUE_CAPACITY, LiveNoteSpan, LiveNoteStateTracker, LiveSyncTiming,
    LiveVisualDelayQueue, ScheduledVisualEvent,
};
pub use error::SceneError;
pub use keyboard::{
    BLACK_KEY_COUNT, BLACK_KEY_HEIGHT_RATIO, BLACK_KEY_WIDTH_RATIO, KeyGeometry, KeyboardLayout,
    Rect, WHITE_KEY_COUNT, is_black_key,
};
pub use projector::{
    BackgroundMode, BackgroundVisual, ColoringMode, DEFAULT_HORIZON_GLOW_HEIGHT_PX,
    DEFAULT_TIME_SPAN_SEC, FlowMode, HorizonGlowBand, PartStyle, ProjectableNote, ProjectedKey,
    ProjectedNoteBar, Viewport, VisualizerConfig, VisualizerProjector, VisualizerScene,
    compute_smf_visual_time_us,
};
