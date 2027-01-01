use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub(crate) const PROTOCOL_VERSION: &str = "2025-06-18";
pub(crate) const SERVER_NAME: &str = "strikebrain-viewer";

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct JsonRpcRequest {
    pub(crate) jsonrpc: String,
    #[serde(default)]
    pub(crate) id: Option<Value>,
    pub(crate) method: String,
    #[serde(default)]
    pub(crate) params: Value,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct JsonRpcResponse {
    pub(crate) jsonrpc: &'static str,
    pub(crate) id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) error: Option<JsonRpcError>,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct JsonRpcError {
    pub(crate) code: i32,
    pub(crate) message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) data: Option<Value>,
}

impl JsonRpcResponse {
    #[must_use]
    pub(crate) fn ok(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: Some(result),
            error: None,
        }
    }

    #[must_use]
    pub(crate) fn err(
        id: Value,
        code: i32,
        message: impl Into<String>,
        data: Option<Value>,
    ) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.into(),
                data,
            }),
        }
    }
}

#[must_use]
pub(crate) fn tool_success(structured: &Value) -> Value {
    let text = serde_json::to_string(structured).unwrap_or_else(|_| "{}".to_owned());
    json!({
        "content": [{ "type": "text", "text": text }],
        "structuredContent": structured,
        "isError": false,
    })
}

#[must_use]
pub(crate) fn tool_error(code: &str, message: impl Into<String>) -> Value {
    let msg = message.into();
    let structured = json!({
        "ok": false,
        "error": {
            "code": code,
            "message": msg,
        }
    });
    let text = serde_json::to_string(&structured).unwrap_or_else(|_| msg.clone());
    json!({
        "content": [{ "type": "text", "text": text }],
        "structuredContent": structured,
        "isError": true,
    })
}

#[must_use]
pub(crate) fn initialize_result(requested_version: Option<&str>, mode: &str) -> Value {
    let version = match requested_version {
        Some("2025-03-26") => "2025-03-26",
        Some("2024-11-05") => "2024-11-05",
        _ => PROTOCOL_VERSION,
    };
    json!({
        "protocolVersion": version,
        "capabilities": {
            "tools": { "listChanged": false },
            "resources": { "subscribe": false, "listChanged": false },
        },
        "serverInfo": {
            "name": SERVER_NAME,
            "version": env!("CARGO_PKG_VERSION"),
        },
        "instructions": format!(
            "Strikebrain Viewer Control Center ({mode}). Use `query_library` for hybrid/semantic/FTS5 search over indexed folders, `get_app_state` to inspect live workspace state, and `search_commands` -> `describe_command` -> `execute_command` / `batch_commands` to discover and run any of the 140+ integrated viewer controls."
        ),
    })
}

#[must_use]
#[expect(
    clippy::too_many_lines,
    reason = "declarative JSON Schema manifest for the seven core MCP tools"
)]
pub(crate) fn tools_list_result() -> Value {
    json!({
        "tools": [
            {
                "name": "search_commands",
                "description": "Search Strikebrain Viewer's integrated command directory (140+ controls) by intent, name, category, safety tier, or live availability. Returns compact command summaries without schema bloat.",
                "annotations": {
                    "title": "Search Command Directory",
                    "readOnlyHint": true,
                    "destructiveHint": false,
                    "idempotentHint": true,
                    "openWorldHint": false
                },
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "Keywords, natural intent, or command ID fragment (empty lists top commands + categories)." },
                        "category": { "type": "string", "description": "Optional category filter: workspace, navigation, view, filter_and_sort, selection, organize, search, atlas, storage, media_and_doc, index_and_ai, system." },
                        "max_tier": { "type": "string", "enum": ["read_only", "ui_navigation", "reversible_filesystem"], "description": "Maximum safety tier to include." },
                        "available_only": { "type": "boolean", "default": false, "description": "Only return commands executable in the current mode." },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 50, "default": 15 }
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "describe_command",
                "description": "Fetch full parameter JSON Schema, safety tier, undo/dry-run capability, default keybindings, and availability for 1 to 10 command IDs.",
                "annotations": {
                    "title": "Describe Commands",
                    "readOnlyHint": true,
                    "destructiveHint": false,
                    "idempotentHint": true,
                    "openWorldHint": false
                },
                "inputSchema": {
                    "type": "object",
                    "required": ["ids"],
                    "properties": {
                        "ids": {
                            "type": "array",
                            "items": { "type": "string" },
                            "minItems": 1,
                            "maxItems": 10
                        }
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "execute_command",
                "description": "Validate and execute any registered Strikebrain Viewer command through the unified control center. Enforces active safety tier, workspace path containment, and optional dry_run preview.",
                "annotations": {
                    "title": "Execute Command",
                    "readOnlyHint": false,
                    "destructiveHint": true,
                    "idempotentHint": false,
                    "openWorldHint": false
                },
                "inputSchema": {
                    "type": "object",
                    "required": ["id"],
                    "properties": {
                        "id": { "type": "string", "description": "Stable dot-namespaced command ID (discover via search_commands)." },
                        "params": { "type": "object", "description": "Command parameters matching describe_command's schema." },
                        "dry_run": { "type": "boolean", "default": false, "description": "Validate paths, conflicts, and policy without mutating disk or state." }
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "batch_commands",
                "description": "Execute up to 25 commands sequentially in one round-trip (e.g., switch layout, filter, and configure Atlas Compass).",
                "annotations": {
                    "title": "Batch Execute Commands",
                    "readOnlyHint": false,
                    "destructiveHint": true,
                    "idempotentHint": false,
                    "openWorldHint": false
                },
                "inputSchema": {
                    "type": "object",
                    "required": ["steps"],
                    "properties": {
                        "stop_on_error": { "type": "boolean", "default": true },
                        "dry_run": { "type": "boolean", "default": false },
                        "steps": {
                            "type": "array",
                            "minItems": 1,
                            "maxItems": 25,
                            "items": {
                                "type": "object",
                                "required": ["id"],
                                "properties": {
                                    "id": { "type": "string" },
                                    "params": { "type": "object" }
                                },
                                "additionalProperties": false
                            }
                        }
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "get_app_state",
                "description": "Read a structured snapshot of Strikebrain Viewer's workspace, active file, stage view, filters, selection, indexes, shortcuts, and server mode.",
                "annotations": {
                    "title": "Get Application State",
                    "readOnlyHint": true,
                    "destructiveHint": false,
                    "idempotentHint": true,
                    "openWorldHint": false
                },
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "sections": {
                            "type": "array",
                            "items": {
                                "type": "string",
                                "enum": ["workspace", "stage", "navigation", "filter", "selection", "search", "indexes", "shortcuts", "capabilities"]
                            }
                        }
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "query_library",
                "description": "Direct multimodal query gateway over Strikebrain's local indexes: hybrid/semantic/FTS5 search, Find Similar, Related neighbors, Storage breakdown, Folder semantic diff, Smart Views, Concepts, and Index Issues. Works both with live GUI and in offline read-only mode.",
                "annotations": {
                    "title": "Query Multimodal Library & Indexes",
                    "readOnlyHint": true,
                    "destructiveHint": false,
                    "idempotentHint": true,
                    "openWorldHint": false
                },
                "inputSchema": {
                    "type": "object",
                    "required": ["operation"],
                    "properties": {
                        "operation": {
                            "type": "string",
                            "enum": ["hybrid_search", "find_similar", "related", "storage_summary", "compare_folders", "index_status", "index_issues", "smart_views", "concepts"]
                        },
                        "query": { "type": "string" },
                        "path": { "type": "string" },
                        "folder_a": { "type": "string" },
                        "folder_b": { "type": "string" },
                        "folders": { "type": "array", "items": { "type": "string" } },
                        "kind": { "type": "string", "enum": ["all", "images", "audio", "video", "text"] },
                        "mode": { "type": "string", "enum": ["hybrid", "semantic", "exact"] },
                        "sensitivity": { "type": "string", "enum": ["broad", "balanced", "strict"] },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 200, "default": 20 }
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "read_file_preview",
                "description": "Inspect bounded metadata (EXIF, dimensions, codecs, BPM, AI generation prompts) and optional bounded UTF-8 text excerpt for a regular file inside open or indexed workspace folders.",
                "annotations": {
                    "title": "Read Bounded File Preview & Metadata",
                    "readOnlyHint": true,
                    "destructiveHint": false,
                    "idempotentHint": true,
                    "openWorldHint": false
                },
                "inputSchema": {
                    "type": "object",
                    "required": ["path"],
                    "properties": {
                        "path": { "type": "string" },
                        "include_text": { "type": "boolean", "default": true },
                        "max_bytes": { "type": "integer", "minimum": 256, "maximum": 65536, "default": 16384 },
                        "start_line": { "type": "integer", "minimum": 1, "default": 1 }
                    },
                    "additionalProperties": false
                }
            }
        ]
    })
}

#[must_use]
pub(crate) fn resources_list_result() -> Value {
    json!({
        "resources": [
            {
                "uri": "strikebrain://state",
                "name": "Workspace State",
                "description": "Live or saved workspace folders, active file, stage view, filters, and capabilities.",
                "mimeType": "application/json"
            },
            {
                "uri": "strikebrain://commands/catalog",
                "name": "Command Directory Catalog",
                "description": "Compact index of all MCP-exposed Strikebrain Viewer commands grouped by category.",
                "mimeType": "application/json"
            },
            {
                "uri": "strikebrain://indexes",
                "name": "Index & Model Status",
                "description": "Indexed folders, model profile, compute mode, and folder policies.",
                "mimeType": "application/json"
            },
            {
                "uri": "strikebrain://smart-views",
                "name": "Pinned Smart Views",
                "description": "Saved semantic Smart Views configured in the sidebar.",
                "mimeType": "application/json"
            },
            {
                "uri": "strikebrain://concepts",
                "name": "Personal Concepts",
                "description": "Trained few-shot Personal Concept probes.",
                "mimeType": "application/json"
            },
            {
                "uri": "strikebrain://selection",
                "name": "Checked Selection",
                "description": "Currently checked workspace file paths.",
                "mimeType": "application/json"
            },
            {
                "uri": "strikebrain://keymap",
                "name": "Effective Keyboard Shortcuts",
                "description": "Active shortcuts, platform defaults, and user overrides.",
                "mimeType": "application/json"
            }
        ]
    })
}

#[must_use]
pub(crate) fn resource_templates_list_result() -> Value {
    json!({
        "resourceTemplates": [
            {
                "uriTemplate": "strikebrain://commands/{id}",
                "name": "Command Specification",
                "description": "Full schema, safety tier, default keybindings, and availability for a single command ID.",
                "mimeType": "application/json"
            }
        ]
    })
}
