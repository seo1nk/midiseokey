use super::*;
use crate::{AudioEngineConfig, create_audio_engine};
use msk_plugin::{
    PluginCategory, PluginError, ProcessTransportContext, RealtimeAudioProcessor,
    SampleAccurateEvent,
};

struct Instrument;
impl RealtimeAudioProcessor for Instrument {
    fn name(&self) -> &str {
        "Output probe"
    }
    fn category(&self) -> PluginCategory {
        PluginCategory::Instrument
    }
    fn prepare(&mut self, _: f64, _: usize) -> Result<(), PluginError> {
        Ok(())
    }
    fn reset(&mut self) {}
    fn process(
        &mut self,
        l: &mut [f32],
        r: &mut [f32],
        _: &[SampleAccurateEvent],
        _: &ProcessTransportContext,
    ) {
        l.fill(0.5);
        r.fill(-0.25);
    }
}

fn attach(feed: &Arc<Feed>) -> Result<Reader, AudioError> {
    let (tx, rx) = channel(feed.clone(), Arc::new(Bus::new(100, false)));
    feed.replace(Some(tx))?;
    Ok(rx)
}

#[test]
fn direct_audio_and_split_master_have_independent_device_gains_and_mutes() -> Result<(), AudioError>
{
    let (mut handle, mut kernel) = create_audio_engine(AudioEngineConfig::default())?;
    let feed = kernel.monitor.feed();
    let mut reader = attach(&feed)?;
    handle.insert_processor(0, Box::new(Instrument), None)?;
    let mut l = [0.; 256];
    let mut r = [0.; 256];
    feed.local.mute.store(true, Ordering::Release);
    reader.bus.gain.store(50, Ordering::Release);
    for block in 0..2 {
        kernel.process_stereo(&mut l, &mut r, block * 5333);
        assert_eq!(l, [0.; 256]);
        assert_eq!(r, [0.; 256]);
    }
    reader.fill(&mut l, &mut r, 48_000);
    assert_eq!(l, [0.25; 256]);
    assert_eq!(r, [-0.125; 256]);
    assert_eq!(reader.bus.levels().peaks, [0.25, 0.125]);
    assert_eq!(feed.local.levels().peaks, [0.; 2]);
    assert_eq!(handle.monitor_status().master_peaks, [0.5, 0.25]);

    reader.bus.mute.store(true, Ordering::Release);
    feed.local.mute.store(false, Ordering::Release);
    feed.local.gain.store(40, Ordering::Release);
    kernel.process_stereo(&mut l, &mut r, 10_666);
    assert!((l[0] - 0.2).abs() < 1e-6);
    reader.fill(&mut l, &mut r, 48_000);
    assert_eq!(l, [0.; 256]);
    assert_eq!(reader.bus.levels().peaks, [0.; 2]);
    assert!(reader.bus.test().is_err());

    // A fresh device cannot inherit any PCM queued for its predecessor.
    let mut second = attach(&feed)?;
    assert!(!reader.bus.armed.load(Ordering::Acquire));
    assert_eq!(second.rx.slots(), 0);
    handle.set_split_monitor(true, 1.)?;
    for block in 3..5 {
        kernel.process_stereo(&mut l, &mut r, block * 5333);
        assert_eq!(l, [0.; 256]);
    }
    let start = Instant::now();
    while second.rx.slots() < 512 {
        assert!(start.elapsed() < Duration::from_secs(3));
        thread::sleep(Duration::from_millis(1));
    }
    second.fill(&mut l, &mut r, 48_000);
    assert_eq!(l, [0.5; 256]);
    assert_eq!(r, [-0.25; 256]);
    feed.replace(None)?;
    assert!(!second.bus.armed.load(Ordering::Acquire));
    assert!(!feed.enabled.load(Ordering::Acquire));
    Ok(())
}

#[test]
fn test_tones_never_cross_into_another_send_or_the_internal_tap() -> Result<(), AudioError> {
    let (mut handle, mut kernel) = create_audio_engine(AudioEngineConfig::default())?;
    let mut tap = handle.take_master_output().ok_or(AudioError::Offline)?;
    let feed = kernel.monitor.feed();
    let mut reader = attach(&feed)?;
    feed.local.test()?;
    let mut l = [0.; 512];
    let mut r = [0.; 512];
    for n in 0..26 {
        kernel.process_stereo(&mut l, &mut r, n * 10667);
        if n == 0 {
            assert!(l.iter().any(|s| s.abs() > 0.01));
        }
        if n >= 24 {
            assert_eq!(l, [0.; 512]);
        }
        let block = tap.try_read().ok_or(AudioError::Offline)?;
        assert!(block.left().iter().chain(block.right()).all(|&v| v == 0.));
        reader.fill(&mut l, &mut r, 48_000);
        assert_eq!(l, [0.; 512]);
        assert_eq!(r, [0.; 512]);
    }
    reader.bus.test()?;
    kernel.process_stereo(&mut l, &mut r, 280_000);
    assert_eq!(l, [0.; 512]);
    reader.fill(&mut l, &mut r, 48_000);
    assert!(l.iter().any(|s| s.abs() > 0.01));
    assert!(l.iter().all(|s| s.abs() <= 0.05));
    Ok(())
}

#[test]
fn uneven_host_blocks_reassemble_in_order_and_panic_keeps_new_notes() -> Result<(), AudioError> {
    let feed = Arc::<Feed>::default();
    let mut reader = attach(&feed)?;
    feed.begin_block(2048);
    let mut l = [0.; 128];
    let mut r = [0.; 128];
    for n in 0..4 {
        feed.publish(&[n as f32; 512], &[-1.; 512]);
    }
    reader.fill(&mut l, &mut r, 48_000);
    assert_eq!(r, [0.; 128]);
    feed.publish(&[4.; 128], &[-1.; 128]);
    for n in 0..17 {
        reader.fill(&mut l, &mut r, 48_000);
        assert_eq!(l, [(n / 4) as f32; 128]);
        assert_eq!(r, [-1.; 128]);
    }
    assert_eq!(reader.bus.levels().errors, 0);
    reader.fill(&mut l, &mut r, 48_000);
    assert_eq!(reader.bus.levels().underruns, 1);
    assert_eq!(l, [0.; 128]);
    feed.begin_block(256);
    feed.publish(&[1.; 512], &[1.; 512]);
    feed.reset();
    feed.publish(&[0.125; 512], &[0.25; 512]);
    reader.fill(&mut l, &mut r, 48_000);
    assert_eq!(l, [0.125; 128]);
    assert_eq!(r, [0.25; 128]);
    Ok(())
}

#[test]
fn slow_or_failed_master_never_stalls_the_monitor() -> Result<(), AudioError> {
    let (mut handle, mut kernel) = create_audio_engine(AudioEngineConfig::default())?;
    handle.insert_processor(0, Box::new(Instrument), None)?;
    let feed = kernel.monitor.feed();
    let mut reader = attach(&feed)?;
    let mut l = [0.; 512];
    let mut r = [0.; 512];
    for n in 0..80 {
        kernel.process_stereo(&mut l, &mut r, n * 10667);
        assert_eq!(l, [0.5; 512]);
    }
    assert!(reader.bus.levels().errors > 0);
    reader.fill(&mut l, &mut r, 48_000);
    assert_eq!(reader.rx.slots(), 0);
    assert_eq!(l, [0.; 512]);
    // After a full queue the consumer primes again with fresh PCM only.
    feed.publish(&[0.75; 512], &[0.5; 512]);
    feed.publish(&[0.75; 512], &[0.5; 512]);
    reader.fill(&mut l, &mut r, 48_000);
    assert_eq!(l, [0.75; 512]);
    assert_eq!(reader.rx.slots(), 512);
    reader.bus.fail();
    kernel.process_stereo(&mut l, &mut r, 900_000);
    assert_eq!(l, [0.5; 512]);
    assert_eq!(reader.rx.slots(), 512);
    assert!(reader.bus.test().is_err());
    assert_eq!(reader.bus.levels().peaks, [0.; 2]);
    Ok(())
}

#[test]
#[ignore = "opens two silent hardware callbacks on the default output"]
fn silent_secondary_callback_and_route_guards() -> Result<(), AudioError> {
    use msk_midi::MonotonicClock;
    let clock = MonotonicClock::new();
    let (handle, mut local) = CpalAudioStream::start(
        AudioEngineConfig {
            buffer_frames: 0,
            ..Default::default()
        },
        None,
        clock,
    )?;
    let settings = local.settings();
    assert_eq!(local.master_device(), None);
    assert!(
        local
            .set_master_device(Some(&settings.device_name))
            .is_err()
    );
    assert!(
        local
            .set_master_device(Some("missing-master-device"))
            .is_err()
    );
    assert!(local.test_output(OutputBus::Master).is_err());
    assert_eq!(local.master_device(), None);
    // Exercise the second CPAL callback without requiring a virtual cable.
    // The production picker excludes the local device. No tones or notes.
    // Give the local test stream a distinct display label only after
    // exercising the public same-device guard above.
    local.device_name = "Silent monitor fixture".to_owned();
    local.begin_master_device(&settings.device_name)?;
    assert_eq!(
        local.pending_master_device(),
        Some(settings.device_name.as_str())
    );
    assert!(local.begin_master_device(&settings.device_name).is_err());
    let poll = |local: &mut CpalAudioStream| -> Result<(), AudioError> {
        let start = Instant::now();
        loop {
            if let Some(result) = local.poll_master_device() {
                return result;
            }
            assert!(start.elapsed() < Duration::from_secs(6));
            thread::sleep(Duration::from_millis(5));
        }
    };
    poll(&mut local)?;
    local.set_output_mute(OutputBus::Master, true);
    local.set_output_gain(OutputBus::Monitor, 40);
    assert_eq!(local.output_levels(OutputBus::Monitor).gain_percent, 40);
    assert!(!local.output_levels(OutputBus::Monitor).muted);
    assert!(local.output_levels(OutputBus::Master).muted);
    assert!(local.set_master_device(Some("still-missing")).is_err());
    assert_eq!(local.master_device(), Some(settings.device_name.as_str()));
    assert!(local.switch_output(&settings, clock, |_| Ok(())).is_err());
    let start = Instant::now();
    let first = handle.telemetry_snapshot().total_frames_processed;
    while handle.telemetry_snapshot().total_frames_processed < first + 8192 {
        assert!(start.elapsed() < Duration::from_secs(3));
        thread::sleep(Duration::from_millis(5));
    }
    let master = local.output_levels(OutputBus::Master);
    assert!(!master.failed);
    assert_eq!(master.errors, 0);
    let previous = local
        .master
        .as_ref()
        .ok_or(AudioError::Offline)?
        .bus
        .clone();
    previous.fail();
    assert!(local.output_levels(OutputBus::Master).failed);
    local.begin_master_device(&settings.device_name)?;
    local.set_output_gain(OutputBus::Master, 35);
    poll(&mut local)?;
    let resumed = local.output_levels(OutputBus::Master);
    assert!(!resumed.failed && resumed.muted);
    assert_eq!(resumed.gain_percent, 35);
    assert_eq!(local.output_levels(OutputBus::Monitor).gain_percent, 40);
    assert!(!previous.armed.load(Ordering::Acquire));
    // Cancelling even a ready candidate cannot re-enable output on a later poll.
    local.begin_master_device(&settings.device_name)?;
    local.cancel_master_connection();
    assert_eq!(local.master_device(), Some(settings.device_name.as_str()));
    assert!(local.poll_master_device().is_none());
    assert_eq!(local.output_levels(OutputBus::Master).gain_percent, 35);
    local.set_master_device(None)?;
    assert_eq!(local.master_device(), None);
    drop(handle);
    assert!(local.stop().join().is_ok());
    Ok(())
}

#[test]
fn watchdog_silences_a_driver_that_stops_calling_back_until_explicit_retry()
-> Result<(), AudioError> {
    let feed = Arc::<Feed>::default();
    let mut old = attach(&feed)?;
    old.bus.heartbeat();
    let last = old.bus.callback_us.load(Ordering::Acquire);
    old.bus.check_at(last + CALLBACK_TIMEOUT_US);
    assert!(!old.bus.levels().failed);
    old.bus.test()?;
    feed.publish(&[1.; 512], &[1.; 512]);
    let before = feed.epoch();
    old.bus.check_at(last + CALLBACK_TIMEOUT_US + 1);
    old.bus.heartbeat();
    old.bus.fail();
    assert!(old.bus.levels().failed);
    assert_eq!(old.bus.levels().errors, 1);
    assert!(!old.bus.armed.load(Ordering::Acquire));
    let mut l = [0.; 256];
    let mut r = [0.; 256];
    old.fill(&mut l, &mut r, 48_000);
    assert_eq!(l, [0.; 256]);
    assert_eq!(r, [0.; 256]);
    let mut new = attach(&feed)?;
    // A delayed worker completion from before reconnect must never reach the new device.
    feed.publish_for(before, &[1.; 512], &[1.; 512]);
    assert_eq!(new.rx.slots(), 0);
    feed.publish(&[0.25; 512], &[0.125; 512]);
    new.fill(&mut l, &mut r, 48_000);
    assert_eq!(l, [0.25; 256]);
    assert_eq!(r, [0.125; 256]);
    assert_eq!(new.bus.levels().errors, 0);
    Ok(())
}

#[test]
fn dead_candidate_does_not_disarm_a_working_send() -> Result<(), AudioError> {
    let feed = Arc::<Feed>::default();
    let mut current = attach(&feed)?;
    let stamp = feed.epoch();
    let (next, reader) = channel(feed.clone(), Arc::new(Bus::new(100, false)));
    reader.bus.fail();
    assert!(feed.replace(Some(next)).is_err());
    assert_eq!(stamp, feed.epoch());
    assert!(current.bus.armed.load(Ordering::Acquire));
    feed.publish(&[0.5; 512], &[0.25; 512]);
    let mut l = [0.; 256];
    let mut r = [0.; 256];
    current.fill(&mut l, &mut r, 48_000);
    assert_eq!(l, [0.5; 256]);
    assert_eq!(r, [0.25; 256]);
    Ok(())
}
