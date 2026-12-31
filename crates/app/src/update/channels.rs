//! Application-level release discovery. No workbook, room or protocol generation is involved.
use super::{AvailableUpdate, SignedManifest, UpdateSource, VERSION, github, is_newer, lan};
use std::time::{Duration, Instant};

// The existing v1 signature covers notes but not the transport file name.
// Keep the signed bytes intact, including for old clients and the PE trailer.
pub(super) const CHANNEL_TARGET: &str = "windows-x86_64-v3";
const MARKER: &str = "[CELLAN:";
const PUBLIC_INTERVAL: Duration = Duration::from_secs(30 * 60);
const MANUAL_INTERVAL: Duration = Duration::from_secs(15);

fn matches_build() -> bool {
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        // The official binary is already compiled for x86-64-v3. Check the
        // baseline again for clients built locally with less demanding flags.
        crate::win_chrome::windows_os_version().0 >= 10
            && std::is_x86_feature_detected!("avx2")
            && std::is_x86_feature_detected!("bmi1")
            && std::is_x86_feature_detected!("bmi2")
            && std::is_x86_feature_detected!("fma")
            && std::is_x86_feature_detected!("f16c")
            && std::is_x86_feature_detected!("lzcnt")
            && std::is_x86_feature_detected!("movbe")
    }
    #[cfg(not(all(windows, target_arch = "x86_64")))]
    false
}

fn target_notes(notes: &str) -> Option<&str> {
    let rest = notes
        .strip_prefix(MARKER)?
        .strip_prefix(CHANNEL_TARGET)?
        .strip_prefix(']')?;
    if rest.contains(MARKER) {
        return None;
    }
    if rest.is_empty() {
        Some(rest)
    } else {
        rest.strip_prefix(' ')
    }
}

pub(crate) fn display_notes(notes: &str) -> &str {
    target_notes(notes).unwrap_or(notes)
}

pub(super) fn compatible_manifest(m: &SignedManifest) -> bool {
    // Untagged v1 releases are supported on the original, configured paths
    // only. Unknown, malformed and repeated target declarations fail closed.
    if !m.notes.contains(MARKER) {
        return cfg!(all(windows, target_arch = "x86_64"));
    }
    m.exe == "CELLAN.exe" && target_notes(&m.notes).is_some() && matches_build()
}

pub(super) fn is_channel_manifest(m: &SignedManifest) -> bool {
    target_notes(&m.notes).is_some() && super::verify_manifest_sig(m)
}

pub(crate) fn temporary(source: &UpdateSource) -> bool {
    matches!(source, UpdateSource::Lan { .. } | UpdateSource::GitHub)
}

pub(crate) fn valid_for_source(offer: &AvailableUpdate) -> bool {
    if temporary(&offer.source) {
        is_channel_manifest(&offer.manifest)
    } else {
        super::verify_manifest_sig(&offer.manifest)
    }
}

fn priority(src: &UpdateSource) -> u8 {
    match src {
        UpdateSource::Http { .. } | UpdateSource::SharedDir { .. } => 4,
        UpdateSource::Lan { .. } => 3,
        UpdateSource::GitHub => 2,
        UpdateSource::CollabPeer { .. } => 1,
        UpdateSource::PendingSource | UpdateSource::LegacyNoticeOnly { .. } => 0,
    }
}

pub(crate) fn preferable(offer: &AvailableUpdate, old: &AvailableUpdate) -> bool {
    if offer.can_auto_install() != old.can_auto_install() {
        return offer.can_auto_install();
    }
    let v = &offer.manifest.version;
    is_newer(v, &old.manifest.version)
        || (v == &old.manifest.version && priority(&offer.source) > priority(&old.source))
}

fn select(
    sources: impl IntoIterator<Item = AvailableUpdate>,
    floor: Option<&str>,
    avoid: Option<&UpdateSource>,
) -> Option<AvailableUpdate> {
    let mut best = None;
    for offer in sources {
        let v = offer.manifest.version.as_str();
        if !is_newer(v, VERSION)
            || floor.is_some_and(|f| v != f && !is_newer(v, f))
            || (avoid == Some(&offer.source) && (floor == Some(v) || temporary(&offer.source)))
            || (offer.can_auto_install() && !valid_for_source(&offer))
        {
            continue;
        }
        if best.as_ref().is_none_or(|old| preferable(&offer, old)) {
            best = Some(offer);
        }
    }
    best
}

#[derive(Default)]
pub(crate) struct Channels {
    relay: Option<lan::Relay>,
    last_public: Option<Instant>,
    // A transient announcement must never clear a requirement received from a
    // configured server, shared folder or an existing collaboration session.
    pub(crate) durable: Option<SignedManifest>,
    // Room offers are delivered on join, not on a manual source check.
    // Never write the peer or workbook identifier to disk.
    pub(crate) room: Option<(AvailableUpdate, u64)>,
    pub(crate) download_failed: bool,
    pub(crate) last_failed: Option<(UpdateSource, Instant)>,
    last_manual: Option<Instant>,
    muted_until: Option<Instant>,
}

impl Channels {
    pub(crate) fn start(&mut self, ctx: &eframe::egui::Context) {
        if self.relay.is_none() && matches_build() {
            self.relay = lan::start(ctx.clone());
        }
    }

    pub(crate) fn public_due(&mut self, manual: bool, now: Instant) -> bool {
        let interval = if manual {
            MANUAL_INTERVAL
        } else {
            PUBLIC_INTERVAL
        };
        let last = if manual {
            self.last_manual
        } else {
            self.last_public
        };
        if last.is_some_and(|last| now.saturating_duration_since(last) < interval) {
            return false;
        }
        if manual {
            self.last_manual = Some(now);
        }
        self.last_public = Some(now);
        true
    }

    pub(crate) fn mute_until_retry(&mut self, now: Instant) {
        self.muted_until = Some(now + Duration::from_secs(300));
    }

    pub(crate) fn nearby(&self) -> Option<AvailableUpdate> {
        if !self.relay.as_ref()?.take_changed() {
            return None;
        }
        let now = Instant::now();
        if self.muted_until.is_some_and(|until| now < until) {
            return None;
        }
        lan::latest_except(self.failed_source(now))
    }

    pub(crate) fn failed_source(&self, now: Instant) -> Option<&UpdateSource> {
        self.last_failed
            .as_ref()
            .filter(|(_, at)| now.saturating_duration_since(*at) < Duration::from_secs(300))
            .map(|(src, _)| src)
    }
}

/// Called off the UI thread. Internet failure never becomes a CheckDone error.
/// Skip network use in isolated tests, screenshots, and automated probes.
pub(crate) fn probe(
    floor: Option<&str>,
    avoid: Option<&UpdateSource>,
    public_due: bool,
) -> Result<Option<AvailableUpdate>, String> {
    let cached = super::required_manifest();
    let floor = match (floor, cached.as_ref().map(|m| m.version.as_str())) {
        (Some(a), Some(b)) if is_newer(b, a) => Some(b),
        (a, b) => a.or(b),
    };
    let public = (public_due
        && !cfg!(test)
        && !crate::headless_probes::is_headless_probe_env()
        && matches_build())
    .then(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        crate::bg_gate::spawn_named("cellan-update-github", move || {
            let _ = tx.send(github::probe());
        });
        rx
    });
    let local = super::probe_configured_sources(floor, avoid);
    // Do not let a less durable offer hide a corporate requirement in the
    // same check. A newer live LAN package can still satisfy this floor.
    if matches!(&local, Ok(Some(a)) if a.can_auto_install()) {
        return local;
    }
    let nearby = lan::latest_except(avoid);
    // Never make a working local update wait for a blocked Internet endpoint.
    let ready = nearby.as_ref().is_some_and(|a| {
        Some(&a.source) != avoid
            && floor.is_none_or(|f| a.manifest.version == f || is_newer(&a.manifest.version, f))
    });
    let remote = public
        .and_then(|rx| {
            if ready {
                rx.try_recv().ok()
            } else {
                rx.recv_timeout(Duration::from_secs(13)).ok()
            }
        })
        .flatten();
    let configured = local.as_ref().ok().and_then(|a| a.clone());
    let best = select(
        [configured, nearby, remote].into_iter().flatten(),
        floor,
        avoid,
    );
    if best.is_none()
        && let Err(e) = local
        && (!super::candidate_http_urls().is_empty() || super::dir().is_some())
    {
        return Err(e);
    }
    Ok(best)
}

#[cfg(test)]
mod tests;
