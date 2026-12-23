//! Bounded account views for narrow mobile surfaces. Quota values are observations, not balances.

use crate::native_account_capabilities::NativeAccountLanguage;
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

/// Formats one of two translations that capture the same variables.
macro_rules! localized {
    ($language:expr, $en:literal, $zh:literal $(, $arg:expr)* $(,)?) => {
        match $language {
            NativeAccountLanguage::English => format!($en $(, $arg)*),
            NativeAccountLanguage::Chinese => format!($zh $(, $arg)*),
        }
    };
}
pub(crate) use localized;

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
    language: NativeAccountLanguage,
) -> Result<&'a AccountPoolAccount, String> {
    let selector = selector.trim();
    let selector = if let Some(quote @ ('"' | '\'')) = selector.chars().next() {
        selector
            .strip_prefix(quote)
            .and_then(|value| value.strip_suffix(quote))
            .ok_or(language.text("Close the quoted account name.", "请补全账号名称的引号。"))?
    } else {
        selector
    };
    if selector.is_empty() {
        return Err(language
            .text(
                "Specify an account: /account use <label>",
                "请指定账号：/account use <名称>",
            )
            .into());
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
            return Err(language
                .text(
                    "Specify an account selector from /account list.",
                    "请填写 /account list 中的账号选择符。",
                )
                .into());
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
                        Err(language.text("Account not found. Use /account list to see account selectors.", "找不到该账号。用 /account list 查看账号选择符。").into())
                    }
                    (Some(_), Some(_)) => Err(
                        language.text("Ambiguous account selector. Use a longer profile ID prefix from /account list.", "选择符匹配到多个账号。请使用 /account list 中更长的 ID 前缀。")
                            .into(),
                    ),
                }
            }
            (Some(_), Some(_)) => Err(
                language.text("Ambiguous account selector. Use a longer profile ID prefix from /account list.", "选择符匹配到多个账号。请使用 /account list 中更长的 ID 前缀。")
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
                (None, _) => Err(language
                    .text(
                        "Account not found. Use /account to see available names.",
                        "找不到该账号。用 /account 查看可用名称。",
                    )
                    .into()),
                (Some(_), Some(_)) => Err(language
                    .text(
                        "Ambiguous account name. Use an @account selector from /account list.",
                        "名称匹配到多个账号。请使用 /account list 中的 @选择符。",
                    )
                    .into()),
            }
        }
        (Some(_), Some(_)) => Err(language
            .text(
                "Ambiguous account name. Use an @account selector from /account list.",
                "名称匹配到多个账号。请使用 /account list 中的 @选择符。",
            )
            .into()),
    }
}

pub(crate) fn page_accounts(
    pool: &AccountPoolReadResponse,
    page: usize,
    language: NativeAccountLanguage,
) -> Result<Vec<&AccountPoolAccount>, String> {
    const PAGE_SIZE: usize = 4;
    let pages = pool.accounts.len().div_ceil(PAGE_SIZE).max(1);
    if page == 0 || page > pages {
        return Err(localized!(
            language,
            "Page out of range. Use /account list 1 through {pages}.",
            "页码超出范围。可用 /account list 1 到 {pages}。"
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

pub(crate) fn list(
    pool: &AccountPoolReadResponse,
    page: usize,
    language: NativeAccountLanguage,
) -> Result<String, String> {
    list_at(pool, page, Utc::now(), language)
}

fn list_at(
    pool: &AccountPoolReadResponse,
    page: usize,
    now: DateTime<Utc>,
    language: NativeAccountLanguage,
) -> Result<String, String> {
    const PAGE_SIZE: usize = 4;
    let pages = pool.accounts.len().div_ceil(PAGE_SIZE).max(1);
    let accounts = page_accounts(pool, page, language)?;
    let mut lines = vec![
        localized!(
            language,
            "Accounts · {page}/{pages}",
            "账号 · {page}/{pages}"
        ),
        language.text("Cached quota", "缓存额度").into(),
    ];
    for account in accounts {
        let name = label(account);
        let state = availability(account, now, language);
        let current = if account.is_active {
            language.text(" · Current", " · 当前")
        } else {
            ""
        };
        lines.push(format!("\n{name}{current}{state}"));
        lines.push(selection_control(pool, account, language));
        for (name, window, primary) in [
            (
                language.text("Primary", "主额度"),
                account.rate_limits.primary.as_ref(),
                true,
            ),
            (
                language.text("Secondary", "次额度"),
                account.rate_limits.secondary.as_ref(),
                false,
            ),
        ] {
            let observed_at = if primary {
                account.rate_limits.primary_observed_at
            } else {
                account.rate_limits.secondary_observed_at
            };
            lines.push(localized!(
                language,
                "{name}: {} used · {}\nReset: {}",
                "{name}：已用 {} · {}\n重置：{}",
                usage(window, language),
                observation_age(observed_at, now, language),
                reset_label(window, primary, now, language)
            ));
        }
    }
    if page < pages {
        lines.push(localized!(
            language,
            "\nNext: /account list {}",
            "\n下一页：/account list {}",
            page + 1
        ));
    }
    lines.push(language.text("\nEach window retains its last accepted observation.\nDetails: /account show <label|@selector>\nControls: /account help", "\n每个额度窗口保留最近一次有效记录。\n详情：/account show <名称|@选择符>\n命令：/account help").into());
    Ok(lines.join("\n"))
}

pub(crate) fn detail(
    pool: &AccountPoolReadResponse,
    selector: &str,
    language: NativeAccountLanguage,
) -> Result<String, String> {
    detail_at(pool, selector, Utc::now(), language)
}

fn detail_at(
    pool: &AccountPoolReadResponse,
    selector: &str,
    now: DateTime<Utc>,
    language: NativeAccountLanguage,
) -> Result<String, String> {
    let account = resolve(pool, selector, language)?;
    let name = label(account);
    let state = availability(account, now, language);
    let current = if account.is_active {
        language.text(" · Current", " · 当前")
    } else {
        ""
    };
    let mut lines = vec![
        format!("{name}{current}{state}"),
        language.text("Cached quota", "缓存额度").into(),
    ];
    if let Some(email) = account.email.as_deref() {
        lines.push(localized!(
            language,
            "Email: {}",
            "邮箱：{}",
            compact_label(email, 80)
        ));
    }
    if let Some(plan) = account.plan_type {
        lines.push(localized!(
            language,
            "Plan: {}",
            "套餐：{}",
            format!("{plan:?}").to_ascii_lowercase()
        ));
    }
    lines.push(localized!(
        language,
        "Priority: {}",
        "优先级：{}",
        account.priority
    ));
    lines.push(selection_control(pool, account, language));
    for (name, window, primary) in [
        (
            language.text("Primary", "主额度"),
            account.rate_limits.primary.as_ref(),
            true,
        ),
        (
            language.text("Secondary", "次额度"),
            account.rate_limits.secondary.as_ref(),
            false,
        ),
    ] {
        let observed_at = if primary {
            account.rate_limits.primary_observed_at
        } else {
            account.rate_limits.secondary_observed_at
        };
        lines.push(localized!(
            language,
            "{name}: {} used\nReset: {}\nObserved: {} · {}",
            "{name}：已用 {}\n重置：{}\n记录时间：{} · {}",
            usage(window, language),
            reset_label(window, primary, now, language),
            timestamp(observed_at, language),
            observation_age(observed_at, now, language),
        ));
    }
    if let Some(paid_credits) = paid_credits_summary(&account.rate_limits, language) {
        lines.push(localized!(
            language,
            "Paid credits: {paid_credits}",
            "付费余额：{paid_credits}"
        ));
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
            let status = warmup_text(&status, language);
            lines.push(localized!(language, "Warmup: {status}", "预热：{status}"));
        }
    }
    lines.push(
        language
            .text(
                "Cached values remain if refresh fails.",
                "刷新失败时保留缓存数据。",
            )
            .into(),
    );
    Ok(lines.join("\n"))
}

pub(crate) fn settings(
    pool: &codex_config::AccountPoolConfigToml,
    language: NativeAccountLanguage,
) -> String {
    let strategy = match pool.effective_rotation_strategy() {
        codex_config::AccountPoolRotationStrategy::Smart => language.text(
            "smart — follow priority, but use weekly quota before it expires",
            "smart（智能）— 按优先级使用，并先用掉快到期的周额度",
        ),
        codex_config::AccountPoolRotationStrategy::FillFirst => language.text(
            "fill-first — use preferred accounts first",
            "fill-first（按优先级）— 先用首选账号",
        ),
        codex_config::AccountPoolRotationStrategy::EarliestReset => language.text(
            "earliest-reset — use the window that resets soonest",
            "earliest-reset（按重置时间）— 先用最早重置的额度窗口",
        ),
        codex_config::AccountPoolRotationStrategy::LeastUsed => language.text(
            "least-used — use the account with the most remaining headroom",
            "least-used（按剩余额度）— 先用剩余最多的账号",
        ),
    };
    let early = pool
        .effective_preemptive_switch_percent()
        .zip(pool.effective_mid_turn_switch_percent())
        .map(|(percent, mid_turn)| {
            if (mid_turn - percent).abs() > f64::EPSILON {
                localized!(
                    language,
                    "{percent:.0}% used ({mid_turn:.0}% while a turn runs); saved remainder stays reusable",
                    "用到 {percent:.0}%（任务进行中为 {mid_turn:.0}%）；剩余额度仍可备用"
                )
            } else {
                localized!(
                    language,
                    "{percent:.0}% used; saved remainder stays reusable",
                    "用到 {percent:.0}%；剩余额度仍可备用"
                )
            }
        })
        .unwrap_or_else(|| language.text("off", "关").into());
    let warmup = if pool.effective_window_warmup() {
        language.text("on", "开")
    } else {
        language.text("off", "关")
    };
    let wait = pool.effective_reset_wait().as_secs() / 60;
    let resume = if wait > 0 {
        localized!(
            language,
            "on; up to {wait} min, cancellable",
            "开；最多 {wait} 分钟，可取消"
        )
    } else {
        language.text("off", "关").into()
    };
    let credits = match pool.effective_auto_reset_credits() {
        codex_config::AutoResetCredits::Never => language
            .text("never (manual only)", "从不（仅手动）")
            .into(),
        codex_config::AutoResetCredits::WhenPoolExhausted => localized!(
            language,
            "only when all accounts exhaust and natural reset is more than {} min away",
            "仅在账号全部用完、且距自然重置超过 {} 分钟时",
            pool.effective_reset_credit_min_wait_minutes()
        ),
    };
    let overage_credits = if pool.effective_use_overage_credits() {
        language.text(
            "on (only after all free windows exhaust)",
            "开（仅在免费额度全部用完后）",
        )
    } else {
        language.text("off", "关")
    };
    let return_to_preferred = if pool.effective_return_to_preferred() {
        language.text("true", "开")
    } else {
        language.text("false", "关")
    };
    localized!(
        language,
        "Pool settings\nStrategy: {strategy}\nEarly rotation: {early}\nReturn to preferred: {}\nWarmup: {warmup}; every {} min, uses a tiny request\nWait and resume: {resume}\nAuto reset credits: {credits}\nPaid overage credits: {overage_credits}\n\nControls\n/account overview\n/account refresh [all|<label|@selector>]\n/account enable|disable <label|@selector>\n/account priority <label|@selector> <number>\n/account strategy smart|fill-first|earliest-reset|least-used\n/account warmup on|off\n/account resume on|off\n/account wait <minutes: 0..1440>\n/account reset-credits never|when-pool-exhausted\n/account overage-credits on|off\n\nQuota observations are not additive balances. Partial output or unresolved tools may require manual reconciliation.",
        "账号池设置\n策略：{strategy}\n提前切换：{early}\n回到首选账号：{}\n预热：{warmup}；每 {} 分钟检查，会发送极小的请求\n等待并接续：{resume}\n自动重置券：{credits}\n付费余额：{overage_credits}\n\n命令\n/account overview\n/account refresh [all|<名称|@选择符>]\n/account enable|disable <名称|@选择符>\n/account priority <名称|@选择符> <数字>\n/account strategy smart|fill-first|earliest-reset|least-used\n/account warmup on|off\n/account resume on|off\n/account wait <分钟：0..1440>\n/account reset-credits never|when-pool-exhausted\n/account overage-credits on|off\n\n各账号的额度记录不能相加当作余额。输出不完整或工具未结束时，可能需要手动核对。",
        return_to_preferred,
        pool.effective_window_warmup_interval().as_secs() / 60,
    )
}

fn paid_credits_summary(
    limits: &codex_app_server_protocol::AccountPoolRateLimits,
    language: NativeAccountLanguage,
) -> Option<String> {
    if limits.spend_control_reached == Some(true) {
        return Some(language.text("limit reached", "已达上限").into());
    }
    let credits = limits.credits.as_ref()?;
    if credits.unlimited {
        return Some(language.text("unlimited", "不限").into());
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
    Some(units.map_or_else(
        || language.text("available", "可用").into(),
        |units| localized!(language, "{units} credits", "{units} 点"),
    ))
}

pub(crate) fn overview(
    pool: &AccountPoolReadResponse,
    strategy: codex_config::AccountPoolRotationStrategy,
    language: NativeAccountLanguage,
) -> String {
    overview_at(pool, strategy, Utc::now(), language)
}

pub(crate) fn strategy_name(strategy: codex_config::AccountPoolRotationStrategy) -> &'static str {
    match strategy {
        codex_config::AccountPoolRotationStrategy::Smart => "smart",
        codex_config::AccountPoolRotationStrategy::FillFirst => "fill-first",
        codex_config::AccountPoolRotationStrategy::EarliestReset => "earliest-reset",
        codex_config::AccountPoolRotationStrategy::LeastUsed => "least-used",
    }
}

fn overview_at(
    pool: &AccountPoolReadResponse,
    strategy: codex_config::AccountPoolRotationStrategy,
    now: DateTime<Utc>,
    language: NativeAccountLanguage,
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
    let strategy_name = strategy_name(strategy);
    let mut summary = localized!(
        language,
        "Pool overview · {ready}/{} ready · {strategy_name}",
        "账号池概览 · {ready}/{} 可用 · {strategy_name}",
        pool.accounts.len()
    );
    if cooling > 0 || disabled > 0 {
        summary.push_str(&localized!(
            language,
            "\nCooling: {cooling} · Disabled: {disabled}",
            "\n冷却中：{cooling} · 已停用：{disabled}"
        ));
    }
    let mut accounts: Vec<_> = pool.accounts.iter().collect();
    accounts.sort_by_key(|account| (!account.is_active, account.priority, &account.profile_id));
    let mut lines = vec![summary];
    for account in accounts.iter().take(MAX_OVERVIEW_ACCOUNTS) {
        let name = label(account);
        let selector = account_selector(pool, account);
        let current = if account.is_active {
            language.text(" · Current", " · 当前")
        } else {
            ""
        };
        let state = availability(account, now, language);
        lines.push(format!("\n{name}{current}{state} ({selector})"));
        lines.push(format!(
            "  5h {} · {}",
            visual_window_bar(account.rate_limits.primary.as_ref(), now, language),
            reset_label(
                account.rate_limits.primary.as_ref(),
                /*primary*/ true,
                now,
                language
            )
        ));
        lines.push(format!(
            "  7d {} · {}",
            visual_window_bar(account.rate_limits.secondary.as_ref(), now, language),
            reset_label(
                account.rate_limits.secondary.as_ref(),
                /*primary*/ false,
                now,
                language
            )
        ));
    }
    if accounts.len() > MAX_OVERVIEW_ACCOUNTS {
        lines.push(localized!(
            language,
            "\n+{} more · /account list <page>",
            "\n另有 {} 个 · /account list <页码>",
            accounts.len() - MAX_OVERVIEW_ACCOUNTS
        ));
    }
    lines.push(
        language.text("\nQuick menu: /account [en|zh] · Refresh all: /account refresh\nSwitch: /account use <@selector> · Auto: /account auto", "\n快捷菜单：/account [en|zh] · 全部刷新：/account refresh\n切换：/account use <@选择符> · 自动：/account auto")
            .into(),
    );
    lines.join("\n")
}

fn visual_window_bar(
    window: Option<&AccountPoolRateLimitWindow>,
    now: DateTime<Utc>,
    language: NativeAccountLanguage,
) -> String {
    let Some(window) = window.filter(|window| window.used_percent.is_finite()) else {
        return language
            .text("[··········] unknown", "[··········] 未知")
            .into();
    };
    if window
        .resets_at
        .and_then(|ts| DateTime::<Utc>::from_timestamp(ts, 0))
        .is_some_and(|reset| reset <= now)
    {
        return localized!(
            language,
            "[··········] {:.0}% cached (reset passed)",
            "[··········] {:.0}% 缓存（已过重置时间）",
            window.used_percent.clamp(0.0, 100.0)
        );
    }
    let used = window.used_percent.clamp(0.0, 100.0);
    let left = (100.0 - used).clamp(0.0, 100.0);
    let filled = ((used / 10.0).round() as usize).min(10);
    let bar = format!("{}{}", "█".repeat(filled), "░".repeat(10 - filled));
    localized!(
        language,
        "[{bar}] {used:.0}% used ({left:.0}% left)",
        "[{bar}] 已用 {used:.0}%（剩 {left:.0}%）"
    )
}

pub(crate) fn warmup_status(
    pool: &AccountPoolReadResponse,
    debug: &codex_app_server_protocol::AccountPoolWarmupDebugResponse,
    page: usize,
    language: NativeAccountLanguage,
) -> Result<String, String> {
    let accounts = page_accounts(pool, page, language)?;
    let pages = pool.accounts.len().div_ceil(4).max(1);
    let mut lines = vec![
        localized!(
            language,
            "Standby warmup · {page}/{pages}",
            "备用账号预热 · {page}/{pages}"
        ),
        localized!(
            language,
            "Automatic: {} · Task: {}",
            "自动：{} · 任务：{}",
            if debug.enabled {
                language.text("on", "开")
            } else {
                language.text("off", "关")
            },
            if debug.task_running {
                language.text("running", "运行中")
            } else {
                language.text("stopped", "已停止")
            }
        ),
        localized!(
            language,
            "Checks: every {} min; one standby per pass",
            "检查：每 {} 分钟一次，每次一个备用账号",
            debug.interval_seconds / 60
        ),
    ];
    if debug.pass_requested {
        lines.push(
            language
                .text(
                    "One pass requested; refresh this status after it finishes.",
                    "已请求检查一次；完成后请重新查看状态。",
                )
                .into(),
        );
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
                .map(|status| compact_label(&warmup_text(status, language), 120))
                .unwrap_or_else(|| {
                    language
                        .text("No recent warmup attempt recorded", "近期没有预热记录")
                        .into()
                }),
        );
        if let Some(reason) = entry.and_then(|entry| entry.candidate_reason.as_deref()) {
            let reason = compact_label(warmup_reason(reason, language), 140);
            lines.push(localized!(language, "Next: {reason}", "下一步：{reason}"));
        }
        if let Some(attempted_at) = entry.and_then(|entry| entry.attempted_at) {
            lines.push(localized!(
                language,
                "Attempt: {}",
                "尝试时间：{}",
                timestamp(Some(attempted_at), language)
            ));
        }
    }
    if page < pages {
        lines.push(localized!(
            language,
            "\nNext page: /account warmup {}",
            "\n下一页：/account warmup {}",
            page + 1
        ));
    }
    lines.push(language.text("\nControls: /account warmup on|off\nRequest one pass: /account warmup now (may use quota)\n0% does not prove a request was never sent. Pending starts use quota-only confirmation before another generation.", "\n命令：/account warmup on|off\n请求检查一次：/account warmup now（可能消耗额度）\n显示 0% 不代表没发送过请求。待确认的启动会先只查询额度，再决定是否重新发送。").into());
    Ok(lines.join("\n"))
}

fn warmup_text(status: &str, language: NativeAccountLanguage) -> String {
    if language == NativeAccountLanguage::English {
        return status.into();
    }
    let translated = match status {
        "5h confirmed" => "5h 窗口已启动",
        "warmup needs login" => "需要登录",
        "warmup in progress" => "正在预热",
        "warmup attempt; start unconfirmed" => "已尝试，尚未确认启动",
        "warmup sent; start unconfirmed" => "已发送，尚未确认启动",
        "warmup done; start unconfirmed" => "已完成，尚未确认启动",
        "warmup retry ready" => "可以重试",
        _ => {
            return if let Some(reset) = status.strip_prefix("warmup deferred; check ") {
                format!("已推迟，{}检查", reset_text(reset, language))
            } else if let Some(reset) = status.strip_prefix("warmup failed; retry ") {
                format!("失败，{}重试", reset_text(reset, language))
            } else {
                status.into()
            };
        }
    };
    translated.into()
}

fn warmup_reason(reason: &str, language: NativeAccountLanguage) -> &str {
    if language == NativeAccountLanguage::English {
        return reason;
    }
    match reason {
        "account disabled" => "账号已停用",
        "login required" => "需要登录",
        "quota cooldown" => "额度冷却中",
        "current execution account" => "当前使用的账号",
        "automatic warmup is off" => "自动预热已关闭",
        "eligible for quota check and warmup" => "可查询额度并预热",
        "attempt protected; quota-only confirmation or retry later" => {
            "避免重复发送；稍后只查询额度或重试"
        }
        "primary window already has usage" => "主额度窗口已有用量",
        "weekly quota exhausted" => "周额度已用完",
        "no generating request needed" => "无需发送请求",
        _ => reason,
    }
}

/// Translates the relative reset labels shared with the CLI and TUI.
fn reset_text(reset: &str, language: NativeAccountLanguage) -> String {
    if language == NativeAccountLanguage::English {
        return reset.into();
    }
    match reset {
        "due" => "已到期".into(),
        "unknown" => "未知".into(),
        "start unconfirmed" => "尚未确认启动".into(),
        _ => reset.strip_prefix("in ").map_or_else(
            || reset.into(),
            |countdown| {
                let parts: Vec<_> = countdown.split_whitespace().collect();
                if let [days, hours, minutes] = parts.as_slice()
                    && let (Some(d), Some(h), Some(m)) = (
                        days.strip_suffix('d'),
                        hours.strip_suffix('h'),
                        minutes.strip_suffix('m'),
                    )
                {
                    format!("{d} 天 {h} 小时 {m} 分后")
                } else {
                    format!("{countdown} 后")
                }
            },
        ),
    }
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

fn selection_control(
    pool: &AccountPoolReadResponse,
    account: &AccountPoolAccount,
    language: NativeAccountLanguage,
) -> String {
    let selector = account_selector(pool, account);
    match account.availability {
        AccountPoolAvailability::Available => localized!(
            language,
            "Select: /account use {selector}",
            "选用：/account use {selector}"
        ),
        AccountPoolAvailability::Exhausted { .. } => {
            localized!(
                language,
                "Retry: /account retry {selector} (probes quota)",
                "重试：/account retry {selector}（重新探测额度）"
            )
        }
        AccountPoolAvailability::Disabled => localized!(
            language,
            "Enable: /account enable {selector}",
            "启用：/account enable {selector}"
        ),
        AccountPoolAvailability::AuthenticationUnavailable { .. } => language
            .text(
                "Sign in again on the host before selecting this account.",
                "请先在主机上重新登录此账号。",
            )
            .into(),
    }
}

fn usage(window: Option<&AccountPoolRateLimitWindow>, language: NativeAccountLanguage) -> String {
    window
        .filter(|window| window.used_percent.is_finite())
        .map(|window| format!("{:.0}%", window.used_percent.clamp(0.0, 100.0)))
        .unwrap_or_else(|| language.text("unknown", "未知").into())
}

fn availability(
    account: &AccountPoolAccount,
    now: DateTime<Utc>,
    language: NativeAccountLanguage,
) -> String {
    match &account.availability {
        AccountPoolAvailability::Available => String::new(),
        AccountPoolAvailability::Exhausted { resets_at } => match resets_at {
            Some(resets_at) => match DateTime::<Utc>::from_timestamp(*resets_at, 0) {
                Some(reset) if reset > now => {
                    let reset = reset_text(&format_relative_reset(reset, now), language);
                    localized!(language, " · Retry {reset}", " · {reset}重试")
                }
                Some(_) => language.text(" · Retry ready", " · 可重试").into(),
                None => language
                    .text(" · Quota unavailable", " · 额度不可用")
                    .into(),
            },
            None => language
                .text(" · Quota unavailable", " · 额度不可用")
                .into(),
        },
        AccountPoolAvailability::Disabled => language.text(" · Disabled", " · 已停用").into(),
        AccountPoolAvailability::AuthenticationUnavailable { .. } => {
            language.text(" · Login required", " · 需要登录").into()
        }
    }
}

fn reset_label(
    window: Option<&AccountPoolRateLimitWindow>,
    primary: bool,
    now: DateTime<Utc>,
    language: NativeAccountLanguage,
) -> String {
    let Some(window) = window else {
        return language.text("unknown", "未知").into();
    };
    if primary && window.used_percent <= 0.0 {
        return reset_text(
            &format_primary_window_reset(window.used_percent, window.resets_at, now),
            language,
        );
    }
    match window
        .resets_at
        .and_then(|ts| DateTime::<Utc>::from_timestamp(ts, 0))
    {
        Some(reset) if reset <= now => language
            .text("passed · awaiting refresh", "已过 · 等待刷新")
            .into(),
        Some(reset) => reset_text(&format_relative_reset(reset, now), language),
        None => language.text("unknown", "未知").into(),
    }
}

fn observation_age(
    value: Option<i64>,
    now: DateTime<Utc>,
    language: NativeAccountLanguage,
) -> String {
    let Some(observed_at) =
        value.and_then(|value| DateTime::<Utc>::from_timestamp(value, /*nsecs*/ 0))
    else {
        return language.text("age unknown", "时效未知").into();
    };
    if observed_at > now {
        return language.text("clock skew", "时钟不一致").into();
    }
    let minutes = now.signed_duration_since(observed_at).num_minutes();
    match minutes {
        0 => language.text("< 1m old", "不到 1 分钟前").into(),
        1..=59 => localized!(language, "{minutes}m old", "{minutes} 分钟前"),
        60..=1439 => localized!(language, "{}h old", "{} 小时前", minutes / 60),
        _ => localized!(language, "{}d old", "{} 天前", minutes / 1440),
    }
}

fn timestamp(value: Option<i64>, language: NativeAccountLanguage) -> String {
    value
        .and_then(|value| DateTime::from_timestamp(value, 0))
        .map(|time| time.format("%m-%d %H:%M UTC").to_string())
        .unwrap_or_else(|| language.text("unknown", "未知").into())
}

#[cfg(test)]
#[path = "mobile_account_status_tests.rs"]
mod tests;
