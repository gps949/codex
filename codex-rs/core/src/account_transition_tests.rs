use super::*;
use crate::context::AccountTransitionToolOutputNotice;
use crate::context::ContextualUserFragment;
use codex_login::AccountProfileId;
use codex_protocol::ResponseItemId;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::InternalChatMessageMetadataPassthrough;
use codex_protocol::models::ReasoningItemReasoningSummary;
use pretty_assertions::assert_eq;

fn envelope(
    item: ResponseItem,
    profile: Option<&str>,
    generation: Option<u64>,
) -> ResponseItemEnvelope {
    ResponseItemEnvelope {
        item,
        metadata: Some(CodexHarnessMetadata {
            execution_profile_id: profile.map(str::to_string),
            execution_generation: generation,
            ..CodexHarnessMetadata::default()
        }),
    }
}

fn unattributed_message(role: &str, suffix: &str, content_kind: &str) -> ResponseItem {
    ResponseItem::Message {
        encrypted_content: None,
        status: None,
        id: Some(ResponseItemId::with_suffix("msg", suffix)),
        role: role.to_string(),
        content: vec![ContentItem::InputText {
            text: suffix.to_string(),
        }],
        phase: None,
        internal_chat_message_metadata_passthrough: Some(InternalChatMessageMetadataPassthrough {
            turn_id: Some(format!("turn-{suffix}")),
            content_item_kinds: Some(vec![ContentItemKind(content_kind.to_string())]),
            ..Default::default()
        }),
    }
}

impl AccountHistoryTransition {
    pub(crate) fn prepare_for_request(
        &self,
        history: Vec<ResponseItemEnvelope>,
    ) -> Result<(Vec<ResponseItem>, AccountHistoryTransitionStats), AccountHistoryTransitionError>
    {
        let (history, stats) = self.prepare_annotated(history)?;
        let items = history
            .into_iter()
            .map(ResponseItemEnvelope::into_item)
            .collect();
        Ok((items, stats))
    }
}

fn reasoning_commentary(text: &str) -> ResponseItem {
    ResponseItem::Message {
        encrypted_content: None,
        status: None,
        id: None,
        role: "assistant".to_string(),
        content: vec![ContentItem::OutputText {
            text: text.to_string(),
            annotations: None,
            logprobs: None,
        }],
        phase: Some(MessagePhase::Commentary),
        internal_chat_message_metadata_passthrough: None,
    }
}

#[test]
fn portable_unattributed_history_retains_ids_and_content_annotations() {
    let portable = vec![
        unattributed_message("user", "user", "user.text"),
        unattributed_message(
            "developer",
            "developer-context",
            "generic.developer_instructions",
        ),
        unattributed_message(
            "developer",
            "world-state",
            "environment_context.instructions",
        ),
    ];
    let model_or_server = [
        ResponseItem::Message {
            encrypted_content: None,
            status: None,
            id: Some(ResponseItemId::with_suffix("msg", "assistant")),
            role: "assistant".to_string(),
            content: vec![ContentItem::OutputText {
                annotations: None,
                logprobs: None,
                text: "model output".to_string(),
            }],
            phase: None,
            internal_chat_message_metadata_passthrough: Some(
                InternalChatMessageMetadataPassthrough {
                    turn_id: Some("turn-assistant".to_string()),
                    ..Default::default()
                },
            ),
        },
        ResponseItem::Reasoning {
            id: Some(ResponseItemId::with_suffix("rs", "reasoning")),
            summary: vec![ReasoningItemReasoningSummary::SummaryText {
                text: "readable summary".to_string(),
            }],
            content: None,
            encrypted_content: Some("opaque-reasoning".to_string()),
            internal_chat_message_metadata_passthrough: None,
        },
        ResponseItem::FunctionCall {
            encrypted_content: None,
            status: None,
            id: Some(ResponseItemId::with_suffix("fc", "tool-call")),
            name: "example".to_string(),
            namespace: None,
            arguments: "{}".to_string(),
            encrypted_function_args: Some(vec!["opaque-arguments".to_string()]),
            call_id: "call-1".to_string(),
            internal_chat_message_metadata_passthrough: None,
        },
        ResponseItem::FunctionCallOutput {
            id: Some(ResponseItemId::with_suffix("fco", "tool-output")),
            call_id: Some("call-1".to_string()),
            name: None,
            namespace: None,
            output: codex_protocol::models::FunctionCallOutputPayload::from_content_items(vec![
                FunctionCallOutputContentItem::InputText {
                    text: "portable tool text".to_string(),
                },
                FunctionCallOutputContentItem::EncryptedContent {
                    encrypted_content: "opaque-tool-output".to_string(),
                },
            ]),
            internal_chat_message_metadata_passthrough: None,
        },
        ResponseItem::Compaction {
            id: Some(ResponseItemId::with_suffix("cmp", "empty")),
            encrypted_content: String::new(),
            internal_chat_message_metadata_passthrough: None,
        },
    ];
    let history = portable
        .iter()
        .chain(model_or_server.iter())
        .cloned()
        .map(ResponseItemEnvelope::new)
        .collect();
    let transition = AccountHistoryTransition {
        target_profile_id: Some("managed-target".to_string()),
        target_generation: 9,
        legacy_unattributed_profile_id: Some("legacy-root".to_string()),
    };

    let (projected, _) = transition
        .prepare_for_request(history)
        .expect("unattributed portable history should be projectable");

    assert_eq!(&projected[..portable.len()], portable.as_slice());
    assert!(
        projected[portable.len()..]
            .iter()
            .all(|item| item.id().is_none())
    );
    assert_eq!(
        projected[portable.len() + 1],
        reasoning_commentary("readable summary")
    );
    let ResponseItem::FunctionCall {
        encrypted_function_args,
        ..
    } = &projected[portable.len() + 2]
    else {
        panic!("expected projected tool call");
    };
    assert_eq!(encrypted_function_args, &None);
    let ResponseItem::FunctionCallOutput { output, .. } = &projected[portable.len() + 3] else {
        panic!("expected projected tool output");
    };
    assert_eq!(
        output.body,
        FunctionCallOutputBody::ContentItems(vec![FunctionCallOutputContentItem::InputText {
            text: "portable tool text".to_string(),
        },])
    );
}

#[test]
fn mixed_agent_message_counts_removed_encrypted_parts() {
    let mut stats = AccountHistoryTransitionStats::default();
    let item = ResponseItem::AgentMessage {
        id: None,
        author: "/root/worker".to_string(),
        recipient: "/root".to_string(),
        content: vec![
            AgentMessageInputContent::InputText {
                text: "portable status".to_string(),
            },
            AgentMessageInputContent::EncryptedContent {
                encrypted_content: "opaque status".to_string(),
            },
        ],
        internal_chat_message_metadata_passthrough: None,
    };

    let projected = sanitize_foreign_item(
        item,
        Some("profile-a"),
        Some("profile-b"),
        /*in_unfinished_turn*/ true,
        &mut stats,
    )
    .expect("mixed agent message should be projectable")
    .expect("plaintext part should keep the agent message");

    assert_eq!(
        projected,
        ResponseItem::AgentMessage {
            id: None,
            author: "/root/worker".to_string(),
            recipient: "/root".to_string(),
            content: vec![AgentMessageInputContent::InputText {
                text: "portable status".to_string(),
            }],
            internal_chat_message_metadata_passthrough: None,
        },
    );
    assert_eq!(stats.stripped_encrypted_agent_message_parts, 1);
}

#[test]
fn single_profile_foreign_history_is_projected() {
    let foreign = ResponseItem::Reasoning {
        id: Some(ResponseItemId::with_suffix("rs", "foreign")),
        summary: vec![ReasoningItemReasoningSummary::SummaryText {
            text: "portable summary".to_string(),
        }],
        content: None,
        encrypted_content: Some("opaque-profile-a-state".to_string()),
        internal_chat_message_metadata_passthrough: Some(InternalChatMessageMetadataPassthrough {
            turn_id: Some("turn-profile-a".to_string()),
            ..Default::default()
        }),
    };
    let history = vec![envelope(foreign, Some("profile-a"), Some(3))];
    let transition = AccountHistoryTransition {
        target_profile_id: Some("profile-b".to_string()),
        target_generation: 1,
        legacy_unattributed_profile_id: None,
    };

    assert!(transition.history_requires_projection(&history));

    let (projected, stats) = transition
        .prepare_for_request(history)
        .expect("foreign history should be projectable with one configured target profile");

    assert_eq!(projected, vec![reasoning_commentary("portable summary")]);
    assert_eq!(
        stats,
        AccountHistoryTransitionStats {
            cleared_response_ids: 1,
            cleared_internal_metadata: 1,
            stripped_reasoning_blobs: 1,
            ..AccountHistoryTransitionStats::default()
        }
    );
}

#[test]
fn foreign_reasoning_becomes_commentary_only_in_the_unfinished_turn() {
    let reasoning = |suffix: &str, summary: &[&str]| ResponseItem::Reasoning {
        id: Some(ResponseItemId::with_suffix("rs", suffix)),
        summary: summary
            .iter()
            .map(|text| ReasoningItemReasoningSummary::SummaryText {
                text: text.to_string(),
            })
            .collect(),
        content: None,
        encrypted_content: Some(format!("opaque-{suffix}")),
        internal_chat_message_metadata_passthrough: None,
    };
    let user =
        |suffix| ResponseItemEnvelope::new(unattributed_message("user", suffix, "user.text"));
    let own = reasoning("own", &["own summary"]);
    let history = vec![
        user("first"),
        envelope(
            reasoning("finished", &["finished"]),
            Some("profile-a"),
            Some(1),
        ),
        user("second"),
        envelope(
            reasoning("current", &["one", " ", "two"]),
            Some("profile-a"),
            Some(1),
        ),
        envelope(reasoning("empty", &[]), Some("profile-a"), Some(1)),
        envelope(own.clone(), Some("profile-b"), Some(2)),
    ];
    let transition = |profile: &str, generation| AccountHistoryTransition {
        target_profile_id: Some(profile.to_string()),
        target_generation: generation,
        legacy_unattributed_profile_id: None,
    };

    let (projected, stats) = transition("profile-b", 2)
        .prepare_for_request(history.clone())
        .expect("foreign reasoning should be projectable");
    assert_eq!(
        projected,
        vec![
            history[0].item.clone(),
            history[2].item.clone(),
            reasoning_commentary("one\n\ntwo"),
            own,
        ]
    );
    assert_eq!(stats.stripped_reasoning_blobs, 3);

    let mut sequenced = history.clone();
    for (sequence, envelope) in (1..).zip(&mut sequenced) {
        envelope
            .metadata
            .get_or_insert_with(CodexHarnessMetadata::default)
            .history_sequence = Some(sequence);
    }
    let (annotated, _) = transition("profile-b", 2)
        .prepare_annotated(sequenced)
        .expect("foreign reasoning should be projectable");
    assert_eq!(
        annotated
            .iter()
            .map(|envelope| envelope.metadata.as_ref()?.history_sequence)
            .collect::<Vec<_>>(),
        vec![Some(1), Some(3), Some(4), Some(6)]
    );

    // Switching back restores the original account's encrypted reasoning.
    let (restored, _) = transition("profile-a", 1)
        .prepare_for_request(history.clone())
        .expect("original account should resume its history");
    assert_eq!(
        restored[..5],
        history[..5]
            .iter()
            .map(|e| e.item.clone())
            .collect::<Vec<_>>()
    );
    assert_eq!(restored[5], reasoning_commentary("own summary"));
}

#[test]
fn foreign_encrypted_only_tool_output_keeps_call_pair_with_placeholder() {
    let mut stats = AccountHistoryTransitionStats::default();
    let item = ResponseItem::FunctionCallOutput {
        id: None,
        call_id: Some("call-1".to_string()),
        name: None,
        namespace: None,
        output: codex_protocol::models::FunctionCallOutputPayload::from_content_items(vec![
            FunctionCallOutputContentItem::EncryptedContent {
                encrypted_content: "opaque-tool-output".to_string(),
            },
        ]),
        internal_chat_message_metadata_passthrough: None,
    };
    let sanitized = sanitize_foreign_item(
        item,
        Some("account-a"),
        Some("account-b"),
        /*in_unfinished_turn*/ true,
        &mut stats,
    )
    .expect("tool output should be sanitizable")
    .expect("tool output must remain paired");
    let ResponseItem::FunctionCallOutput { output, .. } = sanitized else {
        panic!("expected tool output");
    };
    assert_eq!(
        output.body,
        FunctionCallOutputBody::Text(
            AccountTransitionToolOutputNotice
                .render()
                .into_text()
                .unwrap_or_default()
        )
    );
    assert_eq!(stats.stripped_encrypted_tool_outputs, 1);
}

#[test]
fn foreign_opaque_compaction_fails_closed() {
    let mut stats = AccountHistoryTransitionStats::default();
    let error = sanitize_foreign_item(
        ResponseItem::Compaction {
            id: None,
            encrypted_content: "opaque-compaction".to_string(),
            internal_chat_message_metadata_passthrough: None,
        },
        Some("account-a"),
        Some("account-b"),
        /*in_unfinished_turn*/ true,
        &mut stats,
    )
    .expect_err("opaque compaction must not be silently discarded");
    assert!(matches!(
        error,
        AccountHistoryTransitionError::OpaqueCompaction { .. }
    ));
}

#[test]
fn metadata_fixture_documents_history_wire_extension() {
    let profile = AccountProfileId::new("account-a").expect("valid id");
    let envelope = envelope(
        ResponseItem::Message {
            encrypted_content: None,
            status: None,
            id: None,
            role: "assistant".to_string(),
            content: Vec::new(),
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        },
        Some(profile.as_str()),
        Some(7),
    );
    assert_eq!(
        envelope
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.execution_profile_id.as_deref()),
        Some("account-a")
    );
}

#[test]
fn foreign_non_reasoning_items_strip_top_level_encrypted_content() {
    let history = vec![
        envelope(
            ResponseItem::Message {
                encrypted_content: Some("enc-message".to_string()),
                status: None,
                id: Some(ResponseItemId::with_suffix("msg", "1")),
                role: "assistant".to_string(),
                content: vec![ContentItem::OutputText {
                    text: "hello".to_string(),
                    annotations: None,
                    logprobs: None,
                }],
                phase: None,
                internal_chat_message_metadata_passthrough: None,
            },
            Some("account-a"),
            Some(1),
        ),
        envelope(
            ResponseItem::FunctionCall {
                id: Some(ResponseItemId::with_suffix("fc", "1")),
                status: None,
                name: "shell".to_string(),
                namespace: None,
                arguments: "{}".to_string(),
                call_id: "call-1".to_string(),
                encrypted_function_args: Some(vec!["enc-args".to_string()]),
                encrypted_content: Some("enc-fc".to_string()),
                internal_chat_message_metadata_passthrough: None,
            },
            Some("account-a"),
            Some(1),
        ),
    ];

    let transition = AccountHistoryTransition {
        target_profile_id: Some("account-b".to_string()),
        target_generation: 2,
        legacy_unattributed_profile_id: None,
    };
    let (items, _) = transition
        .prepare_for_request(history)
        .expect("projection succeeds");

    match &items[0] {
        ResponseItem::Message {
            encrypted_content, ..
        } => assert_eq!(encrypted_content.as_deref(), None),
        other => panic!("expected message, got {other:?}"),
    }
    match &items[1] {
        ResponseItem::FunctionCall {
            encrypted_function_args,
            encrypted_content,
            ..
        } => {
            assert_eq!(encrypted_function_args.as_deref(), None);
            assert_eq!(encrypted_content.as_deref(), None);
        }
        other => panic!("expected function call, got {other:?}"),
    }
}
