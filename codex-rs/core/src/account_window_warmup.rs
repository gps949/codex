//! Identity-preserving primary (5h) window warmup for standby account-pool profiles.
//!
//! ChatGPT's 5h window does not start ticking while usage stays at 0%. Under `fill_first`,
//! backup accounts can sit idle indefinitely until failover. Every few minutes this task
//! picks one standby whose 5h window is still unused and sends one Codex-shaped Responses
//! turn with that profile's own AuthManager. It does not call `activate` / `lease`, so the
//! active execution identity and prompt cache stay put.
//!
//! A pass lists models through the same `ModelsManager` path as the session
//! picker and `codex debug models` (`GET /models`, cache then network). It then
//! posts one turn with a ChatGPT-capable slug from that catalog, using the
//! same tool harness a session would advertise (`exec`/`wait` for
//! `code_mode_only` models). The stream is drained until `Completed` — aborting
//! on the first tool call cancels billing. Unknown or reserved slugs are never
//! posted. If the API rejects the first slug as unusable, the same pass tries
//! the catalog default once. `/models` is existence/source of truth, not a
//! ChatGPT allowlist — gpt-5.2 still appears there. Every attempt is shared with
//! other processes so unsuccessful standbys do not starve later candidates or
//! consume quota repeatedly while the backend is still publishing usage.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use chrono::DateTime;
use chrono::Utc;
use codex_backend_client::Client as BackendClient;
use codex_login::AccountPool;
use codex_login::AccountProfileId;
use codex_login::AccountRateLimitWindow;
use codex_login::AccountRateLimits;
use codex_login::AccountRuntimeStateStore;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_login::WindowWarmupDebugKind;
use codex_login::WindowWarmupObservation;
use codex_login::WindowWarmupOutcome;
use codex_login::record_window_warmup_debug;
use codex_otel::SessionTelemetry;
use codex_protocol::ThreadId;
use codex_protocol::protocol::RateLimitSnapshot;
use codex_protocol::protocol::RateLimitWindow;
use codex_protocol::protocol::SessionSource;
use tokio::sync::Notify;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::debug;
use tracing::warn;

use crate::account_window_warmup_request::WarmupStreamEvidence;
use crate::account_window_warmup_request::stream_warmup_turn;
use crate::account_window_warmup_request::warmup_prompt;
use crate::account_window_warmup_request::warmup_responses_metadata;
use crate::client::ModelClient;
use crate::client::agent_identity_auth_policy;
use crate::config::Config;
use crate::resolve_installation_id;

#[path = "account_window_warmup_guard.rs"]
pub(crate) mod guard;

#[path = "account_window_warmup_execution.rs"]
mod execution;
#[path = "account_window_warmup_quota.rs"]
pub(crate) mod quota;
use execution::confirm_profile;
use execution::profile_allows_generation;
#[cfg(test)]
use execution::warm_profile;
use execution::warm_profile_with_guard;

/// Full Codex instructions + tools take longer than the old toy prompt.
const PER_PROFILE_TIMEOUT: Duration = Duration::from_secs(90);
const PER_PASS_TIMEOUT: Duration = Duration::from_secs(120);
const GET_REFRESH_TIMEOUT: Duration = Duration::from_secs(8);
/// Cold-idle Responses headers usually still show 0%. Poll accounts usage a few times before
/// declaring NOOP so lagging GETs do not produce false "warmup retry" loops.
const GET_VERIFY_DELAYS_SECS: &[u64] = &[0, 1, 2, 4, 8];
const URGENT_WARMUP_INTERVAL: Duration = Duration::from_secs(5 * 60);
const STANDBY_QUOTA_STALE_AFTER_MINUTES: i64 = 10;
const STANDBY_QUOTA_REFRESH_DEBOUNCE: Duration = Duration::from_secs(5 * 60);
/// Give quota probes a moment to land, then start warming — do not wait a full interval.
pub(crate) const INITIAL_WARMUP_SETTLE: Duration = Duration::from_secs(30);

static STANDBY_QUOTA_REFRESH_ATTEMPTS: LazyLock<
    Mutex<HashMap<(PathBuf, AccountProfileId), Instant>>,
> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// Use the process originator (same header as interactive turns). A made-up warmup
/// originator is not first-party and can be rejected independently of ChatGPT bearer auth.
fn warmup_originator() -> String {
    codex_login::default_client::originator().value
}

fn urgent_active_usage_percent(preemptive_switch_percent: Option<f64>) -> Option<f64> {
    preemptive_switch_percent
        .filter(|percent| percent.is_finite())
        .map(|percent| (percent - 15.0).max(75.0))
}

/// Spawns the periodic standby-window warmup loop. The caller owns the handle and may abort it.
pub(crate) fn spawn_window_warmup_task(
    pool: Arc<AccountPool>,
    mut config_rx: watch::Receiver<Config>,
    requested: Arc<Notify>,
) -> JoinHandle<()> {
    record_window_warmup_debug(WindowWarmupDebugKind::TaskSpawned);
    tokio::spawn(async move {
        let initial_deadline = tokio::time::Instant::now() + INITIAL_WARMUP_SETTLE;
        let mut last_pass = None;
        let mut pool_changes = pool.change_receiver();
        loop {
            let _ = pool_changes.borrow_and_update();
            let config = config_rx.borrow_and_update().clone();
            let urgent_threshold = urgent_active_usage_percent(
                config.account_pool.effective_preemptive_switch_percent(),
            );
            let needs_urgent_pass = pool.needs_urgent_window_warmup(urgent_threshold)
                || !pool
                    .stale_standby_quota_refresh_candidates(
                        chrono::Duration::minutes(STANDBY_QUOTA_STALE_AFTER_MINUTES),
                        urgent_threshold.unwrap_or(80.0),
                        /*max_candidates*/ 1,
                    )
                    .is_empty();
            let sleep_for = if needs_urgent_pass {
                URGENT_WARMUP_INTERVAL.min(config.account_pool.effective_window_warmup_interval())
            } else {
                config.account_pool.effective_window_warmup_interval()
            };
            let deadline =
                last_pass.map_or(initial_deadline, |completed_at| completed_at + sleep_for);
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => {}
                _ = requested.notified() => {}
                changed = config_rx.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    continue;
                }
                changed = pool_changes.changed(), if !needs_urgent_pass => {
                    if changed.is_err() {
                        return;
                    }
                    continue;
                }
            }
            let config = config_rx.borrow_and_update().clone();
            if !config.account_pool.effective_window_warmup() {
                record_window_warmup_debug(WindowWarmupDebugKind::WarmupDisabled);
                return;
            }
            if let Err(error) = run_warmup_pass(&pool, &config).await {
                debug!(error = %error, "account window warmup pass failed");
                record_window_warmup_debug(WindowWarmupDebugKind::PassFailed {
                    error: error.to_string(),
                });
            }
            last_pass = Some(tokio::time::Instant::now());
        }
    })
}

#[derive(Debug)]
enum WarmupAttemptOutcome {
    Started,
    Unconfirmed,
    Failed,
    SkippedNoAuth,
    SkippedNotEligible,
}

pub(crate) async fn run_warmup_pass(pool: &AccountPool, config: &Config) -> anyhow::Result<()> {
    if !config.account_pool.effective_window_warmup()
        || codex_login::AccountPoolRuntime::is_home_suspended(&config.codex_home)
    {
        record_window_warmup_debug(WindowWarmupDebugKind::WarmupDisabled);
        return Ok(());
    }
    record_window_warmup_debug(WindowWarmupDebugKind::PassBegin);
    let store = AccountRuntimeStateStore::new(config.codex_home.to_path_buf());
    let Some(_lock) = store.try_lock_window_warmup()? else {
        record_window_warmup_debug(WindowWarmupDebugKind::PassBusy);
        return Ok(());
    };
    if codex_login::AccountPoolRuntime::is_home_suspended(&config.codex_home) {
        return Ok(());
    }
    // Import shared observations without changing the foreground execution selection.
    store.apply_window_warmup_to_pool(pool)?;
    refresh_stale_standby_quotas(pool, config, &store).await;
    let mut profile_id = None;
    for candidate in pool.window_warmup_candidates() {
        if profile_allows_generation(pool, config, &candidate)? {
            profile_id = Some(candidate);
            break;
        }
    }
    let Some(profile_id) = profile_id else {
        // Finish warming new standbys before polling uncertain prior requests. Polls rotate
        // independently and never extend the original request's duplicate-protection deadline.
        static NEXT_CONFIRMATION: AtomicUsize = AtomicUsize::new(0);
        let candidates = pool.window_warmup_confirmation_candidates();
        if !candidates.is_empty() {
            let index = NEXT_CONFIRMATION.fetch_add(1, Ordering::Relaxed) % candidates.len();
            let profile_id = &candidates[index];
            if let Some((_, manager)) = pool
                .auth_managers()
                .into_iter()
                .find(|(id, _)| id == profile_id)
            {
                tokio::time::timeout(
                    PER_PASS_TIMEOUT,
                    confirm_profile(pool, config, profile_id, manager),
                )
                .await??;
                if let Some(snapshot) = pool
                    .snapshots()
                    .into_iter()
                    .find(|snapshot| &snapshot.profile.id == profile_id)
                {
                    store.record_rate_limits(profile_id, snapshot.rate_limits)?;
                    if let Some(observation) = snapshot.window_warmup {
                        store.record_window_warmup(profile_id, observation)?;
                    }
                }
                return Ok(());
            }
        }
        record_window_warmup_debug(WindowWarmupDebugKind::PassNoCandidate);
        return Ok(());
    };
    let Some((_, auth_manager)) = pool
        .auth_managers()
        .into_iter()
        .find(|(id, _)| id == &profile_id)
    else {
        return Ok(());
    };
    let attempted_at = Utc::now();
    let consecutive_failures = pool
        .snapshots()
        .into_iter()
        .find(|snapshot| snapshot.profile.id == profile_id)
        .and_then(|snapshot| snapshot.window_warmup)
        .map_or(1, |observation| {
            observation.consecutive_failures.saturating_add(1)
        });
    let retry_minutes = (5_i64 * (1_i64 << consecutive_failures.saturating_sub(1).min(4))).min(60);
    let request_guard = Arc::new(guard::WarmupRequestGuard::new(
        store.clone(),
        profile_id.clone(),
        attempted_at,
    ));

    let result = match tokio::time::timeout(
        PER_PASS_TIMEOUT,
        warm_profile_with_guard(
            pool,
            config,
            &profile_id,
            auth_manager,
            Arc::clone(&request_guard),
        ),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => {
            record_window_warmup_debug(WindowWarmupDebugKind::RequestTimeout {
                profile_id: profile_id.to_string(),
            });
            Ok(if request_guard.may_have_been_sent() {
                WarmupAttemptOutcome::Unconfirmed
            } else {
                WarmupAttemptOutcome::Failed
            })
        }
    };
    let (outcome, retry_after, failures) = match &result {
        Ok(WarmupAttemptOutcome::Started) => (WindowWarmupOutcome::Succeeded, None, 0),
        Ok(WarmupAttemptOutcome::Unconfirmed) => (
            WindowWarmupOutcome::Failed,
            // Completion proves that a generating request already ran. Rounded or delayed
            // 0% usage is not grounds to spend quota again every few minutes. Keep the
            // start unconfirmed, but share one full-window retry deadline across processes.
            Some(attempted_at + chrono::Duration::hours(5)),
            0,
        ),
        Ok(WarmupAttemptOutcome::SkippedNoAuth) => (
            WindowWarmupOutcome::SkippedNoAuth,
            Some(Utc::now() + chrono::Duration::minutes(10)),
            0,
        ),
        Ok(WarmupAttemptOutcome::Failed) | Err(_) => (
            WindowWarmupOutcome::Failed,
            Some(Utc::now() + chrono::Duration::minutes(retry_minutes)),
            consecutive_failures,
        ),
        Ok(WarmupAttemptOutcome::SkippedNotEligible) => (
            WindowWarmupOutcome::Failed,
            Some(Utc::now() + chrono::Duration::minutes(5)),
            0,
        ),
    };
    let observation = if matches!(&result, Ok(WarmupAttemptOutcome::Unconfirmed)) {
        WindowWarmupObservation::unconfirmed(attempted_at)
    } else {
        WindowWarmupObservation::current(outcome, attempted_at, retry_after, failures)
    };
    pool.record_window_warmup(&profile_id, observation)?;
    if let Some(snapshot) = pool
        .snapshots()
        .into_iter()
        .find(|snapshot| snapshot.profile.id == profile_id)
    {
        store.record_rate_limits(&profile_id, snapshot.rate_limits)?;
        if let Some(observation) = snapshot.window_warmup {
            // Applying already-arrived quota can promote an uncertain result to confirmed.
            // Publish the actual phase instead of overwriting it with the pre-merge result.
            store.record_window_warmup(&profile_id, observation)?;
        }
    }
    result.map(|_| ())
}

async fn refresh_stale_standby_quotas(
    pool: &AccountPool,
    config: &Config,
    store: &AccountRuntimeStateStore,
) {
    let urgent_threshold =
        urgent_active_usage_percent(config.account_pool.effective_preemptive_switch_percent())
            .unwrap_or(80.0);
    let warmup_candidates = pool.window_warmup_candidates();
    let max_refresh = 2usize;
    let candidates: Vec<AccountProfileId> = pool
        .stale_standby_quota_refresh_candidates(
            chrono::Duration::minutes(STANDBY_QUOTA_STALE_AFTER_MINUTES),
            urgent_threshold,
            max_refresh.saturating_add(warmup_candidates.len()),
        )
        .into_iter()
        .filter(|id| !warmup_candidates.contains(id))
        .take(max_refresh)
        .collect();
    if candidates.is_empty() {
        return;
    }
    let managers: HashMap<_, _> = pool.auth_managers().into_iter().collect();
    let home = config.codex_home.to_path_buf();
    for profile_id in candidates {
        if codex_login::AccountPoolRuntime::is_home_suspended(&config.codex_home) {
            return;
        }
        {
            let mut attempts = STANDBY_QUOTA_REFRESH_ATTEMPTS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let now = Instant::now();
            attempts.retain(|_, ts| now.saturating_duration_since(*ts) < Duration::from_secs(3600));
            let key = (home.clone(), profile_id.clone());
            if attempts.get(&key).is_some_and(|last| {
                now.saturating_duration_since(*last) < STANDBY_QUOTA_REFRESH_DEBOUNCE
            }) {
                continue;
            }
            attempts.insert(key, now);
        }
        let Some(manager) = managers.get(&profile_id) else {
            continue;
        };
        manager.reload().await;
        let Some((auth, mut factory)) = manager
            .auth_with_http_client_factory()
            .await
            .filter(|(auth, _)| auth.is_chatgpt_auth())
        else {
            continue;
        };
        let mut base_url = config.chatgpt_base_url.clone();
        if let Ok(Some(clients)) = manager.maintenance_clients(&auth).await {
            factory = clients.http_client_factory;
            base_url = clients.chatgpt_base_url;
        }
        let probe = store
            .capture_quota_probe(pool, &profile_id, &auth)
            .ok()
            .flatten();
        let client = BackendClient::from_auth(base_url, &auth, factory);
        let observed_at = Utc::now();
        let Ok(Ok(observed)) = tokio::time::timeout(
            GET_REFRESH_TIMEOUT,
            client.get_rate_limits_with_reset_credits(),
        )
        .await
        else {
            continue;
        };
        manager.reload().await;
        if !manager
            .auth_cached()
            .as_ref()
            .is_some_and(|current| quota::same_warmup_identity(&auth, current))
        {
            continue;
        }
        if observed
            .account_id
            .as_ref()
            .is_some_and(|id| Some(id) != auth.get_account_id().as_ref())
            || observed
                .user_id
                .as_ref()
                .is_some_and(|id| Some(id) != auth.get_chatgpt_user_id().as_ref())
        {
            continue;
        }
        if let Some(probe) = probe {
            let _ = store.reconcile_quota_probe(
                pool,
                probe,
                codex_login::AccountQuotaEvidence {
                    rate_limits: &observed.rate_limits,
                    ordinary_usage_allowed: observed.ordinary_usage_allowed,
                    account_id: observed.account_id.as_deref(),
                    user_id: observed.user_id.as_deref(),
                    allow_overage_credits: false,
                },
            );
        }
        if let Some(snapshot) = observed
            .rate_limits
            .iter()
            .find(|snapshot| snapshot.limit_id.as_deref() == Some("codex"))
            .or_else(|| {
                observed
                    .rate_limits
                    .iter()
                    .find(|snapshot| snapshot.limit_id.is_none())
            })
        {
            let limits = AccountRateLimits {
                observed_at: Some(observed_at),
                ..quota::convert_rate_limits(snapshot)
            };
            if pool.update_rate_limits(&profile_id, limits).is_ok()
                && let Some(updated) = pool
                    .snapshots()
                    .into_iter()
                    .find(|item| item.profile.id == profile_id)
            {
                let _ = store.record_rate_limits(&profile_id, updated.rate_limits);
            }
        }
    }
}

#[cfg(test)]
#[path = "account_window_warmup_tests.rs"]
mod tests;
