//! Per-window quota observations with a separate snapshot ordering watermark.

use chrono::DateTime;
use chrono::Utc;
use serde::Deserialize;
use serde::Serialize;

/// One rate-limit window reported for an account.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AccountRateLimitWindow {
    pub used_percent: f64,
    pub resets_at: Option<DateTime<Utc>>,
    /// Rolling window length in minutes when the backend reports it (5h primary is `300`).
    #[serde(default)]
    pub window_minutes: Option<i64>,
}

/// Independent times for accepted window evidence; a missing time stays unknown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AccountWindowObservationTimes {
    pub primary: Option<DateTime<Utc>>,
    pub secondary: Option<DateTime<Utc>>,
}

/// Observed paid overage credits (Extra Usage) for one account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountCreditsSnapshot {
    pub has_credits: bool,
    pub unlimited: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub balance: Option<String>,
}

impl AccountCreditsSnapshot {
    pub fn has_usable_credits(&self) -> bool {
        self.unlimited || self.has_credits
    }
}

/// Cached quota is advisory; real request failures remain authoritative for availability.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AccountRateLimits {
    pub primary: Option<AccountRateLimitWindow>,
    pub secondary: Option<AccountRateLimitWindow>,
    /// Latest accepted snapshot time, not proof that every retained window was refreshed.
    pub observed_at: Option<DateTime<Utc>>,
    /// None preserves the legacy shared timestamp. Some with a null member preserves an
    /// explicitly unknown window time instead of borrowing a newer snapshot's timestamp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_observed_at: Option<AccountWindowObservationTimes>,
    /// Paid overage credits reported alongside the account's Codex rate limits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credits: Option<AccountCreditsSnapshot>,
    /// Whether workspace or account spend controls currently block paid overage usage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spend_control_reached: Option<bool>,
}

impl AccountRateLimits {
    pub fn has_usable_credits(&self) -> bool {
        self.spend_control_reached != Some(true)
            && self
                .credits
                .as_ref()
                .is_some_and(AccountCreditsSnapshot::has_usable_credits)
    }

    /// Whether any observed rate-limit window is still at `100%` and has not yet reached its
    /// backend reset timestamp. Timed windows remain authoritative until `resets_at` passes;
    /// untimed observations fall back to the 30-minute freshness bound.
    pub fn has_unreset_exhausted_window(&self, now: &DateTime<Utc>) -> bool {
        [
            (self.primary.as_ref(), self.primary_observed_at()),
            (self.secondary.as_ref(), self.secondary_observed_at()),
        ]
        .into_iter()
        .any(|(window, observed_at)| {
            let Some(window) = window else {
                return false;
            };
            if !window.used_percent.is_finite() || window.used_percent < 100.0 {
                return false;
            }
            let Some(observed) = observed_at.filter(|observed| *observed <= *now) else {
                return false;
            };
            match window.resets_at {
                Some(reset) => reset > *now,
                None => *now - observed < chrono::Duration::minutes(30),
            }
        })
    }

    pub(crate) fn clear_usable_credits(&mut self) {
        if let Some(credits) = self.credits.as_mut() {
            credits.has_credits = false;
            credits.unlimited = false;
        }
    }

    pub(crate) fn discard_windows_before(&mut self, reset_at: DateTime<Utc>) {
        let now = Utc::now();
        if self
            .observed_at
            .is_none_or(|observed| observed <= reset_at || observed > now)
        {
            self.credits = None;
            self.spend_control_reached = None;
        }
        let primary = self.primary_observed_at();
        let secondary = self.secondary_observed_at();
        if primary.is_none_or(|observed| observed <= reset_at || observed > now) {
            self.primary = None;
        }
        if secondary.is_none_or(|observed| observed <= reset_at || observed > now) {
            self.secondary = None;
        }
        let times = AccountWindowObservationTimes {
            primary: self.primary.as_ref().and(primary),
            secondary: self.secondary.as_ref().and(secondary),
        };
        // A clock correction must not retain a future snapshot watermark that later merges
        // would use to reject real observations from the recovered window.
        self.observed_at = self.observed_at.filter(|observed| *observed <= now);
        let shared = self
            .primary
            .as_ref()
            .is_none_or(|_| times.primary == self.observed_at)
            && self
                .secondary
                .as_ref()
                .is_none_or(|_| times.secondary == self.observed_at);
        self.window_observed_at = (!shared).then_some(times);
    }

    pub fn primary_observed_at(&self) -> Option<DateTime<Utc>> {
        self.primary.as_ref()?;
        self.window_observed_at
            .map_or(self.observed_at, |times| times.primary)
    }

    pub fn secondary_observed_at(&self) -> Option<DateTime<Utc>> {
        self.secondary.as_ref()?;
        self.window_observed_at
            .map_or(self.observed_at, |times| times.secondary)
    }
}
