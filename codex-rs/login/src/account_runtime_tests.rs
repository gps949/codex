use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use chrono::Duration;
use chrono::Utc;
use codex_config::ManagedAuthPolicy;
use codex_config::types::AuthCredentialsStoreMode;
use codex_protocol::auth::AuthMode;
use pretty_assertions::assert_eq;
use tempfile::TempDir;

use super::AccountPoolRuntime;
use super::restore_runtime_state;
use crate::AccountAvailability;
use crate::AccountPool;
use crate::AccountProfile;
use crate::AccountProfileId;
use crate::AccountProfileStore;
use crate::AccountRuntimeProfileState;
use crate::AccountRuntimeState;
use crate::AccountRuntimeStateStore;
use crate::AuthConfig;
use crate::AuthDotJson;
use crate::AuthKeyringBackendKind;
use crate::AuthManager;
use crate::TokenData;
use crate::WindowWarmupObservation;
use crate::WindowWarmupOutcome;
use crate::save_auth;

#[test]
fn startup_restore_keeps_reprobe_timing_distinct_from_backend_evidence() {
    let retry = Utc::now() + Duration::minutes(10);
    for backend_reset in [None, Some(Utc::now() + Duration::minutes(5))] {
        let pool = AccountPool::new();
        let id = AccountProfileId::new("fixture").unwrap();
        pool.register(
            AccountProfile::new(id.clone(), "fixture".into(), 0, None),
            AuthManager::from_auth_for_testing(
                crate::CodexAuth::create_dummy_chatgpt_auth_for_testing(),
            ),
        )
        .unwrap();
        let state: AccountRuntimeState = serde_json::from_value(serde_json::json!({
            "profiles": [{"profile_id": "fixture", "exhausted_until": retry,
                "backend_resets_at": backend_reset, "rate_limits": {"primary": null, "secondary": null, "observed_at": null}}]
        })).unwrap();
        restore_runtime_state(&pool, &state).unwrap();
        let snapshot = pool.snapshots().remove(0);
        assert_eq!(
            (snapshot.availability, snapshot.backend_resets_at),
            (
                AccountAvailability::Exhausted {
                    resets_at: Some(retry)
                },
                backend_reset,
            )
        );
    }
}

async fn test_auth_manager(home: &Path) -> std::sync::Arc<AuthManager> {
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

#[tokio::test]
async fn login_marker_retries_transient_credential_read_without_another_login() -> anyhow::Result<()>
{
    let home = TempDir::new()?;
    let store = AccountProfileStore::new(home.path().to_path_buf());
    let profile = store.allocate_profile(/*label*/ None, /*priority*/ 0)?;
    let credentials = chatgpt_auth("synthetic-seat");
    save_auth(
        &profile.credential_home,
        &credentials,
        AuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::default(),
    )?;
    store.complete_profile(&profile.id)?;
    let outer = AuthManager::from_auth_for_testing(
        crate::CodexAuth::create_dummy_chatgpt_auth_for_testing(),
    );
    let runtime = AccountPoolRuntime::install(
        outer,
        test_auth_config(home.path().to_path_buf()),
        /*include_existing_root_login*/ false,
    )
    .await?;
    let pool = runtime.pool();
    let manager = pool
        .auth_managers()
        .into_iter()
        .find(|(id, _)| id == &profile.id)
        .unwrap()
        .1;
    let version_path = profile.credential_home.join(".account-credentials-version");
    let version = "synthetic-completed-login";
    std::fs::write(profile.credential_home.join("auth.json"), "{")?;
    std::fs::write(&version_path, version)?;
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while manager.auth_cached().is_some() {
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    })
    .await?;
    if let Ok(lease) = pool.identity_lease() {
        let _ = pool.mark_authentication_unavailable(&lease, "temporary credential read failure");
    }
    // Restore only the credential file: the completed-login marker does not change.
    save_auth(
        &profile.credential_home,
        &credentials,
        AuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::default(),
    )?;
    tokio::time::timeout(std::time::Duration::from_secs(8), async {
        loop {
            if manager.auth_cached().is_some()
                && pool.snapshots().iter().any(|snapshot| {
                    snapshot.profile.id == profile.id
                        && snapshot.availability == AccountAvailability::Available
                })
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    })
    .await?;
    assert_eq!(std::fs::read_to_string(version_path)?, version);
    assert_eq!(
        manager
            .auth_cached()
            .unwrap()
            .get_chatgpt_user_id()
            .as_deref(),
        Some("synthetic-seat")
    );
    Ok(())
}

fn profile(name: &str, priority: u32) -> AccountProfile {
    AccountProfile::new(
        AccountProfileId::new(name).expect("valid profile id"),
        PathBuf::from(format!("/tmp/{name}")),
        priority,
        None,
    )
}

fn chatgpt_auth(account_id: &str) -> AuthDotJson {
    use crate::token_data::parse_chatgpt_jwt_claims;
    use base64::Engine;

    #[derive(serde::Serialize)]
    struct Header {
        alg: &'static str,
        typ: &'static str,
    }

    let header = Header {
        alg: "none",
        typ: "JWT",
    };
    let payload = serde_json::json!({
        "email": format!("{account_id}@example.com"),
        "https://api.openai.com/auth": {
            "chatgpt_user_id": account_id,
            "user_id": account_id,
            "chatgpt_account_id": account_id
        }
    });
    let b64 = |bytes: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    let header_b64 = b64(&serde_json::to_vec(&header).expect("header should serialize"));
    let payload_b64 = b64(&serde_json::to_vec(&payload).expect("payload should serialize"));
    let fake_jwt = format!("{header_b64}.{payload_b64}.sig");

    AuthDotJson {
        auth_mode: Some(AuthMode::Chatgpt),
        openai_api_key: None,
        tokens: Some(TokenData {
            oauth_provenance: None,
            login_owner_id: None,
            id_token: parse_chatgpt_jwt_claims(&fake_jwt).expect("fake jwt should parse"),
            access_token: format!("{account_id}-access"),
            refresh_token: format!("{account_id}-refresh"),
            account_id: Some(account_id.to_string()),
        }),
        last_refresh: Some(Utc::now()),
        agent_identity: None,
        personal_access_token: None,
        bedrock_api_key: None,
        bedrock_access_keys: None,
    }
}

fn test_auth_config(codex_home: PathBuf) -> AuthConfig {
    AuthConfig {
        codex_home,
        auth_credentials_store_mode: AuthCredentialsStoreMode::File,
        keyring_backend_kind: AuthKeyringBackendKind::default(),
        forced_login_method: None,
        chatgpt_base_url: None,
        forced_chatgpt_workspace_id: None,
        managed_auth_policy: ManagedAuthPolicy::default(),
        auth_route_config: crate::test_support::transport_default_auth_route_config(),
    }
}

/// A persisted state where every profile is still cooling down must restore into a valid pool
/// (reporting the cooldowns) instead of failing the whole runtime install.
#[tokio::test]
async fn restoring_a_fully_cooling_down_pool_succeeds() {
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

    let resets_at = Utc::now() + Duration::hours(2);
    let state = AccountRuntimeState {
        manual_selection: false,
        selection_revision: 0,
        active_profile_id: Some(first.id.clone()),
        profiles: vec![
            AccountRuntimeProfileState {
                reset_credit_excluded_until: None,
                profile_id: first.id.clone(),
                exhausted_until: Some(resets_at),
                preemptive_rotation_until: None,
                quota_reset_at: None,
                quota_reset_observed_at: None,
                quota_failure_at: None,
                rate_limits: Default::default(),
                window_warmup: None,

                backend_resets_at: None,
            },
            AccountRuntimeProfileState {
                reset_credit_excluded_until: None,
                profile_id: second.id.clone(),
                exhausted_until: Some(resets_at),
                preemptive_rotation_until: None,
                quota_reset_at: None,
                quota_reset_observed_at: None,
                quota_failure_at: None,
                rate_limits: Default::default(),
                window_warmup: None,

                backend_resets_at: None,
            },
        ],
    };

    restore_runtime_state(&pool, &state).expect("cooldown-only restore must succeed");

    let snapshots = pool.snapshots();
    assert_eq!(snapshots.len(), 2);
    for snapshot in snapshots {
        assert_eq!(
            snapshot.availability,
            AccountAvailability::Exhausted {
                resets_at: Some(resets_at)
            }
        );
    }
}

/// Remote control keeps a separate root AuthManager. Installing the pool onto the execution
/// manager and rotating away from legacy-root must not change the root-pinned identity.
#[tokio::test]
async fn root_auth_manager_stays_pinned_when_pool_rotates_execution_identity() {
    let codex_home = TempDir::new().expect("temp dir");
    save_auth(
        codex_home.path(),
        &chatgpt_auth("root-account"),
        AuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::default(),
    )
    .expect("save root auth");

    let store = AccountProfileStore::new(codex_home.path().to_path_buf());
    store
        .ensure_legacy_root_profile(Some("Root".to_string()), /*priority*/ 0)
        .unwrap();
    let secondary = store
        .allocate_profile(Some("secondary".to_string()), 10)
        .expect("allocate secondary");
    save_auth(
        &secondary.credential_home,
        &chatgpt_auth("secondary-account"),
        AuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::default(),
    )
    .expect("save secondary auth");
    store
        .complete_profile(&secondary.id)
        .expect("complete secondary");

    let execution_auth_manager = Arc::clone(&test_auth_manager(codex_home.path()).await);
    let remote_control_auth_manager = test_auth_manager(codex_home.path()).await;

    let runtime = AccountPoolRuntime::install(
        Arc::clone(&execution_auth_manager),
        test_auth_config(codex_home.path().to_path_buf()),
        /*include_existing_root_login*/ true,
    )
    .await
    .expect("install pool");

    runtime
        .runtime_state_store()
        .select(
            secondary.id.clone(),
            crate::AccountSelectionMode::AvailableOnly,
        )
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if execution_auth_manager
                .auth()
                .await
                .and_then(|auth| auth.get_account_id())
                .as_deref()
                == Some("secondary-account")
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("running runtime must observe the external selection");

    let execution_account = execution_auth_manager
        .auth()
        .await
        .expect("execution auth")
        .get_account_id();
    let remote_control_account = remote_control_auth_manager
        .auth()
        .await
        .expect("remote-control auth")
        .get_account_id();

    assert_eq!(execution_account.as_deref(), Some("secondary-account"));
    assert_eq!(remote_control_account.as_deref(), Some("root-account"));
}

#[tokio::test]
async fn running_pool_observes_external_selection_without_losing_cooldowns() {
    let home = TempDir::new().unwrap();
    let pool = AccountPool::new();
    let manager = test_auth_manager(home.path()).await;
    pool.register(profile("first", 0), Arc::clone(&manager))
        .unwrap();
    pool.register(profile("second", 1), manager).unwrap();
    let first = AccountProfileId::new("first").unwrap();
    let second = AccountProfileId::new("second").unwrap();
    pool.activate(&first).unwrap();
    let store = crate::AccountRuntimeStateStore::new(home.path().to_path_buf());
    store.save_pool(&pool).unwrap();
    let mut previous = store.load().unwrap();
    let mut selected = previous.clone();
    selected.active_profile_id = Some(second.clone());
    store.save(&selected).unwrap();
    // A local observation arrives after another process has selected second.
    pool.update_rate_limits(
        &first,
        crate::AccountRateLimits {
            observed_at: Some(Utc::now()),
            ..Default::default()
        },
    )
    .unwrap();
    store.synchronize_pool(&pool, &mut previous).unwrap();
    assert_eq!(pool.lease().unwrap().profile().id, second);
    assert_eq!(store.load().unwrap().active_profile_id, Some(second));
}

#[tokio::test]
async fn stale_pool_does_not_undo_selection_of_a_new_profile() {
    let home = TempDir::new().unwrap();
    let pool = AccountPool::new();
    pool.register(profile("first", 0), test_auth_manager(home.path()).await)
        .unwrap();
    pool.lease().unwrap();
    let store = crate::AccountRuntimeStateStore::new(home.path().to_path_buf());
    let mut previous = AccountRuntimeState::default();
    store.synchronize_pool(&pool, &mut previous).unwrap();
    let second = AccountProfileId::new("new-profile").unwrap();
    store
        .select(second.clone(), crate::AccountSelectionMode::AvailableOnly)
        .unwrap();
    for _ in 0..2 {
        store.synchronize_pool(&pool, &mut previous).unwrap();
        assert_eq!(
            store.load().unwrap().active_profile_id,
            Some(second.clone())
        );
    }
}

#[tokio::test]
async fn two_pools_merge_quota_observations_and_force_selection() {
    let home = TempDir::new().unwrap();
    let first = AccountProfileId::new("first").unwrap();
    let second = AccountProfileId::new("second").unwrap();
    let pools = [AccountPool::new(), AccountPool::new()];
    let mut previous = [
        AccountRuntimeState::default(),
        AccountRuntimeState::default(),
    ];
    let store = crate::AccountRuntimeStateStore::new(home.path().to_path_buf());
    for (pool, previous) in pools.iter().zip(&mut previous) {
        let manager = test_auth_manager(home.path()).await;
        pool.register(profile("first", 0), Arc::clone(&manager))
            .unwrap();
        pool.register(profile("second", 1), manager).unwrap();
        pool.activate(&first).unwrap();
        store.synchronize_pool(pool, previous).unwrap();
    }
    let reset = Utc::now() + Duration::hours(1);
    let lease = pools[0].lease().unwrap();
    pools[0].mark_exhausted(&lease, Some(reset)).unwrap();
    store.synchronize_pool(&pools[0], &mut previous[0]).unwrap();
    let limits = crate::AccountRateLimits {
        primary: Some(crate::AccountRateLimitWindow {
            used_percent: 10.0,
            resets_at: Some(reset),
            window_minutes: Some(300),
        }),
        observed_at: Some(Utc::now()),
        ..Default::default()
    };
    pools[1]
        .update_rate_limits(&second, limits.clone())
        .unwrap();
    store.synchronize_pool(&pools[1], &mut previous[1]).unwrap();
    let disk = store.load().unwrap();
    assert_eq!(disk.active_profile_id, Some(second.clone()));
    assert_eq!(
        disk.profiles
            .iter()
            .find(|p| p.profile_id == first)
            .unwrap()
            .exhausted_until,
        Some(reset)
    );
    assert_eq!(
        disk.profiles
            .iter()
            .find(|p| p.profile_id == second)
            .unwrap()
            .rate_limits,
        limits
    );
    assert!(
        store
            .select(first.clone(), crate::AccountSelectionMode::AvailableOnly)
            .is_err()
    );
    store
        .select(first.clone(), crate::AccountSelectionMode::ForceProbe)
        .unwrap();
    for _ in 0..2 {
        for (pool, previous) in pools.iter().zip(&mut previous) {
            store.synchronize_pool(pool, previous).unwrap();
            assert_eq!(pool.lease().unwrap().profile().id, first);
        }
    }
    assert_eq!(
        store
            .load()
            .unwrap()
            .profiles
            .iter()
            .find(|p| p.profile_id == first)
            .unwrap()
            .exhausted_until,
        None
    );
}

#[tokio::test]
async fn running_pool_applies_external_disable_and_metadata_updates() {
    let home = TempDir::new().unwrap();
    let profiles = AccountProfileStore::new(home.path().to_path_buf());
    let first = profiles
        .allocate_profile(Some("Original".to_string()), 0)
        .unwrap();
    profiles.complete_profile(&first.id).unwrap();
    let pool = AccountPool::new();
    pool.register(first.clone(), test_auth_manager(home.path()).await)
        .unwrap();
    pool.lease().unwrap();
    let store = crate::AccountRuntimeStateStore::new(home.path().to_path_buf());
    let mut previous = AccountRuntimeState::default();
    store.synchronize_pool(&pool, &mut previous).unwrap();
    profiles
        .update_profile_metadata(
            &first.id,
            crate::AccountProfileMetadataUpdate {
                label: Some(crate::AccountLabelUpdate::Set("Renamed".to_string())),
                disabled: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
    store.synchronize_pool(&pool, &mut previous).unwrap();
    assert!(pool.lease().is_err());
    assert_eq!(
        pool.snapshots()[0].profile.label.as_deref(),
        Some("Renamed")
    );
    assert!(
        store
            .select(first.id.clone(), crate::AccountSelectionMode::ForceProbe)
            .is_err()
    );
    profiles.remove_profile_metadata(&first.id).unwrap();
    store.remove_profile(&first.id).unwrap();
    store.synchronize_pool(&pool, &mut previous).unwrap();
    assert!(pool.snapshots().is_empty());
    assert!(store.load().unwrap().profiles.is_empty());
}

#[tokio::test]
async fn synchronize_pool_persists_profiles_in_priority_order() {
    let home = TempDir::new().unwrap();
    let pool = AccountPool::new();
    let manager = test_auth_manager(home.path()).await;
    // Register higher priority second so HashMap insertion order differs from priority order.
    pool.register(profile("backup", 10), Arc::clone(&manager))
        .unwrap();
    pool.register(profile("primary", 0), manager).unwrap();
    pool.activate(&AccountProfileId::new("primary").unwrap())
        .unwrap();
    let store = crate::AccountRuntimeStateStore::new(home.path().to_path_buf());
    let mut previous = AccountRuntimeState::default();
    store.synchronize_pool(&pool, &mut previous).unwrap();
    assert_eq!(
        store
            .load()
            .unwrap()
            .profiles
            .iter()
            .map(|profile| profile.profile_id.as_str())
            .collect::<Vec<_>>(),
        vec!["primary", "backup"]
    );
}

fn idle_primary_limits() -> crate::AccountRateLimits {
    crate::AccountRateLimits {
        primary: Some(crate::AccountRateLimitWindow {
            used_percent: 0.0,
            resets_at: Some(Utc::now() + Duration::hours(5)),
            window_minutes: Some(300),
        }),
        ..crate::AccountRateLimits::default()
    }
}

fn failed_warmup(retry_after: chrono::DateTime<Utc>) -> WindowWarmupObservation {
    WindowWarmupObservation::current(
        WindowWarmupOutcome::Failed,
        Utc::now(),
        Some(retry_after),
        /*consecutive_failures*/ 1,
    )
}

#[tokio::test]
async fn second_pool_restores_persisted_window_warmup_outcome() {
    let home = TempDir::new().unwrap();
    let writer = AccountPool::new();
    let reader = AccountPool::new();
    let first = AccountProfileId::new("first").unwrap();
    let second = AccountProfileId::new("second").unwrap();
    for pool in [&writer, &reader] {
        let manager = test_auth_manager(home.path()).await;
        pool.register(profile("first", 0), Arc::clone(&manager))
            .unwrap();
        pool.register(profile("second", 10), manager).unwrap();
        pool.activate(&first).unwrap();
        pool.update_rate_limits(&second, idle_primary_limits())
            .unwrap();
    }
    assert_eq!(writer.window_warmup_candidates(), vec![second.clone()]);
    assert_eq!(reader.window_warmup_candidates(), vec![second.clone()]);

    let retry_after = Utc::now() + Duration::minutes(5);
    writer
        .record_window_warmup(&second, failed_warmup(retry_after))
        .unwrap();
    let store = AccountRuntimeStateStore::new(home.path().to_path_buf());
    let mut writer_previous = AccountRuntimeState::default();
    store
        .synchronize_pool(&writer, &mut writer_previous)
        .unwrap();
    let mut reader_previous = AccountRuntimeState::default();
    store
        .synchronize_pool(&reader, &mut reader_previous)
        .unwrap();

    assert_eq!(
        store
            .load()
            .unwrap()
            .profiles
            .iter()
            .find(|profile| profile.profile_id == second)
            .and_then(|profile| profile.window_warmup.as_ref())
            .map(|observation| observation.outcome),
        Some(WindowWarmupOutcome::Failed)
    );
    assert_eq!(
        reader.window_warmup_candidates(),
        Vec::<AccountProfileId>::new(),
        "persisted backoff prevents another process from duplicating a failed warmup"
    );
}

#[tokio::test]
async fn restore_runtime_state_keeps_warmup_retry_deadline() {
    let pool = AccountPool::new();
    let first = profile("first", 0);
    let second = profile("second", 10);
    for account in [&first, &second] {
        pool.register(
            account.clone(),
            test_auth_manager(&account.credential_home).await,
        )
        .unwrap();
    }
    pool.activate(&first.id).unwrap();
    pool.update_rate_limits(&second.id, idle_primary_limits())
        .unwrap();
    let retry_after = Utc::now() + Duration::minutes(15);
    restore_runtime_state(
        &pool,
        &AccountRuntimeState {
            manual_selection: false,
            selection_revision: 0,
            active_profile_id: Some(first.id.clone()),
            profiles: vec![
                AccountRuntimeProfileState {
                    reset_credit_excluded_until: None,
                    profile_id: first.id.clone(),
                    exhausted_until: None,
                    preemptive_rotation_until: None,
                    quota_reset_at: None,
                    quota_reset_observed_at: None,
                    quota_failure_at: None,
                    rate_limits: Default::default(),
                    window_warmup: None,

                    backend_resets_at: None,
                },
                AccountRuntimeProfileState {
                    reset_credit_excluded_until: None,
                    profile_id: second.id.clone(),
                    exhausted_until: None,
                    preemptive_rotation_until: None,
                    quota_reset_at: None,
                    quota_reset_observed_at: None,
                    quota_failure_at: None,
                    rate_limits: idle_primary_limits(),
                    window_warmup: Some(failed_warmup(retry_after)),

                    backend_resets_at: None,
                },
            ],
        },
    )
    .unwrap();
    assert_eq!(
        pool.window_warmup_candidates(),
        Vec::<AccountProfileId>::new()
    );
}

#[tokio::test]
async fn explicitly_removed_root_profile_stays_out_of_pool_after_restart() {
    let home = TempDir::new().unwrap();
    save_auth(
        home.path(),
        &chatgpt_auth("root"),
        AuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::default(),
    )
    .unwrap();
    let profiles = AccountProfileStore::new(home.path().to_path_buf());
    let root = profiles
        .ensure_legacy_root_profile(Some("Original".to_string()), 20)
        .unwrap();
    let managed = profiles
        .allocate_profile(Some("Managed".to_string()), 0)
        .unwrap();
    save_auth(
        &managed.credential_home,
        &chatgpt_auth("managed"),
        AuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::default(),
    )
    .unwrap();
    profiles.complete_profile(&managed.id).unwrap();
    profiles.remove_profile_metadata(&root.id).unwrap();
    let runtime = AccountPoolRuntime::install(
        test_auth_manager(home.path()).await,
        test_auth_config(home.path().to_path_buf()),
        /*include_existing_root_login*/ true,
    )
    .await
    .unwrap();
    assert_eq!(
        runtime
            .pool()
            .snapshots()
            .iter()
            .map(|account| account.profile.id.clone())
            .collect::<Vec<_>>(),
        vec![managed.id]
    );
    assert!(home.path().join("auth.json").exists());
}

#[tokio::test]
async fn installed_runtime_registers_profiles_added_after_install() {
    let home = TempDir::new().unwrap();
    save_auth(
        home.path(),
        &chatgpt_auth("root"),
        AuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::default(),
    )
    .unwrap();
    let store = AccountProfileStore::new(home.path().to_path_buf());
    store
        .ensure_legacy_root_profile(Some("Root".to_string()), /*priority*/ 0)
        .unwrap();
    let runtime = AccountPoolRuntime::install(
        test_auth_manager(home.path()).await,
        test_auth_config(home.path().to_path_buf()),
        /*include_existing_root_login*/ true,
    )
    .await
    .unwrap();
    assert_eq!(runtime.pool().snapshots().len(), 1);

    let added = store
        .allocate_profile(Some("admin".to_string()), /*priority*/ 10)
        .unwrap();
    save_auth(
        &added.credential_home,
        &chatgpt_auth("admin-account"),
        AuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::default(),
    )
    .unwrap();
    store.complete_profile(&added.id).unwrap();

    let registered = runtime.sync_missing_profiles().await.unwrap();
    assert_eq!(registered, vec![added.id.clone()]);
    let ids = runtime
        .pool()
        .snapshots()
        .into_iter()
        .map(|snapshot| snapshot.profile.id)
        .collect::<Vec<_>>();
    assert!(ids.contains(&added.id), "live pool must include {added:?}");
    assert_eq!(ids.len(), 2);
    assert!(runtime.sync_missing_profiles().await.unwrap().is_empty());
}

#[tokio::test]
async fn account_pool_profiles_ignore_process_auth_after_reload() -> anyhow::Result<()> {
    const CHILD_MARKER: &str = "CODEX_POOL_AUTH_ISOLATION_TEST_CHILD";
    const TEST_NAME: &str =
        "account_runtime::tests::account_pool_profiles_ignore_process_auth_after_reload";
    if std::env::var_os(CHILD_MARKER).is_none() {
        let output = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", TEST_NAME, "--nocapture"])
            .env(CHILD_MARKER, "1")
            .env("CODEX_ACCESS_TOKEN", "invalid.synthetic.jwt")
            .env_remove("CODEX_API_KEY")
            .env_remove("OPENAI_IDENTITY_TOKEN_FILE")
            .env_remove("OPENAI_FEDERATION_RULE_ID")
            .env_remove("OPENAI_WORKLOAD_IDENTITY_CONTEXT")
            .output()?;
        anyhow::ensure!(
            output.status.success(),
            "Child credential-isolation test failed: {} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    }
    let home = TempDir::new()?;
    let store = AccountProfileStore::new(home.path().to_path_buf());
    save_auth(
        home.path(),
        &chatgpt_auth("root-seat"),
        AuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::default(),
    )?;
    let root_profile =
        store.ensure_legacy_root_profile(/*label*/ None, /*priority*/ 20)?;
    let mut profiles = vec![(root_profile, "root-seat")];
    for (priority, owner) in [(0, "first-seat"), (10, "second-seat")] {
        let profile = store.allocate_profile(/*label*/ None, priority)?;
        save_auth(
            &profile.credential_home,
            &chatgpt_auth(owner),
            AuthCredentialsStoreMode::File,
            AuthKeyringBackendKind::default(),
        )?;
        store.complete_profile(&profile.id)?;
        profiles.push((profile, owner));
    }
    // The process login is deliberately different; inference must use only the enrolled homes.
    let outer = AuthManager::from_auth_for_testing(
        crate::CodexAuth::create_dummy_chatgpt_auth_for_testing(),
    );
    let config = test_auth_config(home.path().to_path_buf());
    let runtime = AccountPoolRuntime::install(
        outer,
        config.clone(),
        /*include_existing_root_login*/ false,
    )
    .await?;
    let pool = runtime.pool();
    assert_eq!(pool.snapshots().len(), 3);
    let managers: std::collections::HashMap<_, _> = pool.auth_managers().into_iter().collect();
    for (profile, owner) in &profiles {
        let manager = &managers[&profile.id];
        assert_eq!(
            manager
                .auth()
                .await
                .unwrap()
                .get_chatgpt_user_id()
                .as_deref(),
            Some(*owner)
        );
        crate::auth::login_with_chatgpt_auth_tokens(
            &profile.credential_home,
            &chatgpt_auth("unrelated-process-owner")
                .tokens
                .unwrap()
                .id_token
                .raw_jwt,
            "unrelated-workspace",
            Some("pro"),
        )?;
        manager.reload().await;
        assert_eq!(
            manager
                .auth()
                .await
                .unwrap()
                .get_chatgpt_user_id()
                .as_deref(),
            Some(*owner)
        );
        runtime.runtime_state_store().select(
            profile.id.clone(),
            crate::AccountSelectionMode::AvailableOnly,
        )?;
        pool.activate(&profile.id)?;
        let lease = pool.lease()?;
        assert_eq!(
            (
                lease.profile().id.clone(),
                lease.auth_manager().auth().await.unwrap().get_token()?
            ),
            (profile.id.clone(), format!("{owner}-access"))
        );
    }
    let administration = crate::load_account_pool_for_management(&config).await?;
    let administrative_owners: Vec<_> = administration
        .auth_managers()
        .into_iter()
        .map(|(_, manager)| {
            manager
                .auth_cached()
                .unwrap()
                .get_chatgpt_user_id()
                .unwrap()
        })
        .collect();
    let mut administrative_owners = administrative_owners;
    administrative_owners.sort();
    assert_eq!(
        administrative_owners,
        vec!["first-seat", "root-seat", "second-seat"]
    );
    Ok(())
}

#[tokio::test]
async fn clear_selection_if_active_unpins_disabled_profile_and_identity_lease_rotates() {
    let home = TempDir::new().unwrap();
    let profiles = AccountProfileStore::new(home.path().to_path_buf());
    let first = profiles
        .allocate_profile(Some("First".to_string()), 0)
        .unwrap();
    profiles.complete_profile(&first.id).unwrap();
    let second = profiles
        .allocate_profile(Some("Second".to_string()), 10)
        .unwrap();
    profiles.complete_profile(&second.id).unwrap();

    let store = crate::AccountRuntimeStateStore::new(home.path().to_path_buf());
    store
        .select(first.id.clone(), crate::AccountSelectionMode::AvailableOnly)
        .unwrap();
    let before = store.load().unwrap();
    assert_eq!(before.active_profile_id.as_ref(), Some(&first.id));
    assert!(before.manual_selection);

    assert!(!store.clear_selection_if_active(&second.id).unwrap());
    assert!(store.clear_selection_if_active(&first.id).unwrap());
    let after = store.load().unwrap();
    assert_eq!(after.active_profile_id, None);
    assert!(!after.manual_selection);
    assert_eq!(after.selection_revision, before.selection_revision + 1);

    let manager = test_auth_manager(home.path()).await;
    let pool = AccountPool::new();
    pool.register(first.clone(), Arc::clone(&manager)).unwrap();
    pool.register(second.clone(), manager).unwrap();
    pool.activate(&first.id).unwrap();
    profiles
        .update_profile_metadata(
            &first.id,
            crate::AccountProfileMetadataUpdate {
                disabled: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
    let mut previous = before;
    store.synchronize_pool(&pool, &mut previous).unwrap();
    assert_eq!(pool.identity_lease().unwrap().profile().id, second.id);
}

#[tokio::test]
async fn restore_runtime_state_preserves_failure_timestamp_without_clobbering_concurrent_reset() {
    let home = TempDir::new().unwrap();
    let profiles = AccountProfileStore::new(home.path().to_path_buf());
    let first = profiles
        .allocate_profile(Some("First".to_string()), 0)
        .unwrap();
    profiles.complete_profile(&first.id).unwrap();
    let second = profiles
        .allocate_profile(Some("Second".to_string()), 10)
        .unwrap();
    profiles.complete_profile(&second.id).unwrap();

    let failure_at = Utc::now() - chrono::Duration::minutes(5);
    let exhausted_until = Utc::now() + chrono::Duration::hours(4);
    let persisted = AccountRuntimeState {
        active_profile_id: Some(second.id.clone()),
        manual_selection: false,
        selection_revision: 1,
        profiles: vec![AccountRuntimeProfileState {
            profile_id: first.id.clone(),
            exhausted_until: Some(exhausted_until),
            backend_resets_at: Some(exhausted_until),
            reset_credit_excluded_until: None,
            preemptive_rotation_until: None,
            quota_reset_at: None,
            quota_reset_observed_at: None,
            quota_failure_at: Some(failure_at),
            rate_limits: crate::AccountRateLimits::default(),
            window_warmup: None,
        }],
    };
    let store = crate::AccountRuntimeStateStore::new(home.path().to_path_buf());
    store.save(&persisted).unwrap();

    let manager = test_auth_manager(home.path()).await;
    let pool = AccountPool::new();
    pool.register(first.clone(), Arc::clone(&manager)).unwrap();
    pool.register(second.clone(), manager).unwrap();
    restore_runtime_state(&pool, &persisted).unwrap();
    assert!(
        !pool.has_pending_quota_failure(),
        "restoring persisted cooldown must not fabricate a pending local refusal"
    );

    // Another process redeems a reset credit for `first` after `failure_at`.
    let reset_at = Utc::now();
    let mut after_reset = persisted.clone();
    after_reset.profiles[0].exhausted_until = None;
    after_reset.profiles[0].backend_resets_at = None;
    after_reset.profiles[0].quota_reset_at = Some(reset_at);
    after_reset.profiles[0].quota_reset_observed_at = Some(reset_at);
    store.save(&after_reset).unwrap();

    let mut previous = persisted;
    store.synchronize_pool(&pool, &mut previous).unwrap();
    let on_disk = store.load().unwrap();
    let first_disk = on_disk
        .profiles
        .iter()
        .find(|profile| profile.profile_id == first.id)
        .unwrap();
    assert_eq!(first_disk.exhausted_until, None);
    assert_eq!(first_disk.quota_failure_at, Some(failure_at));
    assert_eq!(first_disk.quota_reset_at, Some(reset_at));
}

#[tokio::test]
async fn install_with_settings_applies_configured_strategy_on_cold_start() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    let profiles = AccountProfileStore::new(home.path().to_path_buf());
    let first = profiles.allocate_profile(Some("First".to_string()), 0)?;
    save_auth(
        &first.credential_home,
        &chatgpt_auth("first-seat"),
        AuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::default(),
    )?;
    profiles.complete_profile(&first.id)?;
    let second = profiles.allocate_profile(Some("Second".to_string()), 10)?;
    save_auth(
        &second.credential_home,
        &chatgpt_auth("second-seat"),
        AuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::default(),
    )?;
    profiles.complete_profile(&second.id)?;

    let now = Utc::now();
    let store = crate::AccountRuntimeStateStore::new(home.path().to_path_buf());
    store.save(&AccountRuntimeState {
        active_profile_id: None,
        manual_selection: false,
        selection_revision: 0,
        profiles: vec![
            AccountRuntimeProfileState {
                profile_id: first.id.clone(),
                exhausted_until: None,
                backend_resets_at: None,
                reset_credit_excluded_until: None,
                preemptive_rotation_until: None,
                quota_reset_at: None,
                quota_reset_observed_at: None,
                quota_failure_at: None,
                rate_limits: crate::AccountRateLimits {
                    primary: Some(crate::AccountRateLimitWindow {
                        used_percent: 85.0,
                        resets_at: Some(now + chrono::Duration::hours(4)),
                        window_minutes: Some(300),
                    }),
                    observed_at: Some(now),
                    ..Default::default()
                },
                window_warmup: None,
            },
            AccountRuntimeProfileState {
                profile_id: second.id.clone(),
                exhausted_until: None,
                backend_resets_at: None,
                reset_credit_excluded_until: None,
                preemptive_rotation_until: None,
                quota_reset_at: None,
                quota_reset_observed_at: None,
                quota_failure_at: None,
                rate_limits: crate::AccountRateLimits {
                    primary: Some(crate::AccountRateLimitWindow {
                        used_percent: 10.0,
                        resets_at: Some(now + chrono::Duration::hours(4)),
                        window_minutes: Some(300),
                    }),
                    observed_at: Some(now),
                    ..Default::default()
                },
                window_warmup: None,
            },
        ],
    })?;

    let outer = AuthManager::from_auth_for_testing(
        crate::CodexAuth::create_dummy_chatgpt_auth_for_testing(),
    );
    let runtime = AccountPoolRuntime::install_with_settings(
        outer,
        test_auth_config(home.path().to_path_buf()),
        /*include_existing_root_login*/ false,
        crate::AccountPoolRuntimeSettings {
            rotation_strategy: codex_config::AccountPoolRotationStrategy::LeastUsed,
            return_to_preferred: true,
            use_overage_credits: true,
        },
    )
    .await?;
    assert_eq!(runtime.pool().lease()?.profile().id, second.id);
    Ok(())
}
