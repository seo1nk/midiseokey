//! Opening or closing a driver may stall. Confine CPAL's non-Send stream
//! to a device thread, including when a connection attempt is cancelled.
use super::*;

const OPEN_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) struct Device {
    name: String,
    pub(super) bus: Arc<Bus>,
    // Dropping this sender retires the native stream on its owner thread.
    _lifetime: mpsc::Sender<()>,
}

struct Candidate {
    device: Device,
    sender: Sender,
}

pub(crate) struct Pending {
    settings: OutputSettings,
    started: Instant,
    result: mpsc::Receiver<Result<Candidate, AudioError>>,
}

impl Pending {
    fn start(
        feed: Arc<Feed>,
        settings: OutputSettings,
        clock: msk_midi::MonotonicClock,
    ) -> Result<Self, AudioError> {
        let (tx, result) = mpsc::channel();
        let target = settings.clone();
        thread::Builder::new()
            .name("msk-master-device".into())
            .spawn(move || {
                let (candidate, _stream, lifetime) = match prepare(feed, &target, clock) {
                    Ok(prepared) => prepared,
                    Err(err) => {
                        let _ = tx.send(Err(err));
                        return;
                    }
                };
                let bus = candidate.device.bus.clone();
                if tx.send(Ok(candidate)).is_err() {
                    return;
                }
                drop(tx);
                while let Err(mpsc::RecvTimeoutError::Timeout) =
                    lifetime.recv_timeout(Duration::from_millis(250))
                {
                    bus.check_at(bus.clock.now_us());
                    if bus.failed.load(Ordering::Acquire) {
                        break;
                    }
                }
            })
            .map_err(|e| AudioError::Stream(e.to_string()))?;
        Ok(Self {
            settings,
            started: Instant::now(),
            result,
        })
    }

    fn poll(&self) -> Option<Result<Candidate, AudioError>> {
        if self.started.elapsed() >= OPEN_TIMEOUT {
            return Some(Err(AudioError::Stream("Master device timed out.".into())));
        }
        match self.result.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Disconnected) => Some(Err(AudioError::Offline)),
            Err(mpsc::TryRecvError::Empty) => None,
        }
    }
}

fn prepare(
    feed: Arc<Feed>,
    settings: &OutputSettings,
    clock: msk_midi::MonotonicClock,
) -> Result<(Candidate, cpal::Stream, mpsc::Receiver<()>), AudioError> {
    let (device, format) = crate::output::resolve(settings)?;
    let config = format.config();
    let bus = Arc::new(Bus::new(100, false, clock));
    let (sender, reader) = channel(feed, bus.clone());
    let stream = match format.sample_format() {
        cpal::SampleFormat::F32 => reader.open::<f32>(&device, &config),
        cpal::SampleFormat::I16 => reader.open::<i16>(&device, &config),
        cpal::SampleFormat::U16 => reader.open::<u16>(&device, &config),
        _ => {
            return Err(AudioError::Stream(
                "Unsupported Master output format.".into(),
            ));
        }
    }?;
    stream
        .play()
        .map_err(|e| AudioError::Stream(e.to_string()))?;
    let start = Instant::now();
    while !bus.ready.load(Ordering::Acquire)
        && !bus.failed.load(Ordering::Acquire)
        && start.elapsed() < Duration::from_millis(500)
    {
        thread::sleep(Duration::from_millis(1));
    }
    if !bus.ready.load(Ordering::Acquire) || bus.failed.load(Ordering::Acquire) {
        return Err(AudioError::Stream("Master output did not start.".into()));
    }
    let (stop, lifetime) = mpsc::channel();
    let device = Device {
        name: settings.device_name.clone(),
        bus,
        _lifetime: stop,
    };
    Ok((Candidate { device, sender }, stream, lifetime))
}

impl CpalAudioStream {
    /// Time from an engine block to its sound on the Master device, in
    /// microseconds, for display sync. Measured per output buffer from stream
    /// positions, so it covers the render worker, queue and driver but excludes
    /// plugin compensation. Before playback it estimates the initial queue.
    pub fn master_output_latency_us(&self) -> Option<u64> {
        let bus = &self.master.as_ref()?.bus;
        bus.check_at(bus.clock.now_us());
        (!bus.failed.load(Ordering::Acquire))
            .then(|| u64::from(bus.latency_us.load(Ordering::Relaxed)))
    }

    /// Active or disconnected destination. Its name remains available for explicit retry.
    pub fn master_device(&self) -> Option<&str> {
        self.master.as_ref().map(|d| d.name.as_str())
    }

    /// Name of a destination opening silently on its own thread.
    pub fn pending_master_device(&self) -> Option<&str> {
        self.master_pending
            .as_ref()
            .map(|p| p.settings.device_name.as_str())
    }

    /// Start or retry a named output at the current sample rate. Call
    /// [Self::poll_master_device] to commit it once ready. No fallback is used.
    pub fn begin_master_device(&mut self, name: &str) -> Result<(), AudioError> {
        if name == self.device_name {
            return Err(AudioError::Stream(
                "Choose a different device for Master.".into(),
            ));
        }
        if self.master_pending.is_some() {
            return Err(AudioError::Stream("Master is already connecting.".into()));
        }
        let settings = OutputSettings {
            device_name: name.to_owned(),
            sample_rate: self.sample_rate,
            buffer_frames: 0,
        };
        self.master_pending = Some(Pending::start(self.feed.clone(), settings, self.clock)?);
        Ok(())
    }

    /// Finish an outstanding request without waiting for the driver. A failed
    /// reconnect leaves the original destination, mute and volume unchanged.
    pub fn poll_master_device(&mut self) -> Option<Result<(), AudioError>> {
        let pending = self.master_pending.as_ref()?;
        let result = pending.poll()?;
        let rate = pending.settings.sample_rate;
        self.master_pending = None;
        Some(result.and_then(|candidate| self.activate_master(candidate, rate)))
    }

    fn activate_master(&mut self, candidate: Candidate, rate: u32) -> Result<(), AudioError> {
        if candidate.device.name == self.device_name || rate != self.sample_rate {
            return Err(AudioError::Stream(
                "Monitor changed while connecting. Choose the Master device again.".into(),
            ));
        }
        // Use the latest controls, including edits made while the device opened.
        let previous = self.output_levels(OutputBus::Master);
        candidate
            .device
            .bus
            .gain
            .store(previous.gain_percent, Ordering::Relaxed);
        candidate
            .device
            .bus
            .mute
            .store(previous.muted, Ordering::Relaxed);
        self.feed.replace(Some(candidate.sender))?;
        self.master = Some(candidate.device);
        Ok(())
    }

    /// Cancel only the silent candidate. A previously active device keeps playing.
    pub fn cancel_master_connection(&mut self) {
        self.master_pending = None;
    }

    /// Synchronous convenience for non-UI clients. None cancels any outstanding
    /// attempt and disarms the active device without waiting for its driver.
    pub fn set_master_device(&mut self, name: Option<&str>) -> Result<(), AudioError> {
        let Some(name) = name else {
            self.master_pending = None;
            self.feed.replace(None)?;
            self.master = None;
            return Ok(());
        };
        self.begin_master_device(name)?;
        loop {
            if let Some(result) = self.poll_master_device() {
                return result;
            }
            thread::sleep(Duration::from_millis(1));
        }
    }
}
