//! Installed VST3 discovery using the isolated scanner and its persistent cache.

use msk_plugin::{
    CacheLookup, PluginCategory, PluginDescriptor, PluginError, PluginFormat, PluginScanCache,
    QuarantineScanOutcome, QuarantineScanner, QuarantineStatus, path_mtime_unix_secs,
};
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Default)]
pub(crate) struct Vst3Catalog {
    pub instruments: Arc<[PluginDescriptor]>,
    pub effects: Arc<[PluginDescriptor]>,
    pub status: Option<String>,
    pub scanning: bool,
    pub can_retry: bool,
}

#[derive(Default)]
struct ScanReport {
    instruments: Vec<PluginDescriptor>,
    effects: Vec<PluginDescriptor>,
    quarantined: usize,
    timed_out: usize,
    multi_class: usize,
    first_issue: Option<String>,
}

impl ScanReport {
    fn issue(&mut self, message: String) {
        eprintln!("{message}");
        if self.first_issue.is_none() {
            self.first_issue = Some(message.chars().take(180).collect());
        }
    }

    fn quarantine(&mut self, bundle: &Path, status: &QuarantineStatus) {
        let name = bundle.file_name().unwrap_or_default().to_string_lossy();
        match status {
            QuarantineStatus::AuthTimeout { .. } => {
                self.timed_out += 1;
                self.issue(format!(
                    "{name} timed out. Check authorization before retrying."
                ));
            }
            QuarantineStatus::Blacklisted { reason, .. } => {
                self.quarantined += 1;
                if reason.contains("multiple VST3 audio classes") {
                    self.multi_class += 1;
                }
                self.issue(format!("{name} quarantined. {reason}"));
            }
        }
    }

    fn finish(self) -> Vst3Catalog {
        let count = |n: usize, what| format!("{n} VST3 {what}{}", if n == 1 { "" } else { "s" });
        let mut status = format!(
            "Found {} and {}",
            count(self.instruments.len(), "instrument"),
            count(self.effects.len(), "effect")
        );
        if self.quarantined > 0 || self.timed_out > 0 {
            status.push_str(&format!(
                " · {} quarantined · {} timed out",
                self.quarantined, self.timed_out
            ));
        }
        if self.multi_class > 0 {
            status.push_str(&format!(
                " · {} bundles export multiple audio classes",
                self.multi_class
            ));
        }
        if let Some(issue) = self.first_issue {
            status.push_str(&format!(" · {issue}"));
        }
        Vst3Catalog {
            instruments: self.instruments.into(),
            effects: self.effects.into(),
            status: Some(status),
            scanning: false,
            can_retry: self.quarantined > 0 || self.timed_out > 0,
        }
    }
}

pub(crate) fn scan_installed(retry_failed: bool) -> Vst3Catalog {
    let cache_path = dirs::data_dir().map(|root| root.join("midiseokey/plugin_cache.json"));
    let mut report = ScanReport::default();
    let mut cache = match cache_path.as_deref().map(PluginScanCache::load_from_file) {
        Some(Ok(cache)) => cache,
        Some(Err(err)) => {
            report.issue(format!("Could not read plugin cache. {err}"));
            PluginScanCache::new()
        }
        None => {
            report.issue(String::from("Plugin cache directory unavailable"));
            PluginScanCache::new()
        }
    };
    let bundles = discover_bundles(installed_roots(), &mut report);
    let scanner = QuarantineScanner::default();
    scan_bundles(&bundles, &mut cache, &mut report, retry_failed, |path| {
        scanner.scan_bundle_with_self(PluginFormat::Vst3, path)
    });

    if let Some(path) = cache_path
        && let Err(err) = persist_cache(&cache, &path)
    {
        report.issue(format!("Could not save plugin cache. {err}"));
    }

    report.finish()
}

fn persist_cache(cache: &PluginScanCache, path: &Path) -> io::Result<()> {
    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    fs::create_dir_all(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer_pretty(&mut file, cache)?;
    file.persist(path)?;
    Ok(())
}

fn installed_roots() -> Vec<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let relative = "Library/Audio/Plug-Ins/VST3";
        dirs::home_dir()
            .map(|home| home.join(relative))
            .into_iter()
            .chain([
                Path::new("/").join(relative),
                Path::new("/Network").join(relative),
            ])
            .collect()
    }

    #[cfg(target_os = "windows")]
    {
        dirs::data_local_dir()
            .map(|local| local.join("Programs/Common/VST3"))
            .into_iter()
            .chain(
                std::env::var_os("CommonProgramFiles")
                    .map(|common| PathBuf::from(common).join("VST3")),
            )
            .collect()
    }
}

fn discover_bundles(roots: Vec<PathBuf>, report: &mut ScanReport) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut bundles = Vec::new();
    let mut pending: Vec<_> = roots.into_iter().rev().collect();
    while let Some(candidate) = pending.pop() {
        let path = match candidate.canonicalize() {
            Ok(path) => path,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                report.issue(format!(
                    "Could not inspect {}. {error}",
                    candidate.display()
                ));
                continue;
            }
        };
        if !seen.insert(path.clone()) {
            continue;
        }
        if path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("vst3"))
        {
            bundles.push(path);
        } else if path.is_dir() {
            match fs::read_dir(&path) {
                Ok(entries) => {
                    let mut children = Vec::new();
                    for entry in entries {
                        match entry {
                            Ok(entry) => children.push(entry.path()),
                            Err(error) => report.issue(format!(
                                "Could not read an entry in {}. {error}",
                                path.display()
                            )),
                        }
                    }
                    children.sort_unstable();
                    pending.extend(children.into_iter().rev());
                }
                Err(error) => report.issue(format!("Could not read {}. {error}", path.display())),
            }
        }
    }
    bundles
}

fn scan_bundles(
    bundles: &[PathBuf],
    cache: &mut PluginScanCache,
    report: &mut ScanReport,
    retry_failed: bool,
    mut scan: impl FnMut(&Path) -> Result<QuarantineScanOutcome, PluginError>,
) {
    for bundle in bundles {
        let Some(key) = bundle.to_str() else {
            report.issue(format!("Unsupported VST3 bundle path {}", bundle.display()));
            continue;
        };
        let mtime = path_mtime_unix_secs(bundle);
        if mtime == 0 {
            report.issue(format!(
                "Could not verify modification time of {}",
                bundle.display()
            ));
            continue;
        }
        if retry_failed {
            cache.clear_quarantine(key);
        }
        let descriptor = match cache.lookup(key, mtime) {
            CacheLookup::Hit(desc) if matching_descriptor(desc, bundle, mtime) => desc.clone(),
            CacheLookup::Quarantined(status) => {
                report.quarantine(bundle, status);
                continue;
            }
            _ => match scan(bundle) {
                Ok(QuarantineScanOutcome::Scanned(desc))
                    if matching_descriptor(&desc, bundle, mtime) =>
                {
                    cache.insert_valid(key, desc.clone());
                    desc
                }
                Ok(QuarantineScanOutcome::Scanned(_)) => {
                    report.issue(format!(
                        "{} changed during verification. Scan again.",
                        bundle.display()
                    ));
                    continue;
                }
                Ok(QuarantineScanOutcome::TimedOut { timeout }) => {
                    cache.mark_auth_timeout(
                        key,
                        mtime,
                        format!("Timed out after {} seconds", timeout.as_secs()),
                    );
                    report.quarantine(bundle, &cache.quarantine[key]);
                    continue;
                }
                Ok(QuarantineScanOutcome::Crashed {
                    stderr,
                    signal,
                    exit_code,
                }) => {
                    let diagnostic = stderr
                        .rsplit_once("Caused by:")
                        .map_or(stderr.as_str(), |(_, cause)| cause)
                        .trim();
                    let reason = if diagnostic.is_empty() {
                        format!("Scanner exited with code {exit_code:?}, signal {signal:?}.")
                    } else {
                        diagnostic
                            .chars()
                            .take(300)
                            .map(|character| {
                                if character.is_control() {
                                    ' '
                                } else {
                                    character
                                }
                            })
                            .collect()
                    };
                    cache.mark_blacklisted(key, mtime, reason);
                    report.quarantine(bundle, &cache.quarantine[key]);
                    continue;
                }
                Ok(QuarantineScanOutcome::InvalidOutput { error, .. }) => {
                    cache.mark_blacklisted(key, mtime, error);
                    report.quarantine(bundle, &cache.quarantine[key]);
                    continue;
                }
                Err(error) => {
                    report.issue(format!("Could not scan {}. {error}", bundle.display()));
                    continue;
                }
            },
        };
        let list = match descriptor.category {
            PluginCategory::Instrument => &mut report.instruments,
            PluginCategory::Effect => &mut report.effects,
        };
        if !list
            .iter()
            .any(|known| known.uid.eq_ignore_ascii_case(&descriptor.uid))
        {
            list.push(descriptor);
        }
    }
    for list in [&mut report.instruments, &mut report.effects] {
        list.sort_by(|left, right| {
            left.name
                .cmp(&right.name)
                .then_with(|| left.uid.cmp(&right.uid))
        });
    }
}

fn matching_descriptor(desc: &PluginDescriptor, path: &Path, mtime: u64) -> bool {
    desc.format == PluginFormat::Vst3
        && desc.bundle_path.as_deref() == Some(path)
        && desc.mtime_unix_secs == mtime
}

pub(crate) fn remains_verified(desc: &PluginDescriptor) -> bool {
    desc.bundle_path.as_ref().is_some_and(|bundle| {
        bundle
            .canonicalize()
            .as_ref()
            .is_ok_and(|path| path == bundle)
            && desc.mtime_unix_secs != 0
            && matching_descriptor(desc, bundle, path_mtime_unix_secs(bundle))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn descriptor(bundle: &Path, category: PluginCategory) -> PluginDescriptor {
        PluginDescriptor {
            uid: String::from("vst3:112233445566778899aabbccddeeff00"),
            name: bundle
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into(),
            vendor: String::from("Fixture"),
            format: PluginFormat::Vst3,
            category,
            bundle_path: Some(bundle.into()),
            mtime_unix_secs: path_mtime_unix_secs(bundle),
            input_channels: 0,
            output_channels: 2,
            has_custom_ui: false,
            au_component: None,
        }
    }

    #[test]
    fn discovers_nested_bundles_without_scanning_bundle_contents_twice() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let user = dir.path().join("user");
        let global = dir.path().join("global");
        let nested = user.join("Vendor/Instrument.VST3");
        let flat = global.join("Effect.vst3");
        fs::create_dir_all(nested.join("Contents/Embedded.vst3"))?;
        fs::create_dir_all(&global)?;
        fs::write(&flat, [])?;

        let bundles =
            discover_bundles(vec![user.clone(), global, user], &mut ScanReport::default());
        assert_eq!(bundles, vec![nested.canonicalize()?, flat.canonicalize()?]);
        Ok(())
    }

    #[test]
    fn caches_effects_and_prefers_the_first_verified_instrument_per_uid() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let bundles = ["Effect.vst3", "User.vst3", "Global.vst3"].map(|name| dir.path().join(name));
        for bundle in &bundles {
            fs::create_dir(bundle)?;
        }
        let mut cache = PluginScanCache::new();
        let mut report = ScanReport::default();
        scan_bundles(&bundles, &mut cache, &mut report, false, |bundle| {
            let category = if bundle == bundles[0] {
                PluginCategory::Effect
            } else {
                PluginCategory::Instrument
            };
            Ok(QuarantineScanOutcome::Scanned(descriptor(bundle, category)))
        });
        assert_eq!(
            report.instruments,
            vec![descriptor(&bundles[1], PluginCategory::Instrument)]
        );
        assert_eq!(
            report.effects,
            vec![descriptor(&bundles[0], PluginCategory::Effect)]
        );
        assert_eq!(cache.entries.len(), 3);

        let mut calls = 0;
        let mut cached = ScanReport::default();
        scan_bundles(&bundles, &mut cache, &mut cached, false, |_| {
            calls += 1;
            Ok(QuarantineScanOutcome::TimedOut {
                timeout: Duration::ZERO,
            })
        });
        assert_eq!(calls, 0);
        assert_eq!(cached.instruments, report.instruments);
        assert_eq!(cached.effects, report.effects);
        let status = cached.finish().status.unwrap_or_default();
        assert_eq!(status, "Found 1 VST3 instrument and 1 VST3 effect");
        Ok(())
    }

    #[test]
    fn quarantine_requires_an_explicit_retry_and_surfaces_timeouts() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let bundle = dir.path().join("Instrument.vst3");
        fs::create_dir(&bundle)?;
        let mut cache = PluginScanCache::new();
        let mut first = ScanReport::default();
        scan_bundles(
            std::slice::from_ref(&bundle),
            &mut cache,
            &mut first,
            false,
            |_| {
                Ok(QuarantineScanOutcome::TimedOut {
                    timeout: Duration::from_secs(8),
                })
            },
        );
        assert_eq!(first.timed_out, 1);
        assert!(first.finish().can_retry);

        let mut calls = 0;
        let mut cached = ScanReport::default();
        scan_bundles(
            std::slice::from_ref(&bundle),
            &mut cache,
            &mut cached,
            false,
            |_| {
                calls += 1;
                Ok(QuarantineScanOutcome::TimedOut {
                    timeout: Duration::ZERO,
                })
            },
        );
        assert_eq!(calls, 0);
        assert_eq!(cached.timed_out, 1);

        let mut retry = ScanReport::default();
        scan_bundles(
            std::slice::from_ref(&bundle),
            &mut cache,
            &mut retry,
            true,
            |bundle| {
                Ok(QuarantineScanOutcome::Scanned(descriptor(
                    bundle,
                    PluginCategory::Instrument,
                )))
            },
        );
        assert_eq!(retry.instruments.len(), 1);
        assert!(cache.quarantine.is_empty());
        assert!(!retry.finish().can_retry);
        Ok(())
    }

    #[test]
    fn rejects_a_descriptor_if_its_bundle_changed_or_disappeared() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let bundle = dir.path().canonicalize()?.join("Instrument.vst3");
        fs::create_dir(&bundle)?;
        let mut instrument = descriptor(&bundle, PluginCategory::Instrument);
        assert!(remains_verified(&instrument));
        instrument.mtime_unix_secs += 1;
        assert!(!remains_verified(&instrument));
        instrument.mtime_unix_secs -= 1;
        fs::remove_dir(&bundle)?;
        assert!(!remains_verified(&instrument));
        Ok(())
    }
}
