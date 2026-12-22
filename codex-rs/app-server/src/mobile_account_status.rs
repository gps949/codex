//! Bounded account views for narrow mobile surfaces. Quota values are observations, not balances.

use chrono::DateTime;
use chrono::Utc;
use codex_app_server_protocol::AccountPoolAccount;
use codex_app_server_protocol::AccountPoolAvailability;
use codex_app_server_protocol::AccountPoolRateLimitWindow;
use codex_app_server_protocol::AccountPoolReadResponse;
use codex_app_server_protocol::RateLimitSnapshot;
use codex_login::format_primary_window_reset;
use codex_login::format_relative_reset;
use codex_login::visible_window_warmup_status;

pub(crate) fn pool_caption(pool: &AccountPoolReadResponse) -> Option<String> {
    pool.enabled.then(|| {
        let ready = pool
            .accounts
            .iter()
            .filter(|account| matches!(account.availability, AccountPoolAvailability::Available))
            .count();
        let name = pool
            .accounts
            .iter()
            .find(|account| Some(account.profile_id.as_str()) == pool.active_profile_id.as_deref())
            .map(|account| compact_label(&label(account), 16))
            .unwrap_or_else(|| "Codex".into());
        format!("{name} · {ready}/{} ready", pool.accounts.len())
    })
}

/// Titles quota windows as observations of the current execution account.
pub(crate) fn quota_caption(pool: &AccountPoolReadResponse) -> Option<String> {
    pool.enabled.then(|| {
        pool.accounts
            .iter()
            .find(|account| Some(account.profile_id.as_str()) == pool.active_profile_id.as_deref())
            .map(|account| format!("{} · Current quota", compact_label(&label(account), 16)))
            .unwrap_or_else(|| "No current account · Quota".into())
    })
}

pub(crate) fn account_caption(pool: &AccountPoolReadResponse) -> String {
    pool_caption(pool).unwrap_or_else(|| "Account pool is not configured.".into())
}

pub(crate) fn label(account: &AccountPoolAccount) -> String {
    compact_label(
        codex_login::account_display_name(
            account.label.as_deref(),
            account.email.as_deref(),
            &account.profile_id,
        ),
        32,
    )
}

pub(crate) fn compact_label(text: &str, max: usize) -> String {
    let mut chars = text
        .chars()
        .map(|character| match character {
            '\n' | '\r' | '\t' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '\\' => ' ',
            other => other,
        })
        .filter(|character| {
            !character.is_control()
                && !matches!(character, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        });
    let mut label: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        label.push('…');
    }
    label
}

pub(crate) fn overlay_snapshot(snapshot: &mut RateLimitSnapshot, caption: &str) {
    if snapshot.limit_id.as_deref().is_none_or(|id| id == "codex") {
        snapshot.limit_name = Some(caption.to_string());
    }
}

pub(crate) fn resolve<'a>(
    pool: &'a AccountPoolReadResponse,
    selector: &str,
) -> Result<&'a AccountPoolAccount, String> {
    let selector = selector.trim();
    let selector = if let Some(quote @ ('"' | '\'')) = selector.chars().next() {
        selector
            .strip_prefix(quote)
            .and_then(|value| value.strip_suffix(quote))
            .ok_or("Close the quoted account name.")?
    } else {
        selector
    };
    if selector.is_empty() {
        return Err("Specify an account: /account use <label>".into());
    }
    if let Some(account) = pool
        .accounts
        .iter()
        .find(|account| account.profile_id == selector)
    {
        return Ok(account);
    }
    if let Some(prefix) = selector.strip_prefix('@') {
        if prefix.is_empty() {
            return Err("Specify an account selector from /account list.".into());
        }
        if let Some(account) = pool
            .accounts
            .iter()
            .find(|account| account.profile_id == prefix)
        {
            return Ok(account);
        }
        let mut matches = pool
            .accounts
            .iter()
            .filter(|account| account.profile_id.starts_with(prefix));
        return match (matches.next(), matches.next()) {
            (Some(account), None) => Ok(account),
            (None, _) => {
                let lower_prefix = prefix.to_ascii_lowercase();
                let mut ci_matches = pool.accounts.iter().filter(|account| {
                    account
                        .profile_id
                        .to_ascii_lowercase()
                        .starts_with(&lower_prefix)
                });
                match (ci_matches.next(), ci_matches.next()) {
                    (Some(account), None) => Ok(account),
                    (None, _) => {
                        Err("Account not found. Use /account list to see account selectors.".into())
                    }
                    (Some(_), Some(_)) => Err(
                        "Ambiguous account selector. Use a longer profile ID prefix from /account list."
                            .into(),
                    ),
                }
            }
            (Some(_), Some(_)) => Err(
                "Ambiguous account selector. Use a longer profile ID prefix from /account list."
                    .into(),
            ),
        };
    }
    let mut matches = pool.accounts.iter().filter(|account| {
        account.label.as_deref() == Some(selector)
            || account.email.as_deref() == Some(selector)
            || label(account) == selector
    });
    match (matches.next(), matches.next()) {
        (Some(account), None) => Ok(account),
        (None, _) => {
            let mut ci_matches = pool.accounts.iter().filter(|account| {
                account
                    .label
                    .as_deref()
                    .is_some_and(|value| value.eq_ignore_ascii_case(selector))
                    || account
                        .email
                        .as_deref()
                        .is_some_and(|value| value.eq_ignore_ascii_case(selector))
                    || label(account).eq_ignore_ascii_case(selector)
            });
            match (ci_matches.next(), ci_matches.next()) {
                (Some(account), None) => Ok(account),
                (None, _) => Err("Account not found. Use /account to see available names.".into()),
                (Some(_), Some(_)) => Err(
                    "Ambiguous account name. Use an @account selector from /account list.".into(),
                ),
            }
        }
        (Some(_), Some(_)) => {
            Err("Ambiguous account name. Use an @account selector from /account list.".into())
        }
    }
}

pub(crate) fn page_accounts(
    pool: &AccountPoolReadResponse,
    page: usize,
) -> Result<Vec<&AccountPoolAccount>, String> {
    const PAGE_SIZE: usize = 4;
    let pages = pool.accounts.len().div_ceil(PAGE_SIZE).max(1);
    if page == 0 || page > pages {
        return Err(format!(
            "Page out of range. Use /account list 1 through {pages}."
        ));
    }
    let mut accounts: Vec<_> = pool.accounts.iter().collect();
    accounts.sort_by_key(|account| (!account.is_active, account.priority, &account.profile_id));
    Ok(accounts
        .into_iter()
        .skip((page - 1) * PAGE_SIZE)
        .take(PAGE_SIZE)
        .collect())
}

pub(crate) fn list(pool: &AccountPoolReadResponse, page: usize) -> Result<String, String> {
    list_at(pool, page, Utc::now())
}

fn list_at(
    pool: &AccountPoolReadResponse,
    page: usize,
    now: DateTime<Utc>,
) -> Result<String, String> {
    const PAGE_SIZE: usize = 4;
    let pages = pool.accounts.len().div_ceil(PAGE_SIZE).max(1);
    let accounts = page_accounts(pool, page)?;
    let mut lines = vec![format!("Accounts · {page}/{pages}"), "Cached quota".into()];
    for account in accounts {
        let name = label(account);
        let state = availability(account, now);
        let current = if account.is_active { " · Current" } else { "" };
        lines.push(format!("\n{name}{current}{state}"));
        lines.push(selection_control(pool, account));
        for (name, window, primary) in [
            ("Primary", account.rate_limits.primary.as_ref(), true),
            ("Secondary", account.rate_limits.secondary.as_ref(), false),
        ] {
            let observed_at = if primary {
                account.rate_limits.primary_observed_at
            } else {
                account.rate_limits.secondary_observed_at
            };
            lines.push(format!(
                "{name}: {} used · {}\nReset: {}",
                usage(window),
                observation_age(observed_at, now),
                reset_label(window, primary, now)
            ));
        }
    }
    if page < pages {
        lines.push(format!("\nNext: /account list {}", page + 1));
    }
    lines.push("\nEach window retains its last accepted observation.\nDetails: /account show <label|@selector>\nControls: /account help".into());
    Ok(lines.join("\n"))
}

pub(crate) fn detail(pool: &AccountPoolReadResponse, selector: &str) -> Result<String, String> {
    detail_at(pool, selector, Utc::now())
}

fn detail_at(
    pool: &AccountPoolReadResponse,
    selector: &str,
    now: DateTime<Utc>,
) -> Result<String, String> {
    let account = resolve(pool, selector)?;
    let name = label(account);
    let state = availability(account, now);
    let current = if account.is_active { " · Current" } else { "" };
    let mut lines = vec![format!("{name}{current}{state}"), "Cached quota".into()];
    if let Some(email) = account.email.as_deref() {
        lines.push(format!("Email: {}", compact_label(email, 80)));
    }
    if let Some(plan) = account.plan_type {
        lines.push(format!(
            "Plan: {}",
            format!("{plan:?}").to_ascii_lowercase()
        ));
    }
    lines.push(selection_control(pool, account));
    for (name, window, primary) in [
        ("Primary", account.rate_limits.primary.as_ref(), true),
        ("Secondary", account.rate_limits.secondary.as_ref(), false),
    ] {
        let observed_at = if primary {
            account.rate_limits.primary_observed_at
        } else {
            account.rate_limits.secondary_observed_at
        };
        lines.push(format!(
            "{name}: {} used\nReset: {}\nObserved: {} · {}",
            usage(window),
            reset_label(window, primary, now),
            timestamp(observed_at),
            observation_age(observed_at, now),
        ));
    }
    if let Some(paid_credits) = paid_credits_summary(&account.rate_limits) {
        lines.push(format!("Paid credits: {paid_credits}"));
    }
    if let Some(warmup) = &account.window_warmup {
        let observation = codex_login::WindowWarmupObservation {
            outcome: match warmup.outcome {
                codex_app_server_protocol::AccountPoolWindowWarmupOutcome::Succeeded => {
                    codex_login::WindowWarmupOutcome::Succeeded
                }
                codex_app_server_protocol::AccountPoolWindowWarmupOutcome::Failed => {
                    codex_login::WindowWarmupOutcome::Failed
                }
                codex_app_server_protocol::AccountPoolWindowWarmupOutcome::SkippedNoAuth => {
                    codex_login::WindowWarmupOutcome::SkippedNoAuth
                }
            },
            phase: warmup.phase.map(|phase| match phase {
                codex_app_server_protocol::AccountPoolWindowWarmupPhase::InProgress => {
                    codex_login::WindowWarmupPhase::InProgress
                }
                codex_app_server_protocol::AccountPoolWindowWarmupPhase::Unconfirmed => {
                    codex_login::WindowWarmupPhase::Unconfirmed
                }
            }),
            attempted_at: DateTime::<Utc>::from_timestamp(warmup.attempted_at, 0).unwrap_or(now),
            retry_after: warmup
                .retry_after
                .and_then(|timestamp| DateTime::<Utc>::from_timestamp(timestamp, 0)),
            consecutive_failures: warmup.consecutive_failures.unwrap_or(1),
            request_generation: 0,
        };
        if let Some(status) = visible_window_warmup_status(
            &observation,
            account
                .rate_limits
                .primary
                .as_ref()
                .map(|window| window.used_percent),
            now,
        ) {
            lines.push(format!("Warmup: {status}"));
        }
    }
    lines.push("Cached values remain if refresh fails.".into());
    Ok(lines.join("\n"))
}

pub(crate) fn settings(pool: &codex_config::AccountPoolConfigToml) -> String {
    let strategy = match pool.effective_rotation_strategy() {
        codex_config::AccountPoolRotationStrategy::Smart => {
            "smart — follow priority, but use weekly quota before it expires"
        }
        codex_config::AccountPoolRotationStrategy::FillFirst => {
            "fill-first — use preferred accounts first"
        }
        codex_config::AccountPoolRotationStrategy::EarliestReset => {
            "earliest-reset — use the window that resets soonest"
        }
        codex_config::AccountPoolRotationStrategy::LeastUsed => {
            "least-used — use the account with the most remaining headroom"
        }
    };
    let early = pool
        .effective_preemptive_switch_percent()
        .zip(pool.effective_mid_turn_switch_percent())
        .map(|(percent, mid_turn)| {
            if (mid_turn - percent).abs() > f64::EPSILON {
                format!(
                    "{percent:.0}% used ({mid_turn:.0}% while a turn runs); saved remainder stays reusable"
                )
            } else {
                format!("{percent:.0}% used; saved remainder stays reusable")
            }
        })
        .unwrap_or_else(|| "off".into());
    let warmup = if pool.effective_window_warmup() {
        "on"
    } else {
        "off"
    };
    let wait = pool.effective_reset_wait().as_secs() / 60;
    let resume = if wait > 0 {
        format!("on; up to {wait} min, cancellable")
    } else {
        "off".into()
    };
    let credits = match pool.effective_auto_reset_credits() {
        codex_config::AutoResetCredits::Never => "never (manual only)".into(),
        codex_config::AutoResetCredits::WhenPoolExhausted => format!(
            "only when all accounts exhaust and natural reset is more than {} min away",
            pool.effective_reset_credit_min_wait_minutes()
        ),
    };
    let overage_credits = if pool.effective_use_overage_credits() {
        "on (only after all free windows exhaust)"
    } else {
        "off"
    };
    format!(
        "Pool settings\nStrategy: {strategy}\nEarly rotation: {early}\nReturn to preferred: {}\nWarmup: {warmup}; every {} min, uses a tiny request\nWait and resume: {resume}\nAuto reset credits: {credits}\nPaid overage credits: {overage_credits}\n\nControls\n/account overview\n/account refresh [all|<label|@selector>]\n/account enable|disable <label|@selector>\n/account strategy smart|fill-first|earliest-reset|least-used\n/account warmup on|off\n/account resume on|off\n/account wait <minutes: 0..1440>\n/account reset-credits never|when-pool-exhausted\n/account overage-credits on|off\n\nQuota observations are not additive balances. Partial output or unresolved tools may require manual reconciliation.",
        pool.effective_return_to_preferred(),
        pool.effective_window_warmup_interval().as_secs() / 60,
    )
}

fn paid_credits_summary(
    limits: &codex_app_server_protocol::AccountPoolRateLimits,
) -> Option<String> {
    if limits.spend_control_reached == Some(true) {
        return Some("limit reached".into());
    }
    let credits = limits.credits.as_ref()?;
    if credits.unlimited {
        return Some("unlimited".into());
    }
    if !credits.has_credits {
        return None;
    }
    let trimmed = credits.balance.as_deref().map(str::trim).unwrap_or("");
    let units = if let Ok(int_value) = trimmed.parse::<i64>()
        && int_value > 0
    {
        Some(int_value.to_string())
    } else if let Ok(value) = trimmed.parse::<f64>()
        && value.is_finite()
        && value > 0.0
    {
        Some((value.round() as i64).to_string())
    } else {
        None
    };
    Some(units.map_or_else(|| "available".into(), |units| format!("{units} credits")))
}

pub(crate) fn overview(
    pool: &AccountPoolReadResponse,
    strategy: codex_config::AccountPoolRotationStrategy,
) -> String {
    overview_at(pool, strategy, Utc::now())
}

fn overview_at(
    pool: &AccountPoolReadResponse,
    strategy: codex_config::AccountPoolRotationStrategy,
    now: DateTime<Utc>,
) -> String {
    const MAX_OVERVIEW_ACCOUNTS: usize = 10;
    let ready = pool
        .accounts
        .iter()
        .filter(|account| matches!(account.availability, AccountPoolAvailability::Available))
        .count();
    let cooling = pool
        .accounts
        .iter()
        .filter(|account| {
            matches!(
                account.availability,
                AccountPoolAvailability::Exhausted { .. }
            )
        })
        .count();
    let disabled = pool
        .accounts
        .iter()
        .filter(|account| matches!(account.availability, AccountPoolAvailability::Disabled))
        .count();
    let strategy_name = match strategy {
        codex_config::AccountPoolRotationStrategy::Smart => "smart",
        codex_config::AccountPoolRotationStrategy::FillFirst => "fill-first",
        codex_config::AccountPoolRotationStrategy::EarliestReset => "earliest-reset",
        codex_config::AccountPoolRotationStrategy::LeastUsed => "least-used",
    };
    let mut summary = format!(
        "Pool overview · {ready}/{} ready · {strategy_name}",
        pool.accounts.len()
    );
    if cooling > 0 || disabled > 0 {
        summary.push_str(&format!("\nCooling: {cooling} · Disabled: {disabled}"));
    }
    let mut accounts: Vec<_> = pool.accounts.iter().collect();
    accounts.sort_by_key(|account| (!account.is_active, account.priority, &account.profile_id));
    let mut lines = vec![summary];
    for account in accounts.iter().take(MAX_OVERVIEW_ACCOUNTS) {
        let name = label(account);
        let selector = account_selector(pool, account);
        let current = if account.is_active { " · Current" } else { "" };
        let state = availability(account, now);
        lines.push(format!("\n{name}{current}{state} ({selector})"));
        lines.push(format!(
            "  5h {} · {}",
            visual_window_bar(account.rate_limits.primary.as_ref(), now),
            reset_label(
                account.rate_limits.primary.as_ref(),
                /*primary*/ true,
                now
            )
        ));
        lines.push(format!(
            "  7d {} · {}",
            visual_window_bar(account.rate_limits.secondary.as_ref(), now),
            reset_label(
                account.rate_limits.secondary.as_ref(),
                /*primary*/ false,
                now
            )
        ));
    }
    if accounts.len() > MAX_OVERVIEW_ACCOUNTS {
        lines.push(format!(
            "\n+{} more · /account list <page>",
            accounts.len() - MAX_OVERVIEW_ACCOUNTS
        ));
    }
    lines.push(
        "\nQuick menu: /account [en|zh] · Refresh all: /account refresh\nSwitch: /account use <@selector> · Auto: /account auto"
            .into(),
    );
    lines.join("\n")
}

fn visual_window_bar(window: Option<&AccountPoolRateLimitWindow>, now: DateTime<Utc>) -> String {
    let Some(window) = window.filter(|window| window.used_percent.is_finite()) else {
        return "[··········] unknown".into();
    };
    if window
        .resets_at
        .and_then(|ts| DateTime::<Utc>::from_timestamp(ts, 0))
        .is_some_and(|reset| reset <= now)
    {
        return format!(
            "[··········] {:.0}% cached (reset passed)",
            window.used_percent.clamp(0.0, 100.0)
        );
    }
    let used = window.used_percent.clamp(0.0, 100.0);
    let left = (100.0 - used).clamp(0.0, 100.0);
    let filled = ((used / 10.0).round() as usize).min(10);
    let bar = format!("{}{}", "█".repeat(filled), "░".repeat(10 - filled));
    format!("[{bar}] {used:.0}% used ({left:.0}% left)")
}

pub(crate) fn warmup_status(
    pool: &AccountPoolReadResponse,
    debug: &codex_app_server_protocol::AccountPoolWarmupDebugResponse,
    page: usize,
) -> Result<String, String> {
    let accounts = page_accounts(pool, page)?;
    let pages = pool.accounts.len().div_ceil(4).max(1);
    let mut lines = vec![
        format!("Standby warmup · {page}/{pages}"),
        format!(
            "Automatic: {} · Task: {}",
            if debug.enabled { "on" } else { "off" },
            if debug.task_running {
                "running"
            } else {
                "stopped"
            }
        ),
        format!(
            "Checks: every {} min; one standby per pass",
            debug.interval_seconds / 60
        ),
    ];
    if debug.pass_requested {
        lines.push("One pass requested; refresh this status after it finishes.".into());
    }
    for account in accounts {
        let entry = debug
            .accounts
            .iter()
            .find(|entry| entry.profile_id == account.profile_id);
        lines.push(format!("\n{}", label(account)));
        lines.push(
            entry
                .and_then(|entry| entry.status.as_deref())
                .map(|status| compact_label(status, 120))
                .unwrap_or_else(|| "No recent warmup attempt recorded".into()),
        );
        if let Some(reason) = entry.and_then(|entry| entry.candidate_reason.as_deref()) {
            lines.push(format!("Next: {}", compact_label(reason, 140)));
        }
        if let Some(attempted_at) = entry.and_then(|entry| entry.attempted_at) {
            lines.push(format!("Attempt: {}", timestamp(Some(attempted_at))));
        }
    }
    if page < pages {
        lines.push(format!("\nNext page: /account warmup {}", page + 1));
    }
    lines.push("\nControls: /account warmup on|off\nRequest one pass: /account warmup now (may use quota)\n0% does not prove a request was never sent. Pending starts use quota-only confirmation before another generation.".into());
    Ok(lines.join("\n"))
}

fn account_selector(pool: &AccountPoolReadResponse, account: &AccountPoolAccount) -> String {
    let id = &account.profile_id;
    for (end, _) in id.char_indices().filter(|(end, _)| *end >= 8) {
        let prefix = &id[..end];
        if pool
            .accounts
            .iter()
            .filter(|other| other.profile_id.starts_with(prefix))
            .count()
            == 1
        {
            return format!("@{prefix}");
        }
    }
    format!("@{id}")
}

fn selection_control(pool: &AccountPoolReadResponse, account: &AccountPoolAccount) -> String {
    let selector = account_selector(pool, account);
    match account.availability {
        AccountPoolAvailability::Available => format!("Select: /account use {selector}"),
        AccountPoolAvailability::Exhausted { .. } => {
            format!("Retry: /account retry {selector} (probes quota)")
        }
        AccountPoolAvailability::Disabled => {
            "Enable this account on the host before selecting it.".into()
        }
        AccountPoolAvailability::AuthenticationUnavailable { .. } => {
            "Sign in again on the host before selecting this account.".into()
        }
    }
}

fn usage(window: Option<&AccountPoolRateLimitWindow>) -> String {
    window
        .filter(|window| window.used_percent.is_finite())
        .map(|window| format!("{:.0}%", window.used_percent.clamp(0.0, 100.0)))
        .unwrap_or_else(|| "unknown".into())
}

fn availability(account: &AccountPoolAccount, now: DateTime<Utc>) -> String {
    match &account.availability {
        AccountPoolAvailability::Available => String::new(),
        AccountPoolAvailability::Exhausted { resets_at } => match resets_at {
            Some(resets_at) => match DateTime::<Utc>::from_timestamp(*resets_at, 0) {
                Some(reset) if reset > now => {
                    format!(" · Retry {}", format_relative_reset(reset, now))
                }
                Some(_) => " · Retry ready".into(),
                None => " · Quota unavailable".into(),
            },
            None => " · Quota unavailable".into(),
        },
        AccountPoolAvailability::Disabled => " · Disabled".into(),
        AccountPoolAvailability::AuthenticationUnavailable { .. } => " · Login required".into(),
    }
}

fn reset_label(
    window: Option<&AccountPoolRateLimitWindow>,
    primary: bool,
    now: DateTime<Utc>,
) -> String {
    let Some(window) = window else {
        return "unknown".into();
    };
    if primary && window.used_percent <= 0.0 {
        return format_primary_window_reset(window.used_percent, window.resets_at, now);
    }
    match window
        .resets_at
        .and_then(|ts| DateTime::<Utc>::from_timestamp(ts, 0))
    {
        Some(reset) if reset <= now => "passed · awaiting refresh".into(),
        Some(reset) => format_relative_reset(reset, now),
        None => "unknown".into(),
    }
}

fn observation_age(value: Option<i64>, now: DateTime<Utc>) -> String {
    let Some(observed_at) =
        value.and_then(|value| DateTime::<Utc>::from_timestamp(value, /*nsecs*/ 0))
    else {
        return "age unknown".into();
    };
    if observed_at > now {
        return "clock skew".into();
    }
    let minutes = now.signed_duration_since(observed_at).num_minutes();
    match minutes {
        0 => "< 1m old".into(),
        1..=59 => format!("{minutes}m old"),
        60..=1439 => format!("{}h old", minutes / 60),
        _ => format!("{}d old", minutes / 1440),
    }
}

fn timestamp(value: Option<i64>) -> String {
    value
        .and_then(|value| DateTime::from_timestamp(value, 0))
        .map(|time| time.format("%m-%d %H:%M UTC").to_string())
        .unwrap_or_else(|| "unknown".into())
}

#[cfg(test)]
#[path = "mobile_account_status_tests.rs"]
mod tests;
