//! Process-local circuit breaker for TemplatePool members (spec 0037 §6).
//! Tracks consecutive startup failures (`Creating | WaitingOnline -> CleanupRequired`)
//! keyed by `(template_profile_key, template_revision)`. After
//! [`POOL_UNHEALTHY_THRESHOLD`] consecutive failures, the member enters an
//! exponential cooldown (`15m -> 30m -> 60m`) during which `redistribute`
//! excludes it from the eligible draw set and `backpressure` pauses Creates
//! when it is drawn. After cooldown expiry, a single half-open probe is
//! admitted; any `Idle`/`Busy` transition clears the streak immediately.

use std::collections::HashMap;
use std::sync::Mutex;

/// Consecutive startup failures before a template revision enters cooldown.
pub const POOL_UNHEALTHY_THRESHOLD: u32 = 2;
/// Initial cooldown after hitting [`POOL_UNHEALTHY_THRESHOLD`]; doubled on
/// each subsequent failed recovery probe up to [`POOL_HEALTH_CAP_COOLDOWN_MS`].
pub const POOL_HEALTH_BASE_COOLDOWN_MS: i64 = 15 * 60 * 1000;
/// Maximum cooldown between recovery probes.
pub const POOL_HEALTH_CAP_COOLDOWN_MS: i64 = 60 * 60 * 1000;

#[derive(Debug, Clone, Copy)]
struct MemberHealth {
    consecutive_failures: u32,
    unhealthy_until: i64,
}

#[derive(Debug, Default)]
pub(crate) struct PoolMemberHealth {
    entries: Mutex<HashMap<(String, i64), MemberHealth>>,
}

impl PoolMemberHealth {
    /// Records one failed startup (`Creating | WaitingOnline -> CleanupRequired`).
    pub(crate) fn record_failure(&self, profile: &str, revision: i64, now: i64) {
        if profile.is_empty() {
            return;
        }
        let Ok(mut map) = self.entries.lock() else {
            return;
        };
        let entry = map
            .entry((profile.to_owned(), revision))
            .or_insert(MemberHealth {
                consecutive_failures: 0,
                unhealthy_until: 0,
            });
        entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
        if entry.consecutive_failures >= POOL_UNHEALTHY_THRESHOLD {
            let shift = entry.consecutive_failures - POOL_UNHEALTHY_THRESHOLD;
            let cooldown = POOL_HEALTH_BASE_COOLDOWN_MS
                .checked_shl(shift)
                .filter(|delay| *delay > 0)
                .map_or(POOL_HEALTH_CAP_COOLDOWN_MS, |delay| {
                    delay.min(POOL_HEALTH_CAP_COOLDOWN_MS)
                });
            entry.unhealthy_until = now.saturating_add(cooldown);
            tracing::warn!(
                template_profile = %profile,
                template_revision = revision,
                consecutive_failures = entry.consecutive_failures,
                cooldown_ms = cooldown,
                "pool template marked unhealthy after consecutive startup failures"
            );
        }
    }

    /// Clears failure streak and cooldown when a runner comes online (`Idle`/`Busy`).
    pub(crate) fn record_healthy(&self, profile: &str, revision: i64) {
        if profile.is_empty() {
            return;
        }
        let Ok(mut map) = self.entries.lock() else {
            return;
        };
        if let Some(prev) = map.remove(&(profile.to_owned(), revision)) {
            if prev.consecutive_failures >= POOL_UNHEALTHY_THRESHOLD {
                tracing::info!(
                    template_profile = %profile,
                    template_revision = revision,
                    "pool template health restored"
                );
            }
        }
    }

    /// Whether `(profile, revision)` is currently in unhealthy cooldown at `now`.
    pub(crate) fn is_unhealthy(&self, profile: &str, revision: i64, now: i64) -> bool {
        let Ok(map) = self.entries.lock() else {
            return false;
        };
        map.get(&(profile.to_owned(), revision)).is_some_and(|e| {
            e.consecutive_failures >= POOL_UNHEALTHY_THRESHOLD && now < e.unhealthy_until
        })
    }

    /// Gates half-open probes: once cooldown expires and one generation is
    /// admitted, holds off further draws for a probe window so demand bursts
    /// do not flood an unverified member before the probe settles.
    pub(crate) fn note_admitted(&self, profile: &str, revision: i64, now: i64) {
        if profile.is_empty() {
            return;
        }
        let Ok(mut map) = self.entries.lock() else {
            return;
        };
        if let Some(entry) = map.get_mut(&(profile.to_owned(), revision)) {
            if entry.consecutive_failures >= POOL_UNHEALTHY_THRESHOLD {
                entry.unhealthy_until = now.saturating_add(POOL_HEALTH_BASE_COOLDOWN_MS);
                tracing::info!(
                    template_profile = %profile,
                    template_revision = revision,
                    "admitted half-open health probe for pool template"
                );
            }
        }
    }
}
