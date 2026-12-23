use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use crate::account_credit_expiry_reminders::AccountCreditExpiryReminders;
use crate::account_window_warmup::spawn_window_warmup_task;
use crate::config::Config;
use crate::execution_request_auth::ExecutionRequestAuth;
use crate::reset_credit_singleflight::ResetCreditRescueAttempt;
use crate::reset_credit_singleflight::ResetCreditRescueAttemptKey;
use crate::reset_credit_singleflight::ResetCreditRescueSingleflight;
use chrono::DateTime;
use chrono::Utc;
use codex_login::AccountAvailability;
use codex_login::AccountAvailabilityMutation;
use codex_login::AccountCreditsSnapshot;
use codex_login::AccountLease;
use codex_login::AccountPool;
use codex_login::AccountPoolError;
use codex_login::AccountPoolRuntime;
use codex_login::AccountPoolRuntimeError;
use codex_login::AccountProfileId;
use codex_login::AccountProfileStore;
use codex_login::AccountRateLimitWindow;
use codex_login::AccountRateLimits;
use codex_login::AuthManager;
use codex_login::WindowWarmupDebugKind;
use codex_login::record_window_warmup_debug;
use codex_model_provider_info::ModelProviderInfo;
use codex_model_provider_info::OPENAI_PROVIDER_ID;
use codex_protocol::auth::AuthMode;
use codex_protocol::protocol::RateLimitSnapshot;
use codex_protocol::protocol::RateLimitWindow;
use tokio::sync::OnceCell;
use tokio::sync::watch;
use tokio::task::JoinHandle;

#[path = "account_pool_recovery_coordinator.rs"]
pub(crate) mod recovery_coordinator;
use recovery_coordinator::RecoveryProbeCoordinator;

/// Process-local registry that preserves one execution-auth coordinator for every live AuthManager.
///
/// This deliberately keys by Arc allocation identity rather than account id: before pooled auth is
/// installed an AuthManager may not have a resolved ChatGPT account yet, and callers that supply a
/// distinct AuthManager must keep their auth lifecycle isolated. The registry intentionally owns
/// a strong process-lifetime reference: the coordinator in turn owns the AuthManager, so pointer
/// identity cannot be recycled while the process is alive and scheduler state survives between turns.
static EXECUTION_AUTH_REGISTRY: OnceLock<StdMutex<HashMap<usize, Arc<ExecutionAuth>>>> =
    OnceLock::new();

/// Process/session-facing authentication facade for inference execution.
///
/// The logical Codex thread, app-server and local state stay account-independent. Every concrete
/// model client/request instead captures an immutable [`ExecutionAuthLease`]. Switching accounts
/// never mutates the AuthManager underneath an already account-bound ModelClient.
///
/// Construction is synchronous so existing ThreadManager creation sites do not need to become
/// async. Native account pooling is installed lazily from the resolved Config when the first
/// session starts. Sessions that already share the same AuthManager automatically share this
/// coordinator through [`Self::shared`], so root threads and subagents do not need another plumbing
/// field just for multi-account execution.
pub(crate) struct ExecutionAuth {
    legacy_manager: Arc<AuthManager>,
    runtime: OnceCell<Arc<AccountPoolRuntime>>,
    change_tx: watch::Sender<u64>,
    reset_credit_rescue_attempt: ResetCreditRescueSingleflight,
    pub(crate) recovery_probes: RecoveryProbeCoordinator,
    pub(crate) credit_expiry_reminders: OnceLock<Arc<AccountCreditExpiryReminders>>,
    window_warmup_task: StdMutex<Option<WindowWarmupTask>>,
    pool_suspended: AtomicBool,
}

struct WindowWarmupTask {
    handle: JoinHandle<()>,
    config_tx: watch::Sender<Config>,
    requested: Arc<tokio::sync::Notify>,
}

/// Private outcome of one lazy pool-install attempt. `NotConfigured` keeps the cell empty so a
/// manifest created later (for example by `codex account add`) is picked up without a restart.
enum RuntimeInitError {
    NotConfigured,
    Failed(AccountPoolRuntimeError),
}

/// Authentication mode selected for one turn after applying provider and credential policy.
pub(crate) enum ExecutionAuthMode {
    Stock,
    Pooled(Arc<AccountPoolRuntime>),
}

impl ExecutionAuthMode {
    pub(crate) fn multi_account_enabled(&self) -> bool {
        match self {
            Self::Stock => false,
            Self::Pooled(runtime) => {
                !runtime.is_suspended() && runtime.pool().snapshots().len() > 1
            }
        }
    }

    pub(crate) fn capture_binding(&self) -> Result<ExecutionAuthBinding, AccountPoolError> {
        match self {
            Self::Stock => Ok(ExecutionAuthBinding::Stock),
            Self::Pooled(runtime) if runtime.is_suspended() => {
                Err(AccountPoolError::NoEligibleAccount)
            }
            Self::Pooled(runtime) => runtime
                .pool()
                .lease()
                .map(ExecutionAuthLease::from_account_lease)
                .map(ExecutionAuthBinding::Pooled),
        }
    }

    pub(crate) fn is_pooled(&self) -> bool {
        matches!(self, Self::Pooled(_))
    }
}

/// Authentication binding captured at one inference request boundary.
#[derive(Clone)]
pub(crate) enum ExecutionAuthBinding {
    Stock,
    Pooled(ExecutionAuthLease),
}

impl ExecutionAuthBinding {
    pub(crate) fn request_auth(&self) -> Option<ExecutionRequestAuth> {
        match self {
            Self::Stock => None,
            Self::Pooled(lease) => Some(lease.request_auth()),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PoolEligibility {
    Eligible,
    Ineligible,
}

/// Immutable execution identity captured by one account-bound model client/request path.
#[derive(Clone)]
pub(crate) struct ExecutionAuthLease {
    account: Option<AccountLease>,
    auth_manager: Arc<AuthManager>,
}

/// A preemptive rotation lacking an authoritative reset timestamp re-probes the parked account
/// after this delay, mirroring the hard-failure reprobe policy in the failover coordinator.
const PREEMPTIVE_UNKNOWN_RESET_REPROBE_DELAY: chrono::Duration = chrono::Duration::minutes(10);

impl std::fmt::Debug for ExecutionAuthLease {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ExecutionAuthLease")
            .field("profile_id", &self.profile_id())
            .field("generation", &self.generation())
            .finish_non_exhaustive()
    }
}

impl ExecutionAuth {
    /// Returns the process-local execution coordinator associated with this exact AuthManager.
    ///
    /// Existing Codex ownership already propagates an AuthManager from a root session to its
    /// descendants. Reusing that identity here therefore gives the whole thread tree one account
    /// pool without changing ThreadManager/SessionSpawnArgs APIs. A caller that intentionally uses
    /// a different AuthManager receives an independent coordinator and keeps legacy behavior.
    pub(crate) fn shared(legacy_manager: Arc<AuthManager>) -> Arc<Self> {
        let key = Arc::as_ptr(&legacy_manager) as usize;
        let registry = EXECUTION_AUTH_REGISTRY.get_or_init(|| StdMutex::new(HashMap::new()));
        let mut registry = registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        if let Some(existing) = registry.get(&key) {
            return Arc::clone(existing);
        }

        let coordinator = Arc::new(Self::legacy(legacy_manager));
        registry.insert(key, Arc::clone(&coordinator));
        coordinator
    }

    pub(crate) fn legacy(legacy_manager: Arc<AuthManager>) -> Self {
        let (change_tx, _change_rx) = watch::channel(0);
        Self {
            legacy_manager,
            runtime: OnceCell::new(),
            change_tx,
            reset_credit_rescue_attempt: ResetCreditRescueSingleflight::default(),
            recovery_probes: RecoveryProbeCoordinator::default(),
            credit_expiry_reminders: OnceLock::new(),
            window_warmup_task: StdMutex::new(None),
            pool_suspended: AtomicBool::new(false),
        }
    }

    /// Resolves stock versus pooled authentication for one turn.
    ///
    /// Provider and credential gating happens before the account manifest is inspected, so custom,
    /// API-key, Bedrock, workload-identity, and host-supplied auth paths retain stock behavior even
    /// when a ChatGPT account manifest exists in the shared Codex home.
    pub(crate) async fn mode_for_turn(
        &self,
        config: &Config,
        provider: &ModelProviderInfo,
    ) -> Result<ExecutionAuthMode, AccountPoolRuntimeError> {
        if pool_eligibility(
            &config.model_provider_id,
            provider,
            self.legacy_manager.get_api_auth_mode(),
            self.legacy_manager.is_workload_identity_selected(),
        ) == PoolEligibility::Ineligible
        {
            return Ok(ExecutionAuthMode::Stock);
        }

        if AccountPoolRuntime::is_home_suspended(&config.codex_home) {
            self.pool_suspended.store(true, Ordering::Release);
            self.legacy_manager.suspend_pool_auth();
            self.stop_window_warmup_task();
            if let Some(runtime) = self.runtime.get() {
                runtime.suspend_for_logout().await?;
            }
            return Ok(ExecutionAuthMode::Stock);
        }
        if let Some(runtime) = self.runtime.get()
            && runtime.is_suspended()
        {
            // Removing the shared marker is explicit user intent from another process.
            runtime.resume().await?;
        }
        self.pool_suspended.store(false, Ordering::Release);
        self.legacy_manager.resume_pool_auth();

        self.install_runtime_from_config(config).await?;
        Ok(match self.runtime() {
            Some(runtime) => ExecutionAuthMode::Pooled(runtime),
            None => ExecutionAuthMode::Stock,
        })
    }

    /// Returns whether startup auth/WebSocket prewarm must wait for per-thread pool preflight.
    ///
    /// This is intentionally a side-effect-free manifest probe. Installing the pool here would
    /// resolve managed credentials before resumed history is available for ownership inspection.
    pub(crate) fn should_skip_startup_prewarm(
        &self,
        config: &Config,
        provider: &ModelProviderInfo,
    ) -> bool {
        pool_eligibility(
            &config.model_provider_id,
            provider,
            self.legacy_manager.get_api_auth_mode(),
            self.legacy_manager.is_workload_identity_selected(),
        ) == PoolEligibility::Eligible
            && AccountProfileStore::new(config.codex_home.to_path_buf())
                .manifest_path()
                .is_file()
    }

    /// Installs native account pooling once a profile manifest exists. Repeated calls are cheap and
    /// safe, and a process that started in stock single-account mode can enable pooling later after
    /// `account add` creates the manifest without requiring a restart.
    pub(crate) async fn ensure_runtime_from_config(
        &self,
        config: &Config,
    ) -> Result<bool, AccountPoolRuntimeError> {
        self.mode_for_turn(config, &config.model_provider)
            .await
            .map(|mode| matches!(mode, ExecutionAuthMode::Pooled(_)))
    }

    async fn install_runtime_from_config(
        &self,
        config: &Config,
    ) -> Result<(), AccountPoolRuntimeError> {
        if let Some(runtime) = self.runtime() {
            if let Err(error) = runtime.sync_missing_profiles().await {
                tracing::warn!("failed to register newly added account profiles: {error}");
            }
            let pool = runtime.pool();
            pool.set_return_to_preferred(config.account_pool.effective_return_to_preferred());
            pool.set_rotation_strategy(config.account_pool.effective_rotation_strategy());
            pool.set_use_overage_credits(config.account_pool.effective_use_overage_credits());
            self.sync_window_warmup_task(Arc::clone(&pool), config);
            return Ok(());
        }

        // OnceCell serializes concurrent initializers without holding a guard across await.
        let newly_installed = AtomicBool::new(false);
        let result = self
            .runtime
            .get_or_try_init(|| async {
                let settings = codex_login::AccountPoolRuntimeSettings {
                    rotation_strategy: config.account_pool.effective_rotation_strategy(),
                    return_to_preferred: config.account_pool.effective_return_to_preferred(),
                    use_overage_credits: config.account_pool.effective_use_overage_credits(),
                };
                match AccountPoolRuntime::try_install_from_config_with_settings(
                    Arc::clone(&self.legacy_manager),
                    config,
                    /*include_existing_root_login*/ false,
                    settings,
                )
                .await
                {
                    Ok(Some(runtime)) => {
                        newly_installed.store(true, Ordering::Release);
                        Ok(Arc::new(runtime))
                    }
                    Ok(None) => Err(RuntimeInitError::NotConfigured),
                    Err(error) => Err(RuntimeInitError::Failed(error)),
                }
            })
            .await;

        match result {
            Ok(runtime) => {
                let pool = runtime.pool();
                pool.set_return_to_preferred(config.account_pool.effective_return_to_preferred());
                pool.set_rotation_strategy(config.account_pool.effective_rotation_strategy());
                pool.set_use_overage_credits(config.account_pool.effective_use_overage_credits());
                if newly_installed.load(Ordering::Acquire) {
                    self.notify_change();
                    self.spawn_pool_change_bridge(Arc::clone(&pool));
                }
                self.sync_window_warmup_task(Arc::clone(&pool), config);
                Ok(())
            }
            Err(RuntimeInitError::NotConfigured) => Ok(()),
            Err(RuntimeInitError::Failed(error)) => Err(error),
        }
    }

    fn sync_window_warmup_task(&self, pool: Arc<AccountPool>, config: &Config) {
        let enabled = config.account_pool.effective_window_warmup() && !self.pool_is_suspended();
        let Ok(mut slot) = self.window_warmup_task.lock() else {
            return;
        };
        let running = slot.as_ref().is_some_and(|task| !task.handle.is_finished());
        match (enabled, running) {
            (true, false) => {
                let (config_tx, config_rx) = watch::channel(config.clone());
                let requested = Arc::new(tokio::sync::Notify::new());
                *slot = Some(WindowWarmupTask {
                    handle: spawn_window_warmup_task(pool, config_rx, Arc::clone(&requested)),
                    config_tx,
                    requested,
                });
            }
            (false, true) => {
                if let Some(previous) = slot.take() {
                    previous.handle.abort();
                    record_window_warmup_debug(WindowWarmupDebugKind::TaskStopped);
                }
            }
            (true, true) => {
                if let Some(task) = slot.as_ref() {
                    task.config_tx.send_if_modified(|current| {
                        let changed = current.model != config.model
                            || current.model_provider != config.model_provider
                            || current.model_reasoning_effort != config.model_reasoning_effort
                            || current.account_pool != config.account_pool
                            || current.features != config.features
                            || current.cwd != config.cwd
                            || current.config_layer_stack != config.config_layer_stack
                            || current.chatgpt_base_url != config.chatgpt_base_url
                            || current.application_network_policy
                                != config.application_network_policy
                            || current.respect_system_proxy != config.respect_system_proxy;
                        if changed {
                            *current = config.clone();
                        }
                        changed
                    });
                }
            }
            (false, false) => {}
        }
    }

    pub(crate) fn window_warmup_task_running(&self) -> bool {
        if self.pool_is_suspended() {
            return false;
        }
        self.window_warmup_task
            .lock()
            .ok()
            .is_some_and(|slot| slot.as_ref().is_some_and(|task| !task.handle.is_finished()))
    }

    pub(crate) fn request_window_warmup_pass_now(&self, config: Config) -> bool {
        if !config.account_pool.effective_window_warmup() || self.pool_is_suspended() {
            record_window_warmup_debug(WindowWarmupDebugKind::WarmupDisabled);
            return false;
        }
        let Some(pool) = self.account_pool() else {
            record_window_warmup_debug(WindowWarmupDebugKind::PassNoCandidate);
            return false;
        };
        self.sync_window_warmup_task(pool, &config);
        let Ok(slot) = self.window_warmup_task.lock() else {
            return false;
        };
        let Some(task) = slot.as_ref().filter(|task| !task.handle.is_finished()) else {
            return false;
        };
        // Notify stores at most one permit: repeated controls request one pending pass,
        // and disabling/logout aborts the same tracked task, including its manual work.
        task.requested.notify_one();
        record_window_warmup_debug(WindowWarmupDebugKind::RunNowRequested);
        true
    }

    pub(crate) fn runtime(&self) -> Option<Arc<AccountPoolRuntime>> {
        if self.pool_is_suspended() {
            return None;
        }
        self.runtime.get().cloned()
    }

    fn pool_is_suspended(&self) -> bool {
        self.pool_suspended.load(Ordering::Acquire)
            || self
                .runtime
                .get()
                .is_some_and(|runtime| runtime.is_suspended())
    }

    fn stop_window_warmup_task(&self) {
        if let Ok(mut slot) = self.window_warmup_task.lock()
            && let Some(task) = slot.take()
        {
            task.handle.abort();
            record_window_warmup_debug(WindowWarmupDebugKind::TaskStopped);
        }
    }

    pub(crate) async fn suspend_for_logout(&self, config: &Config) -> std::io::Result<()> {
        if self.runtime.get().is_none()
            && !AccountProfileStore::new(config.codex_home.to_path_buf())
                .manifest_path()
                .is_file()
        {
            return Ok(());
        }
        self.pool_suspended.store(true, Ordering::Release);
        self.legacy_manager.suspend_pool_auth();
        self.stop_window_warmup_task();
        AccountPoolRuntime::suspend_home(&config.codex_home)?;
        if let Some(runtime) = self.runtime.get() {
            runtime.suspend_for_logout().await?;
        }
        self.notify_change();
        Ok(())
    }

    pub(crate) async fn resume_from_config(
        &self,
        config: &Config,
    ) -> Result<bool, AccountPoolRuntimeError> {
        self.legacy_manager.resume_pool_auth();
        if pool_eligibility(
            &config.model_provider_id,
            &config.model_provider,
            self.legacy_manager.get_api_auth_mode(),
            self.legacy_manager.is_workload_identity_selected(),
        ) == PoolEligibility::Ineligible
        {
            return Ok(false);
        }
        if let Some(runtime) = self.runtime.get() {
            runtime.resume().await?;
        } else {
            AccountPoolRuntime::resume_home(&config.codex_home)?;
        }
        self.pool_suspended.store(false, Ordering::Release);
        match self.ensure_runtime_from_config(config).await {
            Ok(enabled) => {
                self.notify_change();
                Ok(enabled)
            }
            Err(error) => {
                self.suspend_for_logout(config).await?;
                Err(error)
            }
        }
    }

    pub(crate) fn account_pool(&self) -> Option<Arc<AccountPool>> {
        self.runtime().map(|runtime| runtime.pool())
    }

    /// Stable profile that owns rollout items created by stock Codex before execution provenance
    /// existed. The root profile remains meaningful even after another profile becomes active.
    pub(crate) fn legacy_unattributed_profile_id(&self) -> Option<AccountProfileId> {
        // Legacy history keeps its original owner even when that account was removed from
        // scheduling. A missing pool entry must not erase historical provenance.
        self.account_pool()?;
        AccountProfileId::new("legacy-root").ok()
    }

    /// Captures the identity for a new account-bound model client/request.
    ///
    /// If a pool exists but all profiles are unavailable, this intentionally returns `None` rather
    /// than silently falling back to root credentials, because root may itself be the exhausted
    /// profile currently cooling down.
    pub(crate) fn active_lease(&self) -> Option<ExecutionAuthLease> {
        if self.pool_is_suspended() {
            return None;
        }
        match self.account_pool() {
            Some(pool) => pool
                .lease()
                .ok()
                .map(ExecutionAuthLease::from_account_lease),
            None => Some(ExecutionAuthLease::legacy(Arc::clone(&self.legacy_manager))),
        }
    }

    /// Captures maintenance identity for a persisted quota refusal without authorizing inference.
    pub(crate) fn quota_rescue_identity(&self) -> Option<ExecutionAuthLease> {
        if self.pool_is_suspended() {
            return None;
        }
        let pool = self.account_pool()?;
        if pool.lease().is_ok() {
            return None;
        }
        let lease = pool.identity_lease().ok()?;
        pool.snapshots()
            .iter()
            .any(|snapshot| {
                snapshot.profile.id == lease.profile().id
                    && matches!(
                        snapshot.availability,
                        codex_login::AccountAvailability::Exhausted { .. }
                    )
            })
            .then(|| ExecutionAuthLease::from_account_lease(lease))
    }

    /// Compatibility manager for account-aware side systems that have not yet moved to leases.
    /// In pooled mode the AccountPoolRuntime keeps this outer manager synchronized with the active
    /// account; inference itself must use [`Self::active_lease`] instead.
    pub(crate) fn compatibility_auth_manager(&self) -> Arc<AuthManager> {
        self.runtime()
            .map(|runtime| runtime.auth_manager())
            .unwrap_or_else(|| Arc::clone(&self.legacy_manager))
    }

    /// Unified change stream for future app-server/TUI status surfaces. It remains valid across the
    /// transition from legacy auth to pooled auth because `ExecutionAuth` owns the channel itself.
    pub(crate) fn active_auth_change_receiver(&self) -> watch::Receiver<u64> {
        self.change_tx.subscribe()
    }

    pub(crate) fn begin_reset_credit_rescue_attempt(
        &self,
        failed_lease: &ExecutionAuthLease,
    ) -> Option<ResetCreditRescueAttempt> {
        let profile_id = failed_lease.profile_id()?.clone();
        let generation = failed_lease.generation();
        Some(
            self.reset_credit_rescue_attempt
                .begin(ResetCreditRescueAttemptKey {
                    profile_id,
                    generation,
                }),
        )
    }

    /// Lets a new turn move to a better account. Returns whether the account changed.
    pub(crate) fn select_account_for_new_turn(&self) -> bool {
        let Some(pool) = self.account_pool() else {
            return false;
        };
        let before = pool.active_profile_id();
        pool.lease_for_new_turn()
            .is_ok_and(|after| before.as_ref() != Some(&after.profile().id))
    }

    /// Rotates away from the active account before it hits a hard usage limit.
    ///
    /// The decision uses the pool's cached per-account rate-limit windows, which are refreshed on
    /// every successful response. The rotation is skipped when no window has crossed `threshold`,
    /// when the data is stale or already reset, or when no other eligible account has headroom
    /// below `threshold`.
    pub(crate) fn preemptive_rotation(&self, threshold: f64) -> Option<AccountLease> {
        let pool = self.account_pool()?;
        let mut rotated_to = None;
        let max_steps = pool.snapshots().len();
        for _ in 0..max_steps {
            let lease = pool.lease().ok()?;
            let snapshots = pool.snapshots();
            let snapshot = snapshots
                .iter()
                .find(|snapshot| snapshot.profile.id == lease.profile().id)?;

            let now = Utc::now();
            // Every depleted window still constrains this profile. Parking only until the
            // highest-used window resets can return to the preferred account while another
            // near-limit window immediately forces a second switch and discards prompt cache.
            let Some((used_percent, resets_at)) =
                depleted_window_info(&snapshot.rate_limits, threshold, now)
            else {
                break;
            };
            // Do not park this account or discard prompt cache unless another eligible, unparked
            // account still has headroom below `threshold`.
            let has_healthy_alternative = snapshots.iter().any(|candidate| {
                candidate.profile.id != lease.profile().id
                    && match &candidate.availability {
                        AccountAvailability::Available => true,
                        AccountAvailability::Exhausted {
                            resets_at: Some(reset),
                        } => *reset <= now,
                        _ => false,
                    }
                    && candidate
                        .preemptive_rotation_until
                        .is_none_or(|until| until <= now)
                    && !candidate.rate_limits.has_unreset_exhausted_window(&now)
                    && depleted_window_info(&candidate.rate_limits, threshold, now).is_none()
            });
            if !has_healthy_alternative {
                break;
            }
            let Some(next) = pool.rotate_preemptively(&lease, resets_at) else {
                break;
            };
            tracing::info!(
                from_profile = ?lease.profile().id,
                to_profile = ?next.profile().id,
                used_percent,
                %resets_at,
                "switched Codex accounts before a usage limit"
            );
            rotated_to = Some(next);
        }
        rotated_to
    }

    /// Associates a backend rate-limit snapshot with the exact lease that observed it. Cached
    /// snapshots are advisory; a real UsageLimitReached response remains authoritative.
    pub(crate) fn observe_rate_limits(
        &self,
        lease: &ExecutionAuthLease,
        snapshot: &RateLimitSnapshot,
    ) -> std::io::Result<()> {
        if snapshot
            .limit_id
            .as_deref()
            .is_some_and(|limit_id| limit_id != "codex")
        {
            return Ok(());
        }
        let (Some(pool), Some(account_lease)) = (self.account_pool(), lease.account.as_ref())
        else {
            return Ok(());
        };
        pool.update_rate_limits_from_lease(account_lease, convert_rate_limits(snapshot))
            .map_err(std::io::Error::other)
    }

    /// Marks only the lease that actually received the quota rejection as exhausted. Generation
    /// checks inside AccountPool make late failures from old workers harmless.
    pub(crate) fn failover_after_quota_exhausted(
        &self,
        failed_lease: &ExecutionAuthLease,
        recovery: codex_login::AccountQuotaRecovery,
    ) -> std::io::Result<AccountAvailabilityMutation> {
        let (Some(pool), Some(account_lease)) =
            (self.account_pool(), failed_lease.account.as_ref())
        else {
            return Ok(AccountAvailabilityMutation::PoolExhausted);
        };
        pool.mark_exhausted_for_recovery(account_lease, recovery, /*rate_limits*/ None)
            .map_err(std::io::Error::other)
    }

    pub(crate) fn failover_after_usage_limit(
        &self,
        failed_lease: &ExecutionAuthLease,
        recovery: codex_login::AccountQuotaRecovery,
        snapshot: Option<&RateLimitSnapshot>,
    ) -> std::io::Result<AccountAvailabilityMutation> {
        let (Some(pool), Some(account_lease)) =
            (self.account_pool(), failed_lease.account.as_ref())
        else {
            return Ok(AccountAvailabilityMutation::PoolExhausted);
        };
        let limits = snapshot
            .filter(|snapshot| {
                snapshot
                    .limit_id
                    .as_deref()
                    .is_none_or(|limit_id| limit_id == "codex")
            })
            .map(convert_rate_limits);
        pool.mark_exhausted_for_recovery(account_lease, recovery, limits)
            .map_err(std::io::Error::other)
    }

    pub(crate) fn failover_after_auth_unavailable(
        &self,
        failed_lease: &ExecutionAuthLease,
        message: impl Into<String>,
    ) -> std::io::Result<AccountAvailabilityMutation> {
        let (Some(pool), Some(account_lease)) =
            (self.account_pool(), failed_lease.account.as_ref())
        else {
            return Ok(AccountAvailabilityMutation::PoolExhausted);
        };
        pool.mark_authentication_unavailable(account_lease, message)
            .map_err(std::io::Error::other)
    }

    fn spawn_pool_change_bridge(&self, pool: Arc<AccountPool>) {
        let mut changes = pool.change_receiver();
        let change_tx = self.change_tx.clone();
        tokio::spawn(async move {
            while changes.changed().await.is_ok() {
                change_tx.send_modify(|revision| *revision = revision.wrapping_add(1));
            }
        });
    }

    fn notify_change(&self) {
        self.change_tx
            .send_modify(|revision| *revision = revision.wrapping_add(1));
    }
}

fn pool_eligibility(
    provider_id: &str,
    provider: &ModelProviderInfo,
    auth_mode: Option<AuthMode>,
    workload_identity_selected: bool,
) -> PoolEligibility {
    if provider_id == OPENAI_PROVIDER_ID
        && provider.is_openai()
        && provider.requires_openai_auth
        && provider.env_key.is_none()
        && provider.experimental_bearer_token.is_none()
        && provider.auth.is_none()
        && provider.aws.is_none()
        && matches!(auth_mode, None | Some(AuthMode::Chatgpt))
        && !workload_identity_selected
    {
        PoolEligibility::Eligible
    } else {
        PoolEligibility::Ineligible
    }
}

impl ExecutionAuthLease {
    fn legacy(auth_manager: Arc<AuthManager>) -> Self {
        Self {
            account: None,
            auth_manager,
        }
    }

    fn from_account_lease(account: AccountLease) -> Self {
        let auth_manager = account.auth_manager();
        Self {
            account: Some(account),
            auth_manager,
        }
    }

    pub(crate) fn profile_id(&self) -> Option<&AccountProfileId> {
        self.account.as_ref().map(|lease| &lease.profile().id)
    }

    pub(crate) fn notice_label(&self) -> Option<String> {
        self.account.as_ref().map(AccountLease::notice_label)
    }

    pub(crate) fn generation(&self) -> u64 {
        self.account.as_ref().map_or(0, AccountLease::generation)
    }

    pub(crate) fn account_lease(&self) -> Option<&AccountLease> {
        self.account.as_ref()
    }

    pub(crate) fn request_auth(&self) -> ExecutionRequestAuth {
        ExecutionRequestAuth::new(
            self.profile_id().cloned(),
            self.generation(),
            Arc::clone(&self.auth_manager),
        )
    }
}

fn depleted_window_info(
    rate_limits: &AccountRateLimits,
    threshold: f64,
    now: DateTime<Utc>,
) -> Option<(f64, DateTime<Utc>)> {
    [
        (
            rate_limits.primary.as_ref(),
            rate_limits.primary_observed_at(),
        ),
        (
            rate_limits.secondary.as_ref(),
            rate_limits.secondary_observed_at(),
        ),
    ]
    .into_iter()
    .filter_map(|(window, observed_at)| window.map(|window| (window, observed_at)))
    .filter(|(window, _)| window.used_percent.is_finite() && window.used_percent >= threshold)
    .filter(|(window, observed_at)| match window.resets_at {
        // A window whose reset already passed no longer constrains the account.
        Some(resets_at) => resets_at > now,
        None => crate::quota_exhaustion::rate_limit_window_is_fresh(window, *observed_at, now),
    })
    .map(|(window, _)| {
        (
            window.used_percent,
            window
                .resets_at
                .unwrap_or(now + PREEMPTIVE_UNKNOWN_RESET_REPROBE_DELAY),
        )
    })
    .reduce(|(used, reset), (next_used, next_reset)| (used.max(next_used), reset.max(next_reset)))
}

fn convert_rate_limit_window(window: &RateLimitWindow) -> AccountRateLimitWindow {
    AccountRateLimitWindow {
        used_percent: window.used_percent,
        resets_at: window
            .resets_at
            .and_then(|timestamp| DateTime::<Utc>::from_timestamp(timestamp, 0)),
        window_minutes: window.window_minutes,
    }
}

fn convert_rate_limits(snapshot: &RateLimitSnapshot) -> AccountRateLimits {
    AccountRateLimits {
        primary: snapshot.primary.as_ref().map(convert_rate_limit_window),
        secondary: snapshot.secondary.as_ref().map(convert_rate_limit_window),
        observed_at: Some(Utc::now()),
        window_observed_at: None,
        credits: snapshot
            .credits
            .as_ref()
            .map(|credits| AccountCreditsSnapshot {
                has_credits: credits.has_credits,
                unlimited: credits.unlimited,
                balance: credits.balance.clone(),
            }),
        spend_control_reached: snapshot.spend_control_reached,
    }
}

#[cfg(test)]
#[path = "execution_auth_tests.rs"]
mod tests;
