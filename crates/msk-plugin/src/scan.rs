//! Out-of-process quarantine plugin scanner and mtime-validated JSON cache.
//!
//! Per `docs/architecture.md` §6.1:
//! - Main process checks bundle path + `mtime` against `plugin_cache.json` for sub-millisecond
//!   startup when unchanged.
//! - Uncached or updated plugins are inspected in an isolated child process
//!   (`midiseokey --scan-plugin <vst3|au> <bundle_path>`) so segfaults or blocked iLok auth
//!   dialogs never crash or hang the main application.

use crate::error::PluginError;
use crate::processor::{PluginCategory, PluginFormat};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, UNIX_EPOCH};

/// Current JSON schema version for [`PluginScanCache`].
// Version 1 could contain VST3 descriptors synthesized from file names alone.
pub const PLUGIN_CACHE_SCHEMA_VERSION: u32 = 2;

/// Default timeout for out-of-process plugin inspection before marking as auth/hang timeout.
pub const DEFAULT_SCAN_TIMEOUT: Duration = Duration::from_secs(8);

/// Apple AudioUnit v2 4-character component codes (`type:subtype:manufacturer`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AuComponentDesc {
    /// Component type FourCC (e.g., `aumu` for MusicDevice, `aufx` for Effect).
    pub component_type: u32,
    /// Component subtype FourCC (e.g., `Ivry` or `dls `).
    pub component_sub_type: u32,
    /// Manufacturer FourCC (e.g., `SynG` or `appl`).
    pub component_manufacturer: u32,
}

impl AuComponentDesc {
    /// Creates an [`AuComponentDesc`] from raw big-endian FourCC integers.
    #[inline]
    #[must_use]
    pub const fn new(
        component_type: u32,
        component_sub_type: u32,
        component_manufacturer: u32,
    ) -> Self {
        Self {
            component_type,
            component_sub_type,
            component_manufacturer,
        }
    }

    /// Parses three 4-ASCII-byte FourCC strings (e.g., `"aumu"`, `"dls "`, `"appl"`).
    pub fn from_fourcc_strs(
        component_type: &str,
        component_sub_type: &str,
        component_manufacturer: &str,
    ) -> Result<Self, PluginError> {
        Ok(Self {
            component_type: parse_fourcc(component_type)?,
            component_sub_type: parse_fourcc(component_sub_type)?,
            component_manufacturer: parse_fourcc(component_manufacturer)?,
        })
    }

    /// Parses a colon-separated UID such as `"aumu:Ivry:SynG"` or `"aufx:mrev:appl"`.
    pub fn from_uid(uid: &str) -> Result<Self, PluginError> {
        let mut parts = uid.split(':');
        let (Some(t), Some(s), Some(m), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(PluginError::InvalidFourCc {
                value: uid.to_owned(),
            });
        };
        Self::from_fourcc_strs(t, s, m)
    }

    /// Formats this component descriptor as `"type:sub:manu"`.
    #[must_use]
    pub fn to_uid(self) -> String {
        format!(
            "{}:{}:{}",
            fourcc_to_string(self.component_type),
            fourcc_to_string(self.component_sub_type),
            fourcc_to_string(self.component_manufacturer),
        )
    }
}

/// Converts a 4-byte ASCII string into a big-endian FourCC `u32`.
pub fn parse_fourcc(s: &str) -> Result<u32, PluginError> {
    let bytes = s.as_bytes();
    if bytes.len() != 4 {
        return Err(PluginError::InvalidFourCc {
            value: s.to_owned(),
        });
    }
    Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// Converts a big-endian FourCC `u32` into a printable 4-character `String`.
#[must_use]
pub fn fourcc_to_string(code: u32) -> String {
    let bytes = code.to_be_bytes();
    let mut out = String::with_capacity(4);
    for b in bytes {
        if (0x20..=0x7E).contains(&b) {
            out.push(b as char);
        } else {
            out.push('?');
        }
    }
    out
}

/// Metadata describing an available built-in, SoundFont, VST3, or AudioUnit plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginDescriptor {
    /// Stable unique plugin identifier (e.g., `"aumu:Ivry:SynG"` or VST3 32-hex UID).
    pub uid: String,
    /// Human-readable plugin name.
    pub name: String,
    /// Vendor / manufacturer name.
    pub vendor: String,
    /// Plugin host format.
    pub format: PluginFormat,
    /// Instrument or Effect category.
    pub category: PluginCategory,
    /// On-disk bundle path (for VST3 / SoundFont / bundle-backed plugins).
    pub bundle_path: Option<PathBuf>,
    /// Last modification timestamp (`mtime`) in Unix seconds used for cache invalidation.
    pub mtime_unix_secs: u64,
    /// Number of audio input channels (`0` for pure instruments, `2` for stereo FX).
    pub input_channels: u16,
    /// Number of audio output channels (`2` for stereo).
    pub output_channels: u16,
    /// Whether the plugin advertises a custom native editor GUI.
    pub has_custom_ui: bool,
    /// Optional AudioUnit v2 component codes (populated when `format == PluginFormat::AudioUnit`).
    pub au_component: Option<AuComponentDesc>,
}

/// Quarantine record stored in [`PluginScanCache`] when an out-of-process scan fails or hangs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum QuarantineStatus {
    /// Child scanner crashed (segfault, abort, non-zero exit) or emitted corrupt output.
    Blacklisted {
        /// Diagnostic failure summary.
        reason: String,
        /// Bundle `mtime` when blacklisted (updating the plugin auto-invalidates the blacklist).
        mtime_unix_secs: u64,
    },
    /// Child scanner exceeded timeout (e.g., blocked by an iLok / license authorization modal).
    AuthTimeout {
        /// Diagnostic timeout summary.
        reason: String,
        /// Bundle `mtime` when timed out.
        mtime_unix_secs: u64,
    },
}

impl QuarantineStatus {
    /// Returns the bundle `mtime` associated with this quarantine record.
    #[inline]
    #[must_use]
    pub const fn mtime_unix_secs(&self) -> u64 {
        match self {
            Self::Blacklisted {
                mtime_unix_secs, ..
            }
            | Self::AuthTimeout {
                mtime_unix_secs, ..
            } => *mtime_unix_secs,
        }
    }
}

/// Result of consulting [`PluginScanCache::lookup`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheLookup<'a> {
    /// Valid cached descriptor matching current `mtime`.
    Hit(&'a PluginDescriptor),
    /// Previously crashed or timed-out plugin matching current `mtime`.
    Quarantined(&'a QuarantineStatus),
    /// Not cached or `mtime` has changed since last scan.
    Miss,
}

/// Persistent JSON cache of verified plugins and quarantined (blacklisted / timed-out) bundles.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginScanCache {
    /// Schema version for forward-compatible invalidation.
    pub schema_version: u32,
    /// Verified plugin descriptors keyed by scan key (canonical bundle path or UID).
    pub entries: BTreeMap<String, PluginDescriptor>,
    /// Quarantined scan keys skipped during startup until updated or manually cleared.
    pub quarantine: BTreeMap<String, QuarantineStatus>,
}

impl Default for PluginScanCache {
    fn default() -> Self {
        Self::new()
    }
}

impl PluginScanCache {
    /// Creates an empty plugin scan cache.
    #[must_use]
    pub fn new() -> Self {
        Self {
            schema_version: PLUGIN_CACHE_SCHEMA_VERSION,
            entries: BTreeMap::new(),
            quarantine: BTreeMap::new(),
        }
    }

    /// Loads a cache from JSON on disk. If the file does not exist, returns an empty cache.
    /// If the schema version differs, returns a fresh empty cache so plugins are cleanly rescanned.
    pub fn load_from_file(path: impl AsRef<Path>) -> Result<Self, PluginError> {
        let p = path.as_ref();
        if !p.exists() {
            return Ok(Self::new());
        }
        let text = fs::read_to_string(p)?;
        Self::from_json(&text)
    }

    /// Saves the cache as pretty-printed JSON to disk, creating parent directories if needed.
    pub fn save_to_file(&self, path: impl AsRef<Path>) -> Result<(), PluginError> {
        let p = path.as_ref();
        if let Some(parent) = p.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let json = self.to_json()?;
        // Atomic write via sibling temp file + rename to prevent corrupt partial cache files.
        let tmp = p.with_extension("json.tmp");
        fs::write(&tmp, json)?;
        fs::rename(&tmp, p)?;
        Ok(())
    }

    /// Serializes this cache to pretty JSON.
    pub fn to_json(&self) -> Result<String, PluginError> {
        Ok(serde_json::to_string_pretty(self)?)
    }

    /// Deserializes a cache from JSON, resetting cleanly on schema version mismatch.
    pub fn from_json(json: &str) -> Result<Self, PluginError> {
        let mut parsed: Self = serde_json::from_str(json)?;
        if parsed.schema_version != PLUGIN_CACHE_SCHEMA_VERSION {
            return Ok(Self::new());
        }
        parsed
            .entries
            .retain(|_, desc| validate_descriptor(desc).is_ok());
        Ok(parsed)
    }

    /// Looks up `key` against `current_mtime_unix_secs` to avoid spawning a scan subprocess on hit.
    #[must_use]
    pub fn lookup(&self, key: &str, current_mtime_unix_secs: u64) -> CacheLookup<'_> {
        if let Some(desc) = self.entries.get(key)
            && desc.mtime_unix_secs == current_mtime_unix_secs
        {
            return CacheLookup::Hit(desc);
        }
        if let Some(status) = self.quarantine.get(key)
            && status.mtime_unix_secs() == current_mtime_unix_secs
        {
            return CacheLookup::Quarantined(status);
        }
        CacheLookup::Miss
    }

    /// Inserts or updates a valid scanned descriptor and clears any prior quarantine entry.
    pub fn insert_valid(&mut self, key: impl Into<String>, descriptor: PluginDescriptor) {
        let k = key.into();
        if let Err(reason) = validate_descriptor(&descriptor) {
            self.mark_blacklisted(k, descriptor.mtime_unix_secs, reason);
            return;
        }
        self.quarantine.remove(&k);
        self.entries.insert(k, descriptor);
    }

    /// Marks `key` as blacklisted (crashed or invalid output) for `mtime_unix_secs`.
    pub fn mark_blacklisted(
        &mut self,
        key: impl Into<String>,
        mtime_unix_secs: u64,
        reason: impl Into<String>,
    ) {
        let k = key.into();
        self.entries.remove(&k);
        self.quarantine.insert(
            k,
            QuarantineStatus::Blacklisted {
                reason: reason.into(),
                mtime_unix_secs,
            },
        );
    }

    /// Marks `key` as timed out (e.g., iLok authorization modal) for `mtime_unix_secs`.
    pub fn mark_auth_timeout(
        &mut self,
        key: impl Into<String>,
        mtime_unix_secs: u64,
        reason: impl Into<String>,
    ) {
        let k = key.into();
        self.entries.remove(&k);
        self.quarantine.insert(
            k,
            QuarantineStatus::AuthTimeout {
                reason: reason.into(),
                mtime_unix_secs,
            },
        );
    }

    /// Removes `key` from quarantine so a user-requested rescan can retry it.
    pub fn clear_quarantine(&mut self, key: &str) -> bool {
        self.quarantine.remove(key).is_some()
    }

    /// Returns all currently valid cached descriptors.
    #[must_use]
    pub fn valid_descriptors(&self) -> Vec<&PluginDescriptor> {
        self.entries.values().collect()
    }
}

/// Outcome of an isolated out-of-process plugin inspection call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuarantineScanOutcome {
    /// Subprocess succeeded and returned a valid [`PluginDescriptor`] on stdout.
    Scanned(PluginDescriptor),
    /// Subprocess terminated abnormally (crash signal or non-zero exit code).
    Crashed {
        /// Process exit code if terminated normally with error status.
        exit_code: Option<i32>,
        /// Unix signal number if terminated by a crash signal (e.g., `11` for SIGSEGV).
        signal: Option<i32>,
        /// Captured stderr output for diagnostics.
        stderr: String,
    },
    /// Subprocess did not finish before `timeout` and was terminated (e.g., iLok modal hang).
    TimedOut {
        /// Timeout threshold that was exceeded.
        timeout: Duration,
    },
    /// Subprocess exceeded the output limit or returned an invalid descriptor.
    InvalidOutput {
        /// Captured stdout.
        stdout: String,
        /// Captured stderr.
        stderr: String,
        /// Output validation error description.
        error: String,
    },
}

/// Crash-resilient helper that executes plugin inspection in an isolated child process.
#[derive(Debug, Clone)]
pub struct QuarantineScanner {
    /// Maximum duration to wait before killing a hung scanner subprocess.
    pub timeout: Duration,
    /// Poll interval while waiting for the child process.
    pub poll_interval: Duration,
}

impl Default for QuarantineScanner {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_SCAN_TIMEOUT,
            poll_interval: Duration::from_millis(10),
        }
    }
}

impl QuarantineScanner {
    /// Creates a scanner with a custom timeout.
    #[must_use]
    pub fn with_timeout(timeout: Duration) -> Self {
        Self {
            timeout,
            poll_interval: Duration::from_millis(5),
        }
    }

    /// Runs `program` with `args` in an isolated child process and parses a [`PluginDescriptor`]
    /// JSON object from its stdout.
    ///
    /// Guarantees that crashes (`SIGSEGV`, `SIGABRT`, non-zero exit) and hangs (timeout -> `kill`)
    /// are cleanly reported as [`QuarantineScanOutcome`] without affecting the caller process.
    pub fn scan_command(
        &self,
        program: &Path,
        args: &[&str],
    ) -> Result<QuarantineScanOutcome, PluginError> {
        self.scan_process(Command::new(program).args(args))
    }

    fn scan_process(&self, command: &mut Command) -> Result<QuarantineScanOutcome, PluginError> {
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|source| PluginError::ScannerSpawn {
                program: PathBuf::from(command.get_program()),
                source,
            })?;

        let start = Instant::now();
        let outcome = (|| {
            let mut stdout = CapturedOutput::new(child.stdout.take())?;
            let mut stderr = CapturedOutput::new(child.stderr.take())?;

            loop {
                let remaining = self.timeout.saturating_sub(start.elapsed());
                if remaining.is_zero() {
                    return Ok(QuarantineScanOutcome::TimedOut {
                        timeout: self.timeout,
                    });
                }

                stdout.drain()?;
                stderr.drain()?;
                if stdout.overflowed() || stderr.overflowed() {
                    return Ok(QuarantineScanOutcome::InvalidOutput {
                        stdout: stdout.text(),
                        stderr: stderr.text(),
                        error: format!(
                            "scanner output exceeded {MAX_SCAN_OUTPUT_BYTES} bytes per stream"
                        ),
                    });
                }

                if let Some(status) = child.try_wait()? {
                    if !status.success() {
                        stderr.drain()?;
                        #[cfg(unix)]
                        let signal = std::os::unix::process::ExitStatusExt::signal(&status);
                        #[cfg(not(unix))]
                        let signal = None;

                        return Ok(QuarantineScanOutcome::Crashed {
                            exit_code: status.code(),
                            signal,
                            stderr: stderr.text(),
                        });
                    }

                    // A successful exit still requires complete output. If a descendant holds a
                    // pipe open, continue polling only until the original process deadline.
                    if stdout.eof && stderr.eof {
                        let descriptor = serde_json::from_slice::<PluginDescriptor>(&stdout.bytes)
                            .map_err(|error| error.to_string())
                            .and_then(|descriptor| {
                                validate_descriptor(&descriptor)?;
                                Ok(descriptor)
                            });
                        return Ok(match descriptor {
                            Ok(descriptor) => QuarantineScanOutcome::Scanned(descriptor),
                            Err(error) => QuarantineScanOutcome::InvalidOutput {
                                stdout: stdout.text(),
                                stderr: stderr.text(),
                                error,
                            },
                        });
                    }
                }

                std::thread::sleep(self.poll_interval.min(remaining));
            }
        })();

        if !matches!(child.try_wait(), Ok(Some(_))) {
            let _ = child.kill();
            let _ = child.wait();
        }
        outcome
    }

    /// Invokes the current executable with `--scan-plugin <vst3|au> <bundle_path>`.
    pub fn scan_bundle_with_self(
        &self,
        format: PluginFormat,
        bundle_path: &Path,
    ) -> Result<QuarantineScanOutcome, PluginError> {
        let exe = std::env::current_exe()?;
        let format_arg = match format {
            PluginFormat::Vst3 => "vst3",
            PluginFormat::AudioUnit => "au",
            PluginFormat::SoundFont => "sf2",
            PluginFormat::BuiltIn => "builtin",
        };
        let outcome = self.scan_process(
            Command::new(exe)
                .args(["--scan-plugin", format_arg])
                .arg(bundle_path),
        )?;
        if let QuarantineScanOutcome::Scanned(descriptor) = &outcome
            && (descriptor.format != format
                || (format == PluginFormat::Vst3
                    && fs::canonicalize(bundle_path).ok().as_ref()
                        != descriptor.bundle_path.as_ref()))
        {
            return Ok(QuarantineScanOutcome::InvalidOutput {
                stdout: serde_json::to_string(descriptor)?,
                stderr: String::new(),
                error: String::from("descriptor does not match the requested plugin"),
            });
        }
        Ok(outcome)
    }

    /// Consults `cache` first by `(key, mtime_unix_secs)`. Only runs `program` + `args` on a
    /// [`CacheLookup::Miss`], and updates `cache` with the resulting descriptor or quarantine state.
    pub fn scan_command_cached(
        &self,
        cache: &mut PluginScanCache,
        key: &str,
        mtime_unix_secs: u64,
        program: &Path,
        args: &[&str],
    ) -> Result<QuarantineScanOutcome, PluginError> {
        match cache.lookup(key, mtime_unix_secs) {
            CacheLookup::Hit(desc) => return Ok(QuarantineScanOutcome::Scanned(desc.clone())),
            CacheLookup::Quarantined(QuarantineStatus::Blacklisted { reason, .. }) => {
                return Ok(QuarantineScanOutcome::Crashed {
                    exit_code: None,
                    signal: None,
                    stderr: format!("cached blacklist: {reason}"),
                });
            }
            CacheLookup::Quarantined(QuarantineStatus::AuthTimeout { .. }) => {
                return Ok(QuarantineScanOutcome::TimedOut {
                    timeout: self.timeout,
                });
            }
            CacheLookup::Miss => {}
        }

        let outcome = self.scan_command(program, args)?;
        match &outcome {
            QuarantineScanOutcome::Scanned(desc) => {
                let mut stored = desc.clone();
                stored.mtime_unix_secs = mtime_unix_secs;
                cache.insert_valid(key, stored);
            }
            QuarantineScanOutcome::Crashed {
                exit_code,
                signal,
                stderr,
            } => {
                cache.mark_blacklisted(
                    key,
                    mtime_unix_secs,
                    format!("exit={exit_code:?} signal={signal:?} stderr={stderr}"),
                );
            }
            QuarantineScanOutcome::TimedOut { timeout } => {
                cache.mark_auth_timeout(
                    key,
                    mtime_unix_secs,
                    format!("timed out after {} ms", timeout.as_millis()),
                );
            }
            QuarantineScanOutcome::InvalidOutput { error, .. } => {
                cache.mark_blacklisted(
                    key,
                    mtime_unix_secs,
                    format!("invalid scanner output: {error}"),
                );
            }
        }
        Ok(outcome)
    }
}

const MAX_SCAN_OUTPUT_BYTES: usize = 4 * 1024 * 1024;

fn validate_descriptor(descriptor: &PluginDescriptor) -> Result<(), String> {
    if descriptor.format == PluginFormat::Vst3 {
        let valid_id = descriptor.uid.strip_prefix("vst3:").is_some_and(|id| {
            id.len() == 32
                && id.bytes().all(|byte| byte.is_ascii_hexdigit())
                && id.bytes().any(|byte| byte != b'0')
        });
        if !valid_id
            || descriptor.bundle_path.is_none()
            || descriptor.name.trim().is_empty()
            || descriptor.output_channels == 0
            || descriptor.au_component.is_some()
        {
            return Err(String::from("invalid VST3 class descriptor"));
        }
    }
    Ok(())
}

struct CapturedOutput<R> {
    pipe: R,
    bytes: Vec<u8>,
    eof: bool,
}

#[cfg(unix)]
use std::os::fd::AsFd as PipeHandle;
#[cfg(windows)]
use std::os::windows::io::AsRawHandle as PipeHandle;

impl<R: Read + PipeHandle> CapturedOutput<R> {
    fn new(pipe: Option<R>) -> io::Result<Self> {
        let pipe = pipe.ok_or_else(|| io::Error::other("scanner output pipe is missing"))?;
        #[cfg(unix)]
        {
            use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
            fcntl_setfl(&pipe, fcntl_getfl(&pipe)? | OFlags::NONBLOCK)?;
        }
        Ok(Self {
            pipe,
            bytes: Vec::new(),
            eof: false,
        })
    }

    fn drain(&mut self) -> io::Result<()> {
        let mut buffer = [0_u8; 8192];
        // Limit work per stream so even continuously writable pipes cannot delay the deadline.
        for _ in 0..32 {
            if self.eof || self.overflowed() {
                break;
            }
            let limit = (MAX_SCAN_OUTPUT_BYTES + 1 - self.bytes.len()).min(buffer.len());
            match read_available(&mut self.pipe, &mut buffer[..limit]) {
                Ok(0) => self.eof = true,
                Ok(n) => self.bytes.extend_from_slice(&buffer[..n]),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    fn overflowed(&self) -> bool {
        self.bytes.len() > MAX_SCAN_OUTPUT_BYTES
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes[..self.bytes.len().min(MAX_SCAN_OUTPUT_BYTES)])
            .trim()
            .to_owned()
    }
}

#[cfg(unix)]
fn read_available(pipe: &mut impl Read, buffer: &mut [u8]) -> io::Result<usize> {
    pipe.read(buffer)
}

#[cfg(windows)]
#[expect(
    unsafe_code,
    reason = "PeekNamedPipe is required to bound synchronous pipe reads"
)]
fn read_available(pipe: &mut (impl Read + PipeHandle), buffer: &mut [u8]) -> io::Result<usize> {
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::{ERROR_BROKEN_PIPE, ERROR_PIPE_NOT_CONNECTED};
    use windows_sys::Win32::System::Pipes::PeekNamedPipe;

    let mut available = 0;
    // SAFETY: The owned read handle remains valid, and only the output count is requested.
    let ready = unsafe {
        PeekNamedPipe(
            pipe.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            &mut available,
            null_mut(),
        )
    };
    if ready == 0 {
        let error = io::Error::last_os_error();
        return match error.raw_os_error().map(|code| code as u32) {
            Some(ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED) => Ok(0),
            _ => Err(error),
        };
    }
    if available == 0 {
        return Err(io::ErrorKind::WouldBlock.into());
    }
    let count = buffer.len().min(available as usize);
    pipe.read(&mut buffer[..count])
}

/// Reads a bundle or file's modification time in Unix seconds (returns `0` if unavailable).
#[must_use]
pub fn path_mtime_unix_secs(path: &Path) -> u64 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_descriptor() -> PluginDescriptor {
        PluginDescriptor {
            uid: "aumu:Ivry:SynG".to_owned(),
            name: "Ivory Grand Pianos".to_owned(),
            vendor: "Synthogy".to_owned(),
            format: PluginFormat::AudioUnit,
            category: PluginCategory::Instrument,
            bundle_path: Some(PathBuf::from(
                "/Library/Audio/Plug-Ins/Components/Ivory.component",
            )),
            mtime_unix_secs: 1_700_000_000,
            input_channels: 0,
            output_channels: 2,
            has_custom_ui: true,
            au_component: AuComponentDesc::from_uid("aumu:Ivry:SynG").ok(),
        }
    }

    #[test]
    fn cache_json_round_trip_and_mtime_invalidation() -> Result<(), PluginError> {
        let mut cache = PluginScanCache::new();
        let desc = sample_descriptor();
        cache.insert_valid("ivory", desc.clone());

        let json = cache.to_json()?;
        let reloaded = PluginScanCache::from_json(&json)?;

        assert_eq!(
            reloaded.lookup("ivory", 1_700_000_000),
            CacheLookup::Hit(&desc)
        );
        assert_eq!(reloaded.lookup("ivory", 1_700_000_001), CacheLookup::Miss);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn quarantine_scanner_isolates_crashes_timeouts_and_valid_json() -> Result<(), PluginError> {
        let scanner = QuarantineScanner::with_timeout(Duration::from_millis(200));
        let sh = Path::new("/bin/sh");
        let mut cache = PluginScanCache::new();

        // 1. Valid JSON subprocess scan -> cached hit on second call.
        let desc = sample_descriptor();
        let json = serde_json::to_string(&desc)?;
        let cmd = format!("printf '%s' '{json}'");
        let ok_outcome =
            scanner.scan_command_cached(&mut cache, "good_plugin", 100, sh, &["-c", &cmd])?;
        assert!(matches!(ok_outcome, QuarantineScanOutcome::Scanned(d) if d.uid == desc.uid));
        assert!(matches!(
            cache.lookup("good_plugin", 100),
            CacheLookup::Hit(_)
        ));

        // The scanner reports a crash even if a descendant still holds its pipes open.
        let crash_outcome = scanner.scan_command_cached(
            &mut cache,
            "bad_plugin",
            200,
            sh,
            &["-c", "sleep 2 & echo terminated >&2; kill -TERM $$"],
        )?;
        assert!(matches!(
            crash_outcome,
            QuarantineScanOutcome::Crashed {
                signal: Some(15),
                ..
            }
        ));
        assert!(matches!(
            cache.lookup("bad_plugin", 200),
            CacheLookup::Quarantined(QuarantineStatus::Blacklisted { .. })
        ));

        // 3. Hung subprocess (simulating blocked iLok dialog) -> killed cleanly on timeout.
        let timeout_outcome = scanner.scan_command_cached(
            &mut cache,
            "ilok_plugin",
            300,
            sh,
            &["-c", "exec sleep 5"],
        )?;
        assert!(matches!(
            timeout_outcome,
            QuarantineScanOutcome::TimedOut { .. }
        ));
        assert!(matches!(
            cache.lookup("ilok_plugin", 300),
            CacheLookup::Quarantined(QuarantineStatus::AuthTimeout { .. })
        ));

        // Clearing quarantine allows user-triggered rescan.
        assert!(cache.clear_quarantine("ilok_plugin"));
        assert_eq!(cache.lookup("ilok_plugin", 300), CacheLookup::Miss);

        Ok(())
    }

    #[test]
    fn cache_discards_descriptors_from_the_unverified_vst3_schema() -> Result<(), PluginError> {
        let mut cache = PluginScanCache::new();
        cache.schema_version = 1;
        let mut descriptor = sample_descriptor();
        descriptor.format = PluginFormat::Vst3;
        descriptor.uid = String::from("vst3:Fake");
        cache.entries.insert("fake".into(), descriptor);
        let cache = PluginScanCache::from_json(&cache.to_json()?)?;
        assert_eq!(cache.lookup("fake", 1_700_000_000), CacheLookup::Miss);
        Ok(())
    }

    #[test]
    fn current_cache_rejects_malformed_vst3_on_both_write_and_read() -> Result<(), PluginError> {
        let mut cache = PluginScanCache::new();
        let mut descriptor = sample_descriptor();
        descriptor.format = PluginFormat::Vst3;
        descriptor.au_component = None;
        descriptor.uid = "vst3:00000000000000000000000000000000".into();
        cache.insert_valid("bad", descriptor.clone());
        assert!(cache.valid_descriptors().is_empty());
        cache.entries.insert("corrupt".into(), descriptor);
        let reloaded = PluginScanCache::from_json(&cache.to_json()?)?;
        assert_eq!(reloaded.lookup("corrupt", 1_700_000_000), CacheLookup::Miss);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn scanner_drains_both_streams_while_the_child_runs() -> Result<(), PluginError> {
        let big_scanner = QuarantineScanner::with_timeout(Duration::from_secs(3));
        let mut big_desc = sample_descriptor();
        big_desc.vendor = "V".repeat(160_000);
        let big_json = serde_json::to_string(&big_desc)?;
        let directory = tempfile::tempdir()?;
        let file = directory.path().join("descriptor.json");
        std::fs::write(&file, big_json)?;
        let big_outcome = big_scanner.scan_process(
            Command::new("/bin/sh")
                .args(["-c", "head -c 160000 /dev/zero >&2; cat \"$1\"", "scanner"])
                .arg(file),
        )?;
        assert!(
            matches!(big_outcome, QuarantineScanOutcome::Scanned(d) if d.vendor.len() == 160_000)
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn scanner_bounds_output_even_if_its_prefix_is_a_valid_descriptor() -> Result<(), PluginError> {
        // A slow computer needs many seconds to write this much.
        let scanner = QuarantineScanner::with_timeout(Duration::from_secs(60));
        let json = serde_json::to_string(&sample_descriptor())?;
        let bytes = (MAX_SCAN_OUTPUT_BYTES + 1).to_string();
        let outcome = scanner.scan_command(
            Path::new("/bin/sh"),
            &[
                "-c",
                r#"printf '%s' "$1"; head -c "$2" /dev/zero | tr '\000' ' '"#,
                "scanner",
                &json,
                &bytes,
            ],
        )?;
        assert!(matches!(
            outcome,
            QuarantineScanOutcome::InvalidOutput { error, .. } if error.contains("output exceeded")
        ));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn scanner_deadline_includes_pipes_inherited_by_descendants() -> Result<(), PluginError> {
        let scanner = QuarantineScanner::with_timeout(Duration::from_millis(100));
        let start = Instant::now();
        let outcome = scanner.scan_command(Path::new("/bin/sh"), &["-c", "sleep 2 & exit 0"])?;
        assert!(matches!(outcome, QuarantineScanOutcome::TimedOut { .. }));
        assert!(start.elapsed() < Duration::from_secs(1));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn scanner_blacklists_a_vst3_descriptor_without_a_class_uid() -> Result<(), PluginError> {
        let scanner = QuarantineScanner::with_timeout(Duration::from_secs(2));
        let mut cache = PluginScanCache::new();
        let mut descriptor = sample_descriptor();
        descriptor.format = PluginFormat::Vst3;
        descriptor.uid = String::from("vst3:Fake");
        let json = serde_json::to_string(&descriptor)?;
        let outcome = scanner.scan_command_cached(
            &mut cache,
            "fake",
            12,
            Path::new("/bin/sh"),
            &["-c", r#"printf '%s' "$1""#, "scanner", &json],
        )?;
        assert!(matches!(
            outcome,
            QuarantineScanOutcome::InvalidOutput { .. }
        ));
        assert!(matches!(
            cache.lookup("fake", 12),
            CacheLookup::Quarantined(QuarantineStatus::Blacklisted { .. })
        ));
        let cached =
            scanner.scan_command_cached(&mut cache, "fake", 12, Path::new("/missing"), &[])?;
        assert!(matches!(
            cached,
            QuarantineScanOutcome::Crashed {
                exit_code: None,
                ..
            }
        ));
        assert_eq!(cache.lookup("fake", 13), CacheLookup::Miss);
        Ok(())
    }
}
