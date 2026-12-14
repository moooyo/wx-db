use std::collections::HashSet;
use std::io::{self, BufRead, Write};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use wx_core::TxKind;
use wx_search::{SearchEngine, SearchRequest};
use wx_store::{CoreStore, LedgerFilter};

use crate::redaction::redact_sensitive_text;

/// Guardrail policy restricting what a local AI Agent may read over MCP.
#[derive(Debug, Clone)]
pub struct McpScopeConfig {
    pub allowed_talkers: Option<HashSet<String>>,
    pub max_lookback_seconds: Option<i64>,
    pub max_response_chars: usize,
    pub enable_redaction: bool,
}

impl Default for McpScopeConfig {
    fn default() -> Self {
        Self {
            allowed_talkers: None,
            max_lookback_seconds: None,
            max_response_chars: 12_000,
            enable_redaction: true,
        }
    }
}

#[derive(Debug, Deserialize)]
struct JsonRpcRequest {
    #[allow(dead_code)]
    jsonrpc: Option<String>,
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
    error: Option<Value>,
}

/// Run the read-only Model Context Protocol (MCP) JSON-RPC 2.0 server over stdio.
pub fn run_mcp_stdio(
    core: &CoreStore,
    search: &SearchEngine,
    scope: &McpScopeConfig,
) -> io::Result<()> {
    let stdin = io::stdin();
    let mut stdout = io::stdout();

    for line in stdin.lock().lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: JsonRpcRequest = match serde_json::from_str(trimmed) {
            Ok(r) => r,
            Err(err) => {
                let resp = JsonRpcResponse {
                    jsonrpc: "2.0",
                    id: Value::Null,
                    result: None,
                    error: Some(json!({ "code": -32700, "message": format!("parse error: {err}") })),
                };
                writeln!(stdout, "{}", serde_json::to_string(&resp).unwrap())?;
                stdout.flush()?;
                continue;
            }
        };

        let Some(id) = req.id else {
            continue;
        };

        let resp = handle_mcp_request(id, &req.method, &req.params, core, search, scope);
        writeln!(stdout, "{}", serde_json::to_string(&resp).unwrap())?;
        stdout.flush()?;
    }
    Ok(())
}

pub fn handle_mcp_request(
    id: Value,
    method: &str,
    params: &Value,
    core: &CoreStore,
    search: &SearchEngine,
    scope: &McpScopeConfig,
) -> Value {
    match method {
        "initialize" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": "2024-11-05",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "wx-db-mcp", "version": env!("CARGO_PKG_VERSION") }
            }
        }),
        "tools/list" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "tools": [
                    {
                        "name": "search_messages",
                        "description": "Search archived WeChat messages with exact CJK substring & power syntax filtering (privacy-redacted).",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "query": { "type": "string" },
                                "talker": { "type": "string" },
                                "limit": { "type": "integer", "default": 15 }
                            },
                            "required": ["query"]
                        }
                    },
                    {
                        "name": "get_conversation_context",
                        "description": "Retrieve bounded surrounding conversation context around a message_id (privacy-redacted).",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "message_id": { "type": "integer" },
                                "before": { "type": "integer", "default": 10 },
                                "after": { "type": "integer", "default": 10 }
                            },
                            "required": ["message_id"]
                        }
                    },
                    {
                        "name": "query_ledger",
                        "description": "Query reconciled WeChat Pay transactions, refunds, and instant coupon savings.",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "merchant": { "type": "string" },
                                "tx_kind": { "type": "string", "enum": ["expense", "income", "refund", "internal_transfer", "investment"] },
                                "limit": { "type": "integer", "default": 30 }
                            }
                        }
                    },
                    {
                        "name": "resolve_contact",
                        "description": "Look up contacts by current remark/nickname/alias or historical aliases.",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "query": { "type": "string" },
                                "limit": { "type": "integer", "default": 20 }
                            },
                            "required": ["query"]
                        }
                    },
                    {
                        "name": "list_sessions",
                        "description": "List recent non-hidden WeChat conversations.",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "limit": { "type": "integer", "default": 30 }
                            }
                        }
                    }
                ]
            }
        }),
        "tools/call" => {
            let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            match dispatch_tool(name, &args, core, search, scope) {
                Ok(text) => {
                    let safe = if scope.enable_redaction {
                        redact_sensitive_text(&text)
                    } else {
                        text
                    };
                    let truncated = truncate_budget(&safe, scope.max_response_chars);
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{ "type": "text", "text": truncated }]
                        }
                    })
                }
                Err(msg) => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "isError": true,
                        "content": [{ "type": "text", "text": msg }]
                    }
                }),
            }
        }
        _ => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": format!("method not found: {method}") }
        }),
    }
}

fn dispatch_tool(
    name: &str,
    args: &Value,
    core: &CoreStore,
    search: &SearchEngine,
    scope: &McpScopeConfig,
) -> Result<String, String> {
    match name {
        "search_messages" => {
            let query = args
                .get("query")
                .and_then(|v| v.as_str())
                .ok_or("missing required argument 'query'")?
                .to_string();
            let talker = args
                .get("talker")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            if let (Some(ref allowed), Some(ref t)) = (&scope.allowed_talkers, &talker) {
                if !allowed.contains(t) {
                    return Err(format!("talker '{t}' is outside MCP allowed scope"));
                }
            }
            let limit = args
                .get("limit")
                .and_then(|v| v.as_u64())
                .unwrap_or(15)
                .min(50) as usize;
            let after_time = scope.max_lookback_seconds.map(|sec| now_unix() - sec);

            let mut res = search
                .search(
                    core,
                    &SearchRequest {
                        query,
                        talker,
                        after_time,
                        include_hidden: false,
                        limit,
                        ..Default::default()
                    },
                )
                .map_err(|e| e.to_string())?;

            if let Some(ref allowed) = scope.allowed_talkers {
                res.hits.retain(|h| allowed.contains(&h.talker));
                res.facets_by_talker.retain(|f| allowed.contains(&f.talker));
            }
            serde_json::to_string_pretty(&res).map_err(|e| e.to_string())
        }
        "get_conversation_context" => {
            let msg_id = args
                .get("message_id")
                .and_then(|v| v.as_i64())
                .ok_or("missing required argument 'message_id'")?;
            let before = args.get("before").and_then(|v| v.as_u64()).unwrap_or(10).min(30) as usize;
            let after = args.get("after").and_then(|v| v.as_u64()).unwrap_or(10).min(30) as usize;

            let Some(ctx) = core
                .fetch_context_window(msg_id, before, after)
                .map_err(|e| e.to_string())?
            else {
                return Err(format!("message {msg_id} not found"));
            };
            if let Some(ref allowed) = scope.allowed_talkers {
                if !allowed.contains(&ctx.talker) {
                    return Err("conversation is outside MCP allowed scope".into());
                }
            }
            if ctx.messages.iter().any(|m| m.is_hidden_privacy) {
                return Err("conversation is privacy-hidden".into());
            }
            serde_json::to_string_pretty(&ctx).map_err(|e| e.to_string())
        }
        "query_ledger" => {
            let merchant_query = args
                .get("merchant")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let tx_kind = args
                .get("tx_kind")
                .and_then(|v| v.as_str())
                .and_then(parse_tx_kind);
            let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(30).min(100) as usize;
            let res = core
                .query_transactions(&LedgerFilter {
                    merchant_query,
                    tx_kind,
                    limit: Some(limit),
                    ..Default::default()
                })
                .map_err(|e| e.to_string())?;
            serde_json::to_string_pretty(&res).map_err(|e| e.to_string())
        }
        "resolve_contact" => {
            let query = args
                .get("query")
                .and_then(|v| v.as_str())
                .ok_or("missing required argument 'query'")?;
            let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(20).min(50) as usize;
            let matches = core
                .resolve_contacts(query, limit)
                .map_err(|e| e.to_string())?;
            serde_json::to_string_pretty(&matches).map_err(|e| e.to_string())
        }
        "list_sessions" => {
            let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(30).min(100) as usize;
            let mut sessions = core
                .list_sessions(limit, false)
                .map_err(|e| e.to_string())?;
            if let Some(ref allowed) = scope.allowed_talkers {
                sessions.retain(|s| allowed.contains(&s.talker));
            }
            serde_json::to_string_pretty(&sessions).map_err(|e| e.to_string())
        }
        _ => Err(format!("unknown tool: {name}")),
    }
}

fn parse_tx_kind(s: &str) -> Option<TxKind> {
    match s {
        "expense" => Some(TxKind::Expense),
        "income" => Some(TxKind::Income),
        "refund" => Some(TxKind::Refund),
        "internal_transfer" => Some(TxKind::InternalTransfer),
        "investment" => Some(TxKind::Investment),
        _ => None,
    }
}

fn truncate_budget(s: &str, max_chars: usize) -> String {
    let mut it = s.chars();
    let taken: String = it.by_ref().take(max_chars).collect();
    if it.next().is_some() {
        format!("{taken}\n...[truncated to MCP token budget]")
    } else {
        taken
    }
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
