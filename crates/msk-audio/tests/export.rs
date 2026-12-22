//! EXP-01 a song becomes the file that live playback would have recorded.
use msk_audio::{
    AudioEngineConfig, AudioEngineHandle, AudioEngineKernel, Export, ExportOutput, ExportRequest,
    ExportResult, ExportUpdate, ExportWriter, PreparedSmfPlayback, WavFormat, Written,
    create_audio_engine, create_default_audio_engine, unfinished_export,
};
use msk_core::VelocityCurve;
use msk_midi::{LoadedSmf, demo::generate_expressive_piano_demo, load_smf_bytes};
use msk_plugin::{
    PluginCategory, PluginError, PluginEventKind, ProcessTransportContext, RealtimeAudioProcessor,
    SampleAccurateEvent, SimulatedHighPdcFxProcessor as Delay,
};
use std::{
    io,
    path::Path,
    sync::{
        Arc,
        mpsc::{self, Receiver},
    },
    thread,
    time::{Duration, Instant},
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
const TIMEOUT: Duration = Duration::from_secs(20);
const RATE: u64 = 48_000;

/// A key sounds as one loud sample, followed by a steady tone while held.
#[derive(Default)]
struct Probe {
    tone: f32,
    sound: f32,
    /// Lost per sample after a reset. Zero stops at once.
    ring: f32,
    fading: bool,
}

impl RealtimeAudioProcessor for Probe {
    fn name(&self) -> &str {
        "Probe"
    }
    fn category(&self) -> PluginCategory {
        PluginCategory::Instrument
    }
    fn prepare(&mut self, _: f64, _: usize) -> Result<(), PluginError> {
        Ok(())
    }
    fn reset(&mut self) {
        self.fading = self.ring > 0.;
        if !self.fading {
            self.sound = 0.;
        }
    }
    fn process(
        &mut self,
        l: &mut [f32],
        r: &mut [f32],
        events: &[SampleAccurateEvent],
        _: &ProcessTransportContext,
    ) {
        for i in 0..l.len() {
            let mut strike = 0.;
            for event in events.iter().filter(|e| e.sample_offset as usize == i) {
                match event.kind {
                    PluginEventKind::NoteOn { .. } => {
                        (strike, self.sound, self.fading) = (0.5, self.tone, false);
                    }
                    PluginEventKind::NoteOff { .. } if self.tone < 0.1 => self.sound = 0.,
                    _ => {}
                }
            }
            if self.fading {
                self.sound = (self.sound - self.ring).max(0.);
            }
            l[i] = self.sound + strike;
            r[i] = -l[i];
        }
    }
}

struct Rig {
    handle: AudioEngineHandle,
    /// Large, and copied by value in a debug build.
    audio: Box<AudioEngineKernel>,
    frame: u64,
}

impl Rig {
    fn piano() -> TestResult<Self> {
        let (handle, audio) = create_default_audio_engine(AudioEngineConfig::default())?;
        Ok(Self {
            handle,
            audio: Box::new(audio),
            frame: 0,
        })
    }

    fn probe(tone: f32) -> TestResult<Self> {
        Self::ringing(tone, 0.)
    }

    fn ringing(tone: f32, ring: f32) -> TestResult<Self> {
        let (handle, audio) = create_audio_engine(AudioEngineConfig::default())?;
        let mut rig = Self {
            handle,
            audio: Box::new(audio),
            frame: 0,
        };
        let probe = Probe {
            tone,
            ring,
            ..Default::default()
        };
        rig.handle.insert_processor(0, Box::new(probe), None)?;
        Ok(rig)
    }

    fn block(&mut self) -> f32 {
        let (mut l, mut r) = ([0.; 512], [0.; 512]);
        let now = self.frame * 1_000_000 / RATE;
        self.audio.process_stereo(&mut l, &mut r, now);
        self.frame += 512;
        self.handle.collect_garbage();
        l.iter().fold(0f32, |p, s| p.max(s.abs()))
    }

    fn monitor(&mut self, split: bool) -> TestResult {
        self.handle.set_split_monitor(split, 1.)?;
        let deadline = Instant::now() + TIMEOUT;
        loop {
            self.block();
            let status = self.handle.monitor_status();
            if !status.pending && status.split == split {
                return Ok(());
            }
            if Instant::now() > deadline {
                return Err("the monitor did not switch".into());
            }
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn key(&mut self) -> TestResult {
        let event = msk_midi::stamp_raw_midi_message(&[0x90, 60, 100], 0, 0).ok_or("no note")?;
        Ok(self.handle.push_live_midi(event)?)
    }

    fn export(
        &mut self,
        path: &Path,
        song: LoadedSmf,
        real_time: bool,
    ) -> TestResult<(Export, Receiver<ExportUpdate>)> {
        self.export_to(path, ExportOutput::Wav(WavFormat::Float32), song, real_time)
    }

    fn export_to(
        &mut self,
        path: &Path,
        output: ExportOutput,
        song: LoadedSmf,
        real_time: bool,
    ) -> TestResult<(Export, Receiver<ExportUpdate>)> {
        let (tx, rx) = mpsc::channel();
        let request = ExportRequest {
            path: path.into(),
            unfinished: unfinished_export(path),
            output,
            song: PreparedSmfPlayback::from_smf(Arc::new(song)),
            velocity: VelocityCurve::from_preset(msk_core::VelocityCurvePreset::Linear),
            real_time,
            listen: real_time,
        };
        let export = self.handle.export(request, move |update| {
            let _ = tx.send(update);
        })?;
        Ok((export, rx))
    }
}

fn ending(rx: &Receiver<ExportUpdate>) -> TestResult<ExportUpdate> {
    loop {
        match rx.recv_timeout(TIMEOUT)? {
            ExportUpdate::Progress(share) => assert!((0. ..=1.).contains(&share)),
            update => return Ok(update),
        }
    }
}

fn finished(rx: &Receiver<ExportUpdate>) -> TestResult<ExportResult> {
    match ending(rx)? {
        ExportUpdate::Finished(result) => Ok(result),
        other => Err(format!("{other:?}").into()),
    }
}

/// Stereo frames of a finished 32-bit float file.
fn read(path: &Path) -> TestResult<Vec<[f32; 2]>> {
    let bytes = std::fs::read(path)?;
    let sample = |b: &[u8]| f32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    let frames = bytes[116..].chunks_exact(8);
    Ok(frames.map(|f| [sample(&f[..4]), sample(&f[4..])]).collect())
}

/// One second of two beats at 120 BPM. Keys strike at 0 and at half a second,
/// each held for a quarter of a second.
fn song() -> TestResult<LoadedSmf> {
    let mut track = Vec::new();
    for (delta, event) in [
        (0u8, [0x90, 60, 100]),
        (48, [0x80, 60, 0]),
        (48, [0x90, 64, 100]),
        (48, [0x80, 64, 0]),
    ] {
        track.push(delta);
        track.extend(event);
    }
    track.extend([48, 0xff, 0x2f, 0]);
    let mut file = b"MThd\0\0\0\x06\0\0\0\x01\0\x60MTrk".to_vec();
    file.extend((track.len() as u32).to_be_bytes());
    file.extend(track);
    Ok(load_smf_bytes(&file)?)
}

fn strikes(audio: &[[f32; 2]]) -> Vec<usize> {
    let loud = audio.iter().enumerate().filter(|(_, f)| f[0] >= 0.5);
    loud.map(|(i, _)| i).collect()
}

fn play(song: LoadedSmf, frames: usize) -> TestResult<Vec<[f32; 2]>> {
    let mut rig = Rig::piano()?;
    rig.handle.load_smf(Arc::new(song))?;
    rig.handle.set_playing(true)?;
    let mut live = Vec::new();
    while live.len() < frames {
        let (mut l, mut r) = ([0.; 512], [0.; 512]);
        rig.audio
            .process_stereo(&mut l, &mut r, live.len() as u64 * 1_000_000 / RATE);
        live.extend(l.into_iter().zip(r).map(|(l, r)| [l, r]));
    }
    Ok(live)
}

#[test]
fn an_export_is_what_playback_sounds_like() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("song.wav");
    let mut rig = Rig::piano()?;
    rig.monitor(true)?;
    let demo = generate_expressive_piano_demo()?;
    let end = demo.duration_us * RATE / 1_000_000;
    let (_export, rx) = rig.export(&path, demo.clone(), false)?;
    let result = finished(&rx)?;
    assert_eq!((result.lost_events, result.latency), (0, Duration::ZERO));
    let file = read(&path)?;

    let live = play(demo, file.len())?;
    // Everything but the final fade is identical.
    let same = file.len() - 24_000;
    assert!(same as u64 >= end, "the fade reaches into the song");
    assert!(file[..same] == live[..same]);
    assert!(file.iter().any(|f| f[0].abs() > 0.05));
    assert!(file.last().is_some_and(|f| f[0].abs() < 1e-6));
    // The reverb was still audible after the song and was not cut off.
    assert!(result.tail > Duration::from_millis(500) && result.tail < Duration::from_secs(15));
    let before_fade = &live[same - 256..same];
    assert!(before_fade.iter().all(|f| f[0].abs() < 0.02));
    Ok(())
}

#[test]
fn plug_in_delay_is_cut_and_keys_stay_at_their_time() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut rig = Rig::probe(0.01)?;
    rig.handle
        .insert_processor(1, Box::new(Delay::new(4_801)), None)?;
    // Skipping slow effects is a choice for playing, not for the file.
    rig.handle.set_live_bypass_high_pdc(true)?;
    rig.monitor(true)?;
    for real_time in [false, true] {
        let path = dir.path().join(format!("{real_time}.wav"));
        let start = Instant::now();
        let (_export, rx) = rig.export(&path, song()?, real_time)?;
        let result = finished(&rx)?;
        let took = start.elapsed();
        assert_eq!(result.latency, Duration::from_secs_f64(4_801. / 48_000.));
        let audio = read(&path)?;
        assert_eq!(strikes(&audio), [0, 24_000]);
        // The last note keeps its full level to its end. Only silence is faded.
        assert_eq!(audio[35_999], [0.01, -0.01]);
        assert_eq!(audio[36_000], [0.; 2]);
        let length = audio.len() as f64 / RATE as f64;
        assert!((result.length.as_secs_f64() - length).abs() < 1e-6);
        assert_eq!(took >= result.length, real_time, "{took:?}");
        let status = rig.handle.monitor_status();
        assert!(status.split && !status.pending && status.dropped_blocks == 0);
    }
    Ok(())
}

#[test]
fn a_sound_that_never_ends_is_faded_after_fifteen_seconds() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("drone.wav");
    let mut rig = Rig::probe(0.25)?;
    rig.monitor(true)?;
    let song = song()?;
    let end = (song.duration_us * RATE / 1_000_000) as usize;
    let (_export, rx) = rig.export(&path, song, false)?;
    let result = finished(&rx)?;
    assert_eq!(result.tail, Duration::from_secs(15));
    let audio = read(&path)?;
    assert_eq!(audio.len(), end + 15 * RATE as usize);
    let fade = &audio[audio.len() - 24_000..];
    assert_eq!(audio[audio.len() - 24_001][0], 0.25);
    assert!((fade[12_000][0] - 0.125).abs() < 1e-3);
    assert!(fade.windows(2).all(|w| w[1][0] <= w[0][0]));
    assert!(fade[23_999][0].abs() < 1e-6);
    Ok(())
}

#[test]
fn what_was_played_before_does_not_ring_into_the_song() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("song.wav");
    // Two seconds from full level to silence, through an effect that holds
    // back more than the quarter second that counts as silent.
    let mut rig = Rig::ringing(0.2, 0.2 / 96_000.)?;
    rig.handle
        .insert_processor(1, Box::new(Delay::new(20_000)), None)?;
    rig.key()?;
    rig.block();
    rig.monitor(true)?;
    // The song starts with half a second of rest.
    let mut song = song()?;
    song.events.retain(|event| event.time_us >= 500_000);
    let (_export, rx) = rig.export(&path, song, false)?;
    finished(&rx)?;
    let audio = read(&path)?;
    assert_eq!(strikes(&audio), [24_000]);
    let rest = audio[..24_000].iter().fold(0f32, |p, f| p.max(f[0].abs()));
    assert!(rest < 1e-3, "{rest} rings into the song");
    Ok(())
}

#[test]
fn the_player_keeps_the_piano_and_gets_the_instrument_back() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("song.wav");
    let mut rig = Rig::probe(0.01)?;
    assert!(rig.export(&path, song()?, false).is_err(), "still Direct");
    rig.monitor(true)?;
    let (_export, rx) = rig.export(&path, song()?, true)?;
    // Neither a second export nor a switch may take the instrument away.
    assert!(rig.export(&path, song()?, false).is_err());
    assert!(rig.handle.set_split_monitor(false, 1.).is_err());
    rig.key()?;
    let heard = (0..20).fold(0f32, |peak, _| peak.max(rig.block()));
    assert!(heard > 0.001, "the piano is silent");
    // Far more blocks than the queue to the worker holds.
    for _ in 0..500 {
        rig.block();
    }
    finished(&rx)?;
    assert_eq!(rig.handle.monitor_status().dropped_blocks, 0);
    // The live key is not in the file.
    assert_eq!(strikes(&read(&path)?), [0, 24_000]);
    rig.monitor(false)?;
    assert_eq!(rig.block(), 0., "a key hangs");
    rig.key()?;
    assert!(rig.block() > 0.5, "the instrument did not return");
    Ok(())
}

#[test]
fn cancelling_or_failing_leaves_the_older_file_and_no_remains() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("song.wav");
    std::fs::write(&path, b"older")?;
    let mut rig = Rig::probe(0.01)?;
    rig.monitor(true)?;
    let (export, rx) = rig.export(&path, song()?, true)?;
    export.cancel();
    assert_eq!(ending(&rx)?, ExportUpdate::Cancelled);
    // Forgetting the export must not keep it running.
    let (export, rx) = rig.export(&path, song()?, true)?;
    drop(export);
    assert_eq!(ending(&rx)?, ExportUpdate::Cancelled);
    assert_eq!(std::fs::read(&path)?, b"older");
    assert_eq!(std::fs::read_dir(dir.path())?.count(), 1);

    let (_export, rx) = rig.export(&path.join("under-a-file.wav"), song()?, false)?;
    assert!(matches!(ending(&rx)?, ExportUpdate::Failed(_)));
    // The next one works and replaces the file.
    let (_export, rx) = rig.export(&path, song()?, false)?;
    finished(&rx)?;
    assert_eq!(strikes(&read(&path)?), [0, 24_000]);
    assert_eq!(std::fs::read_dir(dir.path())?.count(), 1);

    // Closing the audio output ends an export too.
    let (_export, rx) = rig.export(&path, song()?, true)?;
    let Rig { handle, audio, .. } = rig;
    drop((audio, handle));
    assert_eq!(ending(&rx)?, ExportUpdate::Cancelled);
    Ok(())
}

#[derive(Debug, PartialEq)]
enum Seen {
    Rate(u32),
    Sound(Vec<[f32; 2]>),
    Finished,
    Dropped,
}

/// Tells what it is given, and adds a tenth of a second at the end.
struct Listener(mpsc::Sender<Seen>);

impl ExportWriter for Listener {
    fn write(&mut self, left: &[f32], right: &[f32]) -> io::Result<()> {
        let sound = left.iter().zip(right).map(|(&l, &r)| [l, r]).collect();
        self.0.send(Seen::Sound(sound)).map_err(io::Error::other)
    }
    fn finish(self: Box<Self>, tell: &mut dyn FnMut(f32)) -> io::Result<Written> {
        tell(0.75);
        let _ = self.0.send(Seen::Finished);
        Ok(Written {
            clipped: true,
            silence: RATE / 10,
        })
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = self.0.send(Seen::Dropped);
    }
}

#[test]
fn another_kind_of_file_gets_the_same_sound() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("song.wav");
    let mut rig = Rig::probe(0.01)?;
    rig.monitor(true)?;
    let (_export, rx) = rig.export(&path, song()?, false)?;
    let wav = finished(&rx)?;

    let listen = |tx: mpsc::Sender<Seen>| {
        ExportOutput::Writer(Box::new(move |rate, _| {
            let _ = tx.send(Seen::Rate(rate));
            Ok(Box::new(Listener(tx)))
        }))
    };
    let (tx, seen) = mpsc::channel();
    let (_export, rx) = rig.export_to(&path, listen(tx), song()?, false)?;
    let result = finished(&rx)?;
    assert!(result.clipped && !wav.clipped);
    let added = Duration::from_millis(100);
    assert_eq!(result.length, wav.length + added);
    assert_eq!(result.tail, wav.tail + added);

    let mut seen: Vec<Seen> = seen.iter().collect();
    assert_eq!(seen.remove(0), Seen::Rate(RATE as u32));
    assert_eq!(seen.pop(), Some(Seen::Dropped));
    assert_eq!(seen.pop(), Some(Seen::Finished));
    let mut sound = Vec::new();
    for seen in seen {
        match seen {
            Seen::Sound(block) => sound.extend(block),
            other => return Err(format!("{other:?}").into()),
        }
    }
    assert!(sound == read(&path)?, "the sound differs");

    // The end is told only after a cancelled writer has cleaned up.
    let (tx, seen) = mpsc::channel();
    let (export, rx) = rig.export_to(&path, listen(tx), song()?, true)?;
    export.cancel();
    assert_eq!(ending(&rx)?, ExportUpdate::Cancelled);
    let seen: Vec<Seen> = seen.try_iter().collect();
    assert!(!seen.contains(&Seen::Finished));
    // Cancelled before it began, or cleaned up.
    assert!(seen.is_empty() || seen.last() == Some(&Seen::Dropped));

    let refused = ExportOutput::Writer(Box::new(|_, _| Err(io::Error::other("no encoder"))));
    let (_export, rx) = rig.export_to(&path, refused, song()?, false)?;
    assert!(matches!(ending(&rx)?, ExportUpdate::Failed(why) if why.contains("no encoder")));
    Ok(())
}

#[test]
fn the_player_can_listen_without_changing_the_file_or_master() -> TestResult {
    let dir = tempfile::tempdir()?;
    let (silent, heard) = (dir.path().join("silent.wav"), dir.path().join("heard.wav"));
    let mut rig = Rig::probe(0.01)?;
    let mut master = rig.handle.take_master_output().ok_or("no Master")?;
    rig.monitor(true)?;
    let (_export, rx) = rig.export(&silent, song()?, false)?;
    finished(&rx)?;
    while master.try_read().is_some() {}

    // Turned off before the second strike.
    let (export, rx) = rig.export(&heard, song()?, true)?;
    let start = Instant::now();
    let mut played = Vec::new();
    let mut ended = None;
    while ended.is_none() || start.elapsed() < Duration::from_millis(1_800) {
        if start.elapsed() > Duration::from_millis(900) {
            export.listen(false);
        }
        while (played.len() as f64) < start.elapsed().as_secs_f64() * RATE as f64 {
            let (mut l, mut r) = ([0.; 512], [0.; 512]);
            rig.audio.process_stereo(&mut l, &mut r, 0);
            played.extend(l.into_iter().zip(r).map(|(l, r)| [l, r]));
        }
        match rx.try_recv() {
            Ok(ExportUpdate::Progress(_)) | Err(_) => {}
            Ok(update) => ended = Some(update),
        }
        thread::sleep(Duration::from_millis(1));
    }
    assert!(
        matches!(ended, Some(ExportUpdate::Finished(_))),
        "{ended:?}"
    );
    // One strike of two. The tone after it keeps its level.
    let loud: Vec<_> = (0..played.len()).filter(|&i| played[i][0] > 0.3).collect();
    assert_eq!(loud.len(), 1, "{loud:?}");
    assert!(played[loud[0]][0] > 0.509, "the first attack is faded");
    assert_eq!(played[loud[0] + 1_000], [0.01, -0.01]);
    assert_eq!(played.last(), Some(&[0.; 2]));

    assert!(read(&heard)? == read(&silent)?, "the file differs");
    while let Some(block) = master.try_read() {
        assert!(block.left().iter().all(|s| *s == 0.), "Master heard it");
    }
    Ok(())
}
