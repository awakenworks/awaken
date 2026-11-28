// @formal surface requirement=product.admin_tools.private_registry
// @formal reason: Read-only candidate preparation delegates to the Resources ingestion port; compile-time tool visibility stays in the existing reserved catalog.
//! Skill candidates are conversation results, never another Skill draft store.

use super::{DRAFT_SKILL_TOOL, parse_tool_args_or_error_output};
use async_trait::async_trait;
use awaken_resource_contract::{SkillBundleFile, SkillBundlePreparer, skill_bundle_sha256};
use awaken_runtime_contract::resolved::ToolDescriptor;
use awaken_tool_contract::tool::{RawTool, ToolCall, ToolError, ToolOutput};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TextFile {
    path: String,
    content: String,
    #[serde(default)]
    executable: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    files: Vec<TextFile>,
    #[serde(default)]
    display_title: Option<String>,
}

pub(super) fn descriptor() -> ToolDescriptor {
    ToolDescriptor::pinned(
        "admin",
        DRAFT_SKILL_TOOL,
        "Prepare a complete Skill candidate from UTF-8 files. Include SKILL.md and any relative supporting files. Reuses canonical bundle validation; returns normalized files for human review. Does not create, publish, execute or attach a Skill. Ask the operator to review and save the candidate in Skills, then test that exact saved version with an Agent.",
        serde_json::json!({
            "type": "object",
            "properties": {
                "display_title": { "type": "string" },
                "files": {
                    "type": "array",
                    "items": { "type": "object", "properties": {
                        "path": { "type": "string", "description": "Bundle-relative path, including root SKILL.md." },
                        "content": { "type": "string", "description": "Exact UTF-8 text, not base64." },
                        "executable": { "type": "boolean" }
                    }, "required": ["path", "content"] }
                }
            }, "required": ["files"]
        }),
    )
}

pub(super) struct DraftSkill {
    pub(super) preparer: Arc<dyn SkillBundlePreparer>,
}

#[async_trait]
impl RawTool for DraftSkill {
    fn id(&self) -> &str {
        DRAFT_SKILL_TOOL
    }

    async fn invoke(&self, call: ToolCall) -> Result<ToolOutput, ToolError> {
        let args: Arguments =
            match parse_tool_args_or_error_output(&call.call_id, call.arguments.clone()) {
                Ok(args) => args,
                Err(output) => return Ok(output),
            };
        let files = match self.preparer.prepare(
            args.files
                .into_iter()
                .map(|file| SkillBundleFile {
                    path: file.path,
                    content: file.content.into_bytes(),
                    executable: file.executable,
                })
                .collect(),
        ) {
            Ok(files) => files,
            Err(error) => return Ok(ToolOutput::error(call.call_id, error)),
        };
        let hash = skill_bundle_sha256(&files);
        let files = match files
            .into_iter()
            .map(|file| {
                Ok(TextFile {
                    path: file.path,
                    content: String::from_utf8(file.content)
                        .map_err(|_| "Generated Skill files must be UTF-8 text")?,
                    executable: file.executable,
                })
            })
            .collect::<Result<Vec<_>, &str>>()
        {
            Ok(files) => files,
            Err(error) => return Ok(ToolOutput::error(call.call_id, error)),
        };
        let content = serde_json::to_string(&serde_json::json!({
            "kind": "skill_bundle_proposal", "published": false,
            "display_title": args.display_title, "files": files, "bundle_sha256": hash,
            "note": "Review these files in Skills and explicitly save an immutable version. No Skill was published or executed.",
        })).map_err(|error| ToolError::DefinitiveFailure(format!("serialize Skill proposal: {error}")))?;
        Ok(ToolOutput::ok(call.call_id, content))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct Prepared {
        received: Mutex<Vec<Vec<SkillBundleFile>>>,
        reply: Result<Vec<SkillBundleFile>, String>,
    }
    impl SkillBundlePreparer for Prepared {
        fn prepare(&self, files: Vec<SkillBundleFile>) -> Result<Vec<SkillBundleFile>, String> {
            self.received.lock().unwrap().push(files);
            self.reply.clone()
        }
    }
    fn request(arguments: serde_json::Value) -> ToolCall {
        ToolCall {
            call_id: "original-proposal-call".into(),
            tool_id: DRAFT_SKILL_TOOL.into(),
            arguments,
        }
    }
    #[tokio::test]
    async fn proposal_is_the_prepared_complete_bundle_not_a_publication() {
        // DT-PROPOSAL: P1 typed text input + positive Resources preparation ->
        // exact canonical paths/bytes/executable bit and digest, original call
        // identity, published=false and no version/store/effect capability.
        // P2 Resources refusal -> concrete error, no success-shaped proposal.
        let files = vec![SkillBundleFile {
            path: "SKILL.md".into(),
            content: b"Useful instructions".to_vec(),
            executable: false,
        }];
        let preparer = Arc::new(Prepared {
            received: Mutex::new(vec![]),
            reply: Ok(files.clone()),
        });
        let tool = DraftSkill {
            preparer: preparer.clone(),
        };
        let output = tool.invoke(request(serde_json::json!({ "files": [{ "path": "bundle/SKILL.md", "content": "Useful instructions" }] }))).await.unwrap();
        assert!(!output.is_error);
        let value: serde_json::Value = serde_json::from_str(&output.text()).unwrap();
        assert_eq!(value["kind"], "skill_bundle_proposal");
        assert_eq!(value["published"], false);
        assert_eq!(value["files"][0]["path"], "SKILL.md");
        assert_eq!(value["files"][0]["content"], "Useful instructions");
        assert_eq!(value["bundle_sha256"], skill_bundle_sha256(&files));
        assert!(value.get("version").is_none());
        assert_eq!(
            preparer.received.lock().unwrap()[0][0].path,
            "bundle/SKILL.md"
        );
        let refused = DraftSkill {
            preparer: Arc::new(Prepared {
                received: Mutex::new(vec![]),
                reply: Err("invalid skill bundle path `../SKILL.md`".into()),
            }),
        };
        let output = refused
            .invoke(request(
                serde_json::json!({ "files": [{ "path": "../SKILL.md", "content": "x" }] }),
            ))
            .await
            .unwrap();
        assert!(output.is_error);
        assert!(output.text().contains("../SKILL.md"));
    }

    #[tokio::test]
    async fn malformed_input_never_reaches_resource_preparation() {
        // P3 missing files, extra mutation/authority fields or an unknown file
        // field -> parse refusal before the port. The descriptor remains Gemini
        // compatible; strict argument decoding is the existing execution gate.
        let preparer = Arc::new(Prepared {
            received: Mutex::new(vec![]),
            reply: Ok(vec![]),
        });
        let tool = DraftSkill {
            preparer: preparer.clone(),
        };
        for input in [
            serde_json::json!({}),
            serde_json::json!({ "files": [], "publish": true }),
            serde_json::json!({ "files": [{ "path": "SKILL.md", "content": "x", "workspace_id": "foreign" }] }),
        ] {
            assert!(tool.invoke(request(input)).await.unwrap().is_error);
        }
        assert!(preparer.received.lock().unwrap().is_empty());
    }
}
