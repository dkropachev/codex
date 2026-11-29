use super::*;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn reconnect_holds_mode_submission_until_stream_returns() {
    let (mut chat, mut events, _operations) = make_chatwidget_manual(Some("gpt-5")).await;
    chat.thread_id = Some(ThreadId::new());
    chat.codex_op_target = CodexOpTarget::AppEvent;
    chat.set_feature_enabled(Feature::CollaborationModes, /*enabled*/ true);
    chat.thread_stream_disconnected = true;
    let mode = collaboration_modes::default_mode_mask(chat.model_catalog.as_ref())
        .expect("default collaboration mode");

    chat.submit_user_message_with_mode("Implement the plan.".into(), mode);

    assert_eq!(chat.queued_user_message_texts(), ["Implement the plan."]);
    assert!(
        !std::iter::from_fn(|| events.try_recv().ok())
            .any(|event| matches!(event, AppEvent::CodexOp(AppCommand::UserTurn { .. })))
    );
    let frame = render_bottom_popup(&chat, /*width*/ 80);
    let visible: Vec<_> = frame
        .lines()
        .map(str::trim)
        .filter(|line| line.contains("Implement the plan."))
        .collect();
    insta::assert_snapshot!(visible.join("\n"), @"↳ Implement the plan.");

    chat.thread_stream_disconnected = false;
    assert!(chat.maybe_send_next_queued_input());
    let command = std::iter::from_fn(|| events.try_recv().ok())
        .find_map(|event| match event {
            AppEvent::CodexOp(command @ AppCommand::UserTurn { .. }) => Some(command),
            _ => None,
        })
        .expect("queued mode submission");
    let AppCommand::UserTurn {
        items,
        collaboration_mode,
        ..
    } = command
    else {
        unreachable!("selected a user turn");
    };
    assert_eq!(
        (items, collaboration_mode.map(|mode| mode.mode)),
        (
            vec![UserInput::Text {
                text: "Implement the plan.".into(),
                text_elements: Vec::new(),
            }],
            Some(ModeKind::Default),
        )
    );
}

#[tokio::test]
async fn reconnect_holds_completed_images_ahead_of_later_input() {
    let (mut chat, mut events, _operations) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    chat.codex_op_target = CodexOpTarget::AppEvent;
    chat.snapshot_local_images = true;
    let temp = tempfile::tempdir().expect("image directory");
    let path = temp.path().join("image.png");
    image::RgbImage::new(/*width*/ 1, /*height*/ 1)
        .save(&path)
        .expect("test image");
    let message = UserMessage {
        text: "inspect image".into(),
        local_images: vec![LocalImageAttachment {
            placeholder: "[Image #1]".into(),
            path,
        }],
        ..UserMessage::from(String::new())
    };
    assert!(
        chat.submit_user_message_with_history_and_shell_escape_policy(
            message,
            UserMessageHistoryRecord::UserMessageText,
            ShellEscapePolicy::Disallow,
            UserMessageSource::Prompt,
        )
        .0
    );
    assert!(chat.pending_image_submission.is_some());
    chat.thread_stream_disconnected = true;
    chat.apply_external_edit("later prompt".into());
    chat.handle_key_event(KeyCode::Enter.into());
    let id = tokio::time::timeout(Duration::from_secs(/*secs*/ 10), async {
        loop {
            if let AppEvent::ImagesPrepared(id) = events.recv().await.expect("image event") {
                break id;
            }
        }
    })
    .await
    .expect("image preparation");

    chat.on_images_prepared(id);

    assert!(chat.pending_image_submission.is_none());
    assert_eq!(
        chat.queued_user_message_texts(),
        ["inspect image", "later prompt"]
    );
    assert!(
        !std::iter::from_fn(|| events.try_recv().ok())
            .any(|event| matches!(event, AppEvent::CodexOp(AppCommand::UserTurn { .. })))
    );
    let frame = render_bottom_popup(&chat, /*width*/ 80);
    let visible: Vec<_> = frame
        .lines()
        .map(str::trim)
        .filter(|line| line.contains("inspect image") || line.contains("later prompt"))
        .collect();
    insta::assert_snapshot!(visible.join("\n"), @r"
    ↳ inspect image
    ↳ later prompt
    ");

    chat.thread_stream_disconnected = false;
    assert!(chat.maybe_send_next_queued_input());
    assert_eq!(chat.queued_user_message_texts(), ["later prompt"]);
    let items = std::iter::from_fn(|| events.try_recv().ok())
        .find_map(|event| match event {
            AppEvent::CodexOp(AppCommand::UserTurn { items, .. }) => Some(items),
            _ => None,
        })
        .expect("queued image submission");
    assert_matches!(items.as_slice(), [UserInput::Image { .. }, UserInput::Text { text, .. }]
        if text == "inspect image");
}
