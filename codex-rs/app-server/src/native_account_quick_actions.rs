//! Reversible choices keep the frozen identity and real-turn cancellation checks.

use super::*;

/// Older observations are checked again when the menu shows them.
const STALE_QUOTA_SECONDS: i64 = 5 * 60;
/// Cached values are shown when the backend does not answer in time.
const STALE_REFRESH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

fn subscription_quota_needs_refresh(account: &FrozenAccount, now: i64, stale_before: i64) -> bool {
    let AccountDetail::Subscription {
        primary,
        secondary,
        primary_observed_at,
        secondary_observed_at,
        cooldown_until,
        ..
    } = &account.detail
    else {
        return false;
    };
    let window_stale = |window: Option<&ManagedRateLimitWindow>, observed_at: Option<i64>| {
        window.is_some_and(|window| {
            observed_at.is_none_or(|at| at < stale_before)
                || window.resets_at.is_some_and(|reset| reset <= now)
        })
    };
    (primary_observed_at.is_none() && secondary_observed_at.is_none())
        || window_stale(primary.as_ref(), *primary_observed_at)
        || window_stale(secondary.as_ref(), *secondary_observed_at)
        || (account.state == "coolingDown" && cooldown_until.is_some_and(|until| until <= now))
}

impl NativeMenuSession {
    /// Checks outdated quota for the accounts on the current page, once per account and menu.
    pub(crate) async fn refresh_stale_quota(
        &mut self,
        manager: &Arc<AccountManager>,
        context: &crate::account_management::AccountOperationContext,
    ) {
        let indices = match self.page {
            MenuPage::Quick(page) => self
                .inventory
                .quick_indices()
                .into_iter()
                .skip(page * QUICK_PAGE_SIZE)
                .take(QUICK_PAGE_SIZE)
                .collect::<Vec<_>>(),
            MenuPage::Overview(page) => (0..self.inventory.accounts.len())
                .skip(page * PAGE_SIZE)
                .take(PAGE_SIZE)
                .collect(),
            _ => return,
        };
        let now = chrono::Utc::now().timestamp();
        let stale_before = now - STALE_QUOTA_SECONDS;
        let profile_ids = indices
            .into_iter()
            .map(|index| &self.inventory.accounts[index])
            .filter(|account| {
                !account.disabled
                    && account.login_state == "signedIn"
                    && subscription_quota_needs_refresh(account, now, stale_before)
                    && !self.checked_quota.contains(&account.id)
            })
            .map(|account| account.id.clone())
            .collect::<Vec<_>>();
        if profile_ids.is_empty() {
            return;
        }
        self.checked_quota.extend(profile_ids.iter().cloned());
        // Failures keep the cached values, which are displayed with their age.
        let _ = tokio::time::timeout(
            STALE_REFRESH_TIMEOUT,
            manager.execute_with_context(
                AccountManagerOperation::Refresh {
                    profile_ids: Some(profile_ids),
                },
                context,
            ),
        )
        .await;
        let _ = tokio::time::timeout(STALE_REFRESH_TIMEOUT, self.reload(manager)).await;
    }

    pub(super) async fn execute_quick(
        &mut self,
        action: MenuAction,
        manager: &Arc<AccountManager>,
        language: NativeAccountLanguage,
        context: &crate::account_management::AccountOperationContext,
    ) -> anyhow::Result<MenuOutcome> {
        let fresh = FrozenAccountInventory::from_inventory(manager.inventory().await?);
        let operation = match action {
            MenuAction::SelectSubscription(index) => {
                let target = self.account(index)?.clone();
                anyhow::ensure!(
                    matches!(target.detail, AccountDetail::Subscription { .. })
                        && !target.disabled
                        && target.login_state == "signedIn"
                        && matches!(target.state.as_str(), "ready" | "paused"),
                    "This subscription is unavailable. Inspect its account actions before selecting it."
                );
                validate_target(&target, &fresh)?;
                self.validate_identity(
                    &target,
                    self.identities.get(&target.id).and_then(Option::as_deref),
                    manager,
                )?;
                let current = fresh
                    .accounts
                    .iter()
                    .find(|account| account.id == target.id)
                    .ok_or_else(|| anyhow::anyhow!("Subscription no longer appears"))?;
                anyhow::ensure!(
                    matches!(current.state.as_str(), "ready" | "paused"),
                    "Subscription availability changed. Refresh before selecting it."
                );
                AccountManagerOperation::Use {
                    profile_id: target.id,
                }
            }
            MenuAction::Automatic => AccountManagerOperation::Automatic,
            MenuAction::SetStrategy(strategy) => AccountManagerOperation::Settings {
                values: serde_json::json!({"rotation_strategy": strategy}),
            },
            _ => anyhow::bail!("This action requires explicit confirmation"),
        };
        validate_settings(&operation, &self.inventory, &fresh)?;
        context.ensure_current().await?;
        let result = manager.execute_with_context(operation, context).await?;
        self.reload(manager).await?;
        if let MenuAction::SetStrategy(expected) = action {
            anyhow::ensure!(
                self.inventory.rotation_strategy()? == expected,
                "The requested strategy was saved, but a higher-priority configuration keeps another strategy active."
            );
        }
        Ok(MenuOutcome::Completed(
            dialogs::receipt(&result.message, language).into(),
        ))
    }
}
