use super::*;
use codex_core::config::edit::ConfigEdit;
use codex_core::config::edit::ConfigEditsBuilder;
use codex_login::AccountLabelUpdate;
use codex_login::AccountProfileMetadataUpdate;
use codex_login::AccountRuntimeStateStore;
use codex_login::AccountSelectionMode;
use codex_login::AuthManager;

impl AccountManager {
    pub async fn execute(
        self: &Arc<Self>,
        operation: AccountManagerOperation,
    ) -> anyhow::Result<AccountManagerResult> {
        self.execute_with_context(operation, &AccountOperationContext::Independent)
            .await
    }

    pub(crate) async fn execute_with_context(
        self: &Arc<Self>,
        operation: AccountManagerOperation,
        context: &AccountOperationContext,
    ) -> anyhow::Result<AccountManagerResult> {
        context.ensure_current().await?;
        let mut data = serde_json::Value::Null;
        let message = match operation {
            AccountManagerOperation::ThreadModelAutomatic => {
                let thread = match context {
                    AccountOperationContext::ThreadMenu { thread, .. }
                    | AccountOperationContext::AttachedMenu { thread, .. } => thread,
                    AccountOperationContext::Independent
                    | AccountOperationContext::NativeMenu(_) => {
                        anyhow::bail!(
                            "Open this action in the account menu of the conversation to change."
                        );
                    }
                };
                thread
                    .update_thread_settings(codex_protocol::protocol::ThreadSettingsOverrides {
                        model_selection_intent: Some(
                            codex_protocol::protocol::ModelSelectionIntent::Automatic,
                        ),
                        ..Default::default()
                    })
                    .await?;
                "This thread follows the saved model policy for new tasks. Active work and the global policy are unchanged.".into()
            }
            AccountManagerOperation::RoutingSave {
                config,
                expected_version,
            } => {
                return self.save_model_routing(config, expected_version).await;
            }
            AccountManagerOperation::RoutingPreview { task, config } => {
                return self.preview_model_routing(&task, config).await;
            }
            AccountManagerOperation::RoutingRefreshModels => {
                return self.refresh_routing_models().await;
            }
            AccountManagerOperation::ManualResetReview {
                owner_key,
                idempotency_key,
                expected_digest,
                acknowledge_unconfirmed,
            } => {
                crate::reset_credit_journal::review_manual_reset(
                    &self.config.codex_home,
                    &owner_key,
                    &idempotency_key,
                    &expected_digest,
                    acknowledge_unconfirmed,
                )?;
                "Original reset reviewed and backed up. Its outcome remains unknown; later operations may use another credit. Quota and account access were not changed.".into()
            }
            AccountManagerOperation::ResetJournalArchive {
                file_name,
                expected_digest,
                acknowledge_unconfirmed,
            } => {
                reset_journal::archive(
                    &self.config.codex_home,
                    &file_name,
                    &expected_digest,
                    acknowledge_unconfirmed,
                )?;
                "Unconfirmed reset record archived. No credit was used and quota was not changed."
                    .into()
            }
            AccountManagerOperation::DecisionSave {
                config,
                credential,
                consent,
                expected_version,
            } => {
                return self
                    .save_decision_advisor(config, credential, consent, expected_version)
                    .await;
            }
            AccountManagerOperation::DecisionProbe {
                config,
                credential,
                consent,
                expected_version,
            } => {
                return self
                    .probe_decision_advisor(config, credential, consent, expected_version)
                    .await;
            }
            AccountManagerOperation::PrimaryUse { profile_id } => {
                codex_login::PrimaryLoginStore::new(self.config.codex_home.to_path_buf())
                    .select_profile(
                        &self.config.auth_config(),
                        &codex_login::AccountProfileId::new(profile_id)?,
                    )
                    .await?;
                "Host sign-in selected. Running hosts apply this automatically and continue Remote if it was enabled. Devices may need pairing for the new owner.".into()
            }
            AccountManagerOperation::PrimaryRoot => {
                codex_login::PrimaryLoginStore::new(self.config.codex_home.to_path_buf())
                    .select_root(&self.config.auth_config())
                    .await?;
                "Host sign-in now uses root login. Inference selection is unchanged.".into()
            }
            AccountManagerOperation::PrimaryLogout => {
                codex_login::PrimaryLoginStore::new(self.config.codex_home.to_path_buf())
                    .sign_out()?;
                "Host signed out. Pool credentials were retained.".into()
            }
            operation @ (AccountManagerOperation::ApiAdd { .. }
            | AccountManagerOperation::ApiUpdate { .. }
            | AccountManagerOperation::ApiReplaceKey { .. }
            | AccountManagerOperation::ApiUse { .. }
            | AccountManagerOperation::ApiRemove { .. }
            | AccountManagerOperation::ApiFallback { .. }) => return self.api_operation(operation),
            AccountManagerOperation::Refresh { profile_ids } => {
                self.refresh_profiles(profile_ids).await?
            }
            AccountManagerOperation::Use { profile_id } => {
                self.select(&profile_id, AccountSelectionMode::AvailableOnly, context)
                    .await?;
                "Account selected for subsequent requests.".into()
            }
            AccountManagerOperation::Retry { profile_id } => {
                self.select(&profile_id, AccountSelectionMode::ForceProbe, context)
                    .await?;
                "Local quota cooldown cleared for one probe. No reset credit was used.".into()
            }
            AccountManagerOperation::Automatic => self.select_automatic(context).await?,
            AccountManagerOperation::Update {
                profile_id,
                label,
                priority,
                disabled,
            } => {
                let record = self.profile(&profile_id)?;
                let label = label.map(|label| {
                    let label = label
                        .trim()
                        .chars()
                        .filter(|ch| !ch.is_control())
                        .take(80)
                        .collect::<String>();
                    if label.is_empty() {
                        AccountLabelUpdate::Clear
                    } else {
                        AccountLabelUpdate::Set(label)
                    }
                });
                let updated = self.store().update_profile_metadata(
                    &record.profile.id,
                    AccountProfileMetadataUpdate {
                        label,
                        priority,
                        disabled,
                    },
                )?;
                if updated.disabled
                    && let Err(error) =
                        AccountRuntimeStateStore::new(self.config.codex_home.to_path_buf())
                            .clear_selection_if_active(&updated.id)
                {
                    tracing::warn!(%error, profile_id = %updated.id, "failed to clear active selection for disabled profile");
                }
                "Account details saved. Running clients synchronize the change.".into()
            }
            AccountManagerOperation::Remove {
                profile_id,
                keep_credentials,
            } => {
                let record = self.profile(&profile_id)?;
                // Reject selected host identities before any token revocation.
                self.store().remove_profile_metadata(&record.profile.id)?;
                let mut warnings = Vec::new();
                if let Err(error) =
                    AccountRuntimeStateStore::new(self.config.codex_home.to_path_buf())
                        .remove_profile(&record.profile.id)
                {
                    warnings.push(format!("Scheduler cleanup failed: {error}"));
                }
                let remove_credentials =
                    !keep_credentials && record.profile.id.as_str() != "legacy-root";
                let mut credentials_removed = false;
                if remove_credentials {
                    let mut auth_config = self.config.auth_config();
                    auth_config.codex_home = record.profile.credential_home.clone();
                    let manager =
                        AuthManager::shared_managed_profile_from_auth_config(auth_config).await;
                    // Revocation is best effort. Always report local cleanup separately.
                    match manager.logout_with_revoke().await {
                        Ok(_) => match self.store().purge_managed_credentials(&record.profile.id) {
                            Ok(_) => credentials_removed = true,
                            Err(error) => {
                                warnings.push(format!("Credential folder cleanup failed: {error}"))
                            }
                        },
                        Err(error) => {
                            warnings.push(format!("Local credential removal failed: {error}"))
                        }
                    }
                }
                data = serde_json::json!({
                    "removedFromPool": true,
                    "credentialsRemoved": credentials_removed,
                    "credentialsRetained": !remove_credentials,
                    "cleanupWarnings": warnings,
                });
                if warnings.is_empty() {
                    if remove_credentials {
                        "Account removed from the pool and local credentials deleted. Server token revocation was attempted.".into()
                    } else {
                        "Account removed from the pool. Credentials were retained.".into()
                    }
                } else {
                    format!(
                        "Account removed from the pool; some cleanup remains: {}",
                        warnings.join("; ")
                    )
                }
            }
            AccountManagerOperation::Login { profile_id, label } => {
                data = serde_json::to_value(self.start_login(profile_id, label).await?)?;
                "Open the verification link and complete account login.".into()
            }
            AccountManagerOperation::CancelLogin { operation_id } => {
                let jobs = self.logins.lock().await;
                let job = jobs
                    .get(&operation_id)
                    .ok_or_else(|| anyhow::anyhow!("Login operation no longer exists"))?;
                job.cancel.cancel();
                "Login cancellation requested.".into()
            }
            AccountManagerOperation::Credits { profile_id } => {
                data = self.read_credits(&profile_id).await?;
                "Reset credits loaded for the selected account.".into()
            }
            AccountManagerOperation::Redeem {
                expected_owner_key,
                profile_id,
                credit_id,
                idempotency_key,
            } => {
                self.redeem_credit(
                    &profile_id,
                    &credit_id,
                    &idempotency_key,
                    expected_owner_key.as_deref(),
                    context,
                )
                .await?
            }
            AccountManagerOperation::Settings { values } => {
                self.update_settings(values).await?;
                "Pool settings saved. Active sessions apply them after configuration refresh."
                    .into()
            }
        };
        Ok(AccountManagerResult { message, data })
    }

    async fn update_settings(&self, values: serde_json::Value) -> anyhow::Result<()> {
        let values = values
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("Settings must be an object"))?;
        let allowed = [
            "rotation_strategy",
            "preemptive_switch_percent",
            "return_to_preferred",
            "window_warmup",
            "window_warmup_interval_minutes",
            "resume_after_reset",
            "max_reset_wait_minutes",
            "auto_reset_credits",
            "auto_reset_credit_min_wait_minutes",
            "use_overage_credits",
        ];
        anyhow::ensure!(
            values.keys().all(|key| allowed.contains(&key.as_str())),
            "Unsupported account pool setting"
        );
        let _: codex_config::AccountPoolConfigToml =
            serde_json::from_value(serde_json::Value::Object(values.clone()))?;
        let document: toml_edit::DocumentMut = toml::to_string(values)?.parse()?;
        let edits = document.iter().map(|(key, value)| ConfigEdit::SetPath {
            segments: vec!["account_pool".into(), key.into()],
            value: value.clone(),
        });
        ConfigEditsBuilder::for_config(&self.config)
            .with_edits(edits)
            .apply()
            .await
    }
}
