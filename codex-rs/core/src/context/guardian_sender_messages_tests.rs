use super::*;
use codex_guardian_context::ElasticSectionLimits;

#[test]
fn large_sender_allowance_keeps_recent_evidence_in_a_bounded_fragment() {
    let mut budget = ElasticBudgetConfig::default();
    budget.sections.insert(
        ElasticSection::SenderUserMessages,
        ElasticSectionLimits::new(
            /*min_total_section_tokens*/ 9_000, /*max_section_entry_tokens*/ 9_000,
        )
        .expect("valid section limits"),
    );
    let fragment = GuardianSenderMessages {
        source: None,
        delivery: "Delivery".to_owned(),
        from_storage: false,
        messages: vec![
            GuardianSenderExchange {
                user: Some("Older ".repeat(/*n*/ 1_000)),
                assistant: None,
            },
            GuardianSenderExchange {
                user: Some("Recent ".repeat(/*n*/ 1_000)),
                assistant: None,
            },
        ],
    };
    let rendered = fragment.render_elastic(&budget);

    assert!(rendered.contains(&"Recent ".repeat(/*n*/ 1_000)));
    assert!(!rendered.contains("Older Older"));
    assert!(rendered.contains(OLDER_USER_OMISSION));
    assert!(
        serde_json::to_string(&rendered)
            .expect("serialize fragment")
            .len()
            - 2
            <= MAX_ELASTIC_SENDER_FRAGMENT_BYTES
    );
}
