use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use chrono::DateTime;
use chrono::Utc;
use codex_config::AccountPoolRotationStrategy;
use serde::Deserialize;
use serde::Serialize;
use thiserror::Error;
use tokio::sync::watch;

use crate::auth::AuthManager;

static NEXT_PROFILE_ID: AtomicU64 = AtomicU64::new(1);

/// Stable identifier for one independently authenticated Codex account profile.
///
/// A profile id is deliberately independent from the ChatGPT account id. It is allocated
/// before OAuth begins so file and keyring-backed credentials can use their final storage
/// location for the entire login lifecycle.
#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AccountProfileId(String);

impl AccountProfileId {
    pub fn new(value: impl Into<String>) -> Result<Self, AccountPoolError> {
        let value = value.into();
        if value.is_empty()
            || !value
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
        {
            return Err(AccountPoolError::InvalidProfileId(value));
        }
        Ok(Self(value))
    }

    /// Allocates a profile id before OAuth starts. The id is intentionally opaque and is not
    /// derived from account metadata that is unavailable until login completes.
    pub fn generate() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        let sequence = NEXT_PROFILE_ID.fetch_add(1, Ordering::Relaxed);
        Self(format!("acct-{nanos:x}-{sequence:x}"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for AccountProfileId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Persistent identity and storage information for an account in the pool.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AccountProfile {
    pub id: AccountProfileId,
    pub label: Option<String>,
    pub credential_home: PathBuf,
    /// Lower values are preferred by fill-first selection.
    pub priority: u32,
    /// A disabled profile keeps its credentials but is never scheduled.
    #[serde(default)]
    pub disabled: bool,
}

impl AccountProfile {
    pub fn new(
        id: AccountProfileId,
        credential_home: PathBuf,
        priority: u32,
        label: Option<String>,
    ) -> Self {
        Self {
            id,
            label,
            credential_home,
            priority,
            disabled: false,
        }
    }
}

#[path = "account_quota_observations.rs"]
mod observations;
pub use observations::AccountCreditsSnapshot;
pub use observations::AccountRateLimitWindow;
pub use observations::AccountRateLimits;
pub use observations::AccountWindowObservationTimes;
#[path = "account_quota_recovery.rs"]
mod recovery;
pub use recovery::AccountQuotaRecovery;
use recovery::BackendResetEvidence;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum AccountAvailability {
    Available,
    Exhausted { resets_at: Option<DateTime<Utc>> },
    AuthenticationUnavailable { reason: String },
    Disabled,
}

impl AccountAvailability {
    fn is_eligible(&self, now: &DateTime<Utc>) -> bool {
        match self {
            Self::Available => true,
            Self::Exhausted {
                resets_at: Some(resets_at),
            } => resets_at <= now,
            Self::Exhausted { resets_at: None }
            | Self::AuthenticationUnavailable { .. }
            | Self::Disabled => false,
        }
    }

    fn refresh_for_time(&mut self, now: &DateTime<Utc>) -> bool {
        if matches!(
            self,
            Self::Exhausted {
                resets_at: Some(resets_at)
            } if &*resets_at <= now
        ) {
            *self = Self::Available;
            return true;
        }
        false
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AccountPoolSnapshot {
    pub profile: AccountProfile,
    pub availability: AccountAvailability,
    /// Backend-confirmed natural reset, distinct from a local scheduling or probe deadline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_resets_at: Option<DateTime<Utc>>,
    pub rate_limits: AccountRateLimits,
    pub is_active: bool,
    /// Latest identity-preserving 5h-window warmup observation for this profile, if any.
    pub window_warmup: Option<WindowWarmupObservation>,
    /// A near-limit account stays usable as a fallback until this deadline. This is distinct
    /// from an authoritative backend exhaustion and never discards its remaining quota.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preemptive_rotation_until: Option<DateTime<Utc>>,
    /// Logical epoch of the latest confirmed quota reset, used for cross-process ordering.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_reset_at: Option<DateTime<Utc>>,
    /// Real request cutoff for quota and warmup observations; old records use quota_reset_at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_reset_observed_at: Option<DateTime<Utc>>,
    /// Latest authoritative refusal, including a repeated refusal with an unchanged cooldown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_failure_at: Option<DateTime<Utc>>,
}

/// Outcome of an identity-preserving standby 5h-window warmup attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowWarmupOutcome {
    Succeeded,
    Failed,
    SkippedNoAuth,
}

/// Additional attempt phase; the legacy outcome stays readable by older binaries.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowWarmupPhase {
    InProgress,
    Unconfirmed,
}

/// Warmup attempt persisted in `account-runtime-state.json`. Scheduling shares attempt
/// ordering, generating-request protection, and bounded retries across processes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WindowWarmupObservation {
    pub outcome: WindowWarmupOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<WindowWarmupPhase>,
    pub attempted_at: DateTime<Utc>,
    /// Earliest retry time after a failed or not-yet-confirmed request.
    pub retry_after: Option<DateTime<Utc>>,
    /// Consecutive request failures, used for bounded exponential backoff.
    #[serde(default)]
    pub consecutive_failures: u32,
    /// Request-contract generation; older attempts do not delay the current request shape.
    #[serde(default)]
    pub request_generation: u32,
}

/// Written onto new warmup observations so a request-contract change can bypass old backoff.
///
/// 6: Catalog-backed usable models only; same-pass retry if the API rejects a slug.
pub const CURRENT_WARMUP_REQUEST_GENERATION: u32 = 6;

impl WindowWarmupObservation {
    pub fn current(
        outcome: WindowWarmupOutcome,
        attempted_at: DateTime<Utc>,
        retry_after: Option<DateTime<Utc>>,
        consecutive_failures: u32,
    ) -> Self {
        Self {
            outcome,
            phase: None,
            attempted_at,
            retry_after,
            consecutive_failures,
            request_generation: CURRENT_WARMUP_REQUEST_GENERATION,
        }
    }
}

/// Immutable execution binding handed to account-scoped clients.
///
/// The generation changes whenever the pool switches the active execution identity. A failure
/// reported by an older lease is stale and must never rotate the newly active account again.
#[derive(Clone)]
pub struct AccountLease {
    profile: AccountProfile,
    auth_manager: Arc<AuthManager>,
    generation: u64,
    auth_revision: u64,
    quota_reset_at: Option<DateTime<Utc>>,
}

/// Result of applying an availability observation from one captured execution lease.
///
/// Callers must distinguish a mutation that selected a replacement from a late observation that
/// only updated an inactive profile. Returning the active lease alone would make both cases look
/// like a fresh account switch.
#[derive(Clone)]
pub enum AccountAvailabilityMutation {
    /// The failed lease was active and this mutation selected a replacement.
    Rebound(AccountLease),
    /// The failed lease was active and no replacement is currently schedulable.
    PoolExhausted,
    /// The observation updated its exact inactive profile without changing the active identity.
    InactiveProfileUpdated { active: Option<AccountLease> },
    /// This generation already recorded the same unavailable state; only its refusal barrier advanced.
    AlreadyUnavailable { active: Option<AccountLease> },
    /// The profile has since been activated under a newer generation, so the observation is stale.
    StaleIgnored { active: Option<AccountLease> },
}

impl AccountLease {
    pub fn profile(&self) -> &AccountProfile {
        &self.profile
    }

    pub fn auth_manager(&self) -> Arc<AuthManager> {
        Arc::clone(&self.auth_manager)
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Confirmed quota epoch captured before this request starts.
    pub fn quota_reset_at(&self) -> Option<DateTime<Utc>> {
        self.quota_reset_at
    }

    /// Human-friendly display name (`label` -> cached account email -> `profile.id`).
    pub fn display_name(&self) -> String {
        let email = self
            .auth_manager
            .auth_cached()
            .and_then(|auth| auth.get_account_email());
        crate::account_display::clean_account_display_name(
            self.profile.label.as_deref(),
            email.as_deref(),
            self.profile.id.as_str(),
        )
    }

    /// Markdown-formatted account reference (`\`Label\` (\`id\`)` or `\`id\``) for notices.
    pub fn notice_label(&self) -> String {
        let email = self
            .auth_manager
            .auth_cached()
            .and_then(|auth| auth.get_account_email());
        crate::account_display::format_account_notice_label(
            self.profile.label.as_deref(),
            email.as_deref(),
            self.profile.id.as_str(),
        )
    }
}

struct ManagedAccount {
    profile: AccountProfile,
    auth_manager: Arc<AuthManager>,
    availability: AccountAvailability,
    backend_resets_at: Option<DateTime<Utc>>,
    rate_limits: AccountRateLimits,
    last_active_generation: Option<u64>,
    window_warmup: Option<WindowWarmupObservation>,
    preemptive_rotation_until: Option<DateTime<Utc>>,
    quota_reset_at: Option<DateTime<Utc>>,
    quota_reset_observed_at: Option<DateTime<Utc>>,
    quota_failure_at: Option<DateTime<Utc>>,
    /// Restamped after shared state is imported, then acknowledged only after a successful write.
    quota_failure_pending: bool,
}

struct AccountPoolState {
    accounts: HashMap<AccountProfileId, ManagedAccount>,
    active_profile: Option<AccountProfileId>,
    /// Last shared state imported by this pool or acknowledged after a successful write.
    runtime_state: Option<crate::AccountRuntimeState>,
    generation: u64,
    /// When true, the pool returns to the most preferred profile at the moment
    /// a quota cooldown expires instead of staying on the current account.
    return_to_preferred: bool,
    /// Latched when any cooldown expires (including via `snapshots()`), so a later `lease()` can
    /// still honor `return_to_preferred` even if this call did not itself flip availability.
    pending_return_to_preferred: bool,
    /// True when the active profile was explicitly chosen by the user (`activate` / `use`).
    /// Automatic failover, preemptive rotation, or `activate_automatic` returns to false.
    manual_selection: bool,
    rotation_strategy: AccountPoolRotationStrategy,
    /// When true, accounts whose regular windows are full may continue via paid overage credits
    /// once no regular free headroom remains in the pool.
    use_overage_credits: bool,
}

impl Default for AccountPoolState {
    fn default() -> Self {
        Self {
            accounts: HashMap::new(),
            active_profile: None,
            runtime_state: None,
            generation: 1,
            return_to_preferred: true,
            pending_return_to_preferred: false,
            manual_selection: false,
            // The configured strategy is applied after persisted state is restored. Until then only
            // the user's priority order may choose an account.
            rotation_strategy: AccountPoolRotationStrategy::FillFirst,
            use_overage_credits: true,
        }
    }
}

/// Process-wide execution account pool.
///
/// Threads, conversation state and app-server state remain outside this type and therefore stay
/// shared while only the execution identity changes.
pub struct AccountPool {
    state: Mutex<AccountPoolState>,
    change_tx: watch::Sender<u64>,
}

#[path = "account_pool_sync.rs"]
mod shared_state;

#[path = "account_pool_confirmed_recovery.rs"]
mod confirmed_recovery;
pub(crate) use confirmed_recovery::QuotaProbeGuard;
pub(crate) use confirmed_recovery::QuotaResetOrigin;

#[path = "account_pool_quota.rs"]
mod quota;
use quota::has_fresh_exhausted_window;
pub use quota::merge_rate_limits_monotonic;

#[path = "account_pool_warmup.rs"]
mod window_warmup;
use window_warmup::confirm_started_window_warmup;
use window_warmup::ordered_warmup_candidates;
use window_warmup::standby_needs_window_warmup;

impl Default for AccountPool {
    fn default() -> Self {
        Self::new()
    }
}

impl AccountPool {
    pub fn new() -> Self {
        let (change_tx, _change_rx) = watch::channel(0);
        Self {
            state: Mutex::new(AccountPoolState::default()),
            change_tx,
        }
    }

    /// Subscribes to any account-pool mutation relevant to model execution or UI state.
    ///
    /// Execution identity changes use [`AccountLease::generation`] as their stronger stale-work
    /// guard. This revision stream is intentionally broader and also covers rate-limit/status
    /// updates that app-server, TUI and model-catalog consumers may want to refresh.
    pub fn change_receiver(&self) -> watch::Receiver<u64> {
        self.change_tx.subscribe()
    }

    pub fn register(
        &self,
        profile: AccountProfile,
        auth_manager: Arc<AuthManager>,
    ) -> Result<(), AccountPoolError> {
        let mut state = self.lock_state();
        if state.accounts.contains_key(&profile.id) {
            return Err(AccountPoolError::DuplicateProfile(profile.id));
        }

        let availability = if profile.disabled {
            AccountAvailability::Disabled
        } else {
            AccountAvailability::Available
        };
        state.accounts.insert(
            profile.id.clone(),
            ManagedAccount {
                profile,
                auth_manager,
                availability,
                backend_resets_at: None,
                rate_limits: AccountRateLimits::default(),
                last_active_generation: None,
                window_warmup: None,
                preemptive_rotation_until: None,
                quota_reset_at: None,
                quota_reset_observed_at: None,
                quota_failure_at: None,
                quota_failure_pending: false,
            },
        );
        drop(state);
        self.notify_change();
        Ok(())
    }

    /// Configures whether an expired quota cooldown moves scheduling back to the most preferred
    /// eligible profile instead of staying sticky on the current account.
    pub fn set_return_to_preferred(&self, return_to_preferred: bool) {
        let mut state = self.lock_state();
        state.return_to_preferred = return_to_preferred;
    }

    pub fn set_rotation_strategy(&self, rotation_strategy: AccountPoolRotationStrategy) {
        let mut state = self.lock_state();
        state.rotation_strategy = rotation_strategy;
    }

    pub fn set_use_overage_credits(&self, use_overage_credits: bool) {
        let mut state = self.lock_state();
        state.use_overage_credits = use_overage_credits;
    }

    pub fn use_overage_credits(&self) -> bool {
        self.lock_state().use_overage_credits
    }

    /// Returns a lease for the currently active eligible account. If there is no eligible active
    /// account, automatic selection chooses the next profile using the configured rotation strategy.
    ///
    /// A healthy account is kept for the rest of the turn. Only paid overage credits are left
    /// immediately once free headroom returns.
    pub fn lease(&self) -> Result<AccountLease, AccountPoolError> {
        self.lease_at(LeasePoint::WithinTurn)
    }

    /// Like [`Self::lease`], but may also move to a better account. Changing accounts resends the
    /// conversation, so optional moves happen only here: a return to the preferred account, or
    /// using weekly quota that is about to expire.
    pub fn lease_for_new_turn(&self) -> Result<AccountLease, AccountPoolError> {
        self.lease_at(LeasePoint::TurnStart)
    }

    /// Returns the currently active profile ID without triggering rotation or side effects.
    pub fn active_profile_id(&self) -> Option<AccountProfileId> {
        self.lock_state().active_profile.clone()
    }

    pub(crate) fn has_pending_quota_failure(&self) -> bool {
        self.lock_state()
            .accounts
            .values()
            .any(|account| account.quota_failure_pending)
    }

    /// Restores persisted per-profile cooldowns, quota observations, and warmup state on startup
    /// without fabricating a new local quota refusal (`quota_failure_pending`).
    pub(crate) fn restore_persisted_runtime_state(
        &self,
        runtime_state: &crate::AccountRuntimeState,
    ) {
        let mut state = self.lock_state();
        let now = Utc::now();
        for profile_state in &runtime_state.profiles {
            let Some(account) = state.accounts.get_mut(&profile_state.profile_id) else {
                continue;
            };
            account.quota_reset_at = profile_state.quota_reset_at;
            account.quota_reset_observed_at = profile_state.quota_reset_observed_at;
            account.quota_failure_at = profile_state.quota_failure_at;
            account.quota_failure_pending = false;
            let mut rate_limits = profile_state.rate_limits.clone();
            if let Some(reset_at) = account.quota_reset_observed_at.or(account.quota_reset_at) {
                rate_limits.discard_windows_before(reset_at);
            }
            account.rate_limits = rate_limits;
            let mut window_warmup = profile_state.window_warmup.clone();
            if let Some(observation) = window_warmup.as_mut() {
                observation.infer_legacy_phase();
            }
            if window_warmup.as_ref().is_some_and(|observation| {
                account
                    .quota_reset_observed_at
                    .or(account.quota_reset_at)
                    .is_some_and(|reset| reset >= observation.attempted_at)
            }) {
                window_warmup = None;
            }
            account.window_warmup = window_warmup;
            confirm_started_window_warmup(account);
            if !account.profile.disabled {
                if let Some(reset_at) = profile_state.exhausted_until.filter(|reset| *reset > now) {
                    account.availability = AccountAvailability::Exhausted {
                        resets_at: Some(reset_at),
                    };
                    account.backend_resets_at =
                        profile_state.backend_resets_at.filter(|reset| *reset > now);
                    account.preemptive_rotation_until = None;
                } else {
                    account.backend_resets_at = None;
                    account.preemptive_rotation_until = profile_state
                        .preemptive_rotation_until
                        .filter(|reset| *reset > now);
                }
            }
        }
    }

    /// Moves a new turn to the account that owns its history. Returns whether the account changed.
    ///
    /// Manual selections and accounts without subscription quota are left alone.
    pub fn select_history_owner(&self, owner: &AccountProfileId) -> bool {
        let mut state = self.lock_state();
        let refreshed = refresh_expired_exhaustion(&mut state);
        let now = Utc::now();
        let usable = !state.manual_selection
            && state.accounts.get(owner).is_some_and(|account| {
                account.availability.is_eligible(&now)
                    && !account_blocked_from_overage_credits(
                        account,
                        state.use_overage_credits,
                        &now,
                    )
                    && account_selection_tier(account, state.use_overage_credits, &now)
                        <= AccountSelectionTier::PreemptivelyParked
            });
        let changed = usable && set_active_profile(&mut state, owner);
        if changed {
            // Conversations without this constraint resume priority order.
            state.pending_return_to_preferred = true;
        }
        drop(state);
        if refreshed || changed {
            self.notify_change();
        }
        changed
    }

    fn lease_at(&self, point: LeasePoint) -> Result<AccountLease, AccountPoolError> {
        let mut state = self.lock_state();
        let refreshed = refresh_expired_exhaustion(&mut state);
        let now = Utc::now();

        let active = state.active_profile.clone().and_then(|active_id| {
            state
                .accounts
                .get(&active_id)
                .filter(|account| {
                    account.availability.is_eligible(&now)
                        && !account_blocked_from_overage_credits(
                            account,
                            state.use_overage_credits,
                            &now,
                        )
                })
                .map(|account| {
                    (
                        active_id,
                        account.profile.priority,
                        account_selection_tier(account, state.use_overage_credits, &now),
                    )
                })
        });
        if let Some((active_id, active_priority, active_tier)) = active {
            // Return to a more preferred profile when a cooldown has expired, unless the user
            // explicitly pinned a healthy profile for subsequent turns. Also leave an overage-credit
            // account immediately whenever any free subscription headroom becomes available.
            let active_using_overage = active_tier == AccountSelectionTier::OverageCredits;
            let smart = state.rotation_strategy == AccountPoolRotationStrategy::Smart;
            let active_expiring = smart
                .then(|| {
                    state
                        .accounts
                        .get(&active_id)
                        .and_then(|account| expiring_weekly_reset(account, &now))
                })
                .flatten();
            let at_turn_start = point == LeasePoint::TurnStart;
            // Smart rotation treats a lower-priority account as temporary however it was chosen.
            // Keep an active FreeHeadroom account that is spending expiring weekly quota instead
            // of returning to a non-expiring preferred account, while still allowing a move to an
            // even more urgent expiring account or leaving a parked/overage account for free quota.
            let active_holds_expiring =
                active_tier == AccountSelectionTier::FreeHeadroom && active_expiring.is_some();
            let preferred_return_due = at_turn_start
                && !active_holds_expiring
                && state.return_to_preferred
                && (smart || state.pending_return_to_preferred);
            let active_degraded = at_turn_start && active_tier > AccountSelectionTier::FreeHeadroom;
            let consider_preferred = !state.manual_selection
                && (active_using_overage
                    || preferred_return_due
                    || active_degraded
                    || (at_turn_start && smart));
            let preferred = consider_preferred
                .then(|| select_eligible_account(&state, &now))
                .flatten()
                .filter(|preferred_id| {
                    preferred_id != &active_id
                        && state.accounts.get(preferred_id).is_some_and(|account| {
                            let candidate_tier =
                                account_selection_tier(account, state.use_overage_credits, &now);
                            let candidate_expiring = smart
                                .then(|| expiring_weekly_reset(account, &now))
                                .flatten();
                            let better_free_tier = at_turn_start
                                && active_tier > AccountSelectionTier::FreeHeadroom
                                && candidate_tier == AccountSelectionTier::FreeHeadroom;
                            let more_urgent_expiring = at_turn_start
                                && candidate_tier == AccountSelectionTier::FreeHeadroom
                                && match (active_expiring, candidate_expiring) {
                                    (None, Some(_)) => true,
                                    (Some(active_reset), Some(candidate_reset)) => {
                                        candidate_reset < active_reset
                                            || (candidate_reset == active_reset
                                                && account.profile.priority < active_priority)
                                    }
                                    (_, None) => false,
                                };
                            (active_using_overage
                                && candidate_tier < AccountSelectionTier::OverageCredits)
                                || (preferred_return_due
                                    && candidate_tier <= active_tier
                                    && account.profile.priority < active_priority)
                                || better_free_tier
                                || more_urgent_expiring
                        })
                });
            let selected_id = preferred.unwrap_or(active_id);
            if at_turn_start && !active_holds_expiring {
                // Preferred return was evaluated against the current eligible set.
                state.pending_return_to_preferred = false;
            }
            let switched = set_active_profile(&mut state, &selected_id);
            let account = state
                .accounts
                .get(&selected_id)
                .ok_or_else(|| AccountPoolError::UnknownProfile(selected_id.clone()))?;
            let lease = make_lease(account, state.generation);
            drop(state);
            if refreshed || switched {
                self.notify_change();
            }
            return Ok(lease);
        }

        // Active is ineligible; selecting a replacement also consumes the preferred-return latch
        // and hands control back to automatic scheduling.
        state.pending_return_to_preferred = false;
        state.manual_selection = false;
        let selected_id =
            select_eligible_account(&state, &now).ok_or(AccountPoolError::NoEligibleAccount)?;
        let active_changed = set_active_profile(&mut state, &selected_id);
        let account = state
            .accounts
            .get(&selected_id)
            .ok_or_else(|| AccountPoolError::UnknownProfile(selected_id.clone()))?;
        let lease = make_lease(account, state.generation);
        drop(state);
        if refreshed || active_changed {
            self.notify_change();
        }
        Ok(lease)
    }

    /// Lease used only for AuthManager identity (login status / RPC auth), including profiles that
    /// are cooling down. Turn sampling still goes through [`Self::lease`] and stays fail-closed.
    pub fn identity_lease(&self) -> Result<AccountLease, AccountPoolError> {
        let mut state = self.lock_state();
        let refreshed = refresh_expired_exhaustion(&mut state);
        let now = Utc::now();
        let selected_id = state
            .active_profile
            .clone()
            .filter(|id| {
                state.accounts.get(id).is_some_and(|account| {
                    !matches!(
                        account.availability,
                        AccountAvailability::Disabled
                            | AccountAvailability::AuthenticationUnavailable { .. }
                    )
                })
            })
            .or_else(|| select_eligible_account(&state, &now))
            .or_else(|| {
                state
                    .accounts
                    .values()
                    .filter(|account| {
                        !matches!(
                            account.availability,
                            AccountAvailability::Disabled
                                | AccountAvailability::AuthenticationUnavailable { .. }
                        )
                    })
                    .min_by_key(|account| account.profile.priority)
                    .map(|account| account.profile.id.clone())
            })
            .ok_or(AccountPoolError::NoEligibleAccount)?;
        let switched = set_active_profile(&mut state, &selected_id);
        let account = state
            .accounts
            .get(&selected_id)
            .ok_or_else(|| AccountPoolError::UnknownProfile(selected_id.clone()))?;
        let lease = make_lease(account, state.generation);
        drop(state);
        if refreshed || switched {
            self.notify_change();
        }
        Ok(lease)
    }

    /// Explicitly selects a profile. This is primarily for user-directed account selection and
    /// does not bypass disabled/auth-unavailable state.
    pub fn activate(
        &self,
        profile_id: &AccountProfileId,
    ) -> Result<AccountLease, AccountPoolError> {
        self.activate_with_mode(profile_id, /*manual_selection*/ true)
    }

    /// Restores a persisted active profile while preserving whether it was manually chosen.
    pub(crate) fn restore_active_profile(
        &self,
        profile_id: &AccountProfileId,
        manual_selection: bool,
    ) -> Result<AccountLease, AccountPoolError> {
        self.activate_with_mode(profile_id, manual_selection)
    }

    fn activate_with_mode(
        &self,
        profile_id: &AccountProfileId,
        manual_selection: bool,
    ) -> Result<AccountLease, AccountPoolError> {
        let mut state = self.lock_state();
        let refreshed = refresh_expired_exhaustion(&mut state);
        let now = Utc::now();
        let account = state
            .accounts
            .get(profile_id)
            .ok_or_else(|| AccountPoolError::UnknownProfile(profile_id.clone()))?;
        if !account.availability.is_eligible(&now) {
            return Err(AccountPoolError::ProfileUnavailable(profile_id.clone()));
        }

        state.pending_return_to_preferred = false;
        state.manual_selection = manual_selection;
        let unparked = manual_selection
            && state
                .accounts
                .get_mut(profile_id)
                .is_some_and(|account| account.preemptive_rotation_until.take().is_some());
        let active_changed = set_active_profile(&mut state, profile_id);
        let account = state
            .accounts
            .get(profile_id)
            .ok_or_else(|| AccountPoolError::UnknownProfile(profile_id.clone()))?;
        let lease = make_lease(account, state.generation);
        drop(state);
        if refreshed || unparked || active_changed {
            self.notify_change();
        }
        Ok(lease)
    }

    /// Explicitly re-enters automatic scheduling, selecting the next eligible profile even if
    /// another profile is currently active.
    pub fn activate_fill_first(&self) -> Result<AccountLease, AccountPoolError> {
        self.activate_automatic(AutomaticSelectionEligibility::AvailableOnly)
    }

    /// Returns whether the currently active profile was explicitly chosen by the user.
    pub fn is_manual_selection(&self) -> bool {
        self.lock_state().manual_selection
    }

    /// Re-enters automatic scheduling while allowing one user-requested probe of a quota-cooled
    /// profile whose observed rate-limit window has already reached its reset time.
    pub fn force_activate_automatic(&self) -> Result<AccountLease, AccountPoolError> {
        self.activate_automatic(AutomaticSelectionEligibility::IncludeDueResetCooldowns)
    }

    fn activate_automatic(
        &self,
        eligibility: AutomaticSelectionEligibility,
    ) -> Result<AccountLease, AccountPoolError> {
        let mut state = self.lock_state();
        let refreshed = refresh_expired_exhaustion(&mut state);
        let now = Utc::now();
        let selected_id =
            select_account(&state, &now, eligibility).ok_or(AccountPoolError::NoEligibleAccount)?;
        state.pending_return_to_preferred = false;
        state.manual_selection = false;
        let forced = if eligibility == AutomaticSelectionEligibility::IncludeDueResetCooldowns {
            let account = state
                .accounts
                .get_mut(&selected_id)
                .ok_or_else(|| AccountPoolError::UnknownProfile(selected_id.clone()))?;
            if !account.availability.is_eligible(&now) {
                account.availability = AccountAvailability::Available;
                account.backend_resets_at = None;
                true
            } else {
                false
            }
        } else {
            false
        };
        let active_changed = set_active_profile(&mut state, &selected_id);
        let account = state
            .accounts
            .get(&selected_id)
            .ok_or_else(|| AccountPoolError::UnknownProfile(selected_id.clone()))?;
        let lease = make_lease(account, state.generation);
        drop(state);
        if refreshed || forced || active_changed {
            self.notify_change();
        }
        Ok(lease)
    }

    /// Explicitly selects a profile while allowing a user to probe a profile that is only in
    /// quota cooldown. Disabled and authentication-unavailable profiles remain unavailable.
    pub fn force_activate(
        &self,
        profile_id: &AccountProfileId,
    ) -> Result<AccountLease, AccountPoolError> {
        let mut state = self.lock_state();
        let refreshed = refresh_expired_exhaustion(&mut state);
        let forced = {
            let account = state
                .accounts
                .get_mut(profile_id)
                .ok_or_else(|| AccountPoolError::UnknownProfile(profile_id.clone()))?;
            let forced = match &account.availability {
                AccountAvailability::Available => false,
                AccountAvailability::Exhausted { .. } => true,
                AccountAvailability::AuthenticationUnavailable { .. }
                | AccountAvailability::Disabled => {
                    return Err(AccountPoolError::ProfileUnavailable(profile_id.clone()));
                }
            };
            if forced {
                account.availability = AccountAvailability::Available;
                account.backend_resets_at = None;
            }
            account.preemptive_rotation_until.take().is_some() || forced
        };
        state.pending_return_to_preferred = false;
        state.manual_selection = true;
        let active_changed = set_active_profile(&mut state, profile_id);
        let account = state
            .accounts
            .get(profile_id)
            .ok_or_else(|| AccountPoolError::UnknownProfile(profile_id.clone()))?;
        let lease = make_lease(account, state.generation);
        drop(state);
        if refreshed || forced || active_changed {
            self.notify_change();
        }
        Ok(lease)
    }

    /// Rotates away from a still-working lease whose observed usage is close to its limit.
    ///
    /// Unlike [`Self::mark_exhausted`], this never leaves the pool without an active account: the
    /// rotation only happens when another eligible, unparked profile with potential headroom
    /// exists to take over. Freshly observed exhausted quota is not a useful replacement.
    /// The previous account remains eligible as a lower-priority fallback, so its remaining
    /// quota is recovered automatically when the other accounts run out.
    pub fn rotate_preemptively(
        &self,
        lease: &AccountLease,
        resets_at: DateTime<Utc>,
    ) -> Option<AccountLease> {
        let mut state = self.lock_state();
        let refreshed = refresh_expired_exhaustion(&mut state);
        let now = Utc::now();

        let rotated = 'rotation: {
            if state.active_profile.as_ref() != Some(&lease.profile.id)
                || state.generation != lease.generation
            {
                break 'rotation None;
            }
            let has_alternative = state.accounts.values().any(|account| {
                account.profile.id != lease.profile.id
                    && account_is_eligible(
                        account,
                        state.use_overage_credits,
                        &now,
                        AutomaticSelectionEligibility::AvailableOnly,
                    )
                    && account_selection_tier(account, state.use_overage_credits, &now)
                        == AccountSelectionTier::FreeHeadroom
            });
            if !has_alternative {
                break 'rotation None;
            }

            let Some(account) = state.accounts.get_mut(&lease.profile.id) else {
                break 'rotation None;
            };
            account.preemptive_rotation_until = Some(resets_at);
            state.active_profile = None;
            state.manual_selection = false;
            state.pending_return_to_preferred = false;
            let Some(selected_id) = select_eligible_account(&state, &now) else {
                break 'rotation None;
            };
            set_active_profile(&mut state, &selected_id);
            state
                .accounts
                .get(&selected_id)
                .map(|account| make_lease(account, state.generation))
        };

        drop(state);
        if refreshed || rotated.is_some() {
            self.notify_change();
        }
        rotated
    }

    /// Lists per-profile auth managers so background maintenance (for example token keep-alive)
    /// can run without holding the pool lock across awaits.
    pub fn auth_managers(&self) -> Vec<(AccountProfileId, Arc<AuthManager>)> {
        let state = self.lock_state();
        state
            .accounts
            .values()
            .map(|account| {
                (
                    account.profile.id.clone(),
                    Arc::clone(&account.auth_manager),
                )
            })
            .collect()
    }

    /// Standby profiles whose primary (5h) window has not started, or whose primary quota is still
    /// unknown.
    ///
    /// These are eligible for an identity-preserving warmup request so `fill_first` backups can
    /// begin ticking without switching the active execution account. Unknown primary windows are
    /// included so a GET/warmup pass can discover whether they still need a kick. Known idle
    /// primaries only need `used_percent <= 0` (and a 5h/`None` window length when present); do
    /// not require `resets_at ≈ now+5h`, because that check drifts as time passes after the
    /// quota observation and would skip still-idle standbys. Expired primary observations are
    /// probed again; the least recently attempted standby wins before profile priority.
    pub fn window_warmup_candidates(&self) -> Vec<AccountProfileId> {
        let state = self.lock_state();
        let now = Utc::now();
        ordered_warmup_candidates(&state, now, standby_needs_window_warmup)
    }

    /// Records a monotonically advancing attempt for fair shared scheduling.
    pub fn record_window_warmup(
        &self,
        profile_id: &AccountProfileId,
        mut observation: WindowWarmupObservation,
    ) -> Result<(), AccountPoolError> {
        let mut state = self.lock_state();
        let account = state
            .accounts
            .get_mut(profile_id)
            .ok_or_else(|| AccountPoolError::UnknownProfile(profile_id.clone()))?;
        if account.profile.disabled {
            return Err(AccountPoolError::ProfileUnavailable(profile_id.clone()));
        }
        observation.infer_legacy_phase();
        if account.window_warmup.as_ref().is_some_and(|current| {
            current.attempted_at <= Utc::now() && current.compare_progress(&observation).is_gt()
        }) || account
            .quota_reset_observed_at
            .or(account.quota_reset_at)
            .is_some_and(|reset| reset >= observation.attempted_at)
        {
            return Ok(());
        }
        account.window_warmup = Some(observation);
        confirm_started_window_warmup(account);
        drop(state);
        self.notify_change();
        Ok(())
    }

    /// True when the active account is near the preemptive switch threshold and at least one
    /// standby still needs its 5h window started — warmup should run more aggressively.
    pub fn needs_urgent_window_warmup(&self, preemptive_switch_percent: Option<f64>) -> bool {
        let Some(threshold) = preemptive_switch_percent.filter(|percent| percent.is_finite())
        else {
            return false;
        };
        let state = self.lock_state();
        let now = Utc::now();
        let Some(active_id) = state.active_profile.as_ref() else {
            return false;
        };
        let Some(active) = state.accounts.get(active_id) else {
            return false;
        };
        let active_near_threshold = [
            active.rate_limits.primary.as_ref(),
            active.rate_limits.secondary.as_ref(),
        ]
        .into_iter()
        .flatten()
        .any(|window| {
            window.used_percent.is_finite()
                && window.resets_at.is_none_or(|reset| reset > now)
                && window.used_percent + f64::EPSILON >= threshold
        });
        if !active_near_threshold {
            return false;
        }
        state.accounts.values().any(|account| {
            account.availability.is_eligible(&now)
                && Some(&account.profile.id) != state.active_profile.as_ref()
                && standby_needs_window_warmup(account, now)
        })
    }

    /// Standby profiles that warrant a passive read-only `GET /wham/usage` quota refresh:
    /// - any standby with a positive rate-limit window whose `resets_at` has already elapsed, or
    /// - stale standbys (`observed_at` missing or older than `stale_after`) when the active
    ///   account's usage reaches `urgent_active_percent`.
    pub fn stale_standby_quota_refresh_candidates(
        &self,
        stale_after: chrono::Duration,
        urgent_active_percent: f64,
        max_candidates: usize,
    ) -> Vec<AccountProfileId> {
        if max_candidates == 0 {
            return Vec::new();
        }
        let mut state = self.lock_state();
        let refreshed = refresh_expired_exhaustion(&mut state);
        let now = Utc::now();
        let active_urgent = urgent_active_percent.is_finite()
            && state
                .active_profile
                .as_ref()
                .and_then(|id| state.accounts.get(id))
                .is_some_and(|active| {
                    [
                        active.rate_limits.primary.as_ref(),
                        active.rate_limits.secondary.as_ref(),
                    ]
                    .into_iter()
                    .flatten()
                    .any(|window| {
                        window.used_percent.is_finite()
                            && window.resets_at.is_none_or(|reset| reset > now)
                            && window.used_percent + f64::EPSILON >= urgent_active_percent
                    })
                });
        let mut candidates: Vec<(bool, Option<DateTime<Utc>>, u32, AccountProfileId)> = state
            .accounts
            .values()
            .filter(|account| {
                Some(&account.profile.id) != state.active_profile.as_ref()
                    && !account.profile.disabled
                    && !matches!(
                        account.availability,
                        AccountAvailability::Disabled
                            | AccountAvailability::AuthenticationUnavailable { .. }
                    )
            })
            .filter_map(|account| {
                let due_window_reset = [
                    account.rate_limits.primary.as_ref(),
                    account.rate_limits.secondary.as_ref(),
                ]
                .into_iter()
                .flatten()
                .any(|window| {
                    window.used_percent.is_finite()
                        && window.used_percent > 0.0
                        && window.resets_at.is_some_and(|reset| reset <= now)
                });
                let observed_at = account.rate_limits.observed_at;
                let is_stale = observed_at.is_none_or(|observed| now - observed >= stale_after);
                if due_window_reset || (active_urgent && is_stale) {
                    Some((
                        !due_window_reset,
                        observed_at,
                        account.profile.priority,
                        account.profile.id.clone(),
                    ))
                } else {
                    None
                }
            })
            .collect();
        drop(state);
        if refreshed {
            self.notify_change();
        }
        candidates.sort_by(|left, right| {
            left.0
                .cmp(&right.0)
                .then_with(|| left.1.cmp(&right.1))
                .then_with(|| left.2.cmp(&right.2))
                .then_with(|| left.3.as_str().cmp(right.3.as_str()))
        });
        candidates
            .into_iter()
            .take(max_candidates)
            .map(|(_, _, _, id)| id)
            .collect()
    }

    /// Marks a lease exhausted and rotates only when that exact lease is still the active
    /// generation. Late failures from stale workers cannot rotate a newer account.
    pub fn mark_exhausted(
        &self,
        lease: &AccountLease,
        resets_at: Option<DateTime<Utc>>,
    ) -> Result<AccountAvailabilityMutation, AccountPoolError> {
        let recovery = match resets_at {
            Some(resets_at) => AccountQuotaRecovery::BackendReset {
                resets_at,
                retry_at: resets_at,
            },
            None => AccountQuotaRecovery::Unscheduled,
        };
        self.mark_exhausted_for_recovery(lease, recovery, /*rate_limits*/ None)
    }

    /// Records the rate-limit snapshot and exhaustion from one lease atomically.
    pub fn mark_exhausted_with_rate_limits(
        &self,
        lease: &AccountLease,
        resets_at: Option<DateTime<Utc>>,
        rate_limits: AccountRateLimits,
    ) -> Result<AccountAvailabilityMutation, AccountPoolError> {
        let recovery = match resets_at {
            Some(resets_at) => AccountQuotaRecovery::BackendReset {
                resets_at,
                retry_at: resets_at,
            },
            None => AccountQuotaRecovery::Unscheduled,
        };
        self.mark_exhausted_for_recovery(lease, recovery, Some(rate_limits))
    }

    /// Marks a permanently failed authentication profile unavailable after its own normal token
    /// refresh/recovery path has been exhausted.
    pub fn mark_authentication_unavailable(
        &self,
        lease: &AccountLease,
        reason: impl Into<String>,
    ) -> Result<AccountAvailabilityMutation, AccountPoolError> {
        self.mark_unavailable_from_lease(
            lease,
            AccountAvailability::AuthenticationUnavailable {
                reason: reason.into(),
            },
            /*rate_limits*/ None,
            BackendResetEvidence::Unknown,
        )
    }

    /// Clears sticky [`AccountAvailability::AuthenticationUnavailable`] after out-of-process
    /// re-login refreshed on-disk credentials and the profile AuthManager was reloaded.
    ///
    /// Returns `true` when availability changed to [`AccountAvailability::Available`]. Exhausted /
    /// disabled profiles are left unchanged so quota and operator intent stay authoritative.
    pub fn clear_authentication_unavailable(
        &self,
        profile_id: &AccountProfileId,
    ) -> Result<bool, AccountPoolError> {
        let mut state = self.lock_state();
        let account = state
            .accounts
            .get_mut(profile_id)
            .ok_or_else(|| AccountPoolError::UnknownProfile(profile_id.clone()))?;
        if !matches!(
            account.availability,
            AccountAvailability::AuthenticationUnavailable { .. }
        ) {
            return Ok(false);
        }
        account.availability = AccountAvailability::Available;
        account.backend_resets_at = None;
        drop(state);
        self.notify_change();
        Ok(true)
    }

    pub fn set_disabled(
        &self,
        profile_id: &AccountProfileId,
        disabled: bool,
    ) -> Result<(), AccountPoolError> {
        let mut state = self.lock_state();
        let new_availability = if disabled {
            AccountAvailability::Disabled
        } else {
            AccountAvailability::Available
        };
        let account = state
            .accounts
            .get_mut(profile_id)
            .ok_or_else(|| AccountPoolError::UnknownProfile(profile_id.clone()))?;
        let availability_changed = account.availability != new_availability
            || account.preemptive_rotation_until.take().is_some();
        if availability_changed {
            account.quota_failure_at = Some(next_failure_at(account));
            account.quota_failure_pending = true;
        }
        account.availability = new_availability;
        account.backend_resets_at = None;
        if disabled {
            account.last_active_generation = None;
        }

        let active_changed = if disabled && state.active_profile.as_ref() == Some(profile_id) {
            state.active_profile = None;
            state.manual_selection = false;
            state.generation = state.generation.wrapping_add(1);
            true
        } else {
            false
        };
        drop(state);
        if availability_changed || active_changed {
            self.notify_change();
        }
        Ok(())
    }

    /// Records a backend-confirmed reset, discarding quota from the previous windows and
    /// invalidating outstanding execution leases so late failures cannot reapply the old ban.
    pub fn reset_rate_limits(&self, profile_id: &AccountProfileId) -> Result<(), AccountPoolError> {
        self.apply_quota_reset(profile_id, Utc::now())
    }

    /// Applies a shared, confirmed reset while retaining its original epoch.
    pub fn apply_quota_reset(
        &self,
        profile_id: &AccountProfileId,
        reset_at: DateTime<Utc>,
    ) -> Result<(), AccountPoolError> {
        self.apply_quota_reset_with_cutoff(
            profile_id,
            reset_at,
            reset_at,
            QuotaResetOrigin::Confirmed,
        )
    }

    pub fn update_rate_limits(
        &self,
        profile_id: &AccountProfileId,
        mut rate_limits: AccountRateLimits,
    ) -> Result<(), AccountPoolError> {
        let mut state = self.lock_state();
        let account = state
            .accounts
            .get_mut(profile_id)
            .ok_or_else(|| AccountPoolError::UnknownProfile(profile_id.clone()))?;
        let cutoff = account.quota_reset_observed_at.or(account.quota_reset_at);
        if cutoff.is_some() && rate_limits.observed_at <= cutoff {
            return Ok(());
        }
        if let Some(reset_at) = cutoff {
            rate_limits.discard_windows_before(reset_at);
        }
        let merged = merge_rate_limits_monotonic(&account.rate_limits, rate_limits);
        let mut changed = account.rate_limits != merged;
        account.rate_limits = merged;
        changed |= confirm_started_window_warmup(account);
        drop(state);
        if changed {
            self.notify_change();
        }
        Ok(())
    }

    /// Updates advisory rate limits only when the observation came from the profile generation
    /// represented by `lease`. A delayed response must not overwrite data for a later activation
    /// of the same profile.
    pub fn update_rate_limits_from_lease(
        &self,
        lease: &AccountLease,
        mut rate_limits: AccountRateLimits,
    ) -> Result<(), AccountPoolError> {
        let mut state = self.lock_state();
        let account = state
            .accounts
            .get_mut(&lease.profile.id)
            .ok_or_else(|| AccountPoolError::UnknownProfile(lease.profile.id.clone()))?;
        if account.last_active_generation != Some(lease.generation) {
            return Ok(());
        }
        let cutoff = account.quota_reset_observed_at.or(account.quota_reset_at);
        if cutoff.is_some() && rate_limits.observed_at <= cutoff {
            return Ok(());
        }
        if let Some(reset_at) = cutoff {
            rate_limits.discard_windows_before(reset_at);
        }
        let merged = merge_rate_limits_monotonic(&account.rate_limits, rate_limits);
        let mut changed = account.rate_limits != merged;
        account.rate_limits = merged;
        changed |= confirm_started_window_warmup(account);
        drop(state);
        if changed {
            self.notify_change();
        }
        Ok(())
    }

    pub fn snapshots(&self) -> Vec<AccountPoolSnapshot> {
        let mut state = self.lock_state();
        let refreshed = refresh_expired_exhaustion(&mut state);
        let active_profile = state.active_profile.clone();
        let mut snapshots = state
            .accounts
            .values()
            .map(|account| AccountPoolSnapshot {
                profile: account.profile.clone(),
                availability: account.availability.clone(),
                backend_resets_at: account.backend_resets_at,
                rate_limits: account.rate_limits.clone(),
                is_active: active_profile.as_ref() == Some(&account.profile.id),
                window_warmup: account.window_warmup.clone(),
                preemptive_rotation_until: account.preemptive_rotation_until,
                quota_reset_at: account.quota_reset_at,
                quota_reset_observed_at: account.quota_reset_observed_at,
                quota_failure_at: account.quota_failure_at,
            })
            .collect::<Vec<_>>();
        snapshots.sort_by(|left, right| {
            left.profile
                .priority
                .cmp(&right.profile.priority)
                .then_with(|| left.profile.id.as_str().cmp(right.profile.id.as_str()))
        });
        drop(state);
        if refreshed {
            self.notify_change();
        }
        snapshots
    }

    fn mark_unavailable_from_lease(
        &self,
        lease: &AccountLease,
        availability: AccountAvailability,
        rate_limits: Option<AccountRateLimits>,
        reset_evidence: BackendResetEvidence,
    ) -> Result<AccountAvailabilityMutation, AccountPoolError> {
        let mut state = self.lock_state();
        let refreshed = refresh_expired_exhaustion(&mut state);

        let lease_matches_profile_generation = state
            .accounts
            .get(&lease.profile.id)
            .ok_or_else(|| AccountPoolError::UnknownProfile(lease.profile.id.clone()))?
            .last_active_generation
            == Some(lease.generation);
        if !lease_matches_profile_generation {
            let active = active_lease(&state);
            drop(state);
            if refreshed {
                self.notify_change();
            }
            return Ok(AccountAvailabilityMutation::StaleIgnored { active });
        }

        let account = state
            .accounts
            .get_mut(&lease.profile.id)
            .ok_or_else(|| AccountPoolError::UnknownProfile(lease.profile.id.clone()))?;
        if matches!(
            availability,
            AccountAvailability::AuthenticationUnavailable { .. }
        ) && lease.auth_revision != *account.auth_manager.auth_change_receiver().borrow()
            && account.auth_manager.auth_cached().is_some_and(|auth| {
                auth.is_chatgpt_auth()
                    && account
                        .auth_manager
                        .refresh_failure_for_auth(&auth)
                        .is_none()
            })
        {
            let active = active_lease(&state);
            drop(state);
            if refreshed {
                self.notify_change();
            }
            return Ok(AccountAvailabilityMutation::StaleIgnored { active });
        }
        let merged_availability = match (&account.availability, availability) {
            (
                AccountAvailability::AuthenticationUnavailable { .. }
                | AccountAvailability::Disabled,
                _,
            ) => account.availability.clone(),
            (
                AccountAvailability::Exhausted { resets_at: current },
                AccountAvailability::Exhausted {
                    resets_at: observed,
                },
            ) => AccountAvailability::Exhausted {
                resets_at: match (*current, observed) {
                    (Some(current), Some(observed)) => Some(current.max(observed)),
                    (None, _) | (_, None) => None,
                },
            },
            (_, observed) => observed,
        };
        let backend_resets_at =
            if matches!(merged_availability, AccountAvailability::Exhausted { .. }) {
                let previous = account
                    .backend_resets_at
                    .filter(|reset| *reset > Utc::now());
                match reset_evidence {
                    BackendResetEvidence::Known(reset) => {
                        previous.max((reset > Utc::now()).then_some(reset))
                    }
                    BackendResetEvidence::Unknown => previous,
                }
            } else {
                None
            };
        let availability_changed = account.availability != merged_availability
            || account.backend_resets_at != backend_resets_at
            || account.preemptive_rotation_until.take().is_some();
        // A bare refusal is authoritative for availability, not a new quota observation.
        // Partial observations keep their ordering timestamp so delayed data cannot replace them.
        let mut rate_limits = rate_limits
            .filter(|limits| {
                limits.credits.is_some()
                    || limits.spend_control_reached.is_some()
                    || limits
                        .primary
                        .iter()
                        .chain(limits.secondary.iter())
                        .any(|window| window.used_percent.is_finite() && window.used_percent >= 0.0)
            })
            .map(|mut limits| {
                if let Some(reset_at) = account.quota_reset_observed_at.or(account.quota_reset_at) {
                    limits.discard_windows_before(reset_at);
                }
                merge_rate_limits_monotonic(&account.rate_limits, limits)
            });
        // An authoritative exhaustion refusal proves paid credits did not authorize this request.
        if matches!(merged_availability, AccountAvailability::Exhausted { .. }) {
            if let Some(limits) = rate_limits.as_mut() {
                limits.clear_usable_credits();
            } else if account.rate_limits.has_usable_credits() {
                let mut cleared = account.rate_limits.clone();
                cleared.clear_usable_credits();
                rate_limits = Some(cleared);
            }
        }
        let rate_limits_changed = rate_limits
            .as_ref()
            .is_some_and(|rate_limits| account.rate_limits != *rate_limits);
        // Every accepted refusal invalidates metadata requests already in flight, even when
        // the scheduler deadline and cached percentages did not change.
        account.quota_failure_at = Some(next_failure_at(account));
        account.quota_failure_pending = true;
        if !availability_changed && !rate_limits_changed {
            let active = active_lease(&state);
            drop(state);
            self.notify_change();
            return Ok(AccountAvailabilityMutation::AlreadyUnavailable { active });
        }
        if let Some(rate_limits) = rate_limits {
            account.rate_limits = rate_limits;
        }
        account.availability = merged_availability;
        account.backend_resets_at = backend_resets_at;

        if state.active_profile.as_ref() != Some(&lease.profile.id) {
            let active = active_lease(&state);
            drop(state);
            self.notify_change();
            return Ok(AccountAvailabilityMutation::InactiveProfileUpdated { active });
        }

        state.active_profile = None;
        state.manual_selection = false;

        let now = Utc::now();
        let next = if let Some(selected_id) = select_eligible_account(&state, &now) {
            set_active_profile(&mut state, &selected_id);
            let account = state
                .accounts
                .get(&selected_id)
                .ok_or_else(|| AccountPoolError::UnknownProfile(selected_id.clone()))?;
            AccountAvailabilityMutation::Rebound(make_lease(account, state.generation))
        } else {
            state.generation = state.generation.wrapping_add(1);
            AccountAvailabilityMutation::PoolExhausted
        };
        drop(state);
        self.notify_change();
        Ok(next)
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, AccountPoolState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn notify_change(&self) {
        self.change_tx.send_modify(|revision| {
            *revision = revision.wrapping_add(1);
        });
    }
}

fn next_failure_at(account: &ManagedAccount) -> DateTime<Utc> {
    let next = account
        .quota_failure_at
        .max(account.quota_reset_at)
        .map(|previous| {
            previous
                .checked_add_signed(chrono::Duration::nanoseconds(1))
                .unwrap_or(DateTime::<Utc>::MAX_UTC)
        });
    Utc::now().max(next.unwrap_or(DateTime::<Utc>::MIN_UTC))
}

fn make_lease(account: &ManagedAccount, generation: u64) -> AccountLease {
    AccountLease {
        profile: account.profile.clone(),
        auth_manager: Arc::clone(&account.auth_manager),
        generation,
        auth_revision: *account.auth_manager.auth_change_receiver().borrow(),
        quota_reset_at: account.quota_reset_at,
    }
}

fn active_lease(state: &AccountPoolState) -> Option<AccountLease> {
    state
        .active_profile
        .as_ref()
        .and_then(|profile_id| state.accounts.get(profile_id))
        .map(|account| make_lease(account, state.generation))
}

fn refresh_expired_exhaustion(state: &mut AccountPoolState) -> bool {
    let now = Utc::now();
    let mut changed = false;
    let active_profile = state.active_profile.clone();
    for account in state.accounts.values_mut() {
        if account
            .preemptive_rotation_until
            .is_some_and(|reset| reset <= now)
        {
            account.preemptive_rotation_until = None;
            state.pending_return_to_preferred = true;
            changed = true;
        }
        if account.availability.refresh_for_time(&now) {
            account.backend_resets_at = None;
            if active_profile.as_ref() == Some(&account.profile.id) {
                // The profile is still the sticky active identity. Keep a generation guard so a
                // later usage-limit / auth failure from its live lease is not treated as stale.
                account.last_active_generation = Some(state.generation);
            } else {
                account.last_active_generation = None;
            }
            state.pending_return_to_preferred = true;
            changed = true;
        }
    }
    changed
}

fn select_eligible_account(
    state: &AccountPoolState,
    now: &DateTime<Utc>,
) -> Option<AccountProfileId> {
    select_account(state, now, AutomaticSelectionEligibility::AvailableOnly)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LeasePoint {
    TurnStart,
    WithinTurn,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AutomaticSelectionEligibility {
    AvailableOnly,
    IncludeDueResetCooldowns,
}

fn select_account(
    state: &AccountPoolState,
    now: &DateTime<Utc>,
    eligibility: AutomaticSelectionEligibility,
) -> Option<AccountProfileId> {
    match state.rotation_strategy {
        AccountPoolRotationStrategy::Smart => select_smart(state, now, eligibility),
        AccountPoolRotationStrategy::FillFirst => select_fill_first(state, now, eligibility),
        AccountPoolRotationStrategy::EarliestReset => {
            select_earliest_reset(state, now, eligibility)
        }
        AccountPoolRotationStrategy::LeastUsed => select_least_used(state, now, eligibility),
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum AccountSelectionTier {
    /// Regular subscription window has headroom (or is unknown) and is not preemptively parked.
    FreeHeadroom,
    /// Regular subscription window was preemptively parked (e.g. >= 95%) while still below 100%.
    PreemptivelyParked,
    /// Regular subscription window is freshly at 100%, and paid overage credits are usable.
    OverageCredits,
    /// Regular subscription window is freshly at 100% with no usable paid overage credits.
    ExhaustedWindow,
}

fn account_blocked_from_overage_credits(
    account: &ManagedAccount,
    use_overage_credits: bool,
    now: &DateTime<Utc>,
) -> bool {
    !use_overage_credits
        && account.rate_limits.has_usable_credits()
        && account.rate_limits.has_unreset_exhausted_window(now)
}

fn account_selection_tier(
    account: &ManagedAccount,
    use_overage_credits: bool,
    now: &DateTime<Utc>,
) -> AccountSelectionTier {
    if use_overage_credits
        && account.rate_limits.has_usable_credits()
        && account.rate_limits.has_unreset_exhausted_window(now)
    {
        AccountSelectionTier::OverageCredits
    } else if has_fresh_exhausted_window(&account.rate_limits, now) {
        AccountSelectionTier::ExhaustedWindow
    } else if account.preemptive_rotation_until.is_some() {
        AccountSelectionTier::PreemptivelyParked
    } else {
        AccountSelectionTier::FreeHeadroom
    }
}

fn select_fill_first(
    state: &AccountPoolState,
    now: &DateTime<Utc>,
    eligibility: AutomaticSelectionEligibility,
) -> Option<AccountProfileId> {
    state
        .accounts
        .values()
        .filter(|account| account_is_eligible(account, state.use_overage_credits, now, eligibility))
        .min_by(|left, right| {
            account_selection_tier(left, state.use_overage_credits, now)
                .cmp(&account_selection_tier(
                    right,
                    state.use_overage_credits,
                    now,
                ))
                .then_with(|| {
                    left.preemptive_rotation_until
                        .is_some()
                        .cmp(&right.preemptive_rotation_until.is_some())
                })
                .then_with(|| left.profile.priority.cmp(&right.profile.priority))
                // Equal-priority: prefer unstarted 5h windows so the first lease starts the clock.
                .then_with(|| earliest_reset_key(left, now).cmp(&earliest_reset_key(right, now)))
                .then_with(|| left.profile.id.as_str().cmp(right.profile.id.as_str()))
        })
        .map(|account| account.profile.id.clone())
}

fn select_smart(
    state: &AccountPoolState,
    now: &DateTime<Utc>,
    eligibility: AutomaticSelectionEligibility,
) -> Option<AccountProfileId> {
    state
        .accounts
        .values()
        .filter(|account| account_is_eligible(account, state.use_overage_credits, now, eligibility))
        .min_by_key(|account| {
            let expiring = expiring_weekly_reset(account, now);
            (
                account_selection_tier(account, state.use_overage_credits, now),
                account.preemptive_rotation_until.is_some(),
                expiring.is_none(),
                expiring,
                account.profile.priority,
                earliest_reset_key(account, now),
                account.profile.id.to_string(),
            )
        })
        .map(|account| account.profile.id.clone())
}

/// Returns the weekly reset that would discard this account's remaining quota.
///
/// Five-hour windows cap how fast weekly quota can be spent, so a fuller account must start
/// earlier: a full week is due two days before its reset, half a week one day before.
fn expiring_weekly_reset(account: &ManagedAccount, now: &DateTime<Utc>) -> Option<DateTime<Utc>> {
    const FULL_QUOTA_LEAD_MINUTES: f64 = 48.0 * 60.0;
    const MIN_REMAINING_PERCENT: f64 = 10.0;
    const MIN_WEEKLY_WINDOW_MINUTES: i64 = 3 * 24 * 60;
    const IDLE_OBSERVATION_FRESH_HOURS: i64 = 12;
    // Some plans report weekly quota as the primary window. Require multi-day windows when
    // duration is known so a 24h daily window does not trigger a 48h weekly lead time.
    let is_weekly = |window: &&AccountRateLimitWindow| {
        window
            .window_minutes
            .is_some_and(|minutes| minutes >= MIN_WEEKLY_WINDOW_MINUTES)
    };
    let limits = &account.rate_limits;
    let (window, observed_at) = limits
        .primary
        .as_ref()
        .filter(is_weekly)
        .map(|primary| (primary, limits.primary_observed_at()))
        .or_else(|| {
            limits
                .secondary
                .as_ref()
                .filter(|window| window.window_minutes.is_none() || is_weekly(window))
                .map(|secondary| (secondary, limits.secondary_observed_at()))
        })?;
    if !window.used_percent.is_finite() {
        return None;
    }
    let resets_at = window.resets_at.filter(|reset| reset > now)?;
    // An idle 0% window may carry an old `observed_at + 7d` timestamp rather than a ticking
    // countdown; only treat a 0% window as expiring when its observation is recent.
    if window.used_percent <= 0.0 {
        let observed = observed_at.filter(|at| *at <= *now)?;
        if *now - observed > chrono::Duration::hours(IDLE_OBSERVATION_FRESH_HOURS) {
            return None;
        }
    }
    let remaining = 100.0 - window.used_percent.clamp(0.0, 100.0);
    let max_lead = window
        .window_minutes
        .filter(|&minutes| minutes > 0)
        .map_or(FULL_QUOTA_LEAD_MINUTES, |minutes| {
            FULL_QUOTA_LEAD_MINUTES.min(minutes as f64 / 2.0)
        });
    let lead = max_lead * remaining / 100.0;
    (remaining >= MIN_REMAINING_PERCENT && (resets_at - *now).num_minutes() as f64 <= lead)
        .then_some(resets_at)
}

fn select_earliest_reset(
    state: &AccountPoolState,
    now: &DateTime<Utc>,
    eligibility: AutomaticSelectionEligibility,
) -> Option<AccountProfileId> {
    state
        .accounts
        .values()
        .filter(|account| account_is_eligible(account, state.use_overage_credits, now, eligibility))
        .min_by(|left, right| {
            account_selection_tier(left, state.use_overage_credits, now)
                .cmp(&account_selection_tier(
                    right,
                    state.use_overage_credits,
                    now,
                ))
                .then_with(|| {
                    left.preemptive_rotation_until
                        .is_some()
                        .cmp(&right.preemptive_rotation_until.is_some())
                })
                .then_with(|| earliest_reset_key(left, now).cmp(&earliest_reset_key(right, now)))
                .then_with(|| left.profile.priority.cmp(&right.profile.priority))
                .then_with(|| left.profile.id.as_str().cmp(right.profile.id.as_str()))
        })
        .map(|account| account.profile.id.clone())
}

fn select_least_used(
    state: &AccountPoolState,
    now: &DateTime<Utc>,
    eligibility: AutomaticSelectionEligibility,
) -> Option<AccountProfileId> {
    state
        .accounts
        .values()
        .filter(|account| account_is_eligible(account, state.use_overage_credits, now, eligibility))
        .min_by(|left, right| {
            account_selection_tier(left, state.use_overage_credits, now)
                .cmp(&account_selection_tier(
                    right,
                    state.use_overage_credits,
                    now,
                ))
                .then_with(|| {
                    left.preemptive_rotation_until
                        .is_some()
                        .cmp(&right.preemptive_rotation_until.is_some())
                })
                .then_with(|| least_used_key(left, now).cmp(&least_used_key(right, now)))
                .then_with(|| earliest_reset_key(left, now).cmp(&earliest_reset_key(right, now)))
                .then_with(|| left.profile.priority.cmp(&right.profile.priority))
                .then_with(|| left.profile.id.as_str().cmp(right.profile.id.as_str()))
        })
        .map(|account| account.profile.id.clone())
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum LeastUsedKey {
    /// At least one window is known and the tightest known window still has headroom (`< 100%`).
    ///
    /// Ordered by lowest bottleneck usage (`max(primary, secondary)`), then lowest weekly usage
    /// (since weekly quota replenishes much slower than 5h), then lowest 5h usage. Missing
    /// secondary/primary sub-keys sort as `u32::MAX` so `None` is never treated as `0%`.
    Known {
        constraining_bps: u32,
        secondary_bps: u32,
        primary_bps: u32,
    },
    /// Neither window has an observation yet; prefer accounts with confirmed headroom first,
    /// while still probing unknown accounts before unreset 100% windows.
    Unknown,
    /// An unreset window was observed at `100%` usage.
    ExhaustedWindow {
        secondary_bps: u32,
        primary_bps: u32,
    },
}

fn window_effective_used_bps(
    window: Option<&AccountRateLimitWindow>,
    now: &DateTime<Utc>,
) -> Option<u32> {
    let window = window?;
    if !window.used_percent.is_finite() {
        return None;
    }
    if window.resets_at.is_some_and(|resets_at| resets_at <= *now) {
        return Some(0);
    }
    let clamped = window.used_percent.clamp(0.0, 100.0);
    Some((clamped * 100.0).round() as u32)
}

fn least_used_key(account: &ManagedAccount, now: &DateTime<Utc>) -> LeastUsedKey {
    let primary_bps = window_effective_used_bps(account.rate_limits.primary.as_ref(), now);
    let secondary_bps = window_effective_used_bps(account.rate_limits.secondary.as_ref(), now);
    let Some(constraining_bps) = primary_bps.into_iter().chain(secondary_bps).max() else {
        return LeastUsedKey::Unknown;
    };
    let primary_rank = primary_bps.unwrap_or(u32::MAX);
    let secondary_rank = secondary_bps.unwrap_or(u32::MAX);
    if constraining_bps >= 10_000 {
        LeastUsedKey::ExhaustedWindow {
            secondary_bps: secondary_rank,
            primary_bps: primary_rank,
        }
    } else {
        LeastUsedKey::Known {
            constraining_bps,
            secondary_bps: secondary_rank,
            primary_bps: primary_rank,
        }
    }
}

fn account_is_eligible(
    account: &ManagedAccount,
    use_overage_credits: bool,
    now: &DateTime<Utc>,
    eligibility: AutomaticSelectionEligibility,
) -> bool {
    if account_blocked_from_overage_credits(account, use_overage_credits, now) {
        return false;
    }
    account.availability.is_eligible(now)
        || (eligibility == AutomaticSelectionEligibility::IncludeDueResetCooldowns
            && matches!(account.availability, AccountAvailability::Exhausted { .. })
            && has_due_rate_limit_window(account, now))
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum EarliestResetKey {
    Due,
    /// Primary (5h) usage is still 0%, so the backend countdown has not started ticking.
    /// Prefer these when selecting so real traffic starts the window earlier for the pool.
    Unstarted,
    Future(i64),
    Unknown,
}

fn earliest_reset_key(account: &ManagedAccount, now: &DateTime<Utc>) -> EarliestResetKey {
    if let Some(primary) = account.rate_limits.primary.as_ref()
        && primary.used_percent <= 0.0
    {
        if primary.resets_at.is_some_and(|resets_at| resets_at <= *now) {
            return EarliestResetKey::Due;
        }
        return EarliestResetKey::Unstarted;
    }

    let mut earliest_future = None;
    for resets_at in account
        .rate_limits
        .primary
        .iter()
        .chain(account.rate_limits.secondary.iter())
        .filter_map(|window| window.resets_at)
    {
        if resets_at <= *now {
            return EarliestResetKey::Due;
        }
        earliest_future = Some(
            earliest_future.map_or(resets_at, |current: DateTime<Utc>| current.min(resets_at)),
        );
    }
    earliest_future
        .map(|reset| EarliestResetKey::Future(reset.timestamp()))
        .unwrap_or(EarliestResetKey::Unknown)
}

fn has_due_rate_limit_window(account: &ManagedAccount, now: &DateTime<Utc>) -> bool {
    account
        .rate_limits
        .primary
        .iter()
        .chain(account.rate_limits.secondary.iter())
        .any(|window| window.resets_at.is_some_and(|reset| reset <= *now))
}

fn set_active_profile(state: &mut AccountPoolState, profile_id: &AccountProfileId) -> bool {
    if state.active_profile.as_ref() == Some(profile_id) {
        return false;
    }
    state.active_profile = Some(profile_id.clone());
    state.generation = state.generation.wrapping_add(1);
    if let Some(account) = state.accounts.get_mut(profile_id) {
        account.last_active_generation = Some(state.generation);
    }
    true
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum AccountPoolError {
    #[error("invalid account profile id: {0}")]
    InvalidProfileId(String),
    #[error("account profile already exists: {0}")]
    DuplicateProfile(AccountProfileId),
    #[error("unknown account profile: {0}")]
    UnknownProfile(AccountProfileId),
    #[error("account profile is unavailable: {0}")]
    ProfileUnavailable(AccountProfileId),
    #[error("no eligible account is available")]
    NoEligibleAccount,
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::path::PathBuf;

    use chrono::Duration;
    use codex_config::AccountPoolRotationStrategy;
    use codex_config::types::AuthCredentialsStoreMode;

    use super::*;
    use crate::AuthKeyringBackendKind;

    async fn test_auth_manager(home: &Path) -> Arc<AuthManager> {
        AuthManager::shared(
            home.to_path_buf(),
            false,
            AuthCredentialsStoreMode::File,
            None,
            None,
            AuthKeyringBackendKind::default(),
            crate::test_support::transport_default_auth_route_config(),
        )
        .await
    }

    fn profile(name: &str, priority: u32) -> AccountProfile {
        AccountProfile::new(
            AccountProfileId::new(name).expect("valid profile id"),
            PathBuf::from(format!("/tmp/{name}")),
            priority,
            Some(name.to_string()),
        )
    }

    #[test]
    fn generated_profile_ids_are_valid_and_unique() {
        let first = AccountProfileId::generate();
        let second = AccountProfileId::generate();
        assert_ne!(first, second);
        assert!(AccountProfileId::new(first.to_string()).is_ok());
    }

    #[test]
    fn rejects_unsafe_profile_ids() {
        assert!(AccountProfileId::new("").is_err());
        assert!(AccountProfileId::new("../other-home").is_err());
        assert!(AccountProfileId::new("with space").is_err());
    }

    #[tokio::test]
    async fn fill_first_sticks_until_active_account_is_exhausted() {
        let pool = AccountPool::new();
        let first = profile("first", 10);
        let second = profile("second", 20);
        pool.register(
            second.clone(),
            test_auth_manager(&second.credential_home).await,
        )
        .expect("register second");
        pool.register(
            first.clone(),
            test_auth_manager(&first.credential_home).await,
        )
        .expect("register first");

        let lease = pool.lease().expect("initial lease");
        assert_eq!(lease.profile().id, first.id);
        let same_lease = pool.lease().expect("sticky lease");
        assert_eq!(same_lease.profile().id, first.id);
        assert_eq!(same_lease.generation(), lease.generation());

        let next = pool.mark_exhausted(&lease, None).expect("mark exhausted");
        let AccountAvailabilityMutation::Rebound(next) = next else {
            panic!("active exhaustion must select the fallback account");
        };
        assert_eq!(next.profile().id, second.id);
        assert!(next.generation() > lease.generation());
    }

    #[tokio::test]
    async fn preemptive_rotation_switches_to_backup_and_preserves_remaining_quota() {
        let pool = AccountPool::new();
        let first = profile("first", 10);
        let second = profile("second", 20);
        for account in [&first, &second] {
            pool.register(
                account.clone(),
                test_auth_manager(&account.credential_home).await,
            )
            .expect("register account");
        }
        let lease = pool.lease().expect("initial lease");
        assert_eq!(lease.profile().id, first.id);

        let resets_at = Utc::now() + chrono::Duration::hours(1);
        let next = pool
            .rotate_preemptively(&lease, resets_at)
            .expect("rotation must pick the backup");
        assert_eq!(next.profile().id, second.id);

        let first_snapshot = pool
            .snapshots()
            .into_iter()
            .find(|snapshot| snapshot.profile.id == first.id)
            .expect("first profile snapshot");
        assert_eq!(
            (
                first_snapshot.availability,
                first_snapshot.preemptive_rotation_until
            ),
            (AccountAvailability::Available, Some(resets_at))
        );
    }

    #[tokio::test]
    async fn preemptive_rotation_recovers_remaining_quota_after_backups_exhaust() {
        for strategy in [
            AccountPoolRotationStrategy::FillFirst,
            AccountPoolRotationStrategy::EarliestReset,
        ] {
            let pool = AccountPool::new();
            pool.set_rotation_strategy(strategy);
            let first = profile("first", 10);
            let second = profile("second", 20);
            let third = profile("third", 30);
            for account in [&first, &second, &third] {
                pool.register(
                    account.clone(),
                    test_auth_manager(&account.credential_home).await,
                )
                .expect("register account");
            }
            let first_lease = pool.lease().expect("initial lease");
            let reset = Utc::now() + chrono::Duration::hours(1);
            let second_lease = pool
                .rotate_preemptively(&first_lease, reset)
                .expect("prefer backup before using the residual");
            assert_eq!(second_lease.profile().id, second.id);
            let AccountAvailabilityMutation::Rebound(third_lease) = pool
                .mark_exhausted(&second_lease, Some(reset))
                .expect("exhaust second")
            else {
                panic!("third account must be selected before the residual");
            };
            assert_eq!(third_lease.profile().id, third.id);
            let AccountAvailabilityMutation::Rebound(residual_lease) = pool
                .mark_exhausted(&third_lease, Some(reset))
                .expect("exhaust third")
            else {
                panic!("remaining quota must be reclaimed");
            };
            assert_eq!(residual_lease.profile().id, first.id);
            assert!(pool.rotate_preemptively(&residual_lease, reset).is_none());
            assert!(matches!(
                pool.mark_exhausted(&residual_lease, Some(reset))
                    .expect("authoritative exhaustion closes the residual"),
                AccountAvailabilityMutation::PoolExhausted
            ));
        }
    }

    #[tokio::test]
    async fn confirmed_quota_reset_invalidates_usage_and_late_failure_lease() {
        let pool = AccountPool::new();
        let first = profile("first", 10);
        pool.register(
            first.clone(),
            test_auth_manager(&first.credential_home).await,
        )
        .expect("register first");
        let lease = pool.lease().expect("initial lease");
        let reset = Utc::now() + chrono::Duration::hours(1);
        pool.update_rate_limits_from_lease(
            &lease,
            AccountRateLimits {
                primary: Some(AccountRateLimitWindow {
                    used_percent: 100.0,
                    resets_at: Some(reset),
                    window_minutes: Some(300),
                }),
                observed_at: Some(Utc::now()),
                ..AccountRateLimits::default()
            },
        )
        .expect("observe exhaustion");
        pool.reset_rate_limits(&first.id).expect("confirm reset");
        assert!(matches!(
            pool.mark_exhausted(&lease, Some(reset))
                .expect("reject failure from the previous quota window"),
            AccountAvailabilityMutation::StaleIgnored { .. }
        ));
        let snapshot = pool.snapshots().pop().expect("profile snapshot");
        assert_eq!(
            (snapshot.rate_limits.primary, snapshot.availability),
            (None, AccountAvailability::Available)
        );
    }

    #[tokio::test]
    async fn preemptive_rotation_refuses_to_drain_the_last_account() {
        let pool = AccountPool::new();
        let first = profile("first", 10);
        pool.register(
            first.clone(),
            test_auth_manager(&first.credential_home).await,
        )
        .expect("register first");
        let lease = pool.lease().expect("initial lease");

        let resets_at = Utc::now() + chrono::Duration::hours(1);
        assert!(pool.rotate_preemptively(&lease, resets_at).is_none());
        assert_eq!(
            pool.lease().expect("lease keeps working").profile().id,
            first.id
        );
    }

    #[tokio::test]
    async fn expired_cooldown_returns_scheduling_to_preferred_profile() {
        let pool = AccountPool::new();
        let first = profile("first", 10);
        let second = profile("second", 20);
        for account in [&first, &second] {
            pool.register(
                account.clone(),
                test_auth_manager(&account.credential_home).await,
            )
            .expect("register account");
        }
        let lease = pool.lease().expect("initial lease");
        let resets_at = Utc::now() + chrono::Duration::milliseconds(50);
        pool.mark_exhausted(&lease, Some(resets_at))
            .expect("mark exhausted");
        assert_eq!(pool.lease().expect("backup lease").profile().id, second.id);

        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        assert_eq!(
            pool.lease().expect("same-turn lease").profile().id,
            second.id,
            "a healthy account is kept within the turn"
        );
        assert_eq!(
            pool.lease_for_new_turn()
                .expect("preferred lease")
                .profile()
                .id,
            first.id
        );
    }

    #[tokio::test]
    async fn expired_cooldown_stays_sticky_when_return_to_preferred_is_off() {
        let pool = AccountPool::new();
        pool.set_return_to_preferred(false);
        let first = profile("first", 10);
        let second = profile("second", 20);
        for account in [&first, &second] {
            pool.register(
                account.clone(),
                test_auth_manager(&account.credential_home).await,
            )
            .expect("register account");
        }
        let lease = pool.lease().expect("initial lease");
        let resets_at = Utc::now() + chrono::Duration::milliseconds(50);
        pool.mark_exhausted(&lease, Some(resets_at))
            .expect("mark exhausted");
        assert_eq!(pool.lease().expect("backup lease").profile().id, second.id);

        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        assert_eq!(
            pool.lease_for_new_turn()
                .expect("sticky lease")
                .profile()
                .id,
            second.id
        );
    }

    #[tokio::test]
    async fn preferred_return_survives_intervening_snapshots_after_cooldown() {
        let pool = AccountPool::new();
        let first = profile("first", 10);
        let second = profile("second", 20);
        for account in [&first, &second] {
            pool.register(
                account.clone(),
                test_auth_manager(&account.credential_home).await,
            )
            .expect("register account");
        }
        let lease = pool.lease().expect("initial lease");
        let resets_at = Utc::now() + chrono::Duration::milliseconds(50);
        pool.mark_exhausted(&lease, Some(resets_at))
            .expect("mark exhausted");
        assert_eq!(pool.lease().expect("backup lease").profile().id, second.id);

        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        // UI/app-server polls call snapshots() and used to consume the cooldown transition so a
        // later lease() stayed sticky on the backup forever.
        let _ = pool.snapshots();
        assert_eq!(
            pool.lease_for_new_turn()
                .expect("preferred lease after snapshots")
                .profile()
                .id,
            first.id
        );
    }

    #[tokio::test]
    async fn active_profile_keeps_generation_guard_after_its_own_cooldown_expires() {
        let pool = AccountPool::new();
        let only = profile("only", 10);
        pool.register(only.clone(), test_auth_manager(&only.credential_home).await)
            .expect("register");
        let lease = pool.lease().expect("initial lease");
        let resets_at = Utc::now() + chrono::Duration::milliseconds(50);
        assert!(matches!(
            pool.mark_exhausted(&lease, Some(resets_at))
                .expect("mark exhausted"),
            AccountAvailabilityMutation::PoolExhausted
        ));
        // identity_lease can re-stick the only profile while it is still Exhausted.
        let stuck = pool.identity_lease().expect("identity while cooling down");
        assert_eq!(stuck.profile().id, only.id);

        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        // snapshots()/lease() refresh Exhausted→Available without bumping generation. The live
        // identity lease must still be able to record a fresh usage-limit failure.
        let _ = pool.snapshots();
        assert!(matches!(
            pool.mark_exhausted(&stuck, None).expect("mark again"),
            AccountAvailabilityMutation::PoolExhausted
                | AccountAvailabilityMutation::AlreadyUnavailable { .. }
        ));
        let after = pool.snapshots();
        assert!(matches!(
            after[0].availability,
            AccountAvailability::Exhausted { .. }
        ));
    }

    #[tokio::test]
    async fn successful_window_warmup_observation_survives_rate_limit_refresh() {
        let pool = AccountPool::new();
        let standby = profile("standby", 10);
        pool.register(
            standby.clone(),
            test_auth_manager(&standby.credential_home).await,
        )
        .expect("register");
        pool.record_window_warmup(
            &standby.id,
            WindowWarmupObservation::current(
                WindowWarmupOutcome::Succeeded,
                Utc::now(),
                Some(Utc::now() + chrono::Duration::minutes(5)),
                /*consecutive_failures*/ 0,
            ),
        )
        .expect("record success");
        pool.update_rate_limits(
            &standby.id,
            AccountRateLimits {
                primary: Some(AccountRateLimitWindow {
                    used_percent: 1.0,
                    resets_at: Some(Utc::now() + chrono::Duration::hours(5)),
                    window_minutes: Some(300),
                }),
                ..AccountRateLimits::default()
            },
        )
        .expect("later quota probe after success");
        assert_eq!(
            pool.snapshots()[0]
                .window_warmup
                .as_ref()
                .map(|observation| observation.outcome),
            Some(WindowWarmupOutcome::Succeeded)
        );
    }

    #[tokio::test]
    async fn disabled_profile_registers_as_unschedulable() {
        let pool = AccountPool::new();
        let mut first = profile("first", 10);
        first.disabled = true;
        pool.register(
            first.clone(),
            test_auth_manager(&first.credential_home).await,
        )
        .expect("register first");
        assert!(matches!(
            pool.lease(),
            Err(AccountPoolError::NoEligibleAccount)
        ));
    }

    #[tokio::test]
    async fn window_warmup_candidates_skip_active_and_started_windows() {
        let pool = AccountPool::new();
        let active = profile("active", 0);
        let idle = profile("idle", 10);
        let started = profile("started", 20);
        for account in [&active, &idle, &started] {
            pool.register(
                account.clone(),
                test_auth_manager(&account.credential_home).await,
            )
            .expect("register account");
        }
        let lease = pool.lease().expect("activate preferred");
        assert_eq!(lease.profile().id, active.id);
        let now = Utc::now();
        pool.update_rate_limits(
            &active.id,
            AccountRateLimits {
                primary: Some(AccountRateLimitWindow {
                    used_percent: 0.0,
                    resets_at: Some(now + chrono::Duration::hours(5)),
                    window_minutes: Some(300),
                }),
                ..AccountRateLimits::default()
            },
        )
        .expect("active limits");
        pool.update_rate_limits(
            &idle.id,
            AccountRateLimits {
                primary: Some(AccountRateLimitWindow {
                    used_percent: 0.0,
                    resets_at: Some(now + chrono::Duration::hours(5)),
                    window_minutes: Some(300),
                }),
                ..AccountRateLimits::default()
            },
        )
        .expect("idle limits");
        pool.update_rate_limits(
            &started.id,
            AccountRateLimits {
                primary: Some(AccountRateLimitWindow {
                    used_percent: 12.0,
                    resets_at: Some(now + chrono::Duration::hours(2)),
                    window_minutes: Some(300),
                }),
                ..AccountRateLimits::default()
            },
        )
        .expect("started limits");

        assert_eq!(pool.window_warmup_candidates(), vec![idle.id]);
    }

    #[tokio::test]
    async fn window_warmup_candidates_include_unknown_and_still_idle_windows() {
        let pool = AccountPool::new();
        let active = profile("active", 0);
        let idle = profile("idle", 10);
        let unknown = profile("unknown", 20);
        let elapsed_idle = profile("elapsed-idle", 30);
        let weekly = profile("weekly", 40);
        for account in [&active, &idle, &unknown, &elapsed_idle, &weekly] {
            pool.register(
                account.clone(),
                test_auth_manager(&account.credential_home).await,
            )
            .expect("register account");
        }
        let lease = pool.lease().expect("activate preferred");
        assert_eq!(lease.profile().id, active.id);
        let now = Utc::now();
        pool.update_rate_limits(
            &idle.id,
            AccountRateLimits {
                primary: Some(AccountRateLimitWindow {
                    used_percent: 0.0,
                    resets_at: Some(now + chrono::Duration::hours(5)),
                    window_minutes: Some(300),
                }),
                ..AccountRateLimits::default()
            },
        )
        .expect("idle limits");
        pool.update_rate_limits(
            &elapsed_idle.id,
            AccountRateLimits {
                primary: Some(AccountRateLimitWindow {
                    used_percent: 0.0,
                    // Still unused even if the reported reset has drifted since observation.
                    resets_at: Some(now + chrono::Duration::hours(3)),
                    window_minutes: None,
                }),
                ..AccountRateLimits::default()
            },
        )
        .expect("elapsed idle limits");
        pool.update_rate_limits(
            &weekly.id,
            AccountRateLimits {
                primary: Some(AccountRateLimitWindow {
                    used_percent: 0.0,
                    resets_at: Some(now + chrono::Duration::days(4)),
                    window_minutes: Some(10_080),
                }),
                ..AccountRateLimits::default()
            },
        )
        .expect("weekly primary is not a 5h warmup target");

        assert_eq!(
            pool.window_warmup_candidates(),
            vec![unknown.id, idle.id, elapsed_idle.id]
        );
        assert!(!pool.needs_urgent_window_warmup(Some(80.0)));
        pool.update_rate_limits(
            &active.id,
            AccountRateLimits {
                primary: Some(AccountRateLimitWindow {
                    used_percent: 85.0,
                    resets_at: Some(now + chrono::Duration::hours(1)),
                    window_minutes: Some(300),
                }),
                ..AccountRateLimits::default()
            },
        )
        .expect("active near threshold");
        assert!(pool.needs_urgent_window_warmup(Some(80.0)));
        assert!(!pool.needs_urgent_window_warmup(None));
    }

    #[tokio::test]
    async fn window_warmup_candidates_rotate_fairly_after_an_unconfirmed_attempt() {
        let pool = AccountPool::new();
        let active = profile("active", 0);
        let first = profile("first", 10);
        let second = profile("second", 20);
        for account in [&active, &first, &second] {
            pool.register(
                account.clone(),
                test_auth_manager(&account.credential_home).await,
            )
            .expect("register account");
        }
        pool.lease().expect("activate foreground");
        pool.record_window_warmup(
            &first.id,
            WindowWarmupObservation::current(
                WindowWarmupOutcome::Failed,
                Utc::now() - chrono::Duration::minutes(6),
                Some(Utc::now() - chrono::Duration::minutes(1)),
                /*consecutive_failures*/ 1,
            ),
        )
        .expect("record first attempt");
        assert_eq!(
            pool.window_warmup_candidates(),
            vec![second.id, first.id],
            "an unattempted standby must not starve behind a repeated NOOP"
        );
    }

    #[tokio::test]
    async fn expired_primary_window_is_probed_again_after_success() {
        let pool = AccountPool::new();
        let active = profile("active", 0);
        let standby = profile("standby", 10);
        for account in [&active, &standby] {
            pool.register(
                account.clone(),
                test_auth_manager(&account.credential_home).await,
            )
            .expect("register account");
        }
        pool.lease().expect("activate foreground");
        let now = Utc::now();
        pool.update_rate_limits(
            &standby.id,
            AccountRateLimits {
                primary: Some(AccountRateLimitWindow {
                    used_percent: 10.0,
                    resets_at: Some(now - chrono::Duration::minutes(1)),
                    window_minutes: Some(300),
                }),
                ..AccountRateLimits::default()
            },
        )
        .expect("expired cached window");
        pool.record_window_warmup(
            &standby.id,
            WindowWarmupObservation::current(
                WindowWarmupOutcome::Succeeded,
                now - chrono::Duration::hours(5),
                None,
                /*consecutive_failures*/ 0,
            ),
        )
        .expect("previous window success");
        assert_eq!(pool.window_warmup_candidates(), vec![standby.id]);
    }

    #[tokio::test]
    async fn window_warmup_candidates_back_off_after_failed_request() {
        let pool = AccountPool::new();
        let active = profile("active", 0);
        let idle = profile("idle", 10);
        for account in [&active, &idle] {
            pool.register(
                account.clone(),
                test_auth_manager(&account.credential_home).await,
            )
            .expect("register account");
        }
        let _lease = pool.lease().expect("activate preferred");
        let now = Utc::now();
        pool.update_rate_limits(
            &idle.id,
            AccountRateLimits {
                primary: Some(AccountRateLimitWindow {
                    used_percent: 0.0,
                    resets_at: Some(now + chrono::Duration::hours(5)),
                    window_minutes: Some(300),
                }),
                ..AccountRateLimits::default()
            },
        )
        .expect("idle limits");
        assert_eq!(pool.window_warmup_candidates(), vec![idle.id.clone()]);

        pool.record_window_warmup(
            &idle.id,
            WindowWarmupObservation::current(
                WindowWarmupOutcome::Failed,
                now,
                Some(now + chrono::Duration::hours(6)),
                /*consecutive_failures*/ 5,
            ),
        )
        .expect("record leftover failure");
        assert_eq!(
            pool.window_warmup_candidates(),
            Vec::<AccountProfileId>::new()
        );
    }

    #[tokio::test]
    async fn window_warmup_candidates_retry_stale_request_generation() {
        let pool = AccountPool::new();
        let active = profile("active", 0);
        let idle = profile("idle", 10);
        for account in [&active, &idle] {
            pool.register(
                account.clone(),
                test_auth_manager(&account.credential_home).await,
            )
            .expect("register account");
        }
        let _lease = pool.lease().expect("activate preferred");
        let now = Utc::now();
        pool.update_rate_limits(
            &idle.id,
            AccountRateLimits {
                primary: Some(AccountRateLimitWindow {
                    used_percent: 0.0,
                    resets_at: Some(now + chrono::Duration::hours(5)),
                    window_minutes: Some(300),
                }),
                ..AccountRateLimits::default()
            },
        )
        .expect("idle limits");
        pool.record_window_warmup(
            &idle.id,
            WindowWarmupObservation {
                outcome: WindowWarmupOutcome::Failed,
                phase: None,
                attempted_at: now,
                retry_after: Some(now + chrono::Duration::hours(6)),
                consecutive_failures: 5,
                request_generation: 0,
            },
        )
        .expect("record leftover failure");
        assert_eq!(pool.window_warmup_candidates(), vec![idle.id]);
    }

    #[tokio::test]
    async fn window_warmup_candidates_allow_quota_visibility_delay_after_success() {
        let pool = AccountPool::new();
        let active = profile("active", 0);
        let idle = profile("idle", 10);
        for account in [&active, &idle] {
            pool.register(
                account.clone(),
                test_auth_manager(&account.credential_home).await,
            )
            .expect("register account");
        }
        let _lease = pool.lease().expect("activate preferred");
        let now = Utc::now();
        pool.update_rate_limits(
            &idle.id,
            AccountRateLimits {
                primary: Some(AccountRateLimitWindow {
                    used_percent: 0.0,
                    resets_at: Some(now + chrono::Duration::hours(5)),
                    window_minutes: Some(300),
                }),
                ..AccountRateLimits::default()
            },
        )
        .expect("idle limits");
        assert_eq!(pool.window_warmup_candidates(), vec![idle.id.clone()]);

        pool.record_window_warmup(
            &idle.id,
            WindowWarmupObservation::current(
                WindowWarmupOutcome::Succeeded,
                now,
                None,
                /*consecutive_failures*/ 0,
            ),
        )
        .expect("record succeeded");
        assert_eq!(
            pool.window_warmup_candidates(),
            Vec::<AccountProfileId>::new(),
            "fresh success must allow the quota endpoint to catch up"
        );
    }

    #[test]
    fn merge_rate_limits_monotonic_does_not_unstart_primary() {
        let existing = AccountRateLimits {
            primary: Some(AccountRateLimitWindow {
                used_percent: 4.0,
                resets_at: Some(Utc::now() + chrono::Duration::hours(3)),
                window_minutes: Some(300),
            }),
            secondary: None,
            observed_at: Some(Utc::now() - chrono::Duration::minutes(1)),

            window_observed_at: None,
            credits: None,
            spend_control_reached: None,
        };
        let incoming = AccountRateLimits {
            primary: Some(AccountRateLimitWindow {
                used_percent: 0.0,
                resets_at: None,
                window_minutes: Some(300),
            }),
            secondary: None,
            observed_at: Some(Utc::now()),

            window_observed_at: None,
            credits: None,
            spend_control_reached: None,
        };
        let merged = merge_rate_limits_monotonic(&existing, incoming);
        assert_eq!(
            merged.primary.as_ref().map(|window| window.used_percent),
            Some(4.0)
        );
    }

    #[tokio::test]
    async fn fill_first_equal_priority_prefers_unstarted_five_hour_window() {
        let pool = AccountPool::new();
        pool.set_rotation_strategy(AccountPoolRotationStrategy::FillFirst);
        let started = profile("started", 10);
        let idle = profile("idle", 10);
        for account in [&started, &idle] {
            pool.register(
                account.clone(),
                test_auth_manager(&account.credential_home).await,
            )
            .expect("register account");
        }
        let now = Utc::now();
        pool.update_rate_limits(
            &started.id,
            AccountRateLimits {
                primary: Some(AccountRateLimitWindow {
                    used_percent: 20.0,
                    resets_at: Some(now + chrono::Duration::hours(2)),
                    window_minutes: Some(300),
                }),
                ..AccountRateLimits::default()
            },
        )
        .expect("started rate limits");
        pool.update_rate_limits(
            &idle.id,
            AccountRateLimits {
                primary: Some(AccountRateLimitWindow {
                    used_percent: 0.0,
                    resets_at: Some(now + chrono::Duration::hours(5)),
                    window_minutes: Some(300),
                }),
                ..AccountRateLimits::default()
            },
        )
        .expect("idle rate limits");

        let lease = pool.lease().expect("select unstarted among equal priority");
        assert_eq!(lease.profile().id, idle.id);
    }

    #[tokio::test]
    async fn earliest_reset_prefers_unstarted_five_hour_window_over_future() {
        let pool = AccountPool::new();
        pool.set_rotation_strategy(AccountPoolRotationStrategy::EarliestReset);
        let started = profile("started", 0);
        let idle = profile("idle", 10);
        for account in [&started, &idle] {
            pool.register(
                account.clone(),
                test_auth_manager(&account.credential_home).await,
            )
            .expect("register account");
        }
        let now = Utc::now();
        pool.update_rate_limits(
            &started.id,
            AccountRateLimits {
                primary: Some(AccountRateLimitWindow {
                    used_percent: 20.0,
                    resets_at: Some(now + chrono::Duration::hours(2)),
                    window_minutes: Some(300),
                }),
                ..AccountRateLimits::default()
            },
        )
        .expect("started rate limits");
        pool.update_rate_limits(
            &idle.id,
            AccountRateLimits {
                primary: Some(AccountRateLimitWindow {
                    used_percent: 0.0,
                    // Backend reports a full-window reset while usage is still 0%.
                    resets_at: Some(now + chrono::Duration::hours(5)),
                    window_minutes: Some(300),
                }),
                ..AccountRateLimits::default()
            },
        )
        .expect("idle rate limits");

        let lease = pool.lease().expect("unstarted lease");
        assert_eq!(lease.profile().id, idle.id);
    }

    #[tokio::test]
    async fn earliest_reset_prefers_due_over_unstarted() {
        let pool = AccountPool::new();
        pool.set_rotation_strategy(AccountPoolRotationStrategy::EarliestReset);
        let idle = profile("idle", 0);
        let due = profile("due", 10);
        for account in [&idle, &due] {
            pool.register(
                account.clone(),
                test_auth_manager(&account.credential_home).await,
            )
            .expect("register account");
        }
        let now = Utc::now();
        pool.update_rate_limits(
            &idle.id,
            AccountRateLimits {
                primary: Some(AccountRateLimitWindow {
                    used_percent: 0.0,
                    resets_at: Some(now + chrono::Duration::hours(5)),
                    window_minutes: Some(300),
                }),
                ..AccountRateLimits::default()
            },
        )
        .expect("idle rate limits");
        pool.update_rate_limits(
            &due.id,
            AccountRateLimits {
                primary: Some(AccountRateLimitWindow {
                    used_percent: 90.0,
                    resets_at: Some(now - chrono::Duration::minutes(1)),
                    window_minutes: Some(300),
                }),
                ..AccountRateLimits::default()
            },
        )
        .expect("due rate limits");

        let lease = pool.lease().expect("due lease");
        assert_eq!(lease.profile().id, due.id);
    }

    #[tokio::test]
    async fn earliest_reset_prefers_soonest_rate_limit_window() {
        let pool = AccountPool::new();
        pool.set_rotation_strategy(AccountPoolRotationStrategy::EarliestReset);
        let first = profile("first", 10);
        let second = profile("second", 20);
        for account in [&first, &second] {
            pool.register(
                account.clone(),
                test_auth_manager(&account.credential_home).await,
            )
            .expect("register account");
        }
        let later = Utc::now() + chrono::Duration::hours(4);
        let sooner = Utc::now() + chrono::Duration::minutes(30);
        pool.update_rate_limits(
            &first.id,
            AccountRateLimits {
                primary: Some(AccountRateLimitWindow {
                    used_percent: 10.0,
                    resets_at: Some(later),
                    window_minutes: Some(300),
                }),
                ..AccountRateLimits::default()
            },
        )
        .expect("first rate limits");
        pool.update_rate_limits(
            &second.id,
            AccountRateLimits {
                primary: Some(AccountRateLimitWindow {
                    used_percent: 10.0,
                    resets_at: Some(sooner),
                    window_minutes: Some(300),
                }),
                ..AccountRateLimits::default()
            },
        )
        .expect("second rate limits");

        let lease = pool.lease().expect("earliest-reset lease");
        assert_eq!(lease.profile().id, second.id);
    }

    #[tokio::test]
    async fn earliest_reset_prefers_due_windows_then_priority() {
        let pool = AccountPool::new();
        pool.set_rotation_strategy(AccountPoolRotationStrategy::EarliestReset);
        let future = profile("future", 0);
        let due_later_priority = profile("due-later-priority", 20);
        let due_preferred = profile("due-preferred", 10);
        for account in [&future, &due_later_priority, &due_preferred] {
            pool.register(
                account.clone(),
                test_auth_manager(&account.credential_home).await,
            )
            .expect("register account");
        }
        let now = Utc::now();
        pool.update_rate_limits(
            &future.id,
            AccountRateLimits {
                primary: Some(AccountRateLimitWindow {
                    used_percent: 10.0,
                    resets_at: Some(now + chrono::Duration::minutes(30)),
                    window_minutes: Some(300),
                }),
                ..AccountRateLimits::default()
            },
        )
        .expect("future rate limits");
        for account in [&due_later_priority, &due_preferred] {
            pool.update_rate_limits(
                &account.id,
                AccountRateLimits {
                    primary: Some(AccountRateLimitWindow {
                        used_percent: 10.0,
                        resets_at: Some(now - chrono::Duration::minutes(1)),
                        window_minutes: Some(300),
                    }),
                    ..AccountRateLimits::default()
                },
            )
            .expect("due rate limits");
        }

        let lease = pool.lease().expect("due lease");
        assert_eq!(lease.profile().id, due_preferred.id);
    }

    #[tokio::test]
    async fn earliest_reset_prefers_known_future_window_over_unknown_quota() {
        let pool = AccountPool::new();
        pool.set_rotation_strategy(AccountPoolRotationStrategy::EarliestReset);
        let unknown = profile("unknown", 0);
        let future = profile("future", 10);
        for account in [&unknown, &future] {
            pool.register(
                account.clone(),
                test_auth_manager(&account.credential_home).await,
            )
            .expect("register account");
        }
        pool.update_rate_limits(
            &future.id,
            AccountRateLimits {
                primary: Some(AccountRateLimitWindow {
                    used_percent: 10.0,
                    resets_at: Some(Utc::now() + chrono::Duration::minutes(30)),
                    window_minutes: Some(300),
                }),
                ..AccountRateLimits::default()
            },
        )
        .expect("future rate limits");

        let lease = pool.lease().expect("known reset lease");
        assert_eq!(lease.profile().id, future.id);
    }

    #[tokio::test]
    async fn forced_automatic_selection_probes_due_quota_cooldown_once() {
        let pool = AccountPool::new();
        let due = profile("due", 10);
        let fallback = profile("fallback", 20);
        for account in [&due, &fallback] {
            pool.register(
                account.clone(),
                test_auth_manager(&account.credential_home).await,
            )
            .expect("register account");
        }
        pool.update_rate_limits(
            &due.id,
            AccountRateLimits {
                primary: Some(AccountRateLimitWindow {
                    used_percent: 90.0,
                    resets_at: Some(Utc::now() - chrono::Duration::minutes(1)),
                    window_minutes: Some(300),
                }),
                ..AccountRateLimits::default()
            },
        )
        .expect("due rate limits");
        let due_lease = pool.lease().expect("due initial lease");
        pool.mark_exhausted(&due_lease, Some(Utc::now() + chrono::Duration::hours(1)))
            .expect("cool down due account");
        assert_eq!(
            pool.lease().expect("normal fallback lease").profile().id,
            fallback.id
        );

        let forced = pool
            .force_activate_automatic()
            .expect("force automatic due reset");
        assert_eq!(forced.profile().id, due.id);
        assert!(pool.snapshots().into_iter().any(|snapshot| {
            snapshot.profile.id == due.id && snapshot.availability == AccountAvailability::Available
        }));
    }

    #[tokio::test]
    async fn forced_automatic_selection_never_bypasses_disabled_or_broken_auth() {
        let disabled_pool = AccountPool::new();
        let mut disabled = profile("disabled", 10);
        disabled.disabled = true;
        disabled_pool
            .register(
                disabled.clone(),
                test_auth_manager(&disabled.credential_home).await,
            )
            .expect("register disabled account");
        disabled_pool
            .update_rate_limits(
                &disabled.id,
                AccountRateLimits {
                    primary: Some(AccountRateLimitWindow {
                        used_percent: 90.0,
                        resets_at: Some(Utc::now() - chrono::Duration::minutes(1)),
                        window_minutes: Some(300),
                    }),
                    ..AccountRateLimits::default()
                },
            )
            .expect("disabled rate limits");
        assert!(matches!(
            disabled_pool.force_activate_automatic(),
            Err(AccountPoolError::NoEligibleAccount)
        ));

        let broken_pool = AccountPool::new();
        let broken = profile("broken", 10);
        broken_pool
            .register(
                broken.clone(),
                test_auth_manager(&broken.credential_home).await,
            )
            .expect("register broken account");
        broken_pool
            .update_rate_limits(
                &broken.id,
                AccountRateLimits {
                    primary: Some(AccountRateLimitWindow {
                        used_percent: 90.0,
                        resets_at: Some(Utc::now() - chrono::Duration::minutes(1)),
                        window_minutes: Some(300),
                    }),
                    ..AccountRateLimits::default()
                },
            )
            .expect("broken rate limits");
        let broken_lease = broken_pool.lease().expect("broken initial lease");
        broken_pool
            .mark_authentication_unavailable(&broken_lease, "expired credentials")
            .expect("mark broken auth");
        assert!(matches!(
            broken_pool.force_activate_automatic(),
            Err(AccountPoolError::NoEligibleAccount)
        ));
    }

    #[tokio::test]
    async fn activate_fill_first_returns_to_preferred_available_profile() {
        let pool = AccountPool::new();
        let first = profile("first", 10);
        let second = profile("second", 20);
        for account in [&first, &second] {
            pool.register(
                account.clone(),
                test_auth_manager(&account.credential_home).await,
            )
            .expect("register account");
        }
        pool.activate(&second.id).expect("activate second");
        let lease = pool.activate_fill_first().expect("activate fill-first");
        assert_eq!(lease.profile().id, first.id);
    }

    #[tokio::test]
    async fn force_activate_only_bypasses_quota_cooldown() {
        let pool = AccountPool::new();
        let first = profile("first", 10);
        pool.register(
            first.clone(),
            test_auth_manager(&first.credential_home).await,
        )
        .expect("register first");
        let lease = pool.lease().expect("initial lease");
        pool.mark_exhausted(&lease, None).expect("mark exhausted");
        assert!(matches!(
            pool.activate(&first.id),
            Err(AccountPoolError::ProfileUnavailable(_))
        ));
        let forced = pool.force_activate(&first.id).expect("force activate");
        assert_eq!(forced.profile().id, first.id);
    }

    #[tokio::test]
    async fn identity_lease_survives_full_pool_cooldown() {
        let pool = AccountPool::new();
        let first = profile("first", 10);
        let second = profile("second", 20);
        for account in [&first, &second] {
            pool.register(
                account.clone(),
                test_auth_manager(&account.credential_home).await,
            )
            .expect("register account");
        }
        let lease = pool.lease().expect("initial lease");
        pool.mark_exhausted(&lease, Some(Utc::now() + chrono::Duration::hours(1)))
            .expect("exhaust first");
        let backup = pool.lease().expect("backup lease");
        pool.mark_exhausted(&backup, Some(Utc::now() + chrono::Duration::hours(2)))
            .expect("exhaust second");
        assert!(matches!(
            pool.lease(),
            Err(AccountPoolError::NoEligibleAccount)
        ));
        let identity = pool.identity_lease().expect("identity while cooling down");
        assert!(
            identity.profile().id == first.id || identity.profile().id == second.id,
            "expected a stored profile for login status"
        );
    }

    #[tokio::test]
    async fn stale_failure_cannot_rotate_the_new_generation() {
        let pool = AccountPool::new();
        let first = profile("first", 10);
        let second = profile("second", 20);
        let third = profile("third", 30);
        for account in [&first, &second, &third] {
            pool.register(
                account.clone(),
                test_auth_manager(&account.credential_home).await,
            )
            .expect("register account");
        }

        let first_lease = pool.lease().expect("first lease");
        let second_lease = pool
            .mark_exhausted(&first_lease, None)
            .expect("first failover");
        let AccountAvailabilityMutation::Rebound(second_lease) = second_lease else {
            panic!("first failover must select the second account");
        };
        assert_eq!(second_lease.profile().id, second.id);

        let still_second = pool
            .mark_exhausted(&first_lease, None)
            .expect("late first failure is applied without rotating");
        match &still_second {
            AccountAvailabilityMutation::InactiveProfileUpdated {
                active: Some(active),
            }
            | AccountAvailabilityMutation::AlreadyUnavailable {
                active: Some(active),
            } => {
                assert_eq!(active.profile().id, second.id);
                assert_eq!(active.generation(), second_lease.generation());
            }
            other => panic!(
                "unexpected mutation after late first-lease failure: {}",
                match other {
                    AccountAvailabilityMutation::Rebound(_) => "Rebound",
                    AccountAvailabilityMutation::PoolExhausted => "PoolExhausted",
                    AccountAvailabilityMutation::StaleIgnored { .. } => "StaleIgnored",
                    AccountAvailabilityMutation::AlreadyUnavailable { .. } => "AlreadyUnavailable",
                    AccountAvailabilityMutation::InactiveProfileUpdated { .. } => {
                        "InactiveProfileUpdated"
                    }
                }
            ),
        }
    }

    #[tokio::test]
    async fn late_inactive_failure_updates_its_profile_without_rotating_active() {
        let pool = AccountPool::new();
        let first = profile("first", 10);
        let second = profile("second", 20);
        for account in [&first, &second] {
            pool.register(
                account.clone(),
                test_auth_manager(&account.credential_home).await,
            )
            .expect("register account");
        }

        let first_lease = pool.lease().expect("first lease");
        let second_lease = pool.activate(&second.id).expect("activate second");
        let second_generation = second_lease.generation();

        let outcome = pool
            .mark_exhausted(&first_lease, None)
            .expect("record late first failure");
        let AccountAvailabilityMutation::InactiveProfileUpdated {
            active: Some(active),
        } = outcome
        else {
            panic!("late first failure must not be reported as a rebound");
        };
        assert_eq!(
            (active.profile().id.clone(), active.generation()),
            (second.id.clone(), second_generation),
        );

        let snapshots = pool.snapshots();
        assert_eq!(
            snapshots
                .iter()
                .map(|snapshot| (
                    snapshot.profile.id.clone(),
                    snapshot.availability.clone(),
                    snapshot.is_active,
                ))
                .collect::<Vec<_>>(),
            vec![
                (
                    first.id,
                    AccountAvailability::Exhausted { resets_at: None },
                    false,
                ),
                (second.id, AccountAvailability::Available, true),
            ],
        );
        assert_eq!(
            pool.lease().expect("active lease").generation(),
            second_generation
        );
    }

    #[tokio::test]
    async fn stale_usage_limit_cannot_overwrite_or_exhaust_a_new_profile_generation() {
        let pool = AccountPool::new();
        let first = profile("first", 10);
        let second = profile("second", 20);
        for account in [&first, &second] {
            pool.register(
                account.clone(),
                test_auth_manager(&account.credential_home).await,
            )
            .expect("register account");
        }

        let stale_first_lease = pool.lease().expect("first lease");
        pool.activate(&second.id).expect("activate second");
        let current_first_lease = pool.activate(&first.id).expect("reactivate first");
        assert!(current_first_lease.generation() > stale_first_lease.generation());

        let outcome = pool
            .mark_exhausted_with_rate_limits(
                &stale_first_lease,
                /*resets_at*/ None,
                AccountRateLimits {
                    observed_at: Some(Utc::now()),
                    ..AccountRateLimits::default()
                },
            )
            .expect("ignore stale usage limit");
        assert!(matches!(
            outcome,
            AccountAvailabilityMutation::StaleIgnored { active: Some(_) }
        ));

        let first_snapshot = pool
            .snapshots()
            .into_iter()
            .find(|snapshot| snapshot.profile.id == first.id)
            .expect("first snapshot");
        assert_eq!(first_snapshot.rate_limits, AccountRateLimits::default());
        assert_eq!(first_snapshot.availability, AccountAvailability::Available);
        assert!(first_snapshot.is_active);
        assert_eq!(
            pool.lease().expect("current first lease").generation(),
            current_first_lease.generation(),
        );
    }

    #[tokio::test]
    async fn repeated_failure_from_the_same_generation_is_idempotent() {
        let pool = AccountPool::new();
        let first = profile("first", 10);
        let second = profile("second", 20);
        for account in [&first, &second] {
            pool.register(
                account.clone(),
                test_auth_manager(&account.credential_home).await,
            )
            .expect("register account");
        }

        let first_lease = pool.lease().expect("first lease");
        let first_outcome = pool
            .mark_exhausted(&first_lease, /*resets_at*/ None)
            .expect("first failure");
        let AccountAvailabilityMutation::Rebound(second_lease) = first_outcome else {
            panic!("first failure must select the second profile");
        };

        let repeated_outcome = pool
            .mark_exhausted(&first_lease, /*resets_at*/ None)
            .expect("repeated failure");
        let AccountAvailabilityMutation::AlreadyUnavailable {
            active: Some(active),
        } = repeated_outcome
        else {
            panic!("same-generation repeated failure must be idempotent");
        };
        assert_eq!(
            (active.profile().id.clone(), active.generation()),
            (second.id, second_lease.generation()),
        );
    }

    #[tokio::test]
    async fn permanent_auth_failure_is_not_downgraded_by_a_late_quota_failure() {
        let pool = AccountPool::new();
        let first = profile("first", 10);
        let second = profile("second", 20);
        for account in [&first, &second] {
            pool.register(
                account.clone(),
                test_auth_manager(&account.credential_home).await,
            )
            .expect("register account");
        }

        let first_lease = pool.lease().expect("first lease");
        assert!(matches!(
            pool.mark_authentication_unavailable(&first_lease, "refresh permanently failed")
                .expect("permanent auth failure"),
            AccountAvailabilityMutation::Rebound(_)
        ));
        assert!(matches!(
            pool.mark_exhausted(&first_lease, Some(Utc::now() + Duration::hours(1)))
                .expect("late quota failure"),
            AccountAvailabilityMutation::AlreadyUnavailable { active: Some(_) }
        ));

        let first_snapshot = pool
            .snapshots()
            .into_iter()
            .find(|snapshot| snapshot.profile.id == first.id)
            .expect("first snapshot");
        assert_eq!(
            first_snapshot.availability,
            AccountAvailability::AuthenticationUnavailable {
                reason: "refresh permanently failed".to_string(),
            },
        );
    }

    #[tokio::test]
    async fn repeated_exhaustion_updates_snapshot_without_shortening_cooldown() {
        let pool = AccountPool::new();
        let first = profile("first", 10);
        let second = profile("second", 20);
        for account in [&first, &second] {
            pool.register(
                account.clone(),
                test_auth_manager(&account.credential_home).await,
            )
            .expect("register account");
        }

        let first_lease = pool.lease().expect("first lease");
        let resets_at = Utc::now() + Duration::hours(2);
        let initial_limits = AccountRateLimits {
            primary: Some(AccountRateLimitWindow {
                used_percent: 90.0,
                resets_at: Some(resets_at),
                window_minutes: Some(300),
            }),
            observed_at: Some(Utc::now() - Duration::minutes(1)),
            ..AccountRateLimits::default()
        };
        assert!(matches!(
            pool.mark_exhausted_with_rate_limits(&first_lease, Some(resets_at), initial_limits,)
                .expect("first quota failure"),
            AccountAvailabilityMutation::Rebound(_)
        ));

        let updated_limits = AccountRateLimits {
            primary: Some(AccountRateLimitWindow {
                used_percent: 100.0,
                resets_at: Some(resets_at),
                window_minutes: Some(300),
            }),
            observed_at: Some(Utc::now()),
            ..AccountRateLimits::default()
        };
        assert!(matches!(
            pool.mark_exhausted_with_rate_limits(
                &first_lease,
                Some(resets_at - Duration::hours(1)),
                updated_limits.clone(),
            )
            .expect("repeated quota failure"),
            AccountAvailabilityMutation::InactiveProfileUpdated { active: Some(_) }
        ));

        let first_snapshot = pool
            .snapshots()
            .into_iter()
            .find(|snapshot| snapshot.profile.id == first.id)
            .expect("first snapshot");
        assert_eq!(
            (first_snapshot.availability, first_snapshot.rate_limits),
            (
                AccountAvailability::Exhausted {
                    resets_at: Some(resets_at),
                },
                updated_limits,
            ),
        );
    }

    #[tokio::test]
    async fn manually_disabled_active_account_is_reselected() {
        let pool = AccountPool::new();
        let first = profile("first", 10);
        let second = profile("second", 20);
        for account in [&first, &second] {
            pool.register(
                account.clone(),
                test_auth_manager(&account.credential_home).await,
            )
            .expect("register account");
        }

        let lease = pool.lease().expect("first lease");
        assert_eq!(lease.profile().id, first.id);
        pool.set_disabled(&first.id, true).expect("disable first");
        let next = pool.lease().expect("second lease");
        assert_eq!(next.profile().id, second.id);
        assert!(matches!(
            pool.mark_exhausted(&lease, None)
                .expect("late disabled-profile failure"),
            AccountAvailabilityMutation::StaleIgnored { active: Some(_) }
        ));
        assert_eq!(
            pool.lease().expect("second remains active").generation(),
            next.generation()
        );
    }

    #[tokio::test]
    async fn change_receiver_tracks_execution_and_status_mutations() {
        let pool = AccountPool::new();
        let mut changes = pool.change_receiver();
        let first = profile("first", 10);

        pool.register(
            first.clone(),
            test_auth_manager(&first.credential_home).await,
        )
        .expect("register first");
        assert!(changes.has_changed().expect("watch channel open"));
        let after_register = *changes.borrow_and_update();

        let lease = pool.lease().expect("activate first");
        assert!(changes.has_changed().expect("watch channel open"));
        let after_activation = *changes.borrow_and_update();
        assert!(after_activation > after_register);

        pool.update_rate_limits(
            &first.id,
            AccountRateLimits {
                primary: Some(AccountRateLimitWindow {
                    used_percent: 10.0,
                    resets_at: None,
                    window_minutes: Some(300),
                }),
                observed_at: Some(Utc::now()),
                ..AccountRateLimits::default()
            },
        )
        .expect("update rate limits");
        assert!(changes.has_changed().expect("watch channel open"));
        let after_rate_limit = *changes.borrow_and_update();
        assert!(after_rate_limit > after_activation);

        pool.mark_exhausted(&lease, None)
            .expect("mark exhausted without fallback");
        assert!(changes.has_changed().expect("watch channel open"));
        assert!(*changes.borrow_and_update() > after_rate_limit);
    }

    #[tokio::test]
    async fn manual_activate_blocks_return_to_preferred_until_automatic_mode_resumes() {
        let pool = AccountPool::new();
        pool.set_return_to_preferred(true);
        let first = profile("first", 10);
        let second = profile("second", 20);
        for account in [&first, &second] {
            pool.register(
                account.clone(),
                test_auth_manager(&account.credential_home).await,
            )
            .expect("register account");
        }

        let initial = pool.lease().expect("initial lease");
        assert_eq!(initial.profile().id, first.id);

        // Exhaust `first` briefly so failover moves to `second`, then let the cooldown expire
        // and call `snapshots()` so `pending_return_to_preferred` is latched before `activate()`.
        let fallback = pool
            .mark_exhausted(&initial, Some(Utc::now() + Duration::milliseconds(30)))
            .expect("exhaust first");
        let AccountAvailabilityMutation::Rebound(fallback) = fallback else {
            panic!("expected fallback lease");
        };
        assert_eq!(fallback.profile().id, second.id);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let _ = pool.snapshots();

        // User explicitly selects `second`: `lease()` must NOT immediately snap back to `first`.
        let manual = pool.activate(&second.id).expect("manual activate second");
        assert_eq!(manual.profile().id, second.id);
        assert!(pool.is_manual_selection());
        assert_eq!(
            pool.lease_for_new_turn()
                .expect("sticky manual lease")
                .profile()
                .id,
            second.id
        );

        // Even if another cooldown expires while manually pinned, `second` stays selected.
        let temp_first = pool
            .force_activate(&first.id)
            .expect("force activate first");
        let _ = pool
            .mark_exhausted(&temp_first, Some(Utc::now() + Duration::milliseconds(30)))
            .expect("exhaust first again");
        let manual_again = pool
            .force_activate(&second.id)
            .expect("force activate second");
        assert_eq!(manual_again.profile().id, second.id);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let _ = pool.snapshots();
        assert_eq!(
            pool.lease()
                .expect("manual force_activate stays sticky")
                .profile()
                .id,
            second.id
        );

        // Returning to automatic mode resumes normal preferred selection.
        let automatic = pool
            .activate_fill_first()
            .expect("resume automatic selection");
        assert!(!pool.is_manual_selection());
        assert_eq!(automatic.profile().id, first.id);
    }

    #[tokio::test]
    async fn smart_rotation_uses_expiring_weekly_quota_at_the_next_turn() {
        let pool = AccountPool::new();
        pool.set_rotation_strategy(AccountPoolRotationStrategy::Smart);
        let preferred = profile("preferred", 0);
        let later = profile("later", 5);
        let expiring = profile("expiring", 10);
        for account in [&preferred, &later, &expiring] {
            pool.register(
                account.clone(),
                test_auth_manager(&account.credential_home).await,
            )
            .expect("register account");
        }
        let started_at = Utc::now();
        let observe = |id: &AccountProfileId, used_percent: f64, resets_in: Duration| {
            pool.update_rate_limits(
                id,
                AccountRateLimits {
                    secondary: Some(AccountRateLimitWindow {
                        used_percent,
                        resets_at: Some(started_at + resets_in),
                        window_minutes: Some(10_080),
                    }),
                    observed_at: Some(Utc::now()),
                    ..Default::default()
                },
            )
            .expect("record quota");
        };
        let next_turn = || {
            pool.lease_for_new_turn()
                .expect("lease for a new turn")
                .profile()
                .id
                .clone()
        };
        observe(&preferred.id, 30.0, Duration::days(5));
        // Half a week of quota is not urgent three days before the reset.
        observe(&later.id, 50.0, Duration::days(3));
        assert_eq!(next_turn(), preferred.id);

        observe(&expiring.id, 50.0, Duration::hours(20));
        assert_eq!(pool.lease().expect("same turn").profile().id, preferred.id);
        assert_eq!(next_turn(), expiring.id);
        assert_eq!(next_turn(), expiring.id);

        // A manual choice always wins.
        pool.activate(&preferred.id).expect("manual selection");
        assert_eq!(next_turn(), preferred.id);
        pool.activate_fill_first()
            .expect("resume automatic selection");
        assert_eq!(next_turn(), expiring.id);

        // Once little is left to lose, new turns follow priority again.
        observe(&expiring.id, 93.0, Duration::hours(20));
        assert_eq!(pool.lease().expect("same turn").profile().id, expiring.id);
        assert_eq!(next_turn(), preferred.id);
    }

    #[tokio::test]
    async fn smart_rotation_reads_weekly_quota_from_the_primary_window() {
        let pool = AccountPool::new();
        let preferred = profile("preferred", 0);
        let expiring = profile("expiring", 10);
        for account in [&preferred, &expiring] {
            pool.register(
                account.clone(),
                test_auth_manager(&account.credential_home).await,
            )
            .expect("register account");
        }
        pool.update_rate_limits(
            &expiring.id,
            AccountRateLimits {
                primary: Some(AccountRateLimitWindow {
                    used_percent: 50.0,
                    resets_at: Some(Utc::now() + Duration::hours(20)),
                    window_minutes: Some(10_080),
                }),
                observed_at: Some(Utc::now()),
                ..Default::default()
            },
        )
        .expect("record quota");
        // Before the configured strategy is applied, startup follows priority.
        assert_eq!(pool.lease().expect("startup").profile().id, preferred.id);

        pool.set_rotation_strategy(AccountPoolRotationStrategy::Smart);
        assert_eq!(
            pool.lease_for_new_turn().expect("new turn").profile().id,
            expiring.id
        );
    }

    #[tokio::test]
    async fn smart_rotation_resumes_priority_after_a_restart_and_honors_history_owners() {
        let pool = AccountPool::new();
        let preferred = profile("preferred", 0);
        let other = profile("other", 10);
        for account in [&preferred, &other] {
            pool.register(
                account.clone(),
                test_auth_manager(&account.credential_home).await,
            )
            .expect("register account");
        }
        let next_turn = || {
            pool.lease_for_new_turn()
                .expect("new turn")
                .profile()
                .id
                .clone()
        };
        pool.restore_active_profile(&other.id, /*manual_selection*/ false)
            .expect("restore a temporary choice");
        pool.set_rotation_strategy(AccountPoolRotationStrategy::Smart);
        assert_eq!(next_turn(), preferred.id);

        assert!(pool.select_history_owner(&other.id));
        assert_eq!(pool.lease().expect("same turn").profile().id, other.id);
        assert_eq!(next_turn(), preferred.id);

        // A failover may spend expiring quota within one turn and leave nothing to mark it later.
        let lease = pool.lease().expect("same turn");
        pool.mark_exhausted(&lease, Some(Utc::now() + Duration::milliseconds(50)))
            .expect("fail over");
        assert_eq!(next_turn(), other.id);
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        assert_eq!(next_turn(), preferred.id);

        pool.activate(&preferred.id).expect("manual selection");
        assert!(!pool.select_history_owner(&other.id));
    }

    #[tokio::test]
    async fn smart_rotation_prefers_more_urgent_expiring_account_and_leaves_parked_accounts() {
        let pool = AccountPool::new();
        pool.set_rotation_strategy(AccountPoolRotationStrategy::Smart);
        let preferred = profile("preferred", 0);
        let soon = profile("soon", 10);
        let sooner = profile("sooner", 20);
        for account in [&preferred, &soon, &sooner] {
            pool.register(
                account.clone(),
                test_auth_manager(&account.credential_home).await,
            )
            .expect("register account");
        }
        let now = Utc::now();
        let observe_weekly = |id: &AccountProfileId, used_percent: f64, resets_in: Duration| {
            pool.update_rate_limits(
                id,
                AccountRateLimits {
                    secondary: Some(AccountRateLimitWindow {
                        used_percent,
                        resets_at: Some(now + resets_in),
                        window_minutes: Some(10_080),
                    }),
                    observed_at: Some(now),
                    ..Default::default()
                },
            )
            .expect("record quota");
        };
        observe_weekly(&preferred.id, 30.0, Duration::days(5));
        observe_weekly(&soon.id, 50.0, Duration::hours(20));
        assert_eq!(
            pool.lease_for_new_turn().expect("pick soon").profile().id,
            soon.id
        );

        // An account with an even closer weekly reset takes over at the next turn without
        // waiting for the currently active expiring account to drop below 10%.
        observe_weekly(&sooner.id, 50.0, Duration::hours(5));
        assert_eq!(
            pool.lease_for_new_turn().expect("pick sooner").profile().id,
            sooner.id
        );
        assert_eq!(
            pool.lease_for_new_turn()
                .expect("stay on sooner")
                .profile()
                .id,
            sooner.id
        );

        // If an expiring account is preemptively parked (e.g. 5h window near limit) and was used
        // as fallback, recovering free headroom on another account still takes over next turn.
        let sooner_lease = pool.lease().expect("sooner lease");
        pool.rotate_preemptively(&sooner_lease, now + Duration::hours(2))
            .expect("park sooner");
        let soon_lease = pool.lease().expect("soon lease");
        pool.rotate_preemptively(&soon_lease, now + Duration::hours(2))
            .expect("park soon");
        let preferred_lease = pool.lease().expect("preferred lease");
        pool.mark_exhausted(&preferred_lease, Some(now + Duration::milliseconds(50)))
            .expect("exhaust preferred to fall back to parked sooner");
        assert_eq!(pool.lease().expect("fallback").profile().id, sooner.id);

        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        assert_eq!(
            pool.lease_for_new_turn()
                .expect("leave parked expiring account for free headroom")
                .profile()
                .id,
            preferred.id
        );
    }

    #[tokio::test]
    async fn smart_rotation_ignores_stale_idle_weekly_and_daily_windows() {
        let pool = AccountPool::new();
        pool.set_rotation_strategy(AccountPoolRotationStrategy::Smart);
        let preferred = profile("preferred", 0);
        let stale_idle = profile("stale-idle", 10);
        let daily = profile("daily", 20);
        for account in [&preferred, &stale_idle, &daily] {
            pool.register(
                account.clone(),
                test_auth_manager(&account.credential_home).await,
            )
            .expect("register account");
        }
        let now = Utc::now();
        // A 0% window observed 5 days ago likely carried a sliding `observed_at + 7d` reset.
        pool.update_rate_limits(
            &stale_idle.id,
            AccountRateLimits {
                secondary: Some(AccountRateLimitWindow {
                    used_percent: 0.0,
                    resets_at: Some(now + Duration::hours(20)),
                    window_minutes: Some(10_080),
                }),
                observed_at: Some(now - Duration::days(5)),
                ..Default::default()
            },
        )
        .expect("record stale idle weekly");
        // A 24h daily window must not use the 48h weekly lead time.
        pool.update_rate_limits(
            &daily.id,
            AccountRateLimits {
                primary: Some(AccountRateLimitWindow {
                    used_percent: 20.0,
                    resets_at: Some(now + Duration::hours(20)),
                    window_minutes: Some(24 * 60),
                }),
                observed_at: Some(now),
                ..Default::default()
            },
        )
        .expect("record daily window");
        assert_eq!(
            pool.lease_for_new_turn()
                .expect("stay on preferred")
                .profile()
                .id,
            preferred.id
        );
    }

    #[tokio::test]
    async fn least_used_rotation_prefers_lowest_constraining_usage_and_guards_unknowns() {
        let pool = AccountPool::new();
        pool.set_rotation_strategy(AccountPoolRotationStrategy::LeastUsed);
        let heavy_weekly = profile("heavy_weekly", 10);
        let balanced = profile("balanced", 20);
        let unknown = profile("unknown", 5);
        for account in [&heavy_weekly, &balanced, &unknown] {
            pool.register(
                account.clone(),
                test_auth_manager(&account.credential_home).await,
            )
            .expect("register account");
        }

        let now = Utc::now();
        let initial_observed = now - Duration::minutes(50);
        // `heavy_weekly` resets its 5h window sooner and has higher priority,
        // but its weekly window is 92% consumed (`constraining = 92%`).
        pool.update_rate_limits(
            &heavy_weekly.id,
            AccountRateLimits {
                primary: Some(AccountRateLimitWindow {
                    used_percent: 10.0,
                    resets_at: Some(now + Duration::minutes(30)),
                    window_minutes: Some(300),
                }),
                secondary: Some(AccountRateLimitWindow {
                    used_percent: 92.0,
                    resets_at: Some(now + Duration::days(3)),
                    window_minutes: Some(10_080),
                }),
                observed_at: Some(initial_observed),
                window_observed_at: None,
                credits: None,
                spend_control_reached: None,
            },
        )
        .expect("update heavy_weekly");

        // `balanced` has 20% 5h and 15% weekly (`constraining = 20%`, 80% bottleneck headroom).
        pool.update_rate_limits(
            &balanced.id,
            AccountRateLimits {
                primary: Some(AccountRateLimitWindow {
                    used_percent: 20.0,
                    resets_at: Some(now + Duration::hours(4)),
                    window_minutes: Some(300),
                }),
                secondary: Some(AccountRateLimitWindow {
                    used_percent: 15.0,
                    resets_at: Some(now + Duration::days(5)),
                    window_minutes: Some(10_080),
                }),
                observed_at: Some(initial_observed),
                window_observed_at: None,
                credits: None,
                spend_control_reached: None,
            },
        )
        .expect("update balanced");

        // `balanced` beats `heavy_weekly` (20% < 92%) and `unknown` (None is never assumed 0%).
        let selected = pool.activate_fill_first().expect("select least_used");
        assert_eq!(selected.profile().id, balanced.id);

        // If `balanced` and `heavy_weekly` both reach 100% weekly in their current windows
        // (>30m ago), `unknown` is probed before the confirmed-100% windows.
        let stale_observed = now - Duration::minutes(45);
        for (id, primary_reset, secondary_reset) in [
            (
                &heavy_weekly.id,
                now + Duration::minutes(30),
                now + Duration::days(3),
            ),
            (
                &balanced.id,
                now + Duration::hours(4),
                now + Duration::days(5),
            ),
        ] {
            pool.update_rate_limits(
                id,
                AccountRateLimits {
                    primary: Some(AccountRateLimitWindow {
                        used_percent: 20.0,
                        resets_at: Some(primary_reset),
                        window_minutes: Some(300),
                    }),
                    secondary: Some(AccountRateLimitWindow {
                        used_percent: 100.0,
                        resets_at: Some(secondary_reset),
                        window_minutes: Some(10_080),
                    }),
                    observed_at: Some(stale_observed),
                    window_observed_at: None,
                    credits: None,
                    spend_control_reached: None,
                },
            )
            .expect("update stale 100% weekly");
        }

        let fallback = pool
            .activate_fill_first()
            .expect("select unknown before unreset 100% weekly");
        assert_eq!(fallback.profile().id, unknown.id);
    }

    #[tokio::test]
    async fn overage_credits_tier_fallback_and_toggle_and_failure_clearing() {
        let dir = tempfile::tempdir().expect("temp dir");
        let pool = AccountPool::new();
        let no_credits = profile("no-credits", 0);
        let with_credits = profile("with-credits", 1);
        let free_standby = profile("free-standby", 2);
        for p in [&no_credits, &with_credits, &free_standby] {
            pool.register(p.clone(), test_auth_manager(dir.path()).await)
                .expect("register");
        }

        let now = Utc::now();
        let reset = now + Duration::hours(4);
        let full_window = AccountRateLimitWindow {
            used_percent: 100.0,
            resets_at: Some(reset),
            window_minutes: Some(300),
        };
        pool.update_rate_limits(
            &no_credits.id,
            AccountRateLimits {
                primary: Some(full_window.clone()),
                secondary: None,
                observed_at: Some(now),
                window_observed_at: None,
                credits: Some(AccountCreditsSnapshot {
                    has_credits: false,
                    unlimited: false,
                    balance: None,
                }),
                spend_control_reached: Some(false),
            },
        )
        .expect("update no-credits");
        pool.update_rate_limits(
            &with_credits.id,
            AccountRateLimits {
                primary: Some(full_window),
                secondary: None,
                observed_at: Some(now),
                window_observed_at: None,
                credits: Some(AccountCreditsSnapshot {
                    has_credits: true,
                    unlimited: false,
                    balance: Some("15.00".into()),
                }),
                spend_control_reached: Some(false),
            },
        )
        .expect("update with-credits");
        pool.update_rate_limits(
            &free_standby.id,
            AccountRateLimits {
                primary: Some(AccountRateLimitWindow {
                    used_percent: 40.0,
                    resets_at: Some(reset),
                    window_minutes: Some(300),
                }),
                secondary: None,
                observed_at: Some(now),
                window_observed_at: None,
                credits: None,
                spend_control_reached: None,
            },
        )
        .expect("update free-standby");

        // Free headroom always wins over an overage-credits account.
        let free_lease = pool.lease().expect("lease free standby");
        assert_eq!(free_lease.profile().id, free_standby.id);

        // Once the free standby is exhausted, overage credits beat the 100% no-credits account
        // even though no-credits has higher priority (0 < 1).
        pool.mark_exhausted(&free_lease, Some(now + Duration::hours(2)))
            .expect("exhaust free standby");
        let credits_lease = pool.lease().expect("lease overage-credits account");
        assert_eq!(credits_lease.profile().id, with_credits.id);

        // Disabling `use_overage_credits` stops leasing the 100%-window credits account and falls
        // through to the non-credit account instead of spending paid credits.
        pool.set_use_overage_credits(false);
        let fallback_without_overage = pool.lease().expect("skip blocked overage account");
        assert_eq!(fallback_without_overage.profile().id, no_credits.id);

        // If the remaining non-credit account is also exhausted while `use_overage_credits` is off,
        // no account is leased rather than burning paid credits.
        pool.mark_exhausted(&fallback_without_overage, Some(reset))
            .expect("exhaust no-credits");
        assert_eq!(
            pool.lease().err(),
            Some(AccountPoolError::NoEligibleAccount)
        );

        // Re-enabling `use_overage_credits` restores leasing `with_credits`.
        pool.set_use_overage_credits(true);
        let credits_lease = pool.lease().expect("re-enabled overage credits");
        assert_eq!(credits_lease.profile().id, with_credits.id);

        // If any free account recovers while we are on paid credits, `lease()` immediately leaves
        // the overage-credits seat even if the recovered free account has a higher priority number.
        pool.reset_rate_limits(&free_standby.id)
            .expect("recover free standby");
        let returned_free = pool.lease().expect("return to recovered free seat");
        assert_eq!(returned_free.profile().id, free_standby.id);

        // Re-exhausting free standby returns to `with_credits`; an authoritative exhaustion refusal
        // clears stale optimistic `has_credits` on that profile.
        pool.mark_exhausted(&returned_free, Some(reset))
            .expect("re-exhaust free standby");
        let credits_lease = pool.lease().expect("back to overage credits");
        assert_eq!(credits_lease.profile().id, with_credits.id);
        pool.mark_exhausted(&credits_lease, Some(reset))
            .expect("exhaust overage credits");
        let exhausted_snapshot = pool
            .snapshots()
            .into_iter()
            .find(|s| s.profile.id == with_credits.id)
            .expect("snapshot");
        assert!(!exhausted_snapshot.rate_limits.has_usable_credits());
    }

    #[test]
    fn unreset_overage_window_remains_blocked_and_deprioritized_beyond_thirty_minutes() {
        let pool = AccountPool::new();
        let credits_seat = AccountProfile::new(
            AccountProfileId::new("acct-credits-stale").unwrap(),
            "acct-credits-stale".into(),
            /*priority*/ 0,
            Some("Credits Seat".into()),
        );
        let free_seat = AccountProfile::new(
            AccountProfileId::new("acct-free-seat").unwrap(),
            "acct-free-seat".into(),
            /*priority*/ 1,
            Some("Free Seat".into()),
        );
        for profile in [&credits_seat, &free_seat] {
            pool.register(
                profile.clone(),
                AuthManager::from_auth_for_testing(
                    crate::CodexAuth::create_dummy_chatgpt_auth_for_testing(),
                ),
            )
            .expect("register");
        }
        let now = Utc::now();
        let stale_observed = now - Duration::minutes(45);
        let future_reset = now + Duration::hours(4);
        pool.update_rate_limits(
            &credits_seat.id,
            AccountRateLimits {
                primary: Some(AccountRateLimitWindow {
                    used_percent: 100.0,
                    resets_at: Some(future_reset),
                    window_minutes: Some(300),
                }),
                secondary: None,
                observed_at: Some(stale_observed),
                window_observed_at: None,
                credits: Some(AccountCreditsSnapshot {
                    has_credits: true,
                    unlimited: false,
                    balance: Some("20.00".into()),
                }),
                spend_control_reached: Some(false),
            },
        )
        .expect("update credits seat");
        pool.update_rate_limits(
            &free_seat.id,
            AccountRateLimits {
                primary: Some(AccountRateLimitWindow {
                    used_percent: 30.0,
                    resets_at: Some(future_reset),
                    window_minutes: Some(300),
                }),
                secondary: None,
                observed_at: Some(now),
                window_observed_at: None,
                credits: None,
                spend_control_reached: None,
            },
        )
        .expect("update free seat");

        // Even 45 minutes after the 100% observation, the higher-priority credits seat must not
        // cut ahead of a free-quota seat while its backend reset is still in the future.
        let lease = pool.lease().expect("prefer free seat");
        assert_eq!(lease.profile().id, free_seat.id);

        // Once the free seat exhausts, disabling `use_overage_credits` must STILL block the
        // credits seat beyond 30 minutes rather than leaking paid credit spend.
        pool.mark_exhausted(&lease, Some(future_reset))
            .expect("exhaust free seat");
        pool.set_use_overage_credits(false);
        assert_eq!(
            pool.lease().err(),
            Some(AccountPoolError::NoEligibleAccount)
        );

        // Once the backend reset timestamp elapses, the window is no longer unreset and the seat
        // naturally recovers without manual intervention.
        let recovered_pool = AccountPool::new();
        recovered_pool
            .register(
                credits_seat.clone(),
                AuthManager::from_auth_for_testing(
                    crate::CodexAuth::create_dummy_chatgpt_auth_for_testing(),
                ),
            )
            .expect("register");
        recovered_pool.set_use_overage_credits(false);
        recovered_pool
            .update_rate_limits(
                &credits_seat.id,
                AccountRateLimits {
                    primary: Some(AccountRateLimitWindow {
                        used_percent: 100.0,
                        resets_at: Some(now - Duration::seconds(1)),
                        window_minutes: Some(300),
                    }),
                    secondary: None,
                    observed_at: Some(stale_observed),
                    window_observed_at: None,
                    credits: Some(AccountCreditsSnapshot {
                        has_credits: true,
                        unlimited: false,
                        balance: Some("20.00".into()),
                    }),
                    spend_control_reached: Some(false),
                },
            )
            .expect("update elapsed reset");
        assert_eq!(
            recovered_pool
                .lease()
                .expect("recovered after reset")
                .profile()
                .id,
            credits_seat.id
        );
    }

    #[tokio::test]
    async fn fill_first_returns_to_preferred_after_confirmed_reset_and_leaves_parked_at_turn_start()
    {
        let pool = AccountPool::new();
        pool.set_rotation_strategy(AccountPoolRotationStrategy::FillFirst);
        pool.set_return_to_preferred(true);
        let preferred = profile("preferred", 0);
        let backup = profile("backup", 10);
        for account in [&preferred, &backup] {
            pool.register(
                account.clone(),
                test_auth_manager(&account.credential_home).await,
            )
            .expect("register");
        }
        let now = Utc::now();
        let lease = pool.lease().expect("initial preferred");
        assert_eq!(lease.profile().id, preferred.id);
        pool.mark_exhausted(&lease, Some(now + Duration::hours(4)))
            .expect("exhaust preferred");
        assert_eq!(pool.lease().expect("backup active").profile().id, backup.id);

        // Confirmed reset-credit / probe recovery on `preferred` must latch preferred return.
        let reset_at = now + Duration::seconds(1);
        pool.apply_quota_reset_with_cutoff(
            &preferred.id,
            reset_at,
            reset_at,
            QuotaResetOrigin::Confirmed,
        )
        .expect("apply quota reset");
        assert_eq!(
            pool.lease_for_new_turn()
                .expect("return to preferred at next turn")
                .profile()
                .id,
            preferred.id
        );

        // Non-Smart strategies must also leave a PreemptivelyParked fallback for FreeHeadroom
        // at turn start even when return_to_preferred is false.
        pool.set_return_to_preferred(false);
        let pref_lease = pool.lease().expect("preferred");
        pool.rotate_preemptively(&pref_lease, now + Duration::hours(2))
            .expect("park preferred");
        let backup_lease = pool.lease().expect("backup");
        pool.mark_exhausted(&backup_lease, Some(now + Duration::milliseconds(50)))
            .expect("exhaust backup so parked preferred becomes fallback");
        assert_eq!(
            pool.lease().expect("parked fallback").profile().id,
            preferred.id
        );
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        assert_eq!(
            pool.lease_for_new_turn()
                .expect("leave parked account for recovered free headroom")
                .profile()
                .id,
            backup.id
        );
    }

    #[tokio::test]
    async fn select_history_owner_skips_overage_blocked_owner() {
        let pool = AccountPool::new();
        pool.set_use_overage_credits(false);
        let owner = profile("owner", 0);
        let backup = profile("backup", 10);
        for account in [&owner, &backup] {
            pool.register(
                account.clone(),
                test_auth_manager(&account.credential_home).await,
            )
            .expect("register");
        }
        let now = Utc::now();
        pool.update_rate_limits(
            &owner.id,
            AccountRateLimits {
                primary: Some(AccountRateLimitWindow {
                    used_percent: 100.0,
                    resets_at: Some(now + Duration::hours(2)),
                    window_minutes: Some(300),
                }),
                observed_at: Some(now - Duration::hours(1)),
                credits: Some(AccountCreditsSnapshot {
                    has_credits: true,
                    unlimited: false,
                    balance: Some("10.00".into()),
                }),
                spend_control_reached: Some(false),
                ..Default::default()
            },
        )
        .expect("update owner limits");
        assert_eq!(pool.lease().expect("backup active").profile().id, backup.id);
        assert!(
            !pool.select_history_owner(&owner.id),
            "overage-blocked owner must not be selected and then immediately evicted"
        );
        assert_eq!(pool.active_profile_id(), Some(backup.id));
    }
}
