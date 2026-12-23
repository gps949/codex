use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;

/// Default usage percentage that triggers a preemptive account rotation at turn start.
const DEFAULT_PREEMPTIVE_SWITCH_PERCENT: f64 = 95.0;
/// Default usage percentage that triggers a preemptive account rotation between steps of a
/// running turn. Waiting closer to the limit avoids resending the conversation mid-turn.
const DEFAULT_MID_TURN_SWITCH_PERCENT: f64 = 98.0;

/// Default minimum distance to the next natural quota reset before a reset
/// credit is worth redeeming automatically.
const DEFAULT_RESET_CREDIT_MIN_WAIT_MINUTES: i64 = 60;

/// When the scheduler may redeem an earned rate-limit reset credit on the
/// user's behalf. Credits are a limited resource, so automation is opt-in.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AutoResetCredits {
    /// Never redeem automatically (default). Redemption stays an explicit
    /// user action (TUI /status, app UI, `account/rateLimitResetCredit/consume`).
    #[default]
    Never,
    /// Redeem one credit only when every configured account is exhausted and
    /// the earliest natural reset is still further away than
    /// `auto_reset_credit_min_wait_minutes`.
    WhenPoolExhausted,
}

/// How the scheduler picks the next eligible account when the active profile is unavailable
/// or the user selects automatic scheduling.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AccountPoolRotationStrategy {
    /// Follow `priority`, but first use accounts whose remaining weekly quota would otherwise
    /// expire unused (default).
    #[default]
    Smart,
    /// Prefer the lowest `priority` value among eligible profiles.
    FillFirst,
    /// Prefer the eligible profile whose observed rate-limit window resets soonest.
    /// Idle 5h windows (0% used) are preferred over already-started future windows so real
    /// traffic can start their countdown earlier for multi-account durability.
    EarliestReset,
    /// Prefer the eligible profile with the lowest observed constraining usage across active
    /// primary and secondary windows (most remaining headroom), breaking ties by reset timing
    /// and then priority.
    LeastUsed,
}

/// Default cadence for identity-preserving 5h-window warmup of standby accounts.
const DEFAULT_WINDOW_WARMUP_INTERVAL_MINUTES: u64 = 5;

/// Scheduling knobs for the native multi-account execution pool.
///
/// The pool itself is enabled by the account-profile manifest created with `codex account add`;
/// this section only tunes how the scheduler behaves once more than one profile exists.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct AccountPoolConfigToml {
    /// Rotate the active account before a hard usage-limit failure once its observed usage for
    /// any rate-limit window reaches this percentage. Defaults to 95 at turn start and 98 within
    /// a running turn; an explicit value applies to both. Values outside the exclusive (0, 100)
    /// range disable preemptive switching.
    pub preemptive_switch_percent: Option<f64>,
    /// Return to the most preferred (lowest priority value) account when its quota cooldown
    /// expires instead of staying on the currently active account. The return happens when a new
    /// turn starts, never in the middle of one. Defaults to true.
    pub return_to_preferred: Option<bool>,
    /// Automatic account selection strategy when failover or `/account` automatic mode runs.
    /// Defaults to `smart`.
    pub rotation_strategy: Option<AccountPoolRotationStrategy>,
    /// When the scheduler may automatically redeem an earned rate-limit reset credit.
    /// Defaults to `never`: some users prefer waiting out a nearby natural reset or saving
    /// credits for a broader account-wide reset.
    pub auto_reset_credits: Option<AutoResetCredits>,
    /// With `auto_reset_credits = "when_pool_exhausted"`, skip redemption when the earliest
    /// natural reset across the pool is within this many minutes (waiting is free). Defaults
    /// to 60.
    pub auto_reset_credit_min_wait_minutes: Option<i64>,
    /// Continue using an account's paid overage credits (`credits.has_credits` or
    /// `credits.unlimited`) once regular subscription quota windows across the pool are
    /// exhausted. Defaults to true.
    pub use_overage_credits: Option<bool>,
    /// Wait for quota recovery and safely continue an interrupted pooled turn.
    /// Defaults to true; unresolved tool results and visible partial output
    /// still require reconciliation before continuation.
    pub resume_after_reset: Option<bool>,
    /// Maximum natural-reset wait for a single interrupted turn. Defaults to
    /// 360 minutes and is capped at 1440; cancellation remains immediate.
    pub max_reset_wait_minutes: Option<u64>,
    /// Start idle primary (5h) rate-limit windows on standby accounts with a tiny generating
    /// request that never switches the active execution identity. This helps `smart` and
    /// `fill_first` pools keep backup clocks ticking so a later failover waits less than a full 5h.
    /// Defaults to true when a multi-account pool is installed.
    pub window_warmup: Option<bool>,
    /// Minutes between identity-preserving window-warmup passes. Defaults to 5. Values below 5
    /// are clamped to 5.
    pub window_warmup_interval_minutes: Option<u64>,
}

impl AccountPoolConfigToml {
    pub fn effective_reset_wait(&self) -> std::time::Duration {
        if !self.resume_after_reset.unwrap_or(true) {
            return std::time::Duration::ZERO;
        }
        std::time::Duration::from_secs(self.max_reset_wait_minutes.unwrap_or(360).min(1440) * 60)
    }

    /// Effective preemptive switch threshold; `None` means the feature is disabled.
    pub fn effective_preemptive_switch_percent(&self) -> Option<f64> {
        let percent = self
            .preemptive_switch_percent
            .unwrap_or(DEFAULT_PREEMPTIVE_SWITCH_PERCENT);
        (percent > 0.0 && percent < 100.0).then_some(percent)
    }

    /// Effective preemptive switch threshold between steps of a running turn.
    ///
    /// Uses 98% when `preemptive_switch_percent` is unset; respects explicit user overrides.
    pub fn effective_mid_turn_switch_percent(&self) -> Option<f64> {
        match self.preemptive_switch_percent {
            Some(percent) => (percent > 0.0 && percent < 100.0).then_some(percent),
            None => Some(DEFAULT_MID_TURN_SWITCH_PERCENT),
        }
    }

    pub fn effective_return_to_preferred(&self) -> bool {
        self.return_to_preferred.unwrap_or(true)
    }

    pub fn effective_rotation_strategy(&self) -> AccountPoolRotationStrategy {
        self.rotation_strategy.unwrap_or_default()
    }

    pub fn effective_auto_reset_credits(&self) -> AutoResetCredits {
        self.auto_reset_credits.unwrap_or_default()
    }

    pub fn effective_reset_credit_min_wait_minutes(&self) -> i64 {
        self.auto_reset_credit_min_wait_minutes
            .unwrap_or(DEFAULT_RESET_CREDIT_MIN_WAIT_MINUTES)
            .max(0)
    }

    pub fn effective_use_overage_credits(&self) -> bool {
        self.use_overage_credits.unwrap_or(true)
    }

    pub fn effective_window_warmup(&self) -> bool {
        self.window_warmup.unwrap_or(true)
    }

    pub fn effective_window_warmup_interval(&self) -> std::time::Duration {
        let minutes = self
            .window_warmup_interval_minutes
            .unwrap_or(DEFAULT_WINDOW_WARMUP_INTERVAL_MINUTES)
            .max(5);
        std::time::Duration::from_secs(minutes.saturating_mul(60))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn rotation_strategy_defaults_to_smart() {
        assert_eq!(
            AccountPoolConfigToml::default().effective_rotation_strategy(),
            AccountPoolRotationStrategy::Smart
        );
    }

    #[test]
    fn least_used_rotation_strategy_round_trips_toml() {
        let parsed: AccountPoolConfigToml =
            toml::from_str(r#"rotation_strategy = "least_used""#).expect("parse least_used");
        assert_eq!(
            parsed.effective_rotation_strategy(),
            AccountPoolRotationStrategy::LeastUsed
        );
        let encoded = toml::to_string(&parsed).expect("serialize least_used");
        assert!(encoded.contains(r#"rotation_strategy = "least_used""#));
    }

    #[test]
    fn preemptive_switch_defaults_to_95_percent() {
        let config = AccountPoolConfigToml::default();
        assert_eq!(config.effective_preemptive_switch_percent(), Some(95.0));
        assert_eq!(config.effective_mid_turn_switch_percent(), Some(98.0));
    }

    #[test]
    fn explicit_preemptive_switch_applies_to_mid_turn_as_well() {
        for percent in [85.0, 95.0, 99.0] {
            let config = AccountPoolConfigToml {
                preemptive_switch_percent: Some(percent),
                ..Default::default()
            };
            assert_eq!(config.effective_preemptive_switch_percent(), Some(percent));
            assert_eq!(config.effective_mid_turn_switch_percent(), Some(percent));
        }
    }

    #[test]
    fn out_of_range_percent_disables_preemptive_switch() {
        for percent in [0.0, -1.0, 100.0, 250.0] {
            let config = AccountPoolConfigToml {
                preemptive_switch_percent: Some(percent),
                ..Default::default()
            };
            assert_eq!(config.effective_preemptive_switch_percent(), None);
            assert_eq!(config.effective_mid_turn_switch_percent(), None);
        }
    }

    #[test]
    fn window_warmup_defaults_on_with_5_minute_interval() {
        let config = AccountPoolConfigToml::default();
        assert!(config.effective_window_warmup());
        assert_eq!(
            config.effective_window_warmup_interval(),
            std::time::Duration::from_secs(5 * 60)
        );
    }

    #[test]
    fn window_warmup_interval_clamps_below_five_minutes() {
        let config = AccountPoolConfigToml {
            window_warmup_interval_minutes: Some(1),
            ..Default::default()
        };
        assert_eq!(
            config.effective_window_warmup_interval(),
            std::time::Duration::from_secs(5 * 60)
        );
    }

    #[test]
    fn use_overage_credits_defaults_on_and_round_trips_toml() {
        assert!(AccountPoolConfigToml::default().effective_use_overage_credits());
        let parsed: AccountPoolConfigToml =
            toml::from_str("use_overage_credits = false").expect("parse use_overage_credits");
        assert!(!parsed.effective_use_overage_credits());
        let encoded = toml::to_string(&parsed).expect("serialize use_overage_credits");
        assert!(encoded.contains("use_overage_credits = false"));
    }
}
