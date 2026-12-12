use std::time::Duration;

use codex_config::AutoResetCredits;
use codex_core::ExecutionAccountPoolHandle;
use codex_core::StartThreadOptions;
use codex_core::TurnInputRequest;
use codex_login::CodexAuth;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::Op;
use codex_protocol::user_input::UserInput;
use core_test_support::responses;
use core_test_support::responses::ResponsesRequest;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_function_call;
use core_test_support::responses::ev_message_item_added;
use core_test_support::responses::ev_output_text_delta;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_response_sequence;
use core_test_support::responses::mount_sse_sequence;
use core_test_support::responses::sse;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use pretty_assertions::assert_eq;
use serde_json::json;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::header;
use wiremock::matchers::method;
use wiremock::matchers::path;

use super::account_failover::write_account_pool_fixture;
use super::account_failover::write_backup_only_account_pool_fixture;

#[path = "account_recovery_steering.rs"]
mod steering;

fn quota_exceeded_event(response_id: &str) -> serde_json::Value {
    json!({
        "type": "response.failed",
        "response": {
            "id": response_id,
            "error": {
                "code": "insufficient_quota",
                "message": "synthetic quota exhaustion"
            }
        }
    })
}

fn message_count(request: &ResponsesRequest, role: &str, text: &str) -> usize {
    request
        .inputs_of_type("message")
        .into_iter()
        .filter(|item| item["role"].as_str() == Some(role))
        .filter(|item| {
            item["content"].as_array().is_some_and(|content| {
                content
                    .iter()
                    .any(|part| part["text"].as_str() == Some(text))
            })
        })
        .count()
}

fn write_metadata_recovery_fixture(home: &std::path::Path) {
    use base64::Engine as _;

    write_backup_only_account_pool_fixture(home);
    let path = home.join("auth-profiles/backup-acct/auth.json");
    let mut auth: serde_json::Value = serde_json::from_slice(
        &std::fs::read(&path).expect("valid synthetic quota-recovery fixture"),
    )
    .expect("valid synthetic quota-recovery fixture");
    let mut parts = auth["tokens"]["id_token"]
        .as_str()
        .expect("valid synthetic quota-recovery fixture")
        .split('.');
    let jwt_header = parts
        .next()
        .expect("valid synthetic quota-recovery fixture")
        .to_owned();
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(
            parts
                .next()
                .expect("valid synthetic quota-recovery fixture"),
        )
        .expect("valid synthetic quota-recovery fixture");
    let mut payload: serde_json::Value =
        serde_json::from_slice(&payload).expect("valid synthetic quota-recovery fixture");
    payload["https://api.openai.com/auth"]["chatgpt_user_id"] = json!("metadata-owner");
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(serde_json::to_vec(&payload).expect("valid synthetic quota-recovery fixture"));
    auth["tokens"]["id_token"] = json!(format!("{jwt_header}.{payload}.c2ln"));
    std::fs::write(
        path,
        serde_json::to_vec(&auth).expect("valid synthetic quota-recovery fixture"),
    )
    .expect("valid synthetic quota-recovery fixture");
}

fn metadata_recovery_response(reset: i64) -> serde_json::Value {
    json!({
        "plan_type": "pro", "account_id": "account-backup-acct", "user_id": "metadata-owner",
        "rate_limit": {
            "allowed": true, "limit_reached": false,
            "primary_window": {"used_percent": 0, "limit_window_seconds": 18000,
                "reset_after_seconds": 120, "reset_at": reset},
            "secondary_window": {"used_percent": 0, "limit_window_seconds": 604800,
                "reset_after_seconds": 120, "reset_at": reset},
        }, "spend_control": {"reached": false},
    })
}

async fn collect_turn_events(codex: &codex_core::CodexThread) -> anyhow::Result<Vec<EventMsg>> {
    let mut events = Vec::new();
    loop {
        let event = codex.next_event().await?.msg;
        let complete = matches!(event, EventMsg::TurnComplete(_));
        events.push(event);
        if complete {
            return Ok(events);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn account_pool_waits_and_continues_after_external_quota_recovery() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    let reset = chrono::Utc::now().timestamp() + 120;
    let requests = mount_response_sequence(
        &server,
        vec![
        ResponseTemplate::new(/*status*/ 429).set_body_json(json!({"error": {
            "type": "usage_limit_reached", "message": "temporarily exhausted", "resets_at": reset
        }})),
        responses::sse_response(sse(vec![
            ev_response_created("recovered-response"),
            ev_assistant_message("recovered-message", "continued automatically"),
            ev_completed("recovered-response"),
        ])),
    ],
    )
    .await;
    let mut builder = test_codex()
        .without_auth()
        .with_pre_build_hook(write_backup_only_account_pool_fixture)
        .with_config(|config| {
            config.account_pool.resume_after_reset = Some(true);
            config.account_pool.max_reset_wait_minutes = Some(3);
            config.account_pool.window_warmup = Some(false);
        });
    let fixture = builder.build_with_auto_env(&server).await?;
    fixture
        .codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "finish this task without another user message".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    wait_for_event(&fixture.codex, |event| {
        matches!(event, EventMsg::Warning(warning) if warning.message.contains("Waiting to retry"))
    }).await;
    let handle = ExecutionAccountPoolHandle::shared(fixture.thread_manager.auth_manager());
    let profile = codex_login::AccountProfileId::new("backup-acct")?;
    handle.activate(&profile, /*force*/ true).await?;
    let events = collect_turn_events(&fixture.codex).await?;
    assert!(events.iter().any(|event| matches!(event,
        EventMsg::Warning(warning) if warning.message.contains("continues automatically")
    )));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, EventMsg::Error(_)))
    );
    assert_eq!(requests.requests().len(), 2);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exhausted_wait_discovers_backend_recovery_without_consuming_a_credit() -> anyhow::Result<()>
{
    let server = MockServer::start().await;
    let reset = chrono::Utc::now().timestamp() + 120;
    let requests = mount_response_sequence(
        &server,
        vec![
            ResponseTemplate::new(/*status*/ 429).set_body_json(json!({"error": {
                "type": "usage_limit_reached", "message": "temporarily exhausted", "resets_at": reset,
            }})),
            responses::sse_response(sse(vec![
                ev_response_created("metadata-recovered"),
                ev_assistant_message("metadata-message", "recovered from fresh metadata"),
                ev_completed("metadata-recovered"),
            ])),
        ],
    ).await;
    Mock::given(method("GET"))
        .and(path("/backend-api/wham/usage"))
        .and(header("authorization", "Bearer access-backup"))
        .respond_with(
            ResponseTemplate::new(/*status*/ 200).set_body_json(metadata_recovery_response(reset)),
        )
        .expect(1..)
        .mount(&server)
        .await;
    let backend_base_url = format!("{}/backend-api", server.uri());
    let mut builder = test_codex()
        .without_auth()
        .with_pre_build_hook(write_metadata_recovery_fixture)
        .with_config(move |config| {
            config.chatgpt_base_url = backend_base_url;
            config.account_pool.resume_after_reset = Some(true);
            config.account_pool.max_reset_wait_minutes = Some(3);
            config.account_pool.window_warmup = Some(false);
            config.account_pool.auto_reset_credits = Some(AutoResetCredits::Never);
        });
    let fixture = builder.build_with_auto_env(&server).await?;
    fixture
        .codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "discover external recovery while waiting".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    let events =
        tokio::time::timeout(Duration::from_secs(5), collect_turn_events(&fixture.codex)).await??;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, EventMsg::Error(_)))
    );
    assert_eq!(requests.requests().len(), 2);
    assert_eq!(
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|request| {
                request
                    .url
                    .path()
                    .ends_with("/rate-limit-reset-credits/consume")
            })
            .count(),
        0
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exhausted_startup_checks_fresh_usage_before_returning_pool_exhausted() -> anyhow::Result<()>
{
    let server = MockServer::start().await;
    let reset = chrono::Utc::now() + chrono::Duration::hours(2);
    let requests = responses::mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("startup-recovered"),
            ev_assistant_message("startup-message", "recovered before sampling"),
            ev_completed("startup-recovered"),
        ]),
    )
    .await;
    Mock::given(method("GET"))
        .and(path("/backend-api/wham/usage"))
        .respond_with(
            ResponseTemplate::new(/*status*/ 200)
                .set_body_json(metadata_recovery_response(reset.timestamp())),
        )
        .expect(1..)
        .mount(&server)
        .await;
    let backend_base_url = format!("{}/backend-api", server.uri());
    let mut builder = test_codex().without_auth()
        .with_pre_build_hook(move |home| {
            write_metadata_recovery_fixture(home);
            let window = json!({"used_percent": 100.0, "resets_at": reset, "window_minutes": 300});
            std::fs::write(home.join("account-runtime-state.json"), serde_json::to_vec(&json!({
                "version": 1, "active_profile_id": "backup-acct", "profiles": [{
                    "profile_id": "backup-acct", "exhausted_until": reset, "backend_resets_at": reset,
                    "rate_limits": {"primary": window, "secondary": window, "observed_at": chrono::Utc::now()},
                }],
            })).unwrap()).unwrap();
        })
        .with_config(move |config| {
            config.chatgpt_base_url = backend_base_url;
            config.account_pool.resume_after_reset = Some(false);
            config.account_pool.window_warmup = Some(false);
            config.account_pool.auto_reset_credits = Some(AutoResetCredits::Never);
        });
    let fixture = builder.build_with_auto_env(&server).await?;
    fixture
        .codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "retry an externally recovered startup pool".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    let events =
        tokio::time::timeout(Duration::from_secs(5), collect_turn_events(&fixture.codex)).await??;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, EventMsg::Error(_)))
    );
    assert_eq!(requests.requests().len(), 1);
    assert_eq!(
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|request| {
                request
                    .url
                    .path()
                    .ends_with("/rate-limit-reset-credits/consume")
            })
            .count(),
        0
    );
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn repeated_refusal_after_a_tool_uses_the_turns_remaining_wait_budget() -> anyhow::Result<()>
{
    let server = MockServer::start().await;
    let reset = chrono::Utc::now().timestamp() + 50;
    let exhausted = ResponseTemplate::new(/*status*/ 429).set_body_json(json!({"error": {
        "type": "usage_limit_reached", "message": "still exhausted", "resets_at": reset
    }}));
    let call_id = "recovery-budget-plan-call";
    let requests = mount_response_sequence(
        &server,
        vec![
            exhausted.clone(),
            responses::sse_response(sse(vec![
                ev_response_created("recovery-tool-response"),
                ev_function_call(
                    call_id,
                    "update_plan",
                    &json!({
                        "plan": [{"step": "Run once", "status": "completed"}],
                    })
                    .to_string(),
                ),
                ev_completed("recovery-tool-response"),
            ])),
            exhausted,
        ],
    )
    .await;
    let mut builder = test_codex()
        .without_auth()
        .with_pre_build_hook(write_backup_only_account_pool_fixture)
        .with_config(|config| {
            config.update_plan_enabled = true;
            config.account_pool.max_reset_wait_minutes = Some(1);
            config.account_pool.window_warmup = Some(false);
        });
    let fixture = builder.build_with_auto_env(&server).await?;
    fixture
        .codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "continue safely within one wait allowance".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    wait_for_event(&fixture.codex, |event| {
        matches!(event, EventMsg::Warning(warning) if warning.message.contains("Waiting to retry"))
    }).await;

    // Advance only the recovery wait; keep HTTP and credential I/O on real time.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(35)).await;
    tokio::time::resume();
    let handle = ExecutionAccountPoolHandle::shared(fixture.thread_manager.auth_manager());
    handle
        .activate(
            &codex_login::AccountProfileId::new("backup-acct")?,
            /*force*/ true,
        )
        .await?;
    let events = tokio::time::timeout(Duration::from_secs(10), collect_turn_events(&fixture.codex))
        .await??;

    assert_eq!(
        events
            .iter()
            .filter_map(|event| match event {
                EventMsg::Error(error) => error.codex_error_info.clone(),
                _ => None,
            })
            .collect::<Vec<_>>(),
        vec![CodexErrorInfo::UsageLimitExceeded],
    );
    assert!(events.iter().any(|event| matches!(event,
        EventMsg::Warning(warning) if warning.message.contains("became available for retry")
    )));
    assert!(
        !events.iter().any(|event| matches!(event,
            EventMsg::Warning(warning) if warning.message.contains("Waiting to retry")
        )),
        "the next reset is outside the remaining allowance"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, EventMsg::PlanUpdate(_)))
            .count(),
        1
    );
    let requests = requests.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[2]
            .input()
            .iter()
            .filter(|item| {
                item["type"].as_str() == Some("function_call_output")
                    && item["call_id"].as_str() == Some(call_id)
            })
            .count(),
        1,
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_recovery_wait_does_not_resume_after_an_account_becomes_available()
-> anyhow::Result<()> {
    let server = MockServer::start().await;
    let requests = mount_response_sequence(
        &server,
        vec![
            ResponseTemplate::new(/*status*/ 429).set_body_json(json!({"error": {
                "type": "usage_limit_reached", "message": "wait for recovery",
                "resets_at": chrono::Utc::now().timestamp() + 50,
            }})),
        ],
    )
    .await;
    let mut builder = test_codex()
        .without_auth()
        .with_pre_build_hook(write_backup_only_account_pool_fixture)
        .with_config(|config| {
            config.account_pool.max_reset_wait_minutes = Some(1);
            config.account_pool.window_warmup = Some(false);
        });
    let fixture = builder.build_with_auto_env(&server).await?;
    fixture
        .codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "cancel while the pool is exhausted".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    wait_for_event(&fixture.codex, |event| {
        matches!(event, EventMsg::Warning(warning) if warning.message.contains("Waiting to retry"))
    }).await;
    fixture.codex.submit(Op::Interrupt).await?;
    wait_for_event(&fixture.codex, |event| {
        matches!(event, EventMsg::TurnAborted(_))
    })
    .await;
    let handle = ExecutionAccountPoolHandle::shared(fixture.thread_manager.auth_manager());
    handle
        .activate(
            &codex_login::AccountProfileId::new("backup-acct")?,
            /*force*/ true,
        )
        .await?;

    assert_eq!(requests.requests().len(), 1);
    Ok(())
}

enum ResetTiming {
    Known { minutes: i64 },
    Unknown,
}

async fn mount_denied_pool_usage(server: &MockServer, profile_id: &str, access_token: &str) {
    let reset = (chrono::Utc::now() + chrono::Duration::hours(4)).timestamp();
    Mock::given(method("GET"))
        .and(path("/backend-api/wham/usage"))
        .and(header("authorization", format!("Bearer {access_token}")))
        .and(header(
            "chatgpt-account-id",
            format!("account-{profile_id}"),
        ))
        .respond_with(ResponseTemplate::new(/*status*/ 200).set_body_json(json!({
            "plan_type": "pro",
            "account_id": format!("account-{profile_id}"),
            "user_id": format!("user-{profile_id}"),
            "rate_limit": {
                "allowed": false,
                "limit_reached": true,
                "primary_window": {"used_percent": 100, "limit_window_seconds": 18000,
                    "reset_after_seconds": 14400, "reset_at": reset},
                "secondary_window": {"used_percent": 100, "limit_window_seconds": 604800,
                    "reset_after_seconds": 14400, "reset_at": reset},
            },
            "spend_control": {"reached": false},
        })))
        .mount(server)
        .await;
}

async fn run_reset_credit_case(
    mode: AutoResetCredits,
    reset_timing: ResetTiming,
    consume_response: ResponseTemplate,
) -> anyhow::Result<(usize, usize)> {
    run_reset_credit_case_with_history(
        mode,
        reset_timing,
        consume_response,
        ManualResetHistory::Clear,
    )
    .await
}

#[derive(Clone, Copy)]
enum ManualResetHistory {
    Clear,
    Pending,
}

async fn run_reset_credit_case_with_history(
    mode: AutoResetCredits,
    reset_timing: ResetTiming,
    consume_response: ResponseTemplate,
    history: ManualResetHistory,
) -> anyhow::Result<(usize, usize)> {
    let server = MockServer::start().await;
    mount_denied_pool_usage(&server, "backup-acct", "access-backup").await;
    let mut error = json!({"type": "usage_limit_reached", "message": "single profile exhausted"});
    if let ResetTiming::Known { minutes } = reset_timing {
        error["resets_at"] =
            json!((chrono::Utc::now() + chrono::Duration::minutes(minutes)).timestamp());
    }
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .and(header("authorization", "Bearer access-backup"))
        .respond_with(ResponseTemplate::new(/*status*/ 429).set_body_json(json!({"error": error})))
        .expect(/*requests*/ 1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/backend-api/wham/rate-limit-reset-credits/consume"))
        .respond_with(consume_response)
        .mount(&server)
        .await;
    let backend_base_url = format!("{}/backend-api", server.uri());
    let mut builder = test_codex()
        .without_auth()
        .with_pre_build_hook(move |home| {
            write_backup_only_account_pool_fixture(home);
            if matches!(history, ManualResetHistory::Pending) {
                std::fs::write(home.join(".manual-rate-limit-reset-credits.json"), serde_json::to_vec(&json!({
                    "version":2, "operations":[{"ownerDigest":"a".repeat(64),"idempotencyKey":"original-manual-request",
                        "creditId":"synthetic-manual-credit", "phase":{"state":"pending"}}]
                })).expect("serialize synthetic pending reset")).expect("write synthetic pending reset");
            }
        })
        .with_config(move |config| {
            config.chatgpt_base_url = backend_base_url;
            config.account_pool.auto_reset_credits = Some(mode);
            config.account_pool.resume_after_reset = Some(false);
            config.account_pool.auto_reset_credit_min_wait_minutes = Some(60);
        });
    let fixture = builder.build_with_auto_env(&server).await?;
    fixture
        .codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "exercise reset-credit policy".to_string(),
            text_elements: Vec::new(),
        }]))
        .await?;
    let events = collect_turn_events(&fixture.codex).await?;
    let consume_count = server
        .received_requests()
        .await
        .expect("captured reset-credit policy requests")
        .into_iter()
        .filter(|request| {
            request.url.path() == "/backend-api/wham/rate-limit-reset-credits/consume"
        })
        .count();
    let success_warnings = events
        .iter()
        .filter(|event| {
            matches!(
                event,
                EventMsg::Warning(warning)
                    if warning.message.contains("Redeemed one rate-limit reset credit")
            )
        })
        .count();
    Ok((consume_count, success_warnings))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn partial_visible_output_rotates_but_requires_manual_resend() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .and(header("authorization", "Bearer access-primary"))
        .respond_with(responses::sse_response(sse(vec![
            ev_response_created("partial-response"),
            ev_message_item_added("partial-message", ""),
            ev_output_text_delta("visible partial"),
            quota_exceeded_event("partial-response"),
        ])))
        .expect(/*requests*/ 1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .and(header("authorization", "Bearer access-backup"))
        .respond_with(responses::sse_response(sse(vec![
            ev_response_created("unexpected-backup-response"),
            ev_assistant_message("unexpected-backup-message", "must not replay"),
            ev_completed("unexpected-backup-response"),
        ])))
        .mount(&server)
        .await;

    let mut builder = test_codex()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_pre_build_hook(write_account_pool_fixture);
    let fixture = builder.build_with_auto_env(&server).await?;
    fixture
        .codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "stream before failing over".to_string(),
            text_elements: Vec::new(),
        }]))
        .await?;

    let mut visible_deltas = Vec::new();
    let mut switch_warnings = Vec::new();
    let mut errors = Vec::new();
    loop {
        match fixture.codex.next_event().await?.msg {
            EventMsg::AgentMessageContentDelta(delta) => visible_deltas.push(delta.delta),
            EventMsg::Warning(warning) if warning.message.contains("switched to") => {
                switch_warnings.push(warning.message);
            }
            EventMsg::Error(error) => errors.push(error.codex_error_info),
            EventMsg::TurnComplete(_) => break,
            _ => {}
        }
    }

    assert_eq!(visible_deltas, vec!["visible partial".to_string()]);
    assert_eq!(switch_warnings.len(), 1);
    assert!(switch_warnings[0].contains("re-send your message"));
    assert_eq!(errors, vec![Some(CodexErrorInfo::UsageLimitExceeded)]);
    let request_authorizations = server
        .received_requests()
        .await
        .expect("captured requests")
        .into_iter()
        .filter(|request| request.url.path() == "/v1/responses")
        .map(|request| {
            request
                .headers
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .map(str::to_string)
        })
        .collect::<Vec<_>>();
    assert_eq!(
        request_authorizations,
        vec![Some("Bearer access-primary".to_string())],
        "partial output must block an automatic backup request",
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quota_after_durable_assistant_output_continues_from_history() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    let requests = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("durable-response"),
                ev_assistant_message("durable-message", "durable before quota"),
                quota_exceeded_event("durable-response"),
            ]),
            sse(vec![
                ev_response_created("backup-response"),
                ev_assistant_message("backup-message", "continued on backup"),
                ev_completed("backup-response"),
            ]),
        ],
    )
    .await;
    let mut builder = test_codex()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_pre_build_hook(write_account_pool_fixture);
    let fixture = builder.build_with_auto_env(&server).await?;
    fixture
        .codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "continue after durable output".to_string(),
            text_elements: Vec::new(),
        }]))
        .await?;

    let mut switch_warnings = Vec::new();
    let mut errors = Vec::new();
    loop {
        match fixture.codex.next_event().await?.msg {
            EventMsg::Warning(warning) if warning.message.contains("switched to") => {
                switch_warnings.push(warning.message);
            }
            EventMsg::Error(error) => errors.push(error),
            EventMsg::TurnComplete(_) => break,
            _ => {}
        }
    }

    assert_eq!(errors, Vec::new());
    assert_eq!(switch_warnings.len(), 1);
    assert!(switch_warnings[0].contains("continues automatically"));
    let requests = requests.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests
            .iter()
            .map(|request| request.header("authorization"))
            .collect::<Vec<_>>(),
        vec![
            Some("Bearer access-primary".to_string()),
            Some("Bearer access-backup".to_string()),
        ],
    );
    assert_eq!(
        (
            message_count(&requests[1], "user", "continue after durable output"),
            message_count(&requests[1], "assistant", "durable before quota"),
        ),
        (1, 1),
        "the backup request must continue from canonical durable history",
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tool_side_effect_is_not_repeated_when_follow_up_sampling_fails() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    let call_id = "failover-plan-call";
    let plan_arguments = json!({
        "explanation": "Record the failover checkpoint",
        "plan": [{"step": "Run once", "status": "completed"}],
    });
    let requests = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("tool-response"),
                ev_function_call(call_id, "update_plan", &plan_arguments.to_string()),
                ev_completed("tool-response"),
            ]),
            sse(vec![
                ev_response_created("post-tool-quota-response"),
                quota_exceeded_event("post-tool-quota-response"),
            ]),
            sse(vec![
                ev_response_created("post-tool-backup-response"),
                ev_assistant_message("post-tool-backup-message", "continued after the tool"),
                ev_completed("post-tool-backup-response"),
            ]),
        ],
    )
    .await;
    let mut builder = test_codex()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_config(|config| {
            config.update_plan_enabled = true;
        })
        .with_pre_build_hook(write_account_pool_fixture);
    let fixture = builder.build_with_auto_env(&server).await?;
    fixture
        .codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "update the plan once".to_string(),
            text_elements: Vec::new(),
        }]))
        .await?;

    let mut plan_updates = Vec::new();
    let mut errors = Vec::new();
    loop {
        match fixture.codex.next_event().await?.msg {
            EventMsg::PlanUpdate(update) => plan_updates.push(update),
            EventMsg::Error(error) => errors.push(error),
            EventMsg::TurnComplete(_) => break,
            _ => {}
        }
    }

    assert_eq!(errors, Vec::new());
    assert_eq!(
        plan_updates.len(),
        1,
        "the real tool must execute exactly once"
    );
    assert_eq!(
        plan_updates[0].explanation.as_deref(),
        Some("Record the failover checkpoint")
    );
    let requests = requests.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests
            .iter()
            .map(|request| request.header("authorization"))
            .collect::<Vec<_>>(),
        vec![
            Some("Bearer access-primary".to_string()),
            Some("Bearer access-primary".to_string()),
            Some("Bearer access-backup".to_string()),
        ],
    );
    for request in &requests[1..] {
        let input = request.input();
        assert_eq!(
            (
                input
                    .iter()
                    .filter(|item| {
                        item["type"].as_str() == Some("function_call")
                            && item["call_id"].as_str() == Some(call_id)
                    })
                    .count(),
                input
                    .iter()
                    .filter(|item| {
                        item["type"].as_str() == Some("function_call_output")
                            && item["call_id"].as_str() == Some(call_id)
                    })
                    .count(),
            ),
            (1, 1),
            "continuation requests must reuse one durable tool call/output pair",
        );
    }

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_eligible_target_rejects_next_turn_without_sampling() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/backend-api/wham/usage"))
        .respond_with(ResponseTemplate::new(/*status*/ 503))
        .expect(/*requests*/ 2)
        .mount(&server)
        .await;
    let resets_at = chrono::Utc::now().timestamp() + 3600;
    let responses = mount_response_sequence(
        &server,
        vec![
            ResponseTemplate::new(/*status*/ 429).set_body_json(json!({
                "error": {
                    "type": "usage_limit_reached",
                    "message": "primary exhausted",
                    "resets_at": resets_at,
                }
            })),
            ResponseTemplate::new(/*status*/ 429).set_body_json(json!({
                "error": {
                    "type": "usage_limit_reached",
                    "message": "backup exhausted",
                    "resets_at": resets_at,
                }
            })),
        ],
    )
    .await;
    let backend = format!("{}/backend-api", server.uri());
    let mut builder = test_codex()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_pre_build_hook(write_account_pool_fixture)
        .with_config(move |config| {
            config.chatgpt_base_url = backend;
            config.account_pool.resume_after_reset = Some(false);
            config.account_pool.window_warmup = Some(false);
        });
    let fixture = builder.build_with_auto_env(&server).await?;

    for (prompt, expected_switch_count) in [
        ("exhaust the pool", 1),
        ("do not sample without an eligible account", 0),
    ] {
        fixture
            .codex
            .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
                text: prompt.to_string(),
                text_elements: Vec::new(),
            }]))
            .await?;
        let mut warnings = Vec::new();
        let mut errors = Vec::new();
        loop {
            match fixture.codex.next_event().await?.msg {
                EventMsg::Warning(warning) => warnings.push(warning.message),
                EventMsg::Error(error) => errors.push(error.codex_error_info),
                EventMsg::TurnComplete(_) => break,
                _ => {}
            }
        }
        assert_eq!(errors, vec![Some(CodexErrorInfo::UsageLimitExceeded)]);
        assert_eq!(
            warnings
                .iter()
                .filter(|warning| {
                    warning.contains("switched to `backup-acct@example.com` (`backup-acct`)")
                })
                .count(),
            expected_switch_count,
        );
        assert_eq!(
            warnings
                .iter()
                .filter(|warning| {
                    warning.contains(
                        "Quota recovery check is incomplete: 0/2 accounts have a verified denial.",
                    ) && warning.contains("Refresh quota in `/account` or `codex account manage`")
                })
                .count(),
            1,
            "failed quota reads must be reported as incomplete rather than verified exhaustion",
        );
        assert!(warnings.last().is_some_and(|warning| {
            warning.contains("No configured Codex account is currently available")
        }));
        assert_eq!(
            responses.requests().len(),
            2,
            "neither incomplete metadata nor the next turn may cause another inference request",
        );
    }

    let requests = responses.requests();
    assert_eq!(
        requests.len(),
        2,
        "the second turn must fail before sampling"
    );
    assert_eq!(
        requests
            .iter()
            .map(|request| request.header("authorization"))
            .collect::<Vec<_>>(),
        vec![
            Some("Bearer access-primary".to_string()),
            Some("Bearer access-backup".to_string()),
        ],
    );
    server.verify().await;

    Ok(())
}

#[derive(Clone, Copy)]
enum ConcurrentResetCreditOutcome {
    Reset,
    NoCredit,
}

#[derive(Debug, PartialEq, Eq)]
struct ConcurrentResetCreditObservation {
    consume_authorizations: Vec<Option<String>>,
    success_warnings: usize,
    response_requests: usize,
}

async fn run_concurrent_reset_credit_case(
    outcome: ConcurrentResetCreditOutcome,
) -> anyhow::Result<ConcurrentResetCreditObservation> {
    let server = MockServer::start().await;
    mount_denied_pool_usage(&server, "backup-acct", "access-backup").await;
    let reset_at = chrono::Utc::now().timestamp() + 4 * 3600;
    let mut response_templates = vec![
        ResponseTemplate::new(/*status*/ 429).set_body_json(json!({
            "error": {
                "type": "usage_limit_reached",
                "message": "single profile exhausted",
                "resets_at": reset_at,
            }
        })),
        ResponseTemplate::new(/*status*/ 429).set_body_json(json!({
            "error": {
                "type": "usage_limit_reached",
                "message": "concurrent single profile exhausted",
                "resets_at": reset_at,
            }
        })),
    ];
    if matches!(outcome, ConcurrentResetCreditOutcome::Reset) {
        response_templates.push(responses::sse_response(sse(vec![
            ev_response_created("rescued-response"),
            ev_assistant_message("rescued-message", "continued after one reset credit"),
            ev_completed("rescued-response"),
        ])));
    }
    // Concurrent turns race: one request may join reset-credit singleflight before sampling.
    // Allow any count in 1..=templates rather than requiring every template slot.
    let max_response_requests = response_templates.len() as u64;
    let reset_applied = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let usage_reset = std::sync::Arc::clone(&reset_applied);
    Mock::given(method("GET"))
        .and(path("/backend-api/wham/usage"))
        .and(header("authorization", "Bearer access-backup"))
        .and(header("chatgpt-account-id", "account-backup-acct"))
        .respond_with(move |_: &wiremock::Request| {
            let allowed = usage_reset.load(std::sync::atomic::Ordering::SeqCst);
            ResponseTemplate::new(/*status*/ 200).set_body_json(json!({
                "plan_type":"pro", "account_id":"account-backup-acct", "user_id":"user-backup-acct",
                "rate_limit":{"allowed":allowed,"limit_reached":!allowed,
                    "primary_window":{"used_percent":if allowed {0} else {100}, "limit_window_seconds":18000,
                        "reset_after_seconds":14400,"reset_at":reset_at},
                    "secondary_window":{"used_percent":if allowed {0} else {100}, "limit_window_seconds":604800,
                        "reset_after_seconds":14400,"reset_at":reset_at}}
            }))
        })
        .with_priority(1)
        .mount(&server).await;
    let responses = {
        let reset_applied = std::sync::Arc::clone(&reset_applied);
        let (mock, response_mock) = responses::base_mock(wiremock::matchers::any());
        mock.respond_with(move |_: &wiremock::Request| {
            if reset_applied.load(std::sync::atomic::Ordering::SeqCst) {
                response_templates.last().expect("templates").clone()
            } else {
                response_templates[0].clone()
            }
        })
        .up_to_n_times(max_response_requests)
        .expect(1..)
        .mount(&server)
        .await;
        response_mock
    };
    let consume_code = match outcome {
        ConcurrentResetCreditOutcome::Reset => "reset",
        ConcurrentResetCreditOutcome::NoCredit => "no_credit",
    };
    Mock::given(method("POST"))
        .and(path("/backend-api/wham/rate-limit-reset-credits/consume"))
        .respond_with(move |_: &wiremock::Request| {
            // Model the backend state transition, independent of the number/order of
            // concurrent sampling requests. A delayed client response does not undo a reset.
            if matches!(outcome, ConcurrentResetCreditOutcome::Reset) {
                reset_applied.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            ResponseTemplate::new(/*status*/ 200)
                .set_delay(std::time::Duration::from_secs(2))
                .set_body_json(json!({"code": consume_code, "windows_reset": 2}))
        })
        .expect(1)
        .mount(&server)
        .await;
    let backend_base_url = format!("{}/backend-api", server.uri());
    let mut builder = test_codex()
        .without_auth()
        .with_pre_build_hook(write_backup_only_account_pool_fixture)
        .with_config(move |config| {
            config.chatgpt_base_url = backend_base_url;
            config.account_pool.auto_reset_credits = Some(AutoResetCredits::WhenPoolExhausted);
            config.account_pool.resume_after_reset = Some(false);
            config.account_pool.auto_reset_credit_min_wait_minutes = Some(60);
        });
    let fixture = builder.build_with_auto_env(&server).await?;
    let second = fixture
        .thread_manager
        .start_thread(StartThreadOptions::new(fixture.config.clone()))
        .await?;

    let first_start = fixture
        .codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "first concurrent exhaustion".to_string(),
            text_elements: Vec::new(),
        }]));
    let second_start = second
        .thread
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "second concurrent exhaustion".to_string(),
            text_elements: Vec::new(),
        }]));
    let (first_started, second_started) = tokio::join!(first_start, second_start);
    first_started?;
    second_started?;
    let (first_events, second_events) = tokio::join!(
        collect_turn_events(&fixture.codex),
        collect_turn_events(&second.thread),
    );
    let all_events = first_events?
        .into_iter()
        .chain(second_events?)
        .collect::<Vec<_>>();

    let consume_authorizations = server
        .received_requests()
        .await
        .expect("captured reset-credit requests")
        .into_iter()
        .filter(|request| {
            request.url.path() == "/backend-api/wham/rate-limit-reset-credits/consume"
        })
        .map(|request| {
            request
                .headers
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .map(str::to_string)
        })
        .collect::<Vec<_>>();
    Ok(ConcurrentResetCreditObservation {
        consume_authorizations,
        success_warnings: all_events
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    EventMsg::Warning(warning)
                        if warning.message.contains("Redeemed one rate-limit reset credit")
                )
            })
            .count(),
        response_requests: responses.requests().len(),
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_pool_exhaustion_consumes_one_reset_credit_with_failed_profile_auth()
-> anyhow::Result<()> {
    let observed = run_concurrent_reset_credit_case(ConcurrentResetCreditOutcome::Reset).await?;
    assert_eq!(
        observed.consume_authorizations,
        vec![Some("Bearer access-backup".to_string())]
    );
    assert_eq!(observed.success_warnings, 1);
    assert!(
        (2..=3).contains(&observed.response_requests),
        "expected 2..=3 response requests, got {}",
        observed.response_requests
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_non_reset_outcome_is_shared_without_another_consume() -> anyhow::Result<()> {
    let observed = run_concurrent_reset_credit_case(ConcurrentResetCreditOutcome::NoCredit).await?;
    assert_eq!(
        observed.consume_authorizations,
        vec![Some("Bearer access-backup".to_string())]
    );
    assert_eq!(observed.success_warnings, 0);
    assert!(
        (1..=2).contains(&observed.response_requests),
        "expected 1..=2 response requests, got {}",
        observed.response_requests
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reset_credit_default_and_near_reset_make_no_consume_request() -> anyhow::Result<()> {
    for (mode, reset_after_minutes) in [
        (AutoResetCredits::Never, 240),
        (AutoResetCredits::WhenPoolExhausted, 30),
    ] {
        assert_eq!(
            run_reset_credit_case(
                mode,
                ResetTiming::Known {
                    minutes: reset_after_minutes
                },
                ResponseTemplate::new(/*status*/ 200)
                    .set_body_json(json!({"code": "reset", "windows_reset": 2})),
            )
            .await?,
            (0, 0),
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reset_credit_non_reset_response_never_reports_success() -> anyhow::Result<()> {
    assert_eq!(
        run_reset_credit_case(
            AutoResetCredits::WhenPoolExhausted,
            ResetTiming::Known { minutes: 240 },
            ResponseTemplate::new(/*status*/ 200)
                .set_body_json(json!({"code": "no_credit", "windows_reset": 0})),
        )
        .await?,
        (1, 0),
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reset_credit_http_failure_and_timeout_never_report_success() -> anyhow::Result<()> {
    let cases = [
        ResponseTemplate::new(/*status*/ 500).set_body_string("consume failed"),
        ResponseTemplate::new(/*status*/ 200)
            .set_delay(std::time::Duration::from_secs(11))
            .set_body_json(json!({"code": "reset", "windows_reset": 2})),
    ];
    for consume_response in cases {
        assert_eq!(
            run_reset_credit_case(
                AutoResetCredits::WhenPoolExhausted,
                ResetTiming::Known { minutes: 240 },
                consume_response,
            )
            .await?,
            (1, 0),
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reset_credit_rescue_uses_another_exhausted_seat_when_last_has_no_credit()
-> anyhow::Result<()> {
    let server = MockServer::start().await;
    mount_denied_pool_usage(&server, "primary-acct", "access-primary").await;
    mount_denied_pool_usage(&server, "backup-acct", "access-backup").await;
    let exhausted = ResponseTemplate::new(/*status*/ 429).set_body_json(json!({
        "error": {"type": "usage_limit_reached", "message": "fixture exhausted",
            "resets_at": (chrono::Utc::now() + chrono::Duration::hours(5)).timestamp()}
    }));
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .and(header("authorization", "Bearer access-primary"))
        .respond_with(exhausted.clone())
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .and(header("authorization", "Bearer access-backup"))
        .respond_with(exhausted)
        .expect(/*requests*/ 1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/backend-api/wham/rate-limit-reset-credits/consume"))
        .and(header("authorization", "Bearer access-backup"))
        .respond_with(
            ResponseTemplate::new(/*status*/ 200).set_body_json(json!({"code": "no_credit"})),
        )
        .expect(/*requests*/ 1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/backend-api/wham/rate-limit-reset-credits/consume"))
        .and(header("authorization", "Bearer access-primary"))
        .respond_with(
            ResponseTemplate::new(/*status*/ 200)
                .set_body_json(json!({"code": "reset", "windows_reset": 2})),
        )
        .expect(/*requests*/ 1)
        .mount(&server)
        .await;
    // Lower priority so the initial quota failure is used once before this response.
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .and(header("authorization", "Bearer access-primary"))
        .respond_with(responses::sse_response(sse(vec![
            ev_response_created("rescued"),
            ev_assistant_message("rescued-message", "continued"),
            ev_completed("rescued"),
        ])))
        .with_priority(6)
        .expect(/*requests*/ 1)
        .mount(&server)
        .await;
    let backend_base_url = format!("{}/backend-api", server.uri());
    let mut builder = test_codex()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_pre_build_hook(write_account_pool_fixture)
        .with_config(move |config| {
            config.chatgpt_base_url = backend_base_url;
            config.account_pool.auto_reset_credits = Some(AutoResetCredits::WhenPoolExhausted);
            config.account_pool.resume_after_reset = Some(false);
            config.account_pool.window_warmup = Some(false);
        });
    let fixture = builder.build_with_auto_env(&server).await?;
    fixture
        .codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "continue using another seat's earned credit".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    let events = collect_turn_events(&fixture.codex).await?;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, EventMsg::Error(_))),
        "errors={:?}, request paths={:?}",
        events
            .iter()
            .filter(|event| matches!(event, EventMsg::Error(_)))
            .collect::<Vec<_>>(),
        server.received_requests().await.map(|requests| requests
            .into_iter()
            .map(|request| request.url.path().to_string())
            .collect::<Vec<_>>())
    );
    assert_eq!(events.iter().filter(|event| matches!(
        event, EventMsg::Warning(warning) if warning.message.contains("Redeemed one rate-limit reset credit")
    )).count(), 1);
    let requests = server.received_requests().await.expect("fixture requests");
    let consume: Vec<_> = requests
        .iter()
        .filter(|request| {
            request.url.path() == "/backend-api/wham/rate-limit-reset-credits/consume"
        })
        .collect();
    let ids: Vec<_> = consume
        .iter()
        .map(|request| {
            request
                .body_json::<serde_json::Value>()
                .expect("redemption body")["redeem_request_id"]
                .clone()
        })
        .collect();
    assert_eq!(ids.len(), 2);
    assert!(ids.iter().all(serde_json::Value::is_string));
    assert_ne!(ids[0], ids[1]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reset_credit_rescue_skips_entitlement_seat_after_another_seat_exhausts()
-> anyhow::Result<()> {
    let server = MockServer::start().await;
    mount_denied_pool_usage(&server, "backup-acct", "access-backup").await;
    let responses = mount_response_sequence(
        &server,
        vec![
            ResponseTemplate::new(/*status*/ 429).set_body_json(json!({
                "error": {
                    "type": "usage_not_included",
                    "message": "primary lacks entitlement",
                }
            })),
            ResponseTemplate::new(/*status*/ 429).set_body_json(json!({
                "error": {
                    "type": "usage_limit_reached",
                    "message": "backup exhausted",
                    "resets_at": (chrono::Utc::now() + chrono::Duration::hours(5)).timestamp(),
                }
            })),
        ],
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/backend-api/wham/rate-limit-reset-credits/consume"))
        .and(header("authorization", "Bearer access-backup"))
        .respond_with(
            ResponseTemplate::new(/*status*/ 200).set_body_json(json!({"code": "no_credit"})),
        )
        .expect(/*requests*/ 1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/backend-api/wham/rate-limit-reset-credits/consume"))
        .and(header("authorization", "Bearer access-primary"))
        .respond_with(
            ResponseTemplate::new(/*status*/ 200)
                .set_body_json(json!({"code": "reset", "windows_reset": 2})),
        )
        .expect(/*requests*/ 0)
        .mount(&server)
        .await;
    let backend_base_url = format!("{}/backend-api", server.uri());
    let mut builder = test_codex()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_pre_build_hook(write_account_pool_fixture)
        .with_config(move |config| {
            config.chatgpt_base_url = backend_base_url;
            config.account_pool.auto_reset_credits = Some(AutoResetCredits::WhenPoolExhausted);
            config.account_pool.auto_reset_credit_min_wait_minutes = Some(0);
            config.account_pool.max_reset_wait_minutes = Some(0);
            config.account_pool.window_warmup = Some(false);
        });
    let fixture = builder.build_with_auto_env(&server).await?;
    fixture
        .codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "preserve credits on accounts without entitlement".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    let events = collect_turn_events(&fixture.codex).await?;
    assert_eq!(
        events
            .iter()
            .filter_map(|event| match event {
                EventMsg::Error(error) => Some(error.codex_error_info.clone()),
                _ => None,
            })
            .collect::<Vec<_>>(),
        vec![Some(CodexErrorInfo::UsageLimitExceeded)],
    );
    assert_eq!(
        responses
            .requests()
            .iter()
            .map(|request| request.header("authorization"))
            .collect::<Vec<_>>(),
        vec![
            Some("Bearer access-primary".to_string()),
            Some("Bearer access-backup".to_string()),
        ],
    );
    server.verify().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_backend_reset_does_not_treat_reprobe_as_free_recovery() -> anyhow::Result<()> {
    for (mode, expected) in [
        (AutoResetCredits::Never, (0, 0)),
        (AutoResetCredits::WhenPoolExhausted, (1, 0)),
    ] {
        assert_eq!(
            run_reset_credit_case(
                mode,
                ResetTiming::Unknown,
                ResponseTemplate::new(/*status*/ 200)
                    .set_body_json(json!({"code": "no_credit", "windows_reset": 0})),
            )
            .await?,
            expected
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_reset_credit_pending_prevents_an_exhausted_turn_from_spending_a_second_credit()
-> anyhow::Result<()> {
    assert_eq!(
        run_reset_credit_case_with_history(
            AutoResetCredits::WhenPoolExhausted,
            ResetTiming::Known { minutes: 240 },
            ResponseTemplate::new(200).set_body_json(json!({"code":"reset","windows_reset":2})),
            ManualResetHistory::Pending,
        )
        .await?,
        (0, 0)
    );
    Ok(())
}
