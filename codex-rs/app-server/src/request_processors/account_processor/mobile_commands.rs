//! Mobile commands reuse the account and config RPC implementations.

use super::*;
use crate::mobile_account_bridge::MobileSlashCommand;
use crate::mobile_account_bridge::NativeMenuCommand;
use crate::mobile_account_bridge::native_menu_command;
use crate::mobile_account_status as view;
use crate::native_account_capabilities::NativeAccountLanguage;
use crate::native_account_manager::NativeMenuOptions;
use crate::request_processors::config_processor::ConfigRequestProcessor;
use crate::request_serialization::RequestSerializationAccess;
use crate::request_serialization::RequestSerializationQueueKey;
use crate::request_serialization::RequestSerializationQueues;
use codex_app_server_protocol::ConfigBatchWriteParams;
use codex_app_server_protocol::ConfigEdit;
use codex_app_server_protocol::MergeStrategy;
use codex_app_server_protocol::TurnSteerParams;

pub(crate) enum MobileSlashTurnResult {
    Unrecognized,
    Completed(Box<TurnStartResponse>),
    NativeHandled,
}

impl AccountRequestProcessor {
    pub(crate) async fn try_handle_mobile_slash_turn(
        &self,
        request_id: ConnectionRequestId,
        params: TurnStartParams,
        client_name: Option<&str>,
        config_processor: &ConfigRequestProcessor,
        queues: &RequestSerializationQueues,
    ) -> Result<MobileSlashTurnResult, JSONRPCErrorError> {
        let Some(command) = mobile_slash_command(&params.input, client_name) else {
            return Ok(MobileSlashTurnResult::Unrecognized);
        };
        let thread_id = ThreadId::from_string(&params.thread_id)
            .map_err(|err| invalid_request(format!("invalid thread id: {err}")))?;
        let thread = self
            .thread_manager
            .get_thread(thread_id)
            .await
            .map_err(|_| invalid_request(format!("thread not found: {thread_id}")))?;
        super::super::thread_input::ensure_direct_input_allowed(thread.as_ref()).await?;
        if let Some(options) = self.native_menu_options(&params.input, client_name)? {
            self.native_account_manager
                .start(
                    &request_id,
                    Arc::clone(&thread),
                    &params,
                    Arc::clone(&self.native_account_inventory),
                    Arc::clone(&self.outgoing),
                    options,
                )
                .await
                .map_err(invalid_request)?;
            return Ok(MobileSlashTurnResult::NativeHandled);
        }
        // A synthetic turn must not replace the mobile client's real running turn.
        if thread.active_turn_environment_selections().await.is_some()
            || matches!(
                thread.agent_status().await,
                codex_protocol::protocol::AgentStatus::Running
            )
        {
            return Err(invalid_request(
                "A turn is running. Open the Status panel or wait for it to finish.",
            ));
        }
        if command == MobileSlashCommand::Account
            && let Some(V2UserInput::Text { text, .. }) = params.input.first()
            && let Some(reply) = self.try_mobile_capabilities_reply(&request_id, text)?
        {
            return Ok(MobileSlashTurnResult::Completed(Box::new(
                complete_mobile_slash_turn(&self.outgoing, &request_id, thread_id, &params, reply)
                    .await,
            )));
        }
        let V2UserInput::Text { text, .. } = &params.input[0] else {
            unreachable!()
        };
        let text = match self
            .mobile_account_reply_text(text, command, config_processor, queues)
            .await
        {
            Ok(text) => text,
            Err(error) => error.message,
        };
        Ok(MobileSlashTurnResult::Completed(Box::new(
            complete_mobile_slash_turn(&self.outgoing, &request_id, thread_id, &params, text).await,
        )))
    }

    fn try_mobile_capabilities_reply(
        &self,
        request_id: &ConnectionRequestId,
        text: &str,
    ) -> Result<Option<String>, JSONRPCErrorError> {
        let mut words = text.split_whitespace();
        words.next();
        let verb = words.next().unwrap_or_default();
        if !verb.eq_ignore_ascii_case("capabilities") {
            return Ok(None);
        }
        let language = NativeAccountLanguage::parse(words.next().unwrap_or_default())
            .filter(|_| words.next().is_none())
            .ok_or_else(|| invalid_request(format!("Usage: /account {verb} [en|zh-CN]")))?;
        Ok(Some(
            self.native_account_manager
                .describe(request_id.connection_id, language),
        ))
    }

    fn native_menu_options(
        &self,
        input: &[V2UserInput],
        client_name: Option<&str>,
    ) -> Result<Option<NativeMenuOptions>, JSONRPCErrorError> {
        match native_menu_command(input, client_name) {
            NativeMenuCommand::Other => Ok(None),
            NativeMenuCommand::Invalid => {
                Err(invalid_request("Usage: /account [manage] [en|zh-CN]"))
            }
            NativeMenuCommand::Language { entry, language } => {
                Ok(Some(NativeMenuOptions { entry, language }))
            }
            NativeMenuCommand::SavedLanguage(entry) => Ok(Some(NativeMenuOptions {
                entry,
                language: match self.native_account_inventory.preferences().language {
                    crate::account_management::ManagerLanguage::English => {
                        NativeAccountLanguage::English
                    }
                    crate::account_management::ManagerLanguage::SimplifiedChinese => {
                        NativeAccountLanguage::Chinese
                    }
                },
            })),
        }
    }

    /// Returns true after responding itself; ordinary steering must not then be submitted.
    pub(crate) async fn try_handle_mobile_menu_steer(
        &self,
        request_id: &ConnectionRequestId,
        params: &TurnSteerParams,
        client_name: Option<&str>,
        config_processor: &ConfigRequestProcessor,
        queues: &RequestSerializationQueues,
    ) -> Result<bool, JSONRPCErrorError> {
        if let Some(options) = self.native_menu_options(&params.input, client_name)? {
            let thread_id = ThreadId::from_string(&params.thread_id)
                .map_err(|error| invalid_request(format!("invalid thread id: {error}")))?;
            let thread = self
                .thread_manager
                .get_thread(thread_id)
                .await
                .map_err(|_| invalid_request("Thread not found"))?;
            super::super::thread_input::ensure_direct_input_allowed(thread.as_ref()).await?;
            self.native_account_manager
                .start_attached(
                    request_id,
                    thread,
                    crate::native_account_manager::NativeMenuTarget {
                        thread_id,
                        turn_id: params.expected_turn_id.clone(),
                    },
                    Arc::clone(&self.native_account_inventory),
                    Arc::clone(&self.outgoing),
                    options,
                )
                .await
                .map_err(invalid_request)?;
            return Ok(true);
        }

        let Some(command) = mobile_slash_command(&params.input, client_name) else {
            return Ok(false);
        };
        let thread_id = ThreadId::from_string(&params.thread_id)
            .map_err(|error| invalid_request(format!("invalid thread id: {error}")))?;
        let thread = self
            .thread_manager
            .get_thread(thread_id)
            .await
            .map_err(|_| invalid_request("Thread not found"))?;
        super::super::thread_input::ensure_direct_input_allowed(thread.as_ref()).await?;
        if thread
            .current_turn_environment_selections(&params.expected_turn_id)
            .await
            .is_none()
        {
            return Err(invalid_request("The requested turn is no longer running."));
        }
        let V2UserInput::Text { text, .. } = &params.input[0] else {
            return Ok(false);
        };
        let reply = if command == MobileSlashCommand::Account
            && let Some(reply) = match self.try_mobile_capabilities_reply(request_id, text) {
                Ok(reply) => reply,
                Err(error) => Some(error.message),
            } {
            reply
        } else {
            match self
                .mobile_account_reply_text(text, command, config_processor, queues)
                .await
            {
                Ok(reply) => reply,
                Err(error) => error.message,
            }
        };
        crate::mobile_account_bridge::complete_mobile_slash_steer(
            &self.outgoing,
            request_id,
            thread_id,
            &params.expected_turn_id,
            &params.input,
            reply,
        )
        .await;
        Ok(true)
    }

    async fn mobile_account_reply_text(
        &self,
        raw_text: &str,
        command: MobileSlashCommand,
        config_processor: &ConfigRequestProcessor,
        queues: &RequestSerializationQueues,
    ) -> Result<String, JSONRPCErrorError> {
        let text = raw_text.trim().trim_start_matches('/').trim_start();
        let args = text
            .split_once(char::is_whitespace)
            .map_or("", |(_, rest)| rest.trim());
        let mut pool = self.get_account_pool_response().await?;
        if !pool.enabled {
            return Ok("Account pool is not configured. Add accounts on the host with `codex account add`.".into());
        }
        let (verb, value) = args
            .split_once(char::is_whitespace)
            .map_or((args, ""), |(verb, value)| (verb, value.trim()));
        let verb = verb.to_ascii_lowercase();
        if command == MobileSlashCommand::Status && !args.is_empty() && verb != "pool" {
            return Err(invalid_request(
                "Usage: /status pool [page]. You can also use /account list [page].",
            ));
        }
        match (command, verb.as_str()) {
            (MobileSlashCommand::Status, _) | (MobileSlashCommand::Account, "" | "list" | "show") => {
                let page = if matches!(verb.as_str(), "list" | "pool") && !value.is_empty() {
                    value.parse::<usize>().ok().filter(|page| *page > 0)
                        .ok_or_else(|| invalid_request(match command {
                            MobileSlashCommand::Account => "Usage: /account list <page> (page starts at 1).",
                            MobileSlashCommand::Status => "Usage: /status pool <page> (page starts at 1).",
                        }))?
                } else { 1 };
                let profile_ids = if verb == "show" {
                    let profile_id = view::resolve(&pool, value).map_err(invalid_request)?.profile_id.clone();
                    vec![profile_id]
                } else {
                    view::page_accounts(&pool, page).map_err(invalid_request)?
                        .into_iter().map(|account| account.profile_id.clone()).collect()
                };
                // Reject invalid page numbers before performing any network probes.
                pool_quota::refresh(&self.load_latest_config().await, &mut pool, pool_quota::RefreshScope::Profiles(profile_ids), &self.execution_account_pool).await;
                if verb == "show" {
                    view::detail(&pool, value).map_err(invalid_request)
                } else {
                    view::list(&pool, page).map_err(invalid_request)
                }
            }
            (_, "overview" | "summary") => {
                if !value.is_empty() {
                    return Err(invalid_request("Usage: /account overview"));
                }
                let strategy = self
                    .load_latest_config()
                    .await
                    .account_pool
                    .effective_rotation_strategy();
                Ok(view::overview(&pool, strategy))
            }
            (_, "refresh") => {
                let config = self.load_latest_config().await;
                let strategy = config.account_pool.effective_rotation_strategy();
                if value.is_empty() || value.eq_ignore_ascii_case("all") {
                    pool_quota::refresh(
                        &config,
                        &mut pool,
                        pool_quota::RefreshScope::All,
                        &self.execution_account_pool,
                    )
                    .await;
                    Ok(format!(
                        "Refreshed eligible accounts.\n\n{}",
                        view::overview(&pool, strategy)
                    ))
                } else {
                    let profile_id = view::resolve(&pool, value)
                        .map_err(invalid_request)?
                        .profile_id
                        .clone();
                    pool_quota::refresh(
                        &config,
                        &mut pool,
                        pool_quota::RefreshScope::Profiles(vec![profile_id]),
                        &self.execution_account_pool,
                    )
                    .await;
                    view::detail(&pool, value).map_err(invalid_request)
                }
            }
            (_, "enable" | "disable") => {
                if value.is_empty() {
                    return Err(invalid_request(format!(
                        "Usage: /account {verb} <label|@selector>"
                    )));
                }
                let target = view::resolve(&pool, value).map_err(invalid_request)?;
                let target_id = target.profile_id.clone();
                let display_name = view::label(target);
                let disabled = verb == "disable";
                self.native_account_inventory
                    .execute_with_context(
                        crate::account_management::AccountManagerOperation::Update {
                            profile_id: target_id,
                            label: None,
                            priority: None,
                            disabled: Some(disabled),
                        },
                        &crate::account_management::AccountOperationContext::Independent,
                    )
                    .await
                    .map_err(|err| invalid_request(err.to_string()))?;
                pool = self.get_account_pool_response().await?;
                let strategy = self
                    .load_latest_config()
                    .await
                    .account_pool
                    .effective_rotation_strategy();
                let action = if disabled { "Disabled" } else { "Enabled" };
                Ok(format!(
                    "{action}: {display_name}\n\n{}",
                    view::overview(&pool, strategy)
                ))
            }
            (_, "use" | "auto" | "retry") => {
                let profile_id = if verb == "auto" {
                    if !value.is_empty() { return Err(invalid_request("Usage: /account auto")); }
                    None
                } else {
                    let account = view::resolve(&pool, value).map_err(invalid_request)?;
                    if verb == "use" && matches!(account.availability, codex_app_server_protocol::AccountPoolAvailability::Exhausted { .. }) {
                        return Err(invalid_request("This account is cooling down. Choose another account or wait for reset. If quota was reset externally, use /account retry <label|@selector> to probe again."));
                    }
                    Some(account.profile_id.clone())
                };
                self.use_account_pool_response(codex_app_server_protocol::AccountPoolUseParams { profile_id, force: verb == "retry" }).await?;
                pool = self.get_account_pool_response().await?;
                let label = pool.accounts.iter().find(|account| account.is_active)
                    .map(view::label).unwrap_or_else(|| "Account".into());
                Ok(format!("Selected: {label}\nApplies to subsequent requests; automatic failover remains enabled."))
            }
            (_, "settings") if value.is_empty() => {
                Ok(view::settings(&self.load_latest_config().await.account_pool))
            }
            (_, "warmup") if value.is_empty() || value == "now" || value.parse::<usize>().is_ok() => {
                let page = if value.is_empty() || value == "now" { 1 } else {
                    value.parse::<usize>().map_err(|_| invalid_request("Usage: /account warmup [page|now|on|off]"))?
                };
                view::page_accounts(&pool, page).map_err(invalid_request)?;
                let debug = self.account_pool_warmup_debug_response(
                    codex_app_server_protocol::AccountPoolWarmupDebugParams { run_now: value == "now" },
                ).await?;
                pool = self.get_account_pool_response().await?;
                let text = view::warmup_status(&pool, &debug, page).map_err(invalid_request)?;
                if value == "now" && !debug.pass_requested {
                    Ok(format!("No pass requested. Enable warmup with /account warmup on first.\n\n{text}"))
                } else { Ok(text) }
            }
            (_, "warmup" | "resume" | "wait" | "reset-credits" | "overage-credits") => {
                let (key, setting) = match verb.as_str() {
                    "warmup" | "resume" | "overage-credits" => {
                        let enabled = match value {
                            "on" => true,
                            "off" => false,
                            _ => return Err(invalid_request(format!("Usage: /account {verb} <on|off>"))),
                        };
                        let key = match verb.as_str() {
                            "warmup" => "window_warmup",
                            "resume" => "resume_after_reset",
                            "overage-credits" => "use_overage_credits",
                            _ => unreachable!("matched boolean account-pool setting"),
                        };
                        (key, serde_json::json!(enabled))
                    }
                    "wait" => {
                        let minutes = value.parse::<u64>().ok().filter(|n| *n <= 1440)
                            .ok_or_else(|| invalid_request("Usage: /account wait <minutes: 0..1440>"))?;
                        ("max_reset_wait_minutes", serde_json::json!(minutes))
                    }
                    "reset-credits" => {
                        let mode = match value {
                            "never" => "never",
                            "when-pool-exhausted" | "when_pool_exhausted" => "when_pool_exhausted",
                            _ => return Err(invalid_request("Usage: /account reset-credits <never|when-pool-exhausted>")),
                        };
                        ("auto_reset_credits", serde_json::json!(mode))
                    }
                    _ => unreachable!("matched account-pool setting"),
                };
                self.write_mobile_pool_setting(config_processor, queues, key, setting.clone()).await?;
                let config = self.load_latest_config().await;
                let effective = serde_json::to_value(&config.account_pool)
                    .map_err(|err| internal_error(err.to_string()))?;
                let notice = if effective.get(key) == Some(&setting) {
                    "Saved. Applies after configuration refresh."
                } else {
                    "Saved, but overridden by higher-priority configuration."
                };
                Ok(format!("{notice}\n\n{}", view::settings(&config.account_pool)))
            }
            (_, "strategy") => {
                let strategy = match value {
                    "" => self.load_latest_config().await.account_pool.effective_rotation_strategy(),
                    "smart" => codex_config::AccountPoolRotationStrategy::Smart,
                    "fill-first" | "fill_first" => codex_config::AccountPoolRotationStrategy::FillFirst,
                    "earliest-reset" | "earliest_reset" => codex_config::AccountPoolRotationStrategy::EarliestReset,
                    "least-used" | "least_used" => codex_config::AccountPoolRotationStrategy::LeastUsed,
                    _ => return Err(invalid_request("Usage: /account strategy [smart|fill-first|earliest-reset|least-used]")),
                };
                if !value.is_empty() {
                    let value = serde_json::to_value(strategy).map_err(|err| internal_error(err.to_string()))?;
                    self.write_mobile_pool_setting(config_processor, queues, "rotation_strategy", value).await?;
                    self.get_account_pool_response().await?;
                    let effective = self.load_latest_config().await.account_pool.effective_rotation_strategy();
                    if effective != strategy {
                        return Ok("Saved, but overridden by a higher-priority configuration. Use /account strategy to see the effective strategy.".into());
                    }
                }
                let name = match strategy {
                    codex_config::AccountPoolRotationStrategy::Smart => "smart",
                    codex_config::AccountPoolRotationStrategy::FillFirst => "fill-first",
                    codex_config::AccountPoolRotationStrategy::EarliestReset => "earliest-reset",
                    codex_config::AccountPoolRotationStrategy::LeastUsed => "least-used",
                };
                Ok(format!("Strategy: {name}\nUsed at the next automatic selection. Select now: /account auto"))
            }
            (_, "help") if value.is_empty() => Ok("/account [en|zh] — interactive quick menu\n/account manage [en|zh-CN] — full native account manager\n/account overview — compact pool summary with quota bars\n/account refresh [all|<label|@selector>] — refresh backend quota\n/account list [page] — accounts and quota\n/account show <label|@selector> — details\n/account use <label|@selector> — select an available account\n/account retry <label|@selector> — clear local cooldown and probe again\n/account enable|disable <label|@selector> — toggle scheduling\n/account auto — let the strategy select now\n/account strategy [smart|fill-first|earliest-reset|least-used]\n/account settings — effective settings and controls\n/account warmup [page|now|on|off] — status or request one pass\nQuote names containing spaces. Use @selectors for duplicate names. Selection does not permanently pin an account.".into()),
            _ => Err(invalid_request("Unknown /account command. Use /account help.")),
        }
    }
    async fn write_mobile_pool_setting(
        &self,
        config_processor: &ConfigRequestProcessor,
        queues: &RequestSerializationQueues,
        key: &str,
        value: serde_json::Value,
    ) -> Result<(), JSONRPCErrorError> {
        let processor = config_processor.clone();
        let key_path = format!("account_pool.{key}");
        let (tx, rx) = tokio::sync::oneshot::channel();
        queues
            .enqueue_background(
                RequestSerializationQueueKey::Global("config"),
                RequestSerializationAccess::Exclusive,
                async move {
                    let result = processor
                        .batch_write(ConfigBatchWriteParams {
                            edits: vec![ConfigEdit {
                                key_path,
                                value,
                                merge_strategy: MergeStrategy::Replace,
                            }],
                            file_path: None,
                            expected_version: None,
                            reload_user_config: true,
                        })
                        .await;
                    let _ = tx.send(result);
                },
            )
            .await;
        rx.await
            .map_err(|_| internal_error("configuration update interrupted"))??;
        self.get_account_pool_response().await?;
        Ok(())
    }
}
