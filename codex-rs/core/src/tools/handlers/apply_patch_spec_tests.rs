use super::*;
use codex_tools::JsonSchema;
use pretty_assertions::assert_eq;
use std::collections::BTreeMap;

#[test]
fn create_apply_patch_freeform_tool_matches_expected_spec() {
    assert_eq!(
        create_apply_patch_freeform_tool(/*multi_environment*/ true),
        ToolSpec::Freeform(FreeformTool {
            name: "apply_patch".to_string(),
            description:
                "Use the `apply_patch` tool to edit files. This is a FREEFORM tool, so do not wrap the patch in JSON."
                    .to_string(),
            format: FreeformToolFormat {
                r#type: "grammar".to_string(),
                syntax: "lark".to_string(),
                definition: APPLY_PATCH_LARK_GRAMMAR.to_string(),
            },
        })
    );
}

#[test]
fn create_apply_patch_json_tool_matches_expected_spec() {
    assert_eq!(
        create_apply_patch_json_tool(/*multi_environment*/ true),
        ToolSpec::Function(ResponsesApiTool {
            name: "apply_patch".to_string(),
            description: format!(
                "{APPLY_PATCH_JSON_TOOL_DESCRIPTION}{APPLY_PATCH_JSON_TOOL_MULTI_ENVIRONMENT_SUFFIX}"
            ),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(
                BTreeMap::from([
                    (
                        "input".to_string(),
                        JsonSchema::string(Some(
                            "The entire contents of the apply_patch command".to_string(),
                        ),),
                    ),
                    (
                        "environment_id".to_string(),
                        JsonSchema::string(Some(
                            "Optional environment id to target for this patch".to_string(),
                        ),),
                    )
                ]),
                Some(vec!["input".to_string()]),
                Some(false.into())
            ),
            output_schema: None,
        })
    );
}

#[test]
fn strict_apply_patch_tools_do_not_advertise_multi_environment() {
    let freeform = create_apply_patch_freeform_tool(/*multi_environment*/ false);
    let ToolSpec::Freeform(freeform) = freeform else {
        panic!("expected freeform tool");
    };
    let expected_strict = APPLY_PATCH_LARK_GRAMMAR
        .replace(APPLY_PATCH_WITH_ENV_START, APPLY_PATCH_STRICT_START)
        .replace(APPLY_PATCH_ENVIRONMENT_RULE, "");
    assert_eq!(freeform.format.definition, expected_strict);

    let json_tool = create_apply_patch_json_tool(/*multi_environment*/ false);
    let ToolSpec::Function(json_tool) = json_tool else {
        panic!("expected function tool");
    };
    assert_eq!(json_tool.description, APPLY_PATCH_JSON_TOOL_DESCRIPTION);
    let properties = json_tool
        .parameters
        .properties
        .expect("object properties should exist");
    assert!(!properties.contains_key("environment_id"));
}
