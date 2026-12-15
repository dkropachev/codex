use super::*;
use crate::JsonSchema;
use pretty_assertions::assert_eq;
use serde_json::json;

#[test]
fn catalog_overrides_preserve_tool_fields_and_encryption_with_independent_fallbacks() {
    let bundled = ResponsesApiTool {
        name: "example".to_string(),
        description: "Bundled guidance.".to_string(),
        strict: true,
        defer_loading: Some(true),
        parameters: serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "text": {"type": "string", "encrypted": true},
                "title": {"type": "string", "encrypted": true},
                "path": {"type": "string"}
            }
        }))
        .unwrap(),
        output_schema: Some(json!({"type": "string"}).into()),
    };
    assert_eq!(
        with_catalog_tool_message(bundled.clone(), /*messages*/ None),
        bundled,
    );

    let mut catalog = json!({
        "type": "object",
        "properties": {
            "text": {"type": "string", "description": "Catalog guidance.", "encrypted": false},
            "title": {"type": "string"},
            "path": {"type": "string"}
        }
    });
    let parameters = catalog.to_string();
    catalog["properties"]["text"]["encrypted"] = json!(true);
    catalog["properties"]["title"]["encrypted"] = json!(true);
    let expected_parameters: JsonSchema = serde_json::from_value(catalog).unwrap();

    for (description, schema, expected_schema) in [
        (None, None, None),
        (Some(""), None, None),
        (None, Some(parameters.as_str()), Some(&expected_parameters)),
        (
            Some("  Catalog {{literal}} guidance.\n"),
            Some(parameters.as_str()),
            Some(&expected_parameters),
        ),
        (Some("Catalog guidance."), Some("invalid JSON"), None),
        (None, Some(r#"{"type":"string"}"#), None),
        (
            None,
            Some(r#"{"type":"object","properties":{"text":{"type":"unsupported"}}}"#),
            None,
        ),
        (
            Some(""),
            Some(r#"{"type":"object","properties":{"title":{"type":"string"}}}"#),
            None,
        ),
        (
            Some("Catalog guidance."),
            Some(r#"{"type":"object","properties":{"text":{"type":"string"}}}"#),
            None,
        ),
    ] {
        let messages = ToolMessage {
            description: description.map(Into::into),
            parameters: schema.map(Into::into),
        };
        let mut expected = bundled.clone();
        if let Some(description) = description {
            expected.description = description.to_owned();
        }
        if let Some(parameters) = expected_schema {
            expected.parameters = parameters.clone();
        }
        assert_eq!(
            with_catalog_tool_message(bundled.clone(), Some(&messages)),
            expected,
        );
    }
}

#[test]
fn oversized_catalog_fields_fall_back_independently() {
    let bundled = ResponsesApiTool {
        name: "example".to_string(),
        description: "Bundled guidance.".to_string(),
        strict: false,
        defer_loading: None,
        output_schema: None,
        parameters: serde_json::from_value(json!({"type": "object", "properties": {}})).unwrap(),
    };
    for oversized in ["x".repeat(/*n*/ 100_000), "\0".repeat(/*n*/ 1_000)] {
        let messages = ToolMessage {
            description: Some(oversized.clone().into()),
            parameters: Some(
                json!({"type": "object", "description": oversized})
                    .to_string()
                    .into(),
            ),
        };
        assert_eq!(
            with_catalog_tool_message(bundled.clone(), Some(&messages)),
            bundled
        );
    }
    let messages = ToolMessage {
        description: Some("Catalog guidance.".into()),
        parameters: Some("x".repeat(/*n*/ 100_000).into()),
    };
    let mut expected = bundled.clone();
    expected.description = "Catalog guidance.".to_string();
    assert_eq!(
        with_catalog_tool_message(bundled, Some(&messages)),
        expected
    );
}
