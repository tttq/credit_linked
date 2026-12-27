//! Trae CN v5 agent 通道 —— 官方客户端 3.4.44 当前协议。
//!
//! 2026-12-26 起旧 `llm_utils_chat` 与 `create_agent_task` 对非官方客户端统一
//! 403 `4011 access_rejected [U002]`。2026-12-27 实测：官方客户端走的
//! `POST https://trae-api-cn.mchost.guru/api/agent/v5/generate` 仍可用 ——
//! 关键差异是 `X-Harness: true` + 版本码 20261216 + 15 位 device_id / 64 位 hex
//! machine_id（对齐 trae2api-hub build_v5_headers / cn_chat_device）。
//!
//! 本实现是无状态的：每轮把完整对话（含 tool 结果）拍平进 `user_message`，工具走
//! `run_context.capabilities.mcp_tools`（name 前缀 `mcp_codex_`），响应事件：
//! `output_text_delta` / `reasoning_delta` / `tool_call_delta` / `request_completion`。

use credit_core::adapters::Cred;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::upstream::{self, EventStream};

/// v5 generate 端点（CN 消费级账号）
pub const TRAE_V5_URL: &str = "https://trae-api-cn.mchost.guru/api/agent/v5/generate";
const V5_CLIENT_VERSION: &str = "3.4.44";
const V5_CLIENT_CODE: &str = "20261216";
const V5_APP_ID: &str = "6eefa01c-1036-4c7e-9ca5-d891f63bfcd8";
/// v5 工具名统一前缀（模型回来的 tool_name 是 mcp_codex_<name>）
pub const V5_MCP_PREFIX: &str = "mcp_codex_";
const V5_MCP_SERVER: &str = "codex";

/// Trae CN chat 设备形状：15 位数字 device_id + 64 位 hex machine_id。
/// 旧登录态是 16 位 device / UUID machine，必须按 trae2api-hub cn_chat_device 派生，
/// 否则新端点也会 4011（XDTrees #278：15/64 → 200，16/32 → 4011）。
fn v5_device(cred: &Cred) -> (String, String) {
    let uid = cred.uid.as_str();
    let raw_dev = cred.meta.get("deviceId").and_then(Value::as_str).unwrap_or("").trim();
    let raw_mid = cred.meta.get("machineId").and_then(Value::as_str).unwrap_or("").trim();
    let dev = if raw_dev.len() == 15 && raw_dev.bytes().all(|b| b.is_ascii_digit()) {
        raw_dev.to_string()
    } else {
        let mut h = Sha256::new();
        h.update(format!("trae-cn-device\0{raw_dev}\0{uid}").as_bytes());
        let digest = h.finalize();
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        let num = u128::from_str_radix(&hex[..30], 16).unwrap_or(0);
        (100_000_000_000_000u128 + num % 900_000_000_000_000u128).to_string()
    };
    let mid = if raw_mid.len() == 64 && raw_mid.bytes().all(|b| b.is_ascii_hexdigit()) {
        raw_mid.to_ascii_lowercase()
    } else {
        let mut h = Sha256::new();
        h.update(format!("trae-cn-machine\0{raw_mid}\0{uid}").as_bytes());
        h.finalize().iter().map(|b| format!("{b:02x}")).collect()
    };
    (dev, mid)
}

/// v5 请求头（对齐 trae2api-hub build_v5_headers；2026-12-27 实测 HTTP 200）。
pub fn headers(cred: &Cred) -> Vec<(String, String)> {
    let (dev, mid) = v5_device(cred);
    let os_name = cred.meta.get("osName").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
    let device_type = match os_name.as_str() {
        "darwin" | "macos" | "mac" => "mac",
        "linux" => "linux",
        _ => "windows",
    };
    let os_version = cred.meta.get("osVersion").and_then(Value::as_str).unwrap_or("macOS");
    vec![
        ("Accept".into(), "text/event-stream".into()),
        ("Content-Type".into(), "application/json".into()),
        ("User-Agent".into(), format!("Trae/{V5_CLIENT_VERSION}")),
        ("Authorization".into(), format!("Cloud-IDE-JWT {}", cred.token)),
        ("X-Cloudide-Token".into(), cred.token.clone()),
        ("X-Ide-Token".into(), cred.token.clone()),
        ("X-Uid".into(), cred.uid.clone()),
        ("X-Machine-Id".into(), mid),
        ("X-Device-Id".into(), dev),
        ("X-App-Id".into(), V5_APP_ID.into()),
        ("X-App-Version".into(), V5_CLIENT_VERSION.into()),
        ("X-Ide-Version".into(), V5_CLIENT_VERSION.into()),
        ("X-Ide-Version-Code".into(), V5_CLIENT_CODE.into()),
        ("X-App-Version-Code".into(), V5_CLIENT_CODE.into()),
        ("X-Ide-Version-Type".into(), "stable".into()),
        ("X-Device-Type".into(), device_type.into()),
        ("X-OS-Version".into(), os_version.to_string()),
        ("Request-Traffic-Type".into(), "prod".into()),
        ("X-Trae-Request-ID".into(), uuid::Uuid::new_v4().to_string()),
        ("X-Harness".into(), "true".into()),
    ]
}

fn sanitize_tool_name(name: &str, used: &mut std::collections::HashSet<String>) -> String {
    let mut base: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' }).collect();
    if base.is_empty() { base = "tool".into(); }
    let mut candidate = base.clone();
    let mut n = 2;
    while !used.insert(candidate.clone()) {
        candidate = format!("{base}_{n}");
        n += 1;
    }
    candidate
}

/// OpenAI tools → v5 `run_context.capabilities`（mcp_tools）。
fn tool_capabilities(tools: &[Value], tool_choice: Option<&Value>) -> Option<Value> {
    if matches!(tool_choice, Some(Value::String(s)) if s == "none") { return None; }
    let mut used = std::collections::HashSet::new();
    let mut defs = Vec::new();
    let mut safes: Vec<String> = Vec::new();
    let mut labels: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for t in tools {
        let f = t.get("function").unwrap_or(t);
        let name = f.get("name").and_then(Value::as_str).unwrap_or("").trim();
        if name.is_empty() || !seen.insert(name.to_string()) { continue; }
        let safe = sanitize_tool_name(name, &mut used);
        let full = format!("{V5_MCP_PREFIX}{safe}");
        let schema = f.get("parameters").cloned().unwrap_or_else(|| json!({"type":"object","properties":{}}));
        let schema = if schema.is_string() { schema.as_str().unwrap_or("{}").to_string() } else { schema.to_string() };
        let desc = f.get("description").and_then(Value::as_str).unwrap_or("");
        defs.push(json!({"name": safe, "label": safe, "full_label": full, "description": desc, "input_schema": schema}));
        safes.push(safe);
        labels.push(full);
    }
    if defs.is_empty() { return None; }
    Some(json!({
        "available_tool_list": labels,
        "mcp_tool_names": { V5_MCP_SERVER: safes },
        "mcp_tools": [{
            "server_name": V5_MCP_SERVER,
            "server_label": V5_MCP_SERVER,
            "defer_loading": false,
            "tools": defs
        }]
    }))
}

/// 构建 v5 首轮请求体（无状态：完整对话拍平进 user_message，system 进 raw_rules）。
/// v5 agent_type：优先用目录分组缓存（lite 优先；只在 remote 组的必须 remote），
/// 没抓过目录时用兜底名单（2026-12-27 实测：qwen3.8-flash remote 成功、lite 报错；
/// deepseek-v4.1-flash-1214 同样只在 remote 组）。
pub fn agent_type_for(model: &str) -> String {
    if let Some(t) = crate::upstream::trae_agent_type(model) { return t; }
    match model {
        "qwen3.8-flash" | "Kuka-T" | "deepseek-v4.1-flash-1214" | "doubao-seed-2.2-turbo" => "solo_agent_remote".to_string(),
        _ => "solo_agent_lite".to_string(),
    }
}

pub fn chat_body(messages: &[Value], system: &str, model: &str, tools: &[Value], tool_choice: Option<&Value>) -> Value {
    let (prompt, sys_msgs) = crate::trae_agent::flatten(messages).unwrap_or((String::new(), String::new()));
    let mut sys = String::new();
    if !system.trim().is_empty() { sys.push_str(system.trim()); }
    if !sys_msgs.trim().is_empty() {
        if !sys.is_empty() { sys.push_str("\n\n"); }
        sys.push_str(sys_msgs.trim());
    }
    let conv = uuid::Uuid::new_v4().simple().to_string()[..24].to_string();
    let caps = tool_capabilities(tools, tool_choice);
    let mut run_context = json!({
        "agent": { "agent_type": agent_type_for(model), "config_name": model, "model_name": model }
    });
    if !sys.is_empty() {
        run_context["base_render_context"] = json!({"raw_rules": [{"file_path": "SYSTEM_INSTRUCTIONS.md", "content": sys, "rule_type": "always_apply"}]});
    }
    if let Some(c) = caps { run_context["capabilities"] = c; }
    json!({
        "history_id_list": [],
        "turn": {
            "session_id": conv, "conversation_id": conv,
            "user_message_id": uuid::Uuid::new_v4().to_string(),
            "agent_run_id": uuid::Uuid::new_v4().to_string()
        },
        "input": { "user_message": { "messages": [{"type": "text", "text_content": prompt}] } },
        "run_context": run_context
    })
}

/// 发 v5 generate 并把 SSE 转成统一事件流。
pub async fn chat_stream(cred: &Cred, body: &Value) -> Result<EventStream, String> {
    let mut req = upstream::stream_client().post(TRAE_V5_URL).json(body);
    for (k, v) in headers(cred) { req = req.header(k, v); }
    let resp = upstream::send_sse(req).await?;
    // 本次声明的工具名（mcp_codex_<name> → <name>）：未声明的工具调用是 Trae 内部工具
    // （ToolSearch / Task …），不能透传给客户端（否则 DSH 报 unknown tool）。
    let declared: std::collections::HashSet<String> = body
        .pointer("/run_context/capabilities/available_tool_list")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str)
            .map(|s| s.strip_prefix(V5_MCP_PREFIX).unwrap_or(s).to_string())
            .collect())
        .unwrap_or_default();
    Ok(upstream::parse_trae_v5_sse(upstream::into_sse_stream(resp.bytes_stream()), declared))
}
