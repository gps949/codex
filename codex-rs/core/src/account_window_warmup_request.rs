//! Request shape for standby 5h-window warmup.
//!
//! Interactive ChatGPT turns start the 5h window with the model's real
//! instructions plus the same tool harness the session would advertise for that
//! model. Current ChatGPT slugs are `code_mode_only` and expect `exec`/`wait`,
//! not the classic `exec_command` CLI set. Warmup reuses that payload without
//! creating a Session or calling activate/lease.

use super::account_window_warmup::quota::prefer_rate_limit_snapshot;
use crate::client::ModelClient;
use codex_api::ResponseEvent;
use codex_otel::SessionTelemetry;
use codex_protocol::config_types::ReasoningSummary;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::protocol::RateLimitSnapshot;
use codex_rollout_trace::InferenceTraceContext;
use futures::StreamExt;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use crate::client_common::Prompt;
use crate::responses_metadata::CodexResponsesMetadata;
use crate::responses_metadata::CodexResponsesRequestKind;
use crate::tools::code_mode::execute_spec::create_code_mode_tool;
use crate::tools::code_mode::wait_spec::create_wait_tool;
use crate::tools::handlers::apply_patch_spec::create_apply_patch_freeform_tool;
use crate::tools::handlers::plan_spec::create_update_plan_tool;
use crate::tools::handlers::shell_spec::ShellToolContext;
use crate::tools::handlers::shell_spec::create_exec_command_tool;
use crate::tools::handlers::shell_spec::create_write_stdin_tool;
use crate::tools::handlers::unified_exec::ExecCommandHandlerOptions;
use crate::tools::handlers::view_image_spec::ViewImageToolOptions;
use crate::tools::handlers::view_image_spec::create_view_image_tool;
use codex_code_mode::ImageDetailVisibility;
use codex_prompts::ResolvedModelMessages;
use codex_prompts::render_model_instructions;
use codex_protocol::ThreadId;
use codex_protocol::models::BaseInstructions;
use codex_protocol::models::BaseInstructionsProvenance;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ToolMode;
use codex_protocol::protocol::ThreadSource;
use codex_tools::ToolSpec;

const WARMUP_PROMPT: &str = "What is 1+1? Reply with only the single digit. Do not use tools.";

#[cfg(test)]
#[path = "account_window_warmup_request_tests.rs"]
mod tests;

pub(crate) fn warmup_prompt(model_info: &ModelInfo) -> Prompt {
    Prompt {
        input: vec![ResponseItem::Message {
            id: None,
            role: "user".to_string(),
            content: vec![ContentItem::InputText {
                text: WARMUP_PROMPT.to_string(),
            }],
            phase: None,
            status: None,
            encrypted_content: None,
            internal_chat_message_metadata_passthrough: None,
        }],
        tools: warmup_tool_specs(model_info),
        parallel_tool_calls: true,
        base_instructions: warmup_base_instructions(model_info),
        ..Default::default()
    }
}

pub(crate) fn warmup_responses_metadata(
    installation_id: String,
    thread_id: ThreadId,
) -> CodexResponsesMetadata {
    let turn_id = uuid::Uuid::now_v7().to_string();
    CodexResponsesMetadata {
        request_kind: Some(CodexResponsesRequestKind::Turn),
        turn_id: Some(turn_id.clone()),
        root_turn_id: Some(turn_id),
        thread_source: Some(ThreadSource::User),
        ..CodexResponsesMetadata::new(
            installation_id,
            thread_id.to_string(),
            thread_id.to_string(),
            format!("{thread_id}:warmup"),
        )
    }
}

fn warmup_base_instructions(model_info: &ModelInfo) -> BaseInstructions {
    let text = render_model_instructions(model_info);
    if text.trim().is_empty() {
        return BaseInstructions::default();
    }
    BaseInstructions {
        text,
        provenance: Some(BaseInstructionsProvenance::Model {
            model: model_info.slug.clone(),
        }),
    }
}

fn warmup_tool_specs(model_info: &ModelInfo) -> Arc<[ToolSpec]> {
    let model_messages = ResolvedModelMessages::from_model(model_info);
    match model_info.tool_mode {
        Some(ToolMode::CodeMode | ToolMode::CodeModeOnly) => {
            let catalog_format = if model_info.code_mode_all_tools_schema.unwrap_or(false) {
                codex_code_mode::ToolCatalogFormat::Structured
            } else {
                codex_code_mode::ToolCatalogFormat::Legacy
            };
            Arc::from([
                create_code_mode_tool(
                    codex_code_mode::build_exec_tool_description_and_definitions(
                        &[],
                        &[],
                        &BTreeMap::new(),
                        codex_code_mode::DEFAULT_EXEC_YIELD_TIME_MS,
                        matches!(model_info.tool_mode, Some(ToolMode::CodeModeOnly)),
                        ImageDetailVisibility::Visible,
                        codex_code_mode::DeferredToolDiscovery::Catalog,
                        /*incremental_exec_enabled*/ false,
                        catalog_format,
                        codex_code_mode::SchemaComposition::Legacy,
                        model_messages.code_mode(),
                    )
                    .0,
                ),
                create_wait_tool(
                    model_messages.code_mode_wait_description_override(),
                    model_messages.code_mode_wait_parameters_override(),
                ),
            ])
        }
        Some(ToolMode::Direct) | None => Arc::from([
            create_exec_command_tool(
                ExecCommandHandlerOptions {
                    allow_tty: true,
                    include_windows_shell_guidance: cfg!(windows),
                    ..Default::default()
                },
                ShellToolContext::Direct,
            ),
            create_write_stdin_tool(ShellToolContext::Direct),
            create_apply_patch_freeform_tool(/*include_environment_id*/ false),
            create_update_plan_tool(),
            create_view_image_tool(ViewImageToolOptions {
                can_request_original_image_detail: false,
                unified_image_budget: false,
                environment_id_description: None,
            }),
        ]),
    }
}

/// Quota observations and server acceptance captured from one maintenance stream.
pub(crate) struct WarmupStreamEvidence<'a> {
    pub(crate) observed_limits: &'a Arc<tokio::sync::Mutex<Option<RateLimitSnapshot>>>,
    pub(crate) accepted: &'a AtomicBool,
}

pub(crate) async fn stream_warmup_turn(
    client: &ModelClient,
    prompt: &Prompt,
    model_info: &ModelInfo,
    session_telemetry: &SessionTelemetry,
    effort: Option<ReasoningEffort>,
    responses_metadata: &CodexResponsesMetadata,
    evidence: WarmupStreamEvidence<'_>,
) -> anyhow::Result<Option<RateLimitSnapshot>> {
    let WarmupStreamEvidence {
        observed_limits,
        accepted,
    } = evidence;
    let mut session = client.new_session();
    let mut stream = session
        .stream(
            &Arc::new(prompt.clone()),
            model_info,
            session_telemetry,
            effort,
            ReasoningSummary::None,
            /*service_tier*/ None,
            responses_metadata,
            &InferenceTraceContext::disabled(),
        )
        .await?;
    // Opening a WebSocket stream only schedules the request. Wait for response evidence;
    // handshake metadata and quota snapshots can arrive before an explicit rejection.
    let mut observed = None;
    while let Some(event) = stream.next().await {
        match event? {
            ResponseEvent::RateLimits(snapshot) => {
                if snapshot
                    .limit_id
                    .as_deref()
                    .is_none_or(|limit_id| limit_id == "codex")
                {
                    let preferred = prefer_rate_limit_snapshot(observed.clone(), snapshot);
                    observed = Some(preferred.clone());
                    *observed_limits.lock().await = Some(preferred);
                }
            }
            // Do not abort on the first tool call. Current ChatGPT models are
            // code_mode_only and often emit `exec` immediately; dropping the
            // stream there cancels the in-flight Responses turn before
            // Completed, so the 5h window never starts (ma.7: High sol
            // finished in ~3s with get_primary=0).
            ResponseEvent::Completed { .. } => {
                accepted.store(true, Ordering::Relaxed);
                return Ok(observed);
            }
            ResponseEvent::Created { .. }
            | ResponseEvent::OutputItemDone(_)
            | ResponseEvent::OutputItemAdded(_)
            | ResponseEvent::OutputTextDelta(_)
            | ResponseEvent::ToolCallInputDelta { .. }
            | ResponseEvent::ReasoningSummaryDelta { .. }
            | ResponseEvent::ReasoningSummaryDone { .. }
            | ResponseEvent::ReasoningContentDelta { .. }
            | ResponseEvent::ReasoningSummaryPartAdded { .. } => {
                accepted.store(true, Ordering::Relaxed);
            }
            ResponseEvent::GuardianAssessment(_)
            | ResponseEvent::SafetyBuffering(_)
            | ResponseEvent::ServerModel(_)
            | ResponseEvent::ModelVerifications(_)
            | ResponseEvent::TurnModerationMetadata(_)
            | ResponseEvent::ServerReasoningIncluded(_)
            | ResponseEvent::ModelsEtag(_) => {}
        }
    }
    Err(anyhow::anyhow!(
        "standby window warmup stream ended before completion"
    ))
}
