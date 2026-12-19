use super::*;
use crate::context::ContextualUserFragment;
use crate::context::ImageResizeNotice;
use crate::context::ImageResizeNoticeSource;
use crate::context::ResizedImage;
use codex_protocol::models::AudioReference;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::ImageReference;
use codex_protocol::models::InternalChatMessageMetadataPassthrough;
use codex_protocol::models::image_close_tag_text;
use codex_protocol::models::local_image_open_tag_text_with_path;
use pretty_assertions::assert_eq;

fn message(content: Vec<ContentItem>) -> ResponseItem {
    ResponseItem::Message {
        status: None,
        encrypted_content: None,
        id: None,
        role: "user".to_string(),
        content,
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    }
}

fn unknown_annotated_message(content: Vec<ContentItem>) -> ResponseItem {
    let content_item_kinds = vec![ContentItemKind("unknown".to_string()); content.len()];
    let mut message = message(content);
    let ResponseItem::Message {
        internal_chat_message_metadata_passthrough,
        ..
    } = &mut message
    else {
        unreachable!()
    };
    *internal_chat_message_metadata_passthrough = Some(InternalChatMessageMetadataPassthrough {
        content_item_kinds: Some(content_item_kinds),
        ..Default::default()
    });
    message
}

fn image() -> ContentItem {
    ContentItem::InputImage {
        image: ImageReference::Inline {
            image_url: "data:image/png;base64,abc".to_string(),
        },
        detail: None,
    }
}

fn file_image() -> ContentItem {
    ContentItem::InputImage {
        image: ImageReference::File {
            file_id: "file_123".to_string(),
        },
        detail: Some(codex_protocol::models::ImageDetail::Original),
    }
}

fn text(value: &str) -> ContentItem {
    ContentItem::InputText {
        text: value.to_string(),
    }
}

fn trim(items: Vec<ResponseItem>, max_tokens: usize) -> Vec<ResponseItem> {
    truncate_retained_messages(
        &ActiveInputContext::default(),
        items.into_iter().map(ResponseItemEnvelope::new).collect(),
        max_tokens,
        RetainedImageBudget::Enabled,
        &FileAudioDurations::default(),
    )
    .into_iter()
    .map(ResponseItemEnvelope::into_item)
    .collect()
}

fn resize_notice(image_count: usize) -> ResponseItem {
    ContextualUserFragment::into(ImageResizeNotice::new(
        ImageResizeNoticeSource::UserMessage,
        vec![ResizedImage {
            image_number: 1,
            image_count,
            source_width: 3200,
            source_height: 3200,
            prepared_width: 2048,
            prepared_height: 2048,
        }],
    ))
}

#[test]
fn image_only_boundary_is_atomic_and_does_not_backfill_older_messages() {
    let newest = message(vec![text("new")]);
    for image in [image(), file_image()] {
        let items = vec![
            message(vec![text("old")]),
            message(vec![image.clone()]),
            newest.clone(),
        ];
        let image_tokens = media::content_item_token_count(
            &image,
            RetainedImageBudget::Enabled,
            &FileAudioDurations::default(),
        );
        for (max_tokens, expected) in [
            (
                image_tokens + 1,
                vec![message(vec![image.clone()]), newest.clone()],
            ),
            (image_tokens, vec![newest.clone()]),
            (1, vec![newest.clone()]),
        ] {
            assert_eq!(trim(items.clone(), max_tokens), expected);
        }
    }
}

#[test]
fn later_image_parts_preserve_labels_audio_and_annotations() {
    let parts = vec![
        text("earlier text"),
        text(&local_image_open_tag_text_with_path(
            /*label_number*/ 7,
            std::path::Path::new("image.png"),
        )),
        image(),
        text(&image_close_tag_text()),
        text("keep"),
        ContentItem::InputAudio {
            audio: AudioReference::Inline {
                audio_url: "data:audio/wav;base64,abc".to_string(),
            },
        },
    ];
    let kinds = (0..parts.len())
        .map(|i| ContentItemKind(format!("part.{i}")))
        .collect::<Vec<_>>();
    let mut source = message(parts.clone());
    let ResponseItem::Message {
        internal_chat_message_metadata_passthrough,
        ..
    } = &mut source
    else {
        unreachable!()
    };
    *internal_chat_message_metadata_passthrough = Some(InternalChatMessageMetadataPassthrough {
        turn_id: Some("turn-1".to_string()),
        content_item_kinds: Some(kinds.clone()),
        ..Default::default()
    });
    let image_tokens = parts[1..4]
        .iter()
        .map(|item| {
            media::content_item_token_count(
                item,
                RetainedImageBudget::Enabled,
                &FileAudioDurations::default(),
            )
        })
        .sum::<usize>();
    for (max_tokens, start) in [(image_tokens, 4), (image_tokens + 1, 1)] {
        let mut expected = source.clone();
        let ResponseItem::Message {
            content,
            internal_chat_message_metadata_passthrough,
            ..
        } = &mut expected
        else {
            unreachable!()
        };
        *content = parts[start..].to_vec();
        internal_chat_message_metadata_passthrough
            .as_mut()
            .unwrap()
            .content_item_kinds = Some(kinds[start..].to_vec());
        assert_eq!(trim(vec![source.clone()], max_tokens), vec![expected]);
    }
}

#[test]
fn retained_image_message_respects_context_item_limit() {
    let older = message(vec![text("older")]);
    let source = message(vec![image(); 6]);
    let expected = unknown_annotated_message(vec![image(); 5]);

    let retained = trim(vec![older.clone(), source], RETAINED_MESSAGE_TOKEN_BUDGET);

    assert_eq!(retained, vec![older, expected]);
    assert!(
        estimate_item_token_count(&retained[1])
            <= i64::try_from(MAX_MODEL_CONTEXT_ITEM_TOKENS).unwrap_or(i64::MAX)
    );
}

#[test]
fn image_notice_is_retained_only_when_all_source_images_survive() {
    let source = message(vec![image(), image(), text("keep")]);
    let notice = resize_notice(/*image_count*/ 2);
    let retained_source = unknown_annotated_message(vec![image(), text("keep")]);
    let boundary_budget = retained_message_token_count(
        &ResponseItemEnvelope::new(notice.clone()),
        RetainedImageBudget::Disabled,
        &FileAudioDurations::default(),
    )
    .max(1)
        + media::content_item_token_count(
            &image(),
            RetainedImageBudget::Enabled,
            &FileAudioDurations::default(),
        )
        + media::content_item_token_count(
            &text("keep"),
            RetainedImageBudget::Enabled,
            &FileAudioDurations::default(),
        );

    assert_eq!(
        trim(vec![source.clone(), notice.clone()], boundary_budget),
        vec![retained_source]
    );
    assert_eq!(
        trim(
            vec![source.clone(), notice.clone()],
            RETAINED_MESSAGE_TOKEN_BUDGET
        ),
        vec![source, notice]
    );
}

#[test]
fn image_treatment_preserves_text_only_boundary_behavior() {
    let source = ResponseItemEnvelope::new(message(vec![
        text("earlier text"),
        text(&"middle".repeat(20)),
        text("later text"),
        ContentItem::InputAudio {
            audio: AudioReference::Inline {
                audio_url: "data:audio/wav;base64,abc".to_string(),
            },
        },
    ]));
    for max_tokens in [0, 1, 4, 16, 100] {
        assert_eq!(
            truncate_retained_messages(
                &ActiveInputContext::default(),
                vec![source.clone()],
                max_tokens,
                RetainedImageBudget::Enabled,
                &FileAudioDurations::default(),
            ),
            truncate_retained_messages_for_remote_compaction(
                &ActiveInputContext::default(),
                vec![source.clone()],
                max_tokens,
                &FileAudioDurations::default()
            ),
        );
    }
}

#[test]
fn image_treatment_preserves_client_developer_boundary_behavior() {
    let mut item = message(vec![image(), text(&"a".repeat(1000))]);
    let ResponseItem::Message { role, .. } = &mut item else {
        unreachable!()
    };
    *role = "developer".to_string();
    let source = ResponseItemEnvelope {
        item,
        metadata: Some(CodexHarnessMetadata {
            client_authored: true,
            ..Default::default()
        }),
    };
    for max_tokens in [1871, 1879, 1880, 1950, 2200] {
        assert_eq!(
            truncate_retained_messages(
                &ActiveInputContext::default(),
                vec![source.clone()],
                max_tokens,
                RetainedImageBudget::Enabled,
                &FileAudioDurations::default()
            ),
            truncate_retained_messages_for_remote_compaction(
                &ActiveInputContext::default(),
                vec![source.clone()],
                max_tokens,
                &FileAudioDurations::default()
            ),
        );
    }
}
