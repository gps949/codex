use super::*;
use codex_app_server_protocol::AccountPoolRateLimits;
use codex_login::format_reset_countdown;
use pretty_assertions::assert_eq;

fn account_description(account: &AccountPoolAccount, now: DateTime<Utc>) -> Vec<Span<'static>> {
    columns::AccountColumnWidths::new(std::slice::from_ref(account), now).description(account, now)
}

#[tokio::test]
async fn account_pool_picker_aligns_mixed_quota_columns() {
    let (mut chat, _tx, _rx, _op_rx) =
        crate::chatwidget::tests::make_chatwidget_manual_with_sender().await;
    let now = Utc::now().timestamp();
    let active = AccountPoolAccount {
        profile_id: "work".into(),
        label: Some("Work seat".into()),
        priority: 0,
        is_active: true,
        availability: AccountPoolAvailability::Available,
        plan_type: Some(codex_protocol::account::PlanType::Pro),
        email: None,
        rate_limits: AccountPoolRateLimits {
            primary: Some(AccountPoolRateLimitWindow {
                used_percent: 0.0,
                resets_at: Some(now + 5 * 60 * 60),
            }),
            secondary: Some(AccountPoolRateLimitWindow {
                used_percent: 100.0,
                resets_at: Some(now - 60),
            }),
            observed_at: None,

            primary_observed_at: None,
            secondary_observed_at: None,
            credits: None,
            spend_control_reached: None,
        },
        window_warmup: None,

        backend_resets_at: None,
    };
    chat.open_account_pool_picker(Ok(AccountPoolReadResponse {
        enabled: true,
        active_profile_id: Some("work".into()),
        active_generation: Some(1),
        accounts: vec![
            active.clone(),
            AccountPoolAccount {
                profile_id: "spare".into(),
                label: Some("Spare seat".into()),
                priority: 10,
                is_active: false,
                plan_type: Some(codex_protocol::account::PlanType::Plus),
                rate_limits: AccountPoolRateLimits {
                    primary: Some(AccountPoolRateLimitWindow {
                        used_percent: 91.0,
                        resets_at: Some(now + 3 * 60 * 60 + 46 * 60),
                    }),
                    secondary: Some(AccountPoolRateLimitWindow {
                        used_percent: 0.0,
                        resets_at: Some(now + 3 * 24 * 60 * 60 + 21 * 60 * 60 + 2 * 60),
                    }),
                    observed_at: None,

                    primary_observed_at: None,
                    secondary_observed_at: None,
                    credits: None,
                    spend_control_reached: None,
                },
                ..active.clone()
            },
            AccountPoolAccount {
                profile_id: "expired".into(),
                label: Some("Expired seat".into()),
                priority: 100,
                is_active: false,
                availability: AccountPoolAvailability::AuthenticationUnavailable {
                    reason: "Sign-in expired".into(),
                },
                plan_type: None,
                rate_limits: AccountPoolRateLimits::default(),
                ..active.clone()
            },
            AccountPoolAccount {
                profile_id: "cooling".into(),
                label: Some("Cooling seat".into()),
                priority: 1000,
                is_active: false,
                availability: AccountPoolAvailability::Exhausted {
                    resets_at: Some(now + 30 * 60),
                },
                rate_limits: AccountPoolRateLimits {
                    primary: Some(AccountPoolRateLimitWindow {
                        used_percent: 100.0,
                        resets_at: None,
                    }),
                    secondary: None,
                    observed_at: None,

                    primary_observed_at: None,
                    secondary_observed_at: None,
                    credits: None,
                    spend_control_reached: None,
                },
                ..active
            },
        ],
    }));
    let popup = crate::chatwidget::tests::render_bottom_popup(&chat, /*width*/ 220);
    let rows: Vec<_> = ["Work seat", "Spare seat", "Expired seat", "Cooling seat"]
        .into_iter()
        .map(|name| popup.lines().find(|line| line.contains(name)).unwrap())
        .collect();
    let columns: Vec<_> = rows
        .iter()
        .map(|row| {
            ["5h", "week", "priority"].map(|field| {
                row.find(field)
                    .map(|index| unicode_width::UnicodeWidthStr::width(&row[..index]))
            })
        })
        .collect();
    assert_eq!(columns, vec![columns[0]; rows.len()]);
    let weekly_reset_values: Vec<_> = rows
        .iter()
        .take(2)
        .map(|row| {
            let weekly = row.find("weekly left").unwrap();
            let reset = weekly + row[weekly..].find("reset ").unwrap() + "reset ".len();
            unicode_width::UnicodeWidthStr::width(&row[..reset])
        })
        .collect();
    assert_eq!(weekly_reset_values, vec![weekly_reset_values[0]; 2]);
    let priority_ends: Vec<_> = rows
        .iter()
        .map(|row| {
            let start = row.find("priority ").unwrap() + "priority ".len();
            let number: String = row[start..]
                .chars()
                .take_while(|character| character.is_ascii_digit() || *character == ' ')
                .collect();
            unicode_width::UnicodeWidthStr::width(&row[..start])
                + unicode_width::UnicodeWidthStr::width(number.trim_end())
        })
        .collect();
    assert_eq!(priority_ends, vec![priority_ends[0]; rows.len()]);
    insta::assert_snapshot!("account_pool_picker_aligned", popup);
}

#[tokio::test]
async fn account_picker_starts_on_active_account_and_skips_disabled_profile() {
    let (mut chat, _tx, mut rx, _op_rx) =
        crate::chatwidget::tests::make_chatwidget_manual_with_sender().await;
    let active = AccountPoolAccount {
        profile_id: "work".into(),
        label: Some("Work seat".into()),
        priority: 0,
        is_active: true,
        availability: AccountPoolAvailability::Available,
        plan_type: None,
        email: None,
        rate_limits: AccountPoolRateLimits::default(),
        window_warmup: None,

        backend_resets_at: None,
    };
    let pool = AccountPoolReadResponse {
        enabled: true,
        active_profile_id: Some(active.profile_id.clone()),
        active_generation: Some(1),
        accounts: vec![
            AccountPoolAccount {
                profile_id: "personal".into(),
                label: Some("Personal account".into()),
                priority: 10,
                is_active: false,
                ..active.clone()
            },
            active.clone(),
            AccountPoolAccount {
                profile_id: "paused".into(),
                label: Some("Paused account".into()),
                is_active: false,
                availability: AccountPoolAvailability::Disabled,
                ..active.clone()
            },
            AccountPoolAccount {
                profile_id: "relogin".into(),
                label: Some("Sign-in expired".into()),
                is_active: false,
                availability: AccountPoolAvailability::AuthenticationUnavailable {
                    reason: "Refresh token expired".into(),
                },
                ..active
            },
        ],
    };
    chat.open_account_pool_picker(Ok(pool.clone()));
    while rx.try_recv().is_ok() {}
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
    match rx.try_recv().expect("account selection event") {
        AppEvent::ActivateAccountPoolProfile { profile_id, force } => {
            assert_eq!((profile_id.as_deref(), force), (Some("work"), false));
        }
        other => panic!("expected account activation, got {other:?}"),
    }
    chat.open_account_pool_picker(Ok(pool));
    chat.handle_key_event(KeyEvent::from(KeyCode::Down));
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
    match rx.try_recv().expect("automatic selection event") {
        AppEvent::ActivateAccountPoolProfile { profile_id, force } => {
            assert_eq!((profile_id, force), (None, false));
        }
        other => panic!("expected automatic selection, got {other:?}"),
    }
}

#[tokio::test]
async fn exhausted_profile_requires_the_labeled_retry_action() {
    let (mut chat, _tx, mut rx, _op_rx) =
        crate::chatwidget::tests::make_chatwidget_manual_with_sender().await;
    chat.open_account_pool_picker(Ok(AccountPoolReadResponse {
        enabled: true,
        active_profile_id: None,
        active_generation: None,
        accounts: vec![AccountPoolAccount {
            profile_id: "work".into(),
            label: Some("Work seat".into()),
            priority: 0,
            is_active: false,
            availability: AccountPoolAvailability::Exhausted { resets_at: None },
            plan_type: None,
            email: None,
            rate_limits: AccountPoolRateLimits::default(),
            window_warmup: None,

            backend_resets_at: None,
        }],
    }));
    let rendered = crate::chatwidget::tests::render_bottom_popup(&chat, /*width*/ 80);
    assert!(rendered.contains("Retry Work seat"), "{rendered}");
    assert!(rendered.contains("Clear the local cooldown"), "{rendered}");
    while rx.try_recv().is_ok() {}
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
    match rx.try_recv().expect("explicit retry event") {
        AppEvent::ActivateAccountPoolProfile { profile_id, force } => {
            assert_eq!((profile_id.as_deref(), force), (Some("work"), true));
        }
        other => panic!("expected account retry, got {other:?}"),
    }
}

#[tokio::test]
async fn pool_quota_observations_keep_identity_and_only_activation_requires_refresh() {
    let (mut chat, _tx, _rx, _op_rx) =
        crate::chatwidget::tests::make_chatwidget_manual_with_sender().await;
    let mut update = AccountPoolUpdatedNotification {
        active_profile_id: Some("work".into()),
        active_generation: Some(1),
        accounts: vec![AccountPoolAccount {
            profile_id: "work".into(),
            label: Some("Work".into()),
            priority: 0,
            is_active: true,
            availability: AccountPoolAvailability::Available,
            plan_type: None,
            email: Some("member@example.com".into()),
            rate_limits: AccountPoolRateLimits::default(),
            window_warmup: None,

            backend_resets_at: None,
        }],
    };
    assert!(chat.on_account_pool_updated(&update));
    update.accounts[0].rate_limits.primary = Some(AccountPoolRateLimitWindow {
        used_percent: 60.0,
        resets_at: Some(1_900_000_000),
    });
    assert!(!chat.on_account_pool_updated(&update));
    update.accounts[0].label = Some("Work seat".into());
    assert!(!chat.on_account_pool_updated(&update));
    update.active_generation = Some(2);
    assert!(chat.on_account_pool_updated(&update));
}

#[test]
fn reset_countdown_keeps_hours_compact_and_labels_days() {
    assert_eq!(format_reset_countdown(/*remaining_seconds*/ 1), "0:01");
    assert_eq!(format_reset_countdown(/*remaining_seconds*/ 60), "0:01");
    assert_eq!(
        format_reset_countdown(/*remaining_seconds*/ 3 * 60 * 60 + 46 * 60),
        "3:46"
    );
    assert_eq!(
        format_reset_countdown(
            /*remaining_seconds*/ 3 * 24 * 60 * 60 + 21 * 60 * 60 + 2 * 60
        ),
        "3d 21h 2m"
    );
}

#[test]
fn rate_limit_descriptions_color_remaining_percent_and_countdown_by_window() {
    let now = DateTime::from_timestamp(/*secs*/ 1_800_000_000, /*nsecs*/ 0).unwrap();
    let window = AccountPoolRateLimitWindow {
        used_percent: 38.0,
        resets_at: Some(now.timestamp() + 3 * 60 * 60 + 46 * 60),
    };

    assert_eq!(
        account_rate_limit_description(&window, AccountRateLimitKind::FiveHour, now),
        vec![
            " 62%".cyan(),
            " 5h left".dim(),
            ", reset ".dim(),
            "3:46".cyan(),
        ]
    );
    assert_eq!(
        account_rate_limit_description(&window, AccountRateLimitKind::Weekly, now),
        vec![
            " 62%".magenta(),
            " weekly left".dim(),
            ", reset ".dim(),
            "3:46".magenta(),
        ]
    );
}

#[test]
fn zero_percent_five_hour_window_does_not_claim_whether_it_started() {
    let now = DateTime::from_timestamp(/*secs*/ 1_800_000_000, /*nsecs*/ 0).unwrap();
    let idle = AccountPoolRateLimitWindow {
        used_percent: 0.0,
        resets_at: Some(now.timestamp() + 5 * 60 * 60),
    };

    assert_eq!(
        account_rate_limit_description(&idle, AccountRateLimitKind::FiveHour, now),
        vec![
            "100%".cyan(),
            " 5h left".dim(),
            ", ".dim(),
            "start unconfirmed".cyan(),
        ]
    );
    // Weekly windows can legitimately sit at 0% with a real countdown.
    assert_eq!(
        account_rate_limit_description(&idle, AccountRateLimitKind::Weekly, now),
        vec![
            "100%".magenta(),
            " weekly left".dim(),
            ", reset ".dim(),
            "5:00".magenta(),
        ]
    );
}

#[test]
fn elapsed_and_unknown_resets_have_compact_output() {
    let now = DateTime::from_timestamp(/*secs*/ 1_800_000_000, /*nsecs*/ 0).unwrap();
    let elapsed = AccountPoolRateLimitWindow {
        used_percent: 40.0,
        resets_at: Some(now.timestamp() - 1),
    };
    let unknown = AccountPoolRateLimitWindow {
        used_percent: 40.0,
        resets_at: None,
    };

    assert_eq!(
        account_rate_limit_description(&elapsed, AccountRateLimitKind::Weekly, now),
        vec![
            " 60%".magenta(),
            " weekly left".dim(),
            ", ".dim(),
            "reset passed".magenta(),
        ]
    );
    assert_eq!(
        account_rate_limit_description(&unknown, AccountRateLimitKind::Weekly, now),
        vec![" 60%".magenta(), " weekly left".dim()]
    );
}

#[test]
fn account_display_name_prefers_label_over_email_and_profile_id() {
    let with_email = AccountPoolAccount {
        profile_id: "primary-acct".to_string(),
        label: Some("Team plan".to_string()),
        priority: 0,
        is_active: true,
        availability: AccountPoolAvailability::Available,
        plan_type: None,
        email: Some("primary@example.com".to_string()),
        rate_limits: AccountPoolRateLimits::default(),
        window_warmup: None,

        backend_resets_at: None,
    };
    assert_eq!(account_display_name(&with_email), "Team plan".to_string());

    let label_only = AccountPoolAccount {
        email: None,
        ..with_email.clone()
    };
    assert_eq!(account_display_name(&label_only), "Team plan".to_string());

    let email_only = AccountPoolAccount {
        label: Some(" ".to_string()),
        ..with_email.clone()
    };
    assert_eq!(account_display_name(&email_only), "primary@example.com");

    let id_only = AccountPoolAccount {
        label: None,
        email: None,
        ..with_email
    };
    assert_eq!(account_display_name(&id_only), "primary-acct".to_string());
}

#[test]
fn account_description_marks_each_windows_actual_cache_age() {
    let now = Utc::now();
    let account: AccountPoolAccount = serde_json::from_value(serde_json::json!({
        "profileId": "fixture", "label": "Work", "priority": 0, "isActive": true,
        "availability": {"type": "available"}, "rateLimits": {
            "primary": {"usedPercent": 10.0, "resetsAt": null},
            "secondary": {"usedPercent": 20.0, "resetsAt": null},
            "observedAt": now.timestamp(),
            "primaryObservedAt": now.timestamp() - 1800,
            "secondaryObservedAt": now.timestamp() - 2 * 86400,
        }
    }))
    .unwrap();
    let text = account_description(&account, now)
        .into_iter()
        .map(|span| span.content)
        .collect::<String>();
    assert!(text.contains("5h cached 30m ago"));
    assert!(text.contains("weekly cached 2d ago"));
    insta::assert_snapshot!(text, @"ready ·  90% 5h left ·  80% weekly left · plan ? · priority 0 · 5h cached 30m ago · weekly cached 2d ago");
}

#[test]
fn idle_warmup_description_distinguishes_unconfirmed_completion_from_failure() {
    let now = DateTime::from_timestamp(/*secs*/ 1_800_000_000, /*nsecs*/ 0).unwrap();
    let account = AccountPoolAccount {
        profile_id: "backup".to_string(),
        label: None,
        priority: 10,
        is_active: false,
        availability: AccountPoolAvailability::Available,
        plan_type: None,
        email: None,
        rate_limits: AccountPoolRateLimits {
            primary: Some(AccountPoolRateLimitWindow {
                used_percent: 0.0,
                resets_at: Some(now.timestamp() + 5 * 3600),
            }),
            secondary: None,
            observed_at: None,

            primary_observed_at: None,
            secondary_observed_at: None,
            credits: None,
            spend_control_reached: None,
        },
        window_warmup: Some(AccountPoolWindowWarmup {
            outcome: AccountPoolWindowWarmupOutcome::Succeeded,
            phase: None,
            consecutive_failures: None,
            attempted_at: now.timestamp(),
            retry_after: Some(now.timestamp() + 300),
        }),

        backend_resets_at: None,
    };
    let description = account_description(&account, now);
    let succeeded = description
        .iter()
        .map(|span| span.content.as_ref())
        .collect::<String>();

    let mut failed = account;
    failed.window_warmup = Some(AccountPoolWindowWarmup {
        outcome: AccountPoolWindowWarmupOutcome::Failed,
        phase: None,
        consecutive_failures: None,
        attempted_at: now.timestamp(),
        retry_after: Some(now.timestamp() + 60),
    });
    let description = account_description(&failed, now);
    let failure = description
        .iter()
        .map(|span| span.content.as_ref())
        .collect::<String>();
    failed.window_warmup.as_mut().unwrap().consecutive_failures = Some(0);
    let deferred = account_description(&failed, now)
        .iter()
        .map(|span| span.content.as_ref())
        .collect::<String>();
    failed.window_warmup.as_mut().unwrap().phase = Some(AccountPoolWindowWarmupPhase::InProgress);
    let pending = account_description(&failed, now)
        .iter()
        .map(|span| span.content.as_ref())
        .collect::<String>();
    failed.window_warmup.as_mut().unwrap().phase = Some(AccountPoolWindowWarmupPhase::Unconfirmed);
    let unconfirmed = account_description(&failed, now)
        .iter()
        .map(|span| span.content.as_ref())
        .collect::<String>();
    insta::assert_snapshot!(format!(
        "Completed, quota still zero:\n{succeeded}\n\nFailed:\n{failure}\n\nDeferred, no counted failure:\n{deferred}\n\nIn progress:\n{pending}\n\nCompleted, awaiting quota evidence:\n{unconfirmed}"
    ));
    assert!(succeeded.contains("warmup done; start unconfirmed"));
    assert!(failure.contains("warmup failed; retry in 0:01"));
    assert!(deferred.contains("warmup deferred; check in 0:01"));
    assert!(pending.contains("warmup in progress"));
    assert!(unconfirmed.contains("warmup sent; start unconfirmed"));
}

#[test]
fn started_five_hour_window_hides_warmup_failure() {
    let now = DateTime::from_timestamp(/*secs*/ 1_800_000_000, /*nsecs*/ 0).unwrap();
    let account = AccountPoolAccount {
        profile_id: "backup".to_string(),
        label: None,
        priority: 10,
        is_active: false,
        availability: AccountPoolAvailability::Available,
        plan_type: None,
        email: None,
        rate_limits: AccountPoolRateLimits {
            primary: Some(AccountPoolRateLimitWindow {
                used_percent: 4.0,
                resets_at: Some(now.timestamp() + 5 * 3600),
            }),
            secondary: None,
            observed_at: None,

            primary_observed_at: None,
            secondary_observed_at: None,
            credits: None,
            spend_control_reached: None,
        },
        window_warmup: Some(AccountPoolWindowWarmup {
            outcome: AccountPoolWindowWarmupOutcome::Failed,
            phase: None,
            consecutive_failures: None,
            attempted_at: now.timestamp(),
            retry_after: Some(now.timestamp() + 60),
        }),

        backend_resets_at: None,
    };
    let description = account_description(&account, now);
    assert!(
        description
            .iter()
            .all(|span| !span.content.contains("warmup failed")),
        "{description:?}"
    );
}

#[test]
fn active_account_hides_leftover_warmup_failure() {
    let now = DateTime::from_timestamp(/*secs*/ 1_800_000_000, /*nsecs*/ 0).unwrap();
    let account = AccountPoolAccount {
        profile_id: "backup".to_string(),
        label: None,
        priority: 10,
        is_active: true,
        availability: AccountPoolAvailability::Available,
        plan_type: None,
        email: None,
        rate_limits: AccountPoolRateLimits {
            primary: Some(AccountPoolRateLimitWindow {
                used_percent: 0.0,
                resets_at: Some(now.timestamp() + 5 * 3600),
            }),
            secondary: None,
            observed_at: None,

            primary_observed_at: None,
            secondary_observed_at: None,
            credits: None,
            spend_control_reached: None,
        },
        window_warmup: Some(AccountPoolWindowWarmup {
            outcome: AccountPoolWindowWarmupOutcome::Failed,
            phase: None,
            consecutive_failures: None,
            attempted_at: now.timestamp(),
            retry_after: Some(now.timestamp() + 60),
        }),

        backend_resets_at: None,
    };
    let description = account_description(&account, now);
    assert!(
        description
            .iter()
            .all(|span| !span.content.contains("warmup failed")),
        "{description:?}"
    );
}

#[tokio::test]
async fn statusline_account_pool_item_and_inline_account_commands_work() {
    let (mut chat, _tx, mut rx, _op_rx) =
        crate::chatwidget::tests::make_chatwidget_manual_with_sender().await;

    // Omitted when multi-account pool is inactive.
    assert_eq!(
        chat.status_line_value_for_item(crate::bottom_pane::StatusLineItem::AccountPool),
        None
    );

    chat.apply_account_pool_read_response(&AccountPoolReadResponse {
        enabled: true,
        active_profile_id: Some("acct-1".into()),
        active_generation: Some(1),
        accounts: vec![
            AccountPoolAccount {
                profile_id: "acct-1".into(),
                label: Some("Work Pro".into()),
                priority: 0,
                is_active: true,
                availability: AccountPoolAvailability::Available,
                plan_type: None,
                email: Some("work@example.com".into()),
                rate_limits: AccountPoolRateLimits::default(),
                window_warmup: None,
                backend_resets_at: None,
            },
            AccountPoolAccount {
                profile_id: "acct-2".into(),
                label: Some("Backup".into()),
                priority: 10,
                is_active: false,
                availability: AccountPoolAvailability::Exhausted { resets_at: None },
                plan_type: None,
                email: None,
                rate_limits: AccountPoolRateLimits::default(),
                window_warmup: None,
                backend_resets_at: None,
            },
        ],
    });
    assert_eq!(
        chat.status_line_value_for_item(crate::bottom_pane::StatusLineItem::AccountPool),
        Some("Work Pro (1/2)".to_string())
    );
    assert_eq!(
        "account".parse::<crate::bottom_pane::StatusLineItem>(),
        Ok(crate::bottom_pane::StatusLineItem::AccountPool)
    );
    assert_eq!(
        "account-pool".parse::<crate::bottom_pane::StatusLineItem>(),
        Ok(crate::bottom_pane::StatusLineItem::AccountPool)
    );

    // Inline `/account` commands dispatch cleanly, including in side conversations.
    assert!(crate::slash_command::SlashCommand::Account.supports_inline_args());
    assert!(crate::slash_command::SlashCommand::Account.available_in_side_conversation());
    assert!(crate::slash_command::SlashCommand::Warmup.available_in_side_conversation());

    while rx.try_recv().is_ok() {}
    chat.handle_slash_command_with_args_dispatch(
        crate::slash_command::SlashCommand::Account,
        "auto".to_string(),
        Vec::new(),
    );
    match rx.try_recv().expect("account auto event") {
        AppEvent::ActivateAccountPoolProfile { profile_id, force } => {
            assert_eq!((profile_id, force), (None, false));
        }
        other => panic!("expected ActivateAccountPoolProfile, got {other:?}"),
    }

    chat.handle_slash_command_with_args_dispatch(
        crate::slash_command::SlashCommand::Account,
        "retry \"Backup\"".to_string(),
        Vec::new(),
    );
    match rx.try_recv().expect("account retry event") {
        AppEvent::ResolveAndActivateAccountPoolProfile { selector, force } => {
            assert_eq!((selector.as_str(), force), ("Backup", true));
        }
        other => panic!("expected ResolveAndActivateAccountPoolProfile, got {other:?}"),
    }

    chat.handle_slash_command_with_args_dispatch(
        crate::slash_command::SlashCommand::Account,
        "strategy least-used".to_string(),
        Vec::new(),
    );
    match rx.try_recv().expect("account strategy event") {
        AppEvent::UpdateAccountPoolRotationStrategy { strategy } => {
            assert_eq!(
                strategy,
                codex_config::AccountPoolRotationStrategy::LeastUsed
            );
        }
        other => panic!("expected UpdateAccountPoolRotationStrategy, got {other:?}"),
    }

    for (args, expected) in [("overage-credits off", false), ("overage-credits on", true)] {
        chat.handle_slash_command_with_args_dispatch(
            crate::slash_command::SlashCommand::Account,
            args.to_string(),
            Vec::new(),
        );
        match rx.try_recv().expect("account overage credits event") {
            AppEvent::UpdateAccountPoolUseOverageCredits { enabled } => {
                assert_eq!(enabled, expected);
            }
            other => panic!("expected UpdateAccountPoolUseOverageCredits, got {other:?}"),
        }
    }

    for subcommand in ["refresh", "overview", "list"] {
        chat.handle_slash_command_with_args_dispatch(
            crate::slash_command::SlashCommand::Account,
            subcommand.to_string(),
            Vec::new(),
        );
        match rx.try_recv().expect("account refresh event") {
            AppEvent::RefreshAccountPool => {}
            other => panic!("expected RefreshAccountPool for {subcommand}, got {other:?}"),
        }
    }
}

#[test]
fn account_description_and_help_tab_surface_paid_credits() {
    let now = DateTime::from_timestamp(/*secs*/ 1_800_000_000, /*nsecs*/ 0).unwrap();
    let base = AccountPoolAccount {
        profile_id: "paid".to_string(),
        label: Some("Paid Seat".to_string()),
        priority: 10,
        is_active: true,
        availability: AccountPoolAvailability::Available,
        plan_type: Some(codex_protocol::account::PlanType::Pro),
        email: None,
        rate_limits: AccountPoolRateLimits {
            primary: Some(AccountPoolRateLimitWindow {
                used_percent: 100.0,
                resets_at: Some(now.timestamp() + 3600),
            }),
            secondary: None,
            observed_at: Some(now.timestamp()),
            primary_observed_at: Some(now.timestamp()),
            secondary_observed_at: None,
            credits: Some(codex_app_server_protocol::CreditsSnapshot {
                has_credits: true,
                unlimited: false,
                balance: Some("15.2".to_string()),
            }),
            spend_control_reached: Some(false),
        },
        window_warmup: None,
        backend_resets_at: None,
    };
    let finite: String = account_description(&base, now)
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert!(finite.contains("credits 15"), "{finite}");

    let mut unlimited = base.clone();
    unlimited.rate_limits.credits = Some(codex_app_server_protocol::CreditsSnapshot {
        has_credits: false,
        unlimited: true,
        balance: None,
    });
    let unlimited_text: String = account_description(&unlimited, now)
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert!(
        unlimited_text.contains("credits unlimited"),
        "{unlimited_text}"
    );

    let mut capped = base;
    capped.rate_limits.spend_control_reached = Some(true);
    let capped_text: String = account_description(&capped, now)
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert!(
        capped_text.contains("credits limit reached"),
        "{capped_text}"
    );

    let default_help = help::items(&codex_config::AccountPoolConfigToml::default());
    let paid_on = default_help
        .iter()
        .find(|item| item.name == "Paid credits")
        .expect("Paid credits help item");
    assert!(
        paid_on
            .description
            .as_deref()
            .is_some_and(|desc| desc.starts_with("On.")),
        "{:?}",
        paid_on.description
    );

    let disabled_help = help::items(&codex_config::AccountPoolConfigToml {
        use_overage_credits: Some(false),
        ..Default::default()
    });
    let paid_off = disabled_help
        .iter()
        .find(|item| item.name == "Paid credits")
        .expect("Paid credits help item");
    assert!(
        paid_off
            .description
            .as_deref()
            .is_some_and(|desc| desc.starts_with("Off.")),
        "{:?}",
        paid_off.description
    );
}
