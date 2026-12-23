//! Mobile commands reuse the account and config RPC implementations.

use super::*;
use crate::mobile_account_bridge::MobileSlashCommand;
use crate::mobile_account_bridge::NativeMenuCommand;
use crate::mobile_account_bridge::native_menu_command;
use crate::mobile_account_status as view;
use crate::mobile_account_status::localized;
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
            return Err(invalid_request(self.saved_language().text(
                "A turn is running. Open the Status panel or wait for it to finish.",
                "当前有任务正在运行。请打开 Status 面板，或等当前任务结束后再试。",
            )));
        }
        if command == MobileSlashCommand::Account
            && let Some(V2UserInput::Text { text, .. }) = params.input.first()
            && let Some(reply) = match self.try_mobile_capabilities_reply(&request_id, text) {
                Ok(reply) => reply,
                Err(error) => Some(error.message),
            }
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
        let language = match words.next() {
            None => self.saved_language(),
            Some(arg) => NativeAccountLanguage::parse(arg)
                .filter(|_| words.next().is_none())
                .ok_or_else(|| {
                    invalid_request(localized!(
                        self.saved_language(),
                        "Usage: /account {verb} [en|zh-CN]",
                        "用法：/account {verb} [en|zh-CN]"
                    ))
                })?,
        };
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
            NativeMenuCommand::Invalid => Err(invalid_request(self.saved_language().text(
                "Usage: /account [manage] [en|zh-CN]",
                "用法：/account [manage] [en|zh-CN]",
            ))),
            NativeMenuCommand::Language { entry, language } => {
                Ok(Some(NativeMenuOptions { entry, language }))
            }
            NativeMenuCommand::SavedLanguage(entry) => Ok(Some(NativeMenuOptions {
                entry,
                language: self.saved_language(),
            })),
        }
    }

    fn saved_language(&self) -> NativeAccountLanguage {
        match self.native_account_inventory.preferences().language {
            crate::account_management::ManagerLanguage::English => NativeAccountLanguage::English,
            crate::account_management::ManagerLanguage::SimplifiedChinese => {
                NativeAccountLanguage::Chinese
            }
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
            return Err(invalid_request(self.saved_language().text(
                "The requested turn is no longer running.",
                "该任务已结束。",
            )));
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
        let language = self.saved_language();
        let text = raw_text.trim().trim_start_matches('/').trim_start();
        let args = text
            .split_once(char::is_whitespace)
            .map_or("", |(_, rest)| rest.trim());
        let mut pool = self.get_account_pool_response().await?;
        if !pool.enabled {
            return Ok(language.text("Account pool is not configured. Add accounts on the host with `codex account add`.", "尚未配置账号池。请在主机上用 `codex account add` 添加账号。").into());
        }
        let (verb, value) = args
            .split_once(char::is_whitespace)
            .map_or((args, ""), |(verb, value)| (verb, value.trim()));
        let verb = verb.to_ascii_lowercase();
        if command == MobileSlashCommand::Status && !args.is_empty() && verb != "pool" {
            return Err(invalid_request(language.text(
                "Usage: /status pool [page]. You can also use /account list [page].",
                "用法：/status pool [页码]。也可用 /account list [页码]。",
            )));
        }
        match (command, verb.as_str()) {
            (MobileSlashCommand::Status, _) | (MobileSlashCommand::Account, "" | "list" | "show") => {
                let page = if matches!(verb.as_str(), "list" | "pool") && !value.is_empty() {
                    value.parse::<usize>().ok().filter(|page| *page > 0)
                        .ok_or_else(|| invalid_request(match command {
                            MobileSlashCommand::Account => language.text("Usage: /account list <page> (page starts at 1).", "用法：/account list <页码>（从 1 开始）。"),
                            MobileSlashCommand::Status => language.text("Usage: /status pool <page> (page starts at 1).", "用法：/status pool <页码>（从 1 开始）。"),
                        }))?
                } else { 1 };
                let profile_ids = if verb == "show" {
                    let profile_id = view::resolve(&pool, value, language).map_err(invalid_request)?.profile_id.clone();
                    vec![profile_id]
                } else {
                    view::page_accounts(&pool, page, language).map_err(invalid_request)?
                        .into_iter().map(|account| account.profile_id.clone()).collect()
                };
                // Reject invalid page numbers before performing any network probes.
                pool_quota::refresh(&self.load_latest_config().await, &mut pool, pool_quota::RefreshScope::Profiles(profile_ids), &self.execution_account_pool).await;
                if verb == "show" {
                    view::detail(&pool, value, language).map_err(invalid_request)
                } else {
                    view::list(&pool, page, language).map_err(invalid_request)
                }
            }
            (_, "overview" | "summary") => {
                if !value.is_empty() {
                    return Err(invalid_request(language.text("Usage: /account overview", "用法：/account overview")));
                }
                let strategy = self
                    .load_latest_config()
                    .await
                    .account_pool
                    .effective_rotation_strategy();
                Ok(view::overview(&pool, strategy, language))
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
                    Ok(localized!(language, "Refreshed eligible accounts.\n\n{}", "已刷新可用账号。\n\n{}",
                        view::overview(&pool, strategy, language)
                    ))
                } else {
                    let profile_id = view::resolve(&pool, value, language)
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
                    view::detail(&pool, value, language).map_err(invalid_request)
                }
            }
            (_, "enable" | "disable") => {
                if value.is_empty() {
                    return Err(invalid_request(localized!(language, "Usage: /account {verb} <label|@selector>", "用法：/account {verb} <名称|@选择符>"
                    )));
                }
                let target = view::resolve(&pool, value, language).map_err(invalid_request)?;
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
                self.sync_live_account_pool().await;
                pool = self.get_account_pool_response().await?;
                let strategy = self
                    .load_latest_config()
                    .await
                    .account_pool
                    .effective_rotation_strategy();
                let action = if disabled {
                    language.text("Disabled", "已停用")
                } else {
                    language.text("Enabled", "已启用")
                };
                Ok(localized!(
                    language,
                    "{action}: {display_name}\n\n{}",
                    "{action}：{display_name}\n\n{}",
                    view::overview(&pool, strategy, language)
                ))
            }
            (_, "priority") => {
                let Some((selector, raw_priority)) = value.rsplit_once(char::is_whitespace) else {
                    return Err(invalid_request(language.text(
                        "Usage: /account priority <label|@selector> <number>",
                        "用法：/account priority <名称|@选择符> <优先级数字>",
                    )));
                };
                let priority = raw_priority.trim().parse::<u32>().map_err(|_| {
                    invalid_request(language.text(
                        "Priority must be a non-negative integer (lower number = higher priority).",
                        "优先级必须是非负整数（数字越小优先级越高）。",
                    ))
                })?;
                let target = view::resolve(&pool, selector.trim(), language).map_err(invalid_request)?;
                let target_id = target.profile_id.clone();
                let display_name = view::label(target);
                self.native_account_inventory
                    .execute_with_context(
                        crate::account_management::AccountManagerOperation::Update {
                            profile_id: target_id,
                            label: None,
                            priority: Some(priority),
                            disabled: None,
                        },
                        &crate::account_management::AccountOperationContext::Independent,
                    )
                    .await
                    .map_err(|err| invalid_request(err.to_string()))?;
                self.sync_live_account_pool().await;
                pool = self.get_account_pool_response().await?;
                let strategy = self
                    .load_latest_config()
                    .await
                    .account_pool
                    .effective_rotation_strategy();
                Ok(localized!(
                    language,
                    "Updated priority for {display_name} to {priority} (lower = preferred).\n\n{}",
                    "已将 {display_name} 的优先级更新为 {priority}（数字越小越优先）。\n\n{}",
                    view::overview(&pool, strategy, language)
                ))
            }
            (_, "use" | "auto" | "retry") => {
                let profile_id = if verb == "auto" {
                    if !value.is_empty() { return Err(invalid_request(language.text("Usage: /account auto", "用法：/account auto"))); }
                    None
                } else {
                    let account = view::resolve(&pool, value, language).map_err(invalid_request)?;
                    if verb == "use" && matches!(account.availability, codex_app_server_protocol::AccountPoolAvailability::Exhausted { .. }) {
                        return Err(invalid_request(language.text("This account is cooling down. Choose another account or wait for reset. If quota was reset externally, use /account retry <label|@selector> to probe again.", "此账号正在冷却。请选其他账号或等待重置。如果额度已在外部重置，可用 /account retry <名称|@选择符> 重新探测。")));
                    }
                    Some(account.profile_id.clone())
                };
                self.use_account_pool_response(codex_app_server_protocol::AccountPoolUseParams { profile_id, force: verb == "retry" }).await?;
                pool = self.get_account_pool_response().await?;
                let label = pool.accounts.iter().find(|account| account.is_active)
                    .map(view::label).unwrap_or_else(|| language.text("Account", "账号").into());
                Ok(localized!(language, "Selected: {label}\nApplies to subsequent requests; automatic failover remains enabled.", "已选用：{label}\n对后续请求生效；额度用完时仍会自动切换。"))
            }
            (_, "settings") if value.is_empty() => {
                Ok(view::settings(&self.load_latest_config().await.account_pool, language))
            }
            (_, "warmup") if value.is_empty() || value == "now" || value.parse::<usize>().is_ok() => {
                let page = if value.is_empty() || value == "now" { 1 } else {
                    value.parse::<usize>().map_err(|_| invalid_request(language.text("Usage: /account warmup [page|now|on|off]", "用法：/account warmup [页码|now|on|off]")))?
                };
                view::page_accounts(&pool, page, language).map_err(invalid_request)?;
                let debug = self.account_pool_warmup_debug_response(
                    codex_app_server_protocol::AccountPoolWarmupDebugParams { run_now: value == "now" },
                ).await?;
                pool = self.get_account_pool_response().await?;
                let text = view::warmup_status(&pool, &debug, page, language).map_err(invalid_request)?;
                if value == "now" && !debug.pass_requested {
                    Ok(localized!(language, "No pass requested. Enable warmup with /account warmup on first.\n\n{text}", "未请求检查。请先用 /account warmup on 开启预热。\n\n{text}"))
                } else { Ok(text) }
            }
            (_, "warmup" | "resume" | "wait" | "reset-credits" | "overage-credits") => {
                let (key, setting) = match verb.as_str() {
                    "warmup" | "resume" | "overage-credits" => {
                        let enabled = match value {
                            "on" => true,
                            "off" => false,
                            _ => return Err(invalid_request(localized!(language, "Usage: /account {verb} <on|off>", "用法：/account {verb} <on|off>"))),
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
                            .ok_or_else(|| invalid_request(language.text("Usage: /account wait <minutes: 0..1440>", "用法：/account wait <分钟：0..1440>")))?;
                        ("max_reset_wait_minutes", serde_json::json!(minutes))
                    }
                    "reset-credits" => {
                        let mode = match value {
                            "never" => "never",
                            "when-pool-exhausted" | "when_pool_exhausted" => "when_pool_exhausted",
                            _ => return Err(invalid_request(language.text("Usage: /account reset-credits <never|when-pool-exhausted>", "用法：/account reset-credits <never|when-pool-exhausted>"))),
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
                    language.text("Saved. Applies after configuration refresh.", "已保存，配置刷新后生效。")
                } else {
                    language.text("Saved, but overridden by higher-priority configuration.", "已保存，但被更高优先级的配置覆盖。")
                };
                Ok(format!("{notice}\n\n{}", view::settings(&config.account_pool, language)))
            }
            (_, "strategy") => {
                let strategy = match value {
                    "" => self.load_latest_config().await.account_pool.effective_rotation_strategy(),
                    "smart" => codex_config::AccountPoolRotationStrategy::Smart,
                    "fill-first" | "fill_first" => codex_config::AccountPoolRotationStrategy::FillFirst,
                    "earliest-reset" | "earliest_reset" => codex_config::AccountPoolRotationStrategy::EarliestReset,
                    "least-used" | "least_used" => codex_config::AccountPoolRotationStrategy::LeastUsed,
                    _ => return Err(invalid_request(language.text("Usage: /account strategy [smart|fill-first|earliest-reset|least-used]", "用法：/account strategy [smart|fill-first|earliest-reset|least-used]"))),
                };
                if !value.is_empty() {
                    let value = serde_json::to_value(strategy).map_err(|err| internal_error(err.to_string()))?;
                    self.write_mobile_pool_setting(config_processor, queues, "rotation_strategy", value).await?;
                    self.get_account_pool_response().await?;
                    let effective = self.load_latest_config().await.account_pool.effective_rotation_strategy();
                    if effective != strategy {
                        return Ok(language.text("Saved, but overridden by a higher-priority configuration. Use /account strategy to see the effective strategy.", "已保存，但被更高优先级的配置覆盖。用 /account strategy 查看实际生效的策略。").into());
                    }
                }
                let name = view::strategy_name(strategy);
                Ok(localized!(language, "Strategy: {name}\nUsed at the next automatic selection. Select now: /account auto", "策略：{name}\n下次自动选择时使用。立即选择：/account auto"))
            }
            (_, "help") if value.is_empty() => Ok(language.text("/account [en|zh] — interactive quick menu\n/account manage [en|zh-CN] — full native account manager\n/account overview — compact pool summary with quota bars\n/account refresh [all|<label|@selector>] — refresh backend quota\n/account list [page] — accounts and quota\n/account show <label|@selector> — details\n/account use <label|@selector> — select an available account\n/account retry <label|@selector> — clear local cooldown and probe again\n/account enable|disable <label|@selector> — toggle scheduling\n/account priority <label|@selector> <number> — set priority (lower = preferred)\n/account auto — let the strategy select now\n/account strategy [smart|fill-first|earliest-reset|least-used]\n/account settings — effective settings and controls\n/account warmup [page|now|on|off] — status or request one pass\nQuote names containing spaces. Use @selectors for duplicate names. Selection does not permanently pin an account.", "/account [en|zh] — 快捷菜单\n/account manage [en|zh-CN] — 完整账号管理\n/account overview — 账号池概览与额度条\n/account refresh [all|<名称|@选择符>] — 刷新额度\n/account list [页码] — 账号与额度\n/account show <名称|@选择符> — 账号详情\n/account use <名称|@选择符> — 选用可用账号\n/account retry <名称|@选择符> — 清除本地冷却并重新探测\n/account enable|disable <名称|@选择符> — 启用或停用账号\n/account priority <名称|@选择符> <数字> — 设置优先级（数字越小越优先）\n/account auto — 立即按策略选择\n/account strategy [smart|fill-first|earliest-reset|least-used] — 轮换策略\n/account settings — 当前设置与命令\n/account warmup [页码|now|on|off] — 预热状态或请求检查一次\n名称含空格时加引号；重名时用 @选择符。选用账号不会永久锁定。").into()),
            _ => Err(invalid_request(language.text("Unknown /account command. Use /account help.", "未知的 /account 命令。请用 /account help 查看。"))),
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

    async fn sync_live_account_pool(&self) {
        let Some(pool) = self.execution_account_pool.account_pool() else {
            return;
        };
        let codex_home = self.load_latest_config().await.codex_home.to_path_buf();
        let _ = tokio::task::spawn_blocking(move || {
            codex_login::AccountRuntimeStateStore::new(codex_home).synchronize(&pool)
        })
        .await;
    }
}
