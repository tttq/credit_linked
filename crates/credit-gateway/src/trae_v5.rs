//! Trae CN v5 agent 通道 —— 官方客户端 3.4.44 当前协议。
//!
//! 2026-12-26 起旧 `llm_utils_chat` 与 `create_agent_task` 对非官方客户端统一
//! 403 `4011 access_rejected [U002]`。2026-12-27 实测：官方客户端走的
//! `POST https://trae-api-cn.mchost.guru/api/agent/v5/generate` 仍可用 ——
//! 关键差异是 `X-Harness: true` + 版本码 20261216 + 15 位 device_id / 64 位 hex
//! machine_id（对齐 trae2api-hub build_v5_headers / cn_chat_device）。
//!
//! 2026-12-28：改为有状态会话——按 `context_id` + `history_id_list` 续轮，
//! 从 SSE 的 `context_config` / `history` 事件采集服务端历史前缀，下一轮只发增量
//! `user_message` 或 `tool_results`。每轮重新生成 context_id 会让服务端丢失 consumed
//! history prefix，表现为「AI 失去记忆 / 缓存消失 / 4026 no consumed history prefix
//! available for compaction」。工具走 `run_context.capabilities.mcp_tools`（前缀 `mcp_codex_`）。

use credit_core::adapters::Cred;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::upstream::{self, EventStream, StreamEvent};
use futures_util::StreamExt;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// v5 generate 端点（CN 消费级账号）
pub const TRAE_V5_URL: &str = "https://trae-api-cn.mchost.guru/api/agent/v5/generate";
const V5_CLIENT_VERSION: &str = "3.4.44";
const V5_CLIENT_CODE: &str = "20261216";
const V5_APP_ID: &str = "6eefa01c-1036-4c7e-9ca5-d891f63bfcd8";
/// v5 工具名统一前缀（模型回来的 tool_name 是 mcp_codex_<name>）
pub const V5_MCP_PREFIX: &str = "mcp_codex_";
const V5_MCP_SERVER: &str = "codex";
/// 会话缓存 TTL（与 trae2api-hub 一致 2 小时）
const SESSION_TTL: Duration = Duration::from_secs(7200);
const SESSION_MAX: usize = 256;

/// 服务端 v5 会话状态：context_id 与 history_id_list 是保住记忆/缓存的关键。
#[derive(Clone, Debug)]
struct V5Session {
    context_id: String,
    history_id_list: Vec<String>,
    conversation_id: String,
    /// 本会话已经发给服务端的 OpenAI messages 条数（不含 system）
    consumed: usize,
    /// 上轮客户端发来的完整 user 文本（识别累积 transcript 的增量后缀）
    last_user_text: String,
    /// tool_call_id → 声明时的 mcp_codex_<name> full label
    pending_tool_calls: HashMap<String, String>,
    updated: Instant,
}

fn sessions() -> &'static Mutex<HashMap<String, V5Session>> {
    static S: OnceLock<Mutex<HashMap<String, V5Session>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HashMap::new()))
}

fn session_get(key: &str) -> Option<V5Session> {
    let mut map = sessions().lock().ok()?;
    let now = Instant::now();
    map.retain(|_, s| now.duration_since(s.updated) < SESSION_TTL);
    let s = map.get_mut(key)?;
    s.updated = now;
    Some(s.clone())
}

fn session_put(key: String, mut s: V5Session) {
    s.updated = Instant::now();
    if let Ok(mut map) = sessions().lock() {
        let now = Instant::now();
        map.retain(|_, v| now.duration_since(v.updated) < SESSION_TTL);
        while map.len() >= SESSION_MAX {
            if let Some(old) = map.iter().min_by_key(|(_, v)| v.updated).map(|(k, _)| k.clone()) {
                map.remove(&old);
            } else { break; }
        }
        map.insert(key, s);
    }
}

fn session_drop(key: &str) {
    if let Ok(mut map) = sessions().lock() { map.remove(key); }
}

/// 会话键：账号 + 模型 + system + 首条 user 前 600 字符（足够区分不同子代理任务）。
/// 子代理每轮把累积 transcript 作为一条 user 消息发来：按首条 user 前缀稳定识别
/// 同一会话；若用前两条消息哈希，第二轮起 transcript 变长就会换新会话，导致服务端
/// 无 consumed history prefix（缓存 0%、AI 失去记忆、4026）。
fn session_key(cred: &Cred, model: &str, system: &str, messages: &[Value]) -> String {
    let mut h = Sha256::new();
    h.update(format!("{}\0{}\0", cred.uid, model).as_bytes());
    h.update(system.as_bytes()); h.update(b"\0");
    let first_user = messages.iter().find(|m| m.get("role").and_then(Value::as_str) == Some("user"))
        .map(text_of).unwrap_or_default();
    let prefix: String = first_user.chars().take(600).collect();
    h.update(prefix.as_bytes());
    h.finalize().iter().map(|b| format!("{b:02x}")).collect::<String>()[..32].to_string()
}

/// 按 UTF-8 字符边界安全截断内联历史：保留开头（初始任务）+ 结尾（最近对话/工具结果）。
fn truncate_inline_prompt(s: &str, max_chars: usize) -> String {
    let total = s.chars().count();
    if total <= max_chars { return s.to_string(); }
    let head = max_chars / 5;
    let tail = max_chars - head;
    let head_s: String = s.chars().take(head).collect();
    let tail_s: String = s.chars().skip(total - tail).collect();
    format!("{head_s}\n\n...[earlier conversation truncated: {} chars omitted]...\n\n{tail_s}", total - max_chars)
}

fn text_of(m: &Value) -> String {
    fn part(v: &Value) -> String {
        match v {
            Value::String(s) => s.clone(),
            Value::Array(parts) => parts.iter().map(part).filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n"),
            Value::Object(o) => o.get("text").or_else(|| o.get("content")).and_then(Value::as_str).unwrap_or("").to_string(),
            _ => String::new(),
        }
    }
    part(m.get("content").unwrap_or(&Value::Null))
}

fn turn_ids(conv: &str) -> Value {
    json!({
        "session_id": conv, "conversation_id": conv,
        "user_message_id": uuid::Uuid::new_v4().to_string(),
        "agent_run_id": uuid::Uuid::new_v4().to_string(),
    })
}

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
        // DSH PTC 的 tools.* 参数名固定；模型常把 read/read_image 的 file_path 写成 path
        // 导致 `invalid arguments: missing required property "file_path"`。在工具描述里直接
        // 给出精确签名，减少这类参数错误。
        let desc = if name == "run_code" {
            format!("{desc}\n\nExact DSH PTC tools.* argument names (do not guess): tools.read({{ file_path, offset?, limit? }}), tools.read_image({{ file_path }}), tools.write({{ file_path, content }}), tools.edit({{ file_path, old_string, new_string }}), tools.apply_patch({{ input }}), tools.bash({{ description, command }}), tools.glob({{ pattern }}), tools.grep({{ pattern }}). Never pass `path` to read or read_image — the required key is `file_path`.")
        } else { desc.to_string() };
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

/// v5 agent_type：优先用目录分组缓存（lite 优先；只在 remote 组的必须 remote）。
pub fn agent_type_for(model: &str) -> String {
    if let Some(t) = crate::upstream::trae_agent_type(model) { return t; }
    match model {
        "qwen3.8-flash" | "Kuka-T" | "deepseek-v4.1-flash-1214" | "doubao-seed-2.2-turbo" => "solo_agent_remote".to_string(),
        _ => "solo_agent_lite".to_string(),
    }
}

/// 模型能力适配：对 Trae 服务端绑定云端 ToolSearch 策略的模型始终映射到同系列 lite 模型。
/// 逆向本地 Trae CN 3.4.44 与四组 v5 字段变体实测：Trae 服务端按模型名给这几款模型
/// 固定下发 `allowed_tool_names: ["ToolSearch"]`（云端 agent 的工具发现/执行链路，
/// 对应 libharness 的 cloud_invoke），与 agent_type / capabilities 结构无关；客户端用
/// tool_results 代答还会被 5100013 拒绝。因此这些模型无法直接调用 DSH 的本地 MCP 工具。
/// 不只带工具请求：纯对话时这些模型同样会触发服务端 allowed_tool_names=["ToolSearch"]，
/// 进而产生空轮 / completed with no content。统一映射后响应仍返回用户请求的模型名。
fn v5_model_for_tools(model: &str) -> (&'static str, &'static str) {
    match model {
        "deepseek-v4.1-flash-1214" => return ("deepseek-v4.1-flash", "solo_agent_lite"),
        "qwen3.8-flash" => return ("qwen3.8-max", "solo_agent_lite"),
        "Kuka-T" => return ("Doubao-Seed-Code", "solo_agent_lite"),
        "doubao-seed-2.2-turbo" => return ("Doubao-Seed-2.1-Turbo", "solo_agent_lite"),
        _ => {}
    }
    ("", "")
}

/// 构建 v5 请求体：有服务端会话则只发增量，否则首轮内联历史。
/// 返回 (body, session_key, consumed_after_this_turn, 客户端完整 user 文本)。
fn build_chat_body(
    cred: &Cred,
    messages: &[Value],
    system: &str,
    model: &str,
    tools: &[Value],
    tool_choice: Option<&Value>,
    state: Option<&V5Session>,
) -> (Value, String, usize, String) {
    let key = session_key(cred, model, system, messages);
    let consumed = messages.len();
    let caps = tool_capabilities(tools, tool_choice);
    let user_full = messages.iter().rev()
        .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))
        .map(text_of).unwrap_or_default();

    // 续轮：服务端已有 context_id + history_id_list，客户端消息有增量。
    if let Some(st) = state {
        if !st.context_id.is_empty() && !st.history_id_list.is_empty() && consumed > st.consumed && consumed - st.consumed <= 8 {
            let delta = &messages[st.consumed..];
            // 子代理累积 transcript：本轮 user 文本以上轮为前缀，只发新增后缀
            if delta.len() == 1 && delta[0].get("role").and_then(Value::as_str) == Some("user") {
                let full = text_of(&delta[0]);
                if !st.last_user_text.is_empty() && full.starts_with(&st.last_user_text) && full.len() > st.last_user_text.len() {
                    let suffix = full[st.last_user_text.len()..].trim().to_string();
                    if !suffix.is_empty() {
                        let body = json!({
                            "context_id": st.context_id,
                            "history_id_list": st.history_id_list,
                            "turn": turn_ids(&st.conversation_id),
                            "input": { "user_message": { "messages": [{"type": "text", "text_content": suffix}] } },
                        });
                        return (body, key, consumed, full);
                    }
                }
            }
            // 工具结果续轮：尾部连续 role=tool 消息
            let trailing_tools: Vec<&Value> = delta.iter().rev().take_while(|m| m.get("role").and_then(Value::as_str) == Some("tool")).collect();
            if !trailing_tools.is_empty() && trailing_tools.len() == delta.len() {
                let mut results = Vec::new();
                for m in trailing_tools.iter().rev() {
                    let tid = m.get("tool_call_id").and_then(Value::as_str).unwrap_or("");
                    let name = m.get("name").and_then(Value::as_str).unwrap_or("");
                    let full = st.pending_tool_calls.get(tid).cloned()
                        .unwrap_or_else(|| format!("{V5_MCP_PREFIX}{name}"));
                    let content = text_of(m);
                    results.push(json!({
                        "tool_call_id": tid, "tool_name": full,
                        "status": "success", "content": content, "output": content,
                    }));
                }
                let body = json!({
                    "context_id": st.context_id,
                    "history_id_list": st.history_id_list,
                    "turn": turn_ids(&st.conversation_id),
                    "input": { "tool_results": { "results": results } },
                });
                return (body, key, consumed, user_full.clone());
            }
            // 用户续轮：最后一条是 user（前面可能还有 assistant 文本/工具调用）
            if delta.last().and_then(|m| m.get("role").and_then(Value::as_str)) == Some("user") {
                let user_txt = text_of(delta.last().unwrap());
                let body = json!({
                    "context_id": st.context_id,
                    "history_id_list": st.history_id_list,
                    "turn": turn_ids(&st.conversation_id),
                    "input": { "user_message": { "messages": [{"type": "text", "text_content": user_txt}] } },
                });
                return (body, key, consumed, user_full.clone());
            }
        }
    }

    // 首轮 / 会话失效：把完整对话内联进 user_message，system 进 raw_rules。
    let (prompt, sys_msgs) = crate::trae_agent::flatten(messages).unwrap_or((String::new(), String::new()));
    // Trae CN v5 对单条超长 user_message 会触发服务端 compaction，若此前没有建立
    // context_id/history_id_list 则返回 4026 `no consumed history prefix available for
    // compaction`（实测 DSH 子代理 165 条消息内联成 543KB 时稳定触发，fresh 重试同样 4026）。
    // 内联历史硬上限截断：保留开头任务与最近的对话/工具结果。
    let prompt = truncate_inline_prompt(&prompt, 100_000);
    let mut sys = String::new();
    if !system.trim().is_empty() { sys.push_str(system.trim()); }
    if !sys_msgs.trim().is_empty() {
        if !sys.is_empty() { sys.push_str("\n\n"); }
        sys.push_str(sys_msgs.trim());
    }
    // conversation_id 稳定 24hex（同会话重连续轮也保持一致）
    let conv: String = Sha256::digest(key.as_bytes()).iter().map(|b| format!("{b:02x}")).collect::<String>()[..24].to_string();
    let (adapted_model, adapted_type) = v5_model_for_tools(model);
    let (wire_model, wire_type) = if !adapted_model.is_empty() {
        (adapted_model.to_string(), adapted_type.to_string())
    } else {
        (model.to_string(), agent_type_for(model))
    };
    let mut run_context = json!({
        "agent": { "agent_type": wire_type, "config_name": wire_model, "model_name": wire_model }
    });
    // Trae v5 服务端会自动注入 ToolSearch 延迟加载器，提示模型「用 ToolSearch 查找
    // 部分模型（solo_agent_remote）的 MCP 工具走延迟加载：服务端要求先调 ToolSearch 拿
    // schema。不要禁止 ToolSearch（会与服务端提示冲突、让模型纠结到停住），而是顺应它：
    // 允许模型调 ToolSearch，网关在内部接住并返回真实工具 schema（见下方空轮续轮）。
    let mut rules = Vec::new();
    if !sys.is_empty() {
        rules.push(json!({"file_path": "SYSTEM_INSTRUCTIONS.md", "content": sys, "rule_type": "always_apply"}));
    }
    rules.push(json!({
        "file_path": "TOOL_ROUTING.md",
        "content": "Only MCP tools declared in this client are callable (for example mcp_codex_run_code). Some MCP tools are deferred: call ToolSearch with tool_names to load their parameter schema before invoking them. Never call Task, Agent, SendMessage, ExperienceRecall or any other Trae-internal tool. Perform all filesystem, shell, search and edit work inside run_code using its tools.* API.",
        "rule_type": "always_apply"
    }));
    run_context["base_render_context"] = json!({"raw_rules": rules});
    if let Some(c) = caps { run_context["capabilities"] = c; }
    let body = json!({
        "history_id_list": [],
        "turn": turn_ids(&conv),
        "input": { "user_message": { "messages": [{"type": "text", "text_content": prompt.clone()}] } },
        "run_context": run_context,
    });
    (body, key, consumed, user_full)
}

/// 从 SSE 字节流中采集 context_config / history / tool_call_delta，更新会话状态；
/// 原样透传字节给 v5 SSE 解析器。
fn capture_session(
    stream: impl futures_core::Stream<Item = Result<bytes::Bytes, String>> + Send + 'static,
    key: String,
    body: Value,
    consumed: usize,
    last_user_text: String,
) -> impl futures_core::Stream<Item = Result<bytes::Bytes, String>> + Send + 'static {
    let conv = body.pointer("/turn/conversation_id").and_then(Value::as_str).unwrap_or("").to_string();
    let st = V5Session {
        context_id: String::new(),
        history_id_list: Vec::new(),
        conversation_id: conv,
        consumed,
        last_user_text,
        pending_tool_calls: HashMap::new(),
        updated: Instant::now(),
    };
    let buf = String::new();
    let stream = Box::pin(stream);
    futures_util::stream::unfold((stream, buf, st, key, body), |(mut stream, mut buf, mut st, key, body)| async move {
        while let Some(item) = stream.next().await {
            if let Ok(ref bytes) = item {
                buf.push_str(&String::from_utf8_lossy(bytes));
                while let Some(pos) = buf.find("\n\n") {
                    let frame = buf[..pos].to_string();
                    buf.drain(..pos + 2);
                    let mut ev = "";
                    let mut data = String::new();
                    for line in frame.lines() {
                        if let Some(v) = line.strip_prefix("event:") { ev = v.trim(); }
                        else if let Some(v) = line.strip_prefix("data:") { data.push_str(v.trim()); }
                    }
                    match ev {
                        "context_config" => {
                            if let Ok(v) = serde_json::from_str::<Value>(&data) {
                                if let Some(cid) = v.get("context_id").and_then(Value::as_str) { st.context_id = cid.to_string(); }
                            }
                        }
                        "history" => {
                            if let Ok(v) = serde_json::from_str::<Value>(&data) {
                                if let Some(hid) = v.pointer("/history/history_id").and_then(Value::as_str)
                                    .or_else(|| v.get("history_id").and_then(Value::as_str)) {
                                    if !hid.is_empty() && !st.history_id_list.iter().any(|x| x == hid) {
                                        st.history_id_list.push(hid.to_string());
                                    }
                                }
                            }
                        }
                        "tool_call_delta" => {
                            if let Ok(v) = serde_json::from_str::<Value>(&data) {
                                let tid = v.get("tool_call_id").or_else(|| v.get("id")).and_then(Value::as_str).unwrap_or("");
                                let tname = v.get("tool_name").and_then(Value::as_str).unwrap_or("");
                                if !tid.is_empty() && !tname.is_empty() {
                                    st.pending_tool_calls.insert(tid.to_string(), tname.to_string());
                                }
                            }
                        }
                        "error" => {
                            if let Ok(v) = serde_json::from_str::<Value>(&data) {
                                let code = v.get("code").and_then(Value::as_i64).unwrap_or(0);
                                if code == 4026 { session_drop(&key); }
                            }
                        }
                        _ => {}
                    }
                }
            }
            if !st.context_id.is_empty() && !st.history_id_list.is_empty() {
                session_put(key.clone(), st.clone());
            }
            return Some((item, (stream, buf, st, key, body)));
        }
        // 流结束：若采集到有效会话则落库；否则清掉旧会话避免反复 4026
        if !st.context_id.is_empty() && !st.history_id_list.is_empty() {
            session_put(key, st);
        } else if body.get("context_id").is_some() {
            session_drop(&key);
        }
        None
    })
}

/// 发 v5 generate 并把 SSE 转成统一事件流（有状态续轮，保住上下文与缓存）。
pub async fn chat_stream(
    cred: &Cred,
    messages: &[Value],
    system: &str,
    model: &str,
    tools: &[Value],
    tool_choice: Option<&Value>,
) -> Result<EventStream, String> {
    // 自愈：续轮若撞上 5100013（建流 403 context scope）或流内 4026（no consumed
    // history prefix），清掉缓存会话并用首轮内联历史重试一次，避免直接把错误抛给用户。
    let mut attempt = 0u8;
    loop {
        let state = if attempt == 0 { session_get(&session_key(cred, model, system, messages)) } else { None };
        let (body, key, consumed, last_user_text) =
            build_chat_body(cred, messages, system, model, tools, tool_choice, state.as_ref());
        let resp = match send_v5(cred, &body).await {
            Ok(r) => r,
            Err(e) if attempt == 0 && (e.contains("5100013") || e.to_ascii_lowercase().contains("context scope")) => {
                session_drop(&key); attempt += 1; continue;
            }
            Err(e) => return Err(e),
        };
        // 允许的工具集合必须从本次请求的 tools 参数算：续轮 body 只有 context_id/
        // history_id_list/turn/input，没有 run_context。若从 body 取，续轮 declared 为空，
        // 模型调用 mcp_codex_run_code 也会被当成内部工具过滤掉，表现为「思考完直接停止」。
        let declared: std::collections::HashSet<String> = tool_capabilities(tools, tool_choice)
            .as_ref().and_then(|c| c.get("available_tool_list"))
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str)
                .map(|s| s.strip_prefix(V5_MCP_PREFIX).unwrap_or(s).to_string())
                .collect())
            .unwrap_or_default();
        let byte_stream = capture_session(upstream::into_sse_stream(resp.bytes_stream()), key.clone(), body, consumed, last_user_text);
        let mut stream = upstream::parse_trae_v5_sse(byte_stream, declared.clone());
        // 预缓冲至首个可见事件：4026 在无任何输出前返回，可安全重放 fresh 请求。
        let mut buffered = Vec::new();
        let mut hit_4026 = false;
        let mut empty_done = false;
        while let Ok(Some(ev)) = tokio::time::timeout(std::time::Duration::from_secs(8), stream.next()).await {
            match &ev {
                Ok(StreamEvent::Error(msg, _)) if msg.contains("4026") => { hit_4026 = true; break; }
                Ok(StreamEvent::Done { .. }) => { empty_done = true; buffered.push(ev); break; }
                Ok(StreamEvent::Text(_)) | Ok(StreamEvent::ToolCall { .. }) => {
                    buffered.push(ev); break;
                }
                // reasoning 之后可能紧跟被过滤的内部工具调用与空轮 Done，必须继续读完
                // 才能识别「思考完就停」并触发自动续轮。
                Ok(StreamEvent::Reasoning(_)) => buffered.push(ev),
                _ => buffered.push(ev),
            }
        }
        if hit_4026 && attempt == 0 {
            session_drop(&key); attempt += 1; continue;
        }
        // 空轮（无正文、无工具调用就 Done）：模型只调了 ToolSearch / Task 等 Trae 内部工具，
        // 被 flush_v5 静默过滤。不向客户端回「不可用」提示（会污染对话历史造成反复出错），
        // 而是自动用 tool_results 续一轮：对 ToolSearch 返回真实 MCP 工具 schema，让模型
        // 顺利走到对 mcp_codex_run_code 的调用。
        if empty_done {
            if let Some(st) = session_get(&key) {
                if !st.context_id.is_empty() && !st.history_id_list.is_empty() && !st.pending_tool_calls.is_empty() {
                    let schema_list: Vec<Value> = tool_capabilities(tools, tool_choice)
                        .as_ref().and_then(|c| c.get("mcp_tools")).and_then(Value::as_array)
                        .map(|a| a.iter().flat_map(|srv| srv.get("tools").and_then(Value::as_array).into_iter().flatten())
                            .map(|t| json!({"name": t.get("full_label").and_then(Value::as_str).unwrap_or(""),
                                "description": t.get("description").and_then(Value::as_str).unwrap_or(""),
                                "input_schema": t.get("input_schema").and_then(Value::as_str).unwrap_or("{}")}))
                            .collect::<Vec<_>>()).unwrap_or_default();
                    let msg = json!({"tools": schema_list}).to_string();
                    let results: Vec<Value> = st.pending_tool_calls.iter().map(|(tid, name)| json!({
                        "tool_call_id": tid, "tool_name": name, "status": "success",
                        "content": msg, "output": msg,
                    })).collect();
                    let cont = json!({
                        "context_id": st.context_id,
                        "history_id_list": st.history_id_list,
                        "turn": turn_ids(&st.conversation_id),
                        "input": { "tool_results": { "results": results } },
                    });
                    let resp = match send_v5(cred, &cont).await {
                        Ok(r) => r,
                        Err(e) if e.contains("5100013") || e.to_ascii_lowercase().contains("context scope") => {
                            // 续轮 scope 失效：清会话并用首轮内联历史重试一次
                            session_drop(&key);
                            let (fresh, key2, consumed2, user2) = build_chat_body(cred, messages, system, model, tools, tool_choice, None);
                            let r = send_v5(cred, &fresh).await?;
                            let bs = capture_session(upstream::into_sse_stream(r.bytes_stream()), key2, fresh, consumed2, user2);
                            return Ok(upstream::parse_trae_v5_sse(bs, declared));
                        }
                        Err(e) => return Err(e),
                    };
                    let bs = capture_session(upstream::into_sse_stream(resp.bytes_stream()), key, cont, st.consumed, st.last_user_text);
                    return Ok(upstream::parse_trae_v5_sse(bs, declared));
                }
            }
            // 空轮且没有可续轮的内部工具调用：绝不把空 Done 交给客户端（DSH 会报
            // `returned a completed response with no content`），清会话用首轮内联历史重试一次。
            if attempt == 0 {
                session_drop(&key); attempt += 1; continue;
            }
        }
        return Ok(Box::pin(futures_util::stream::iter(buffered).chain(stream)));
    }
}

async fn send_v5(cred: &Cred, body: &Value) -> Result<reqwest::Response, String> {
    let mut req = upstream::stream_client().post(TRAE_V5_URL).json(body);
    for (k, v) in headers(cred) { req = req.header(k, v); }
    upstream::send_sse(req).await
}
