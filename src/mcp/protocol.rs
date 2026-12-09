use crate::cache::WorkspaceCache;
use crate::exec::{run_batch_exec, BatchExecRequest};
use crate::fs::PathFence;
use crate::metrics::{MetricEvent, MetricsLedger};
use crate::output::SpillConfig;
use crate::read::{run_outline, run_read_slices, OutlineRequest, ReadSlicesRequest};
use crate::search::{run_batch_search, SearchRequest};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::{self, BufRead, Write};
use std::sync::Arc;
use std::time::Instant;

pub const PROTOCOL_VERSION: &str = "2024-11-05";
pub const SERVER_NAME: &str = "antigravity-core";
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Fixed deterministic tool order for KV prompt-cache prefix stability.
pub const ALL_TOOL_NAMES: &[&str] = &[
    "core_batch_exec",
    "core_search",
    "core_outline",
    "core_read_slices",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaCompat {
    Standard,
    Minimal,
}

#[derive(Debug, Clone)]
pub struct McpConfig {
    pub fence: PathFence,
    pub cache: Arc<WorkspaceCache>,
    pub spill: SpillConfig,
    pub metrics: MetricsLedger,
    pub enabled_tools: Option<HashSet<String>>,
    pub schema_compat: SchemaCompat,
}

#[derive(Debug, Deserialize)]
struct JsonRpcRequest {
    #[allow(dead_code)]
    jsonrpc: Option<String>,
    #[serde(default)]
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Debug, Serialize)]
struct JsonRpcResponse {
    jsonrpc: &'static str,
    id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<JsonRpcError>,
}

#[derive(Debug, Serialize)]
struct JsonRpcError {
    code: i64,
    message: String,
}

pub struct McpServer {
    cfg: McpConfig,
}

impl McpServer {
    pub fn new(cfg: McpConfig) -> Self {
        Self { cfg }
    }

    /// Return the static, deterministic tool definitions (0 `anyOf`/`oneOf`/`$ref`).
    pub fn tool_definitions(&self) -> Vec<Value> {
        let mut defs = vec![
            tool_core_batch_exec(),
            tool_core_search(),
            tool_core_outline(),
            tool_core_read_slices(),
        ];

        if let Some(ref allow) = self.cfg.enabled_tools {
            defs.retain(|d| {
                d.get("name")
                    .and_then(|v| v.as_str())
                    .map(|n| allow.contains(n))
                    .unwrap_or(false)
            });
        }

        if self.cfg.schema_compat == SchemaCompat::Minimal {
            for d in &mut defs {
                strip_range_keywords(d);
            }
        }

        defs
    }

    /// Run the stdio JSON-RPC 2.0 server loop until EOF.
    pub async fn run_stdio(&self) -> Result<()> {
        let stdin = io::stdin();
        let stdout = io::stdout();
        let mut out = io::BufWriter::new(stdout.lock());

        for line in stdin.lock().lines() {
            let line = match line {
                Ok(l) => l,
                Err(_) => break,
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(resp) = self.handle_raw_line(trimmed).await {
                let encoded = serde_json::to_string(&resp)?;
                writeln!(out, "{}", encoded)?;
                out.flush()?;
            }
        }
        Ok(())
    }

    /// Handle a single JSON-RPC request line (also used by unit/integration tests and `doctor`).
    pub async fn handle_raw_line(&self, line: &str) -> Option<Value> {
        let req: JsonRpcRequest = match serde_json::from_str(line) {
            Ok(r) => r,
            Err(e) => {
                let err = JsonRpcResponse {
                    jsonrpc: "2.0",
                    id: Value::Null,
                    result: None,
                    error: Some(JsonRpcError {
                        code: -32700,
                        message: format!("parse error: {}", e),
                    }),
                };
                return serde_json::to_value(err).ok();
            }
        };

        // Notifications have no `id` and expect no response
        let Some(id) = req.id else {
            return None;
        };

        let response = match req.method.as_str() {
            "initialize" => {
                let requested = req
                    .params
                    .get("protocolVersion")
                    .and_then(|v| v.as_str())
                    .unwrap_or(PROTOCOL_VERSION);
                JsonRpcResponse {
                    jsonrpc: "2.0",
                    id,
                    result: Some(json!({
                        "protocolVersion": requested,
                        "capabilities": {
                            "tools": {}
                        },
                        "serverInfo": {
                            "name": SERVER_NAME,
                            "version": SERVER_VERSION
                        }
                    })),
                    error: None,
                }
            }
            "ping" => JsonRpcResponse {
                jsonrpc: "2.0",
                id,
                result: Some(json!({})),
                error: None,
            },
            "tools/list" => JsonRpcResponse {
                jsonrpc: "2.0",
                id,
                result: Some(json!({
                    "tools": self.tool_definitions()
                })),
                error: None,
            },
            "tools/call" => self.handle_tool_call(id, req.params).await,
            other => JsonRpcResponse {
                jsonrpc: "2.0",
                id,
                result: None,
                error: Some(JsonRpcError {
                    code: -32601,
                    message: format!("method not found: {}", other),
                }),
            },
        };

        serde_json::to_value(response).ok()
    }

    async fn handle_tool_call(&self, id: Value, params: Value) -> JsonRpcResponse {
        let Some(name) = params.get("name").and_then(|v| v.as_str()) else {
            return JsonRpcResponse {
                jsonrpc: "2.0",
                id,
                result: None,
                error: Some(JsonRpcError {
                    code: -32602,
                    message: "missing tool 'name'".to_string(),
                }),
            };
        };

        if let Some(ref allow) = self.cfg.enabled_tools {
            if !allow.contains(name) {
                return tool_error_response(id, format!("tool '{}' is disabled by configuration", name));
            }
        }

        // Tolerate Antigravity eager-mode host-injected fields like `toolSummary`
        let mut args = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        if let Some(obj) = args.as_object_mut() {
            obj.remove("toolSummary");
        }

        let started = Instant::now();
        match name {
            "core_batch_exec" => match serde_json::from_value::<BatchExecRequest>(args) {
                Ok(req) => match run_batch_exec(req, &self.cfg.fence, &self.cfg.spill).await {
                    Ok(res) => {
                        self.cfg.metrics.record(&MetricEvent {
                            ts: chrono::Utc::now().to_rfc3339(),
                            tool: name.to_string(),
                            logical_ops: res.job_count,
                            duration_ms: started.elapsed().as_millis() as u64,
                            raw_bytes: res.raw_bytes,
                            returned_bytes: res.final_bytes,
                            spilled: res.spill_path.is_some(),
                            cache_hits: 0,
                            cache_misses: 0,
                            ok: res.failed == 0,
                        });
                        tool_text_response(id, res.text, false)
                    }
                    Err(e) => {
                        self.record_err(name, started);
                        tool_error_response(id, e.to_string())
                    }
                },
                Err(e) => {
                    self.record_err(name, started);
                    tool_error_response(id, format!("invalid core_batch_exec arguments: {}", e))
                }
            },
            "core_search" => match serde_json::from_value::<SearchRequest>(args) {
                Ok(req) => {
                    match run_batch_search(req, &self.cfg.fence, &self.cfg.cache, &self.cfg.spill)
                        .await
                    {
                        Ok(res) => {
                            self.cfg.metrics.record(&MetricEvent {
                                ts: chrono::Utc::now().to_rfc3339(),
                                tool: name.to_string(),
                                logical_ops: res.query_count,
                                duration_ms: started.elapsed().as_millis() as u64,
                                raw_bytes: res.raw_bytes,
                                returned_bytes: res.final_bytes,
                                spilled: res.spill_path.is_some(),
                                cache_hits: res.cache_hits,
                                cache_misses: res.cache_misses,
                                ok: true,
                            });
                            tool_text_response(id, res.text, false)
                        }
                        Err(e) => {
                            self.record_err(name, started);
                            tool_error_response(id, e.to_string())
                        }
                    }
                }
                Err(e) => {
                    self.record_err(name, started);
                    tool_error_response(id, format!("invalid core_search arguments: {}", e))
                }
            },
            "core_outline" => match serde_json::from_value::<OutlineRequest>(args) {
                Ok(req) => match run_outline(req, &self.cfg.fence, &self.cfg.cache, &self.cfg.spill)
                {
                    Ok(res) => {
                        self.cfg.metrics.record(&MetricEvent {
                            ts: chrono::Utc::now().to_rfc3339(),
                            tool: name.to_string(),
                            logical_ops: res.file_count,
                            duration_ms: started.elapsed().as_millis() as u64,
                            raw_bytes: res.raw_bytes,
                            returned_bytes: res.final_bytes,
                            spilled: res.spill_path.is_some(),
                            cache_hits: 0,
                            cache_misses: 0,
                            ok: true,
                        });
                        tool_text_response(id, res.text, false)
                    }
                    Err(e) => {
                        self.record_err(name, started);
                        tool_error_response(id, e.to_string())
                    }
                },
                Err(e) => {
                    self.record_err(name, started);
                    tool_error_response(id, format!("invalid core_outline arguments: {}", e))
                }
            },
            "core_read_slices" => match serde_json::from_value::<ReadSlicesRequest>(args) {
                Ok(req) => {
                    match run_read_slices(req, &self.cfg.fence, &self.cfg.cache, &self.cfg.spill) {
                        Ok(res) => {
                            self.cfg.metrics.record(&MetricEvent {
                                ts: chrono::Utc::now().to_rfc3339(),
                                tool: name.to_string(),
                                logical_ops: res.slice_count.max(1),
                                duration_ms: started.elapsed().as_millis() as u64,
                                raw_bytes: res.raw_bytes,
                                returned_bytes: res.final_bytes,
                                spilled: res.spill_path.is_some(),
                                cache_hits: 0,
                                cache_misses: 0,
                                ok: true,
                            });
                            tool_text_response(id, res.text, false)
                        }
                        Err(e) => {
                            self.record_err(name, started);
                            tool_error_response(id, e.to_string())
                        }
                    }
                }
                Err(e) => {
                    self.record_err(name, started);
                    tool_error_response(id, format!("invalid core_read_slices arguments: {}", e))
                }
            },
            unknown => JsonRpcResponse {
                jsonrpc: "2.0",
                id,
                result: None,
                error: Some(JsonRpcError {
                    code: -32602,
                    message: format!("unknown tool: {}", unknown),
                }),
            },
        }
    }

    fn record_err(&self, tool: &str, started: Instant) {
        self.cfg.metrics.record(&MetricEvent {
            ts: chrono::Utc::now().to_rfc3339(),
            tool: tool.to_string(),
            logical_ops: 1,
            duration_ms: started.elapsed().as_millis() as u64,
            raw_bytes: 0,
            returned_bytes: 0,
            spilled: false,
            cache_hits: 0,
            cache_misses: 0,
            ok: false,
        });
    }
}

fn tool_text_response(id: Value, text: String, is_error: bool) -> JsonRpcResponse {
    JsonRpcResponse {
        jsonrpc: "2.0",
        id,
        result: Some(json!({
            "content": [{ "type": "text", "text": text }],
            "isError": is_error
        })),
        error: None,
    }
}

fn tool_error_response(id: Value, msg: String) -> JsonRpcResponse {
    tool_text_response(id, format!("ERROR: {}", msg), true)
}

fn strip_range_keywords(val: &mut Value) {
    match val {
        Value::Object(map) => {
            for k in ["minimum", "maximum", "minItems", "maxItems"] {
                map.remove(k);
            }
            for v in map.values_mut() {
                strip_range_keywords(v);
            }
        }
        Value::Array(arr) => {
            for v in arr {
                strip_range_keywords(v);
            }
        }
        _ => {}
    }
}

fn tool_core_batch_exec() -> Value {
    json!({
        "name": "core_batch_exec",
        "description": "Run 1-12 non-interactive build, test, lint, or diagnostic commands concurrently or as a dependency DAG with compact head-tail folded output and orphan-pipe protection.",
        "inputSchema": {
            "type": "object",
            "required": ["commands"],
            "properties": {
                "cwd": { "type": "string", "description": "Workspace directory." },
                "commands": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 12,
                    "items": {
                        "type": "object",
                        "required": ["command"],
                        "properties": {
                            "id": { "type": "string" },
                            "command": { "type": "string" },
                            "cwd": { "type": "string" },
                            "after": { "type": "array", "items": { "type": "string" } },
                            "timeout_sec": { "type": "integer", "minimum": 1, "maximum": 150 }
                        }
                    }
                },
                "concurrency": { "type": "integer", "minimum": 1, "maximum": 8 },
                "timeout_sec": { "type": "integer", "minimum": 1, "maximum": 150 },
                "output_mode": { "type": "string", "enum": ["compact", "full"] },
                "fail_fast": { "type": "boolean" },
                "max_output_bytes": { "type": "integer", "minimum": 500, "maximum": 64000 }
            }
        }
    })
}

fn tool_core_search() -> Value {
    json!({
        "name": "core_search",
        "description": "Run 1-20 concurrent workspace queries (text, regex, symbol, related, glob, fuzzy_path, git_readonly) in-process with RAM caching and compact inline output.",
        "inputSchema": {
            "type": "object",
            "required": ["queries"],
            "properties": {
                "cwd": { "type": "string" },
                "queries": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 20,
                    "items": {
                        "type": "object",
                        "required": ["type", "pattern"],
                        "properties": {
                            "type": { "type": "string", "enum": ["text", "regex", "symbol", "related", "glob", "fuzzy_path", "git_readonly"] },
                            "pattern": { "type": "string" },
                            "path": { "type": "string" },
                            "glob": { "type": "string" },
                            "output_mode": { "type": "string", "enum": ["content", "files_with_matches", "count"] },
                            "case_sensitive": { "type": "boolean" },
                            "context_lines": { "type": "integer", "minimum": 0, "maximum": 10 },
                            "enclosing_symbol": { "type": "boolean" },
                            "max_results": { "type": "integer", "minimum": 1, "maximum": 200 }
                        }
                    }
                },
                "max_output_bytes": { "type": "integer", "minimum": 500, "maximum": 64000 }
            }
        }
    })
}

fn tool_core_outline() -> Value {
    json!({
        "name": "core_outline",
        "description": "Extract structural symbol line ranges or signature skeletons for 1-40 files without full-file reads.",
        "inputSchema": {
            "type": "object",
            "required": ["paths"],
            "properties": {
                "cwd": { "type": "string" },
                "paths": { "type": "array", "minItems": 1, "maxItems": 40, "items": { "type": "string" } },
                "mode": { "type": "string", "enum": ["outline", "skeleton"] },
                "max_output_bytes": { "type": "integer", "minimum": 1000, "maximum": 64000 }
            }
        }
    })
}

fn tool_core_read_slices() -> Value {
    json!({
        "name": "core_read_slices",
        "description": "Read targeted symbol bodies ('path::Sym1,Sym2') and/or line windows ('path:10-40,80-100') across multiple files in one call.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "cwd": { "type": "string" },
                "symbols": { "type": "array", "maxItems": 30, "items": { "type": "string" } },
                "line_ranges": { "type": "array", "maxItems": 30, "items": { "type": "string" } },
                "max_output_bytes": { "type": "integer", "minimum": 1000, "maximum": 64000 }
            }
        }
    })
}
