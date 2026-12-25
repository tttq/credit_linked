//! Trae CN「SOLO agent-v3 任务」通道 —— 桌面端主协议。
//!
//! 背景（2026-12 实测）：`POST {chat}/api/agent/v3/llm_utils_chat`（辅助通道）会按账号
//! 返回 `event:error {code:4011}`，而同一 token 走官方 agent 任务
//! `POST {billing}/api/agent/v3/create_agent_task` 仍能正常出字。因此：
//! - 平时仍走 `llm_utils_chat`（轻、快、兼容多模态 URL 图片）；
//! - 一旦该账号在**尚未产出内容前**收到 4011，本模块接替（同一请求内切主通道），
//!   并给该账号打 1 小时「优先主通道」标记，避免每次都先撞一次 4011。
//!
//! 线格式（对齐 Trae 客户端抓包 / trae2api-hub 的 `trae_agent_v3.py`）：
//! - 请求体 AES-256-GCM 封包：客户端内置 key 的前 8 字节与随机 salt 异或，
//!   12 字节 nonce，`x-requested-at`（unix 秒）作为 AAD，
//!   最终 body = base64(nonce ‖ ciphertext ‖ tag)，salt 以 hex 放 `x-request-pin`；
//! - 对话压成一段 `user_input` 文本，system 进 `raw_rules`（always_apply），
//!   工具作为名为 `client` 的 MCP server 下发，模型回调 `run_mcp`；
//! - 事件流：`thought`（thought=正文，reasoning_content=思考）、`tool_call`、
//!   `token_usage`、`turn_completion`、`error`。
//!
//! 企业租户/国际站不走本通道（其 host 与账号体系不同），维持原辅助通道。

use base64::Engine as _;
use credit_core::adapters::Cred;
use credit_core::crypto::aes_gcm::gcm_seal;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::upstream::{self, EventStream, StreamEvent};

/// 主通道路径（CN 消费级账号）
pub const TRAE_AGENT_PATH: &str = "/api/agent/v3/create_agent_task";
/// CN 计费/agent host（与 chat host `trae-api-cn.mchost.guru` 不同）
pub const TRAE_CN_BILLING_BASE: &str = "https://api5-normal.mchost.guru";
/// 官方客户端内置封包 key（32B hex）
const TRAE_AGENT_KEY_HEX: &str = "6195f24ca4d430f8a4833de7db8dac37d148a084e7464a351ffa68585c16b955";
/// 主通道客户端版本（抓包对齐；服务端按它决定可用模型）
const V3_CLIENT_VERSION: &str = "3.4.38";
const V3_CLIENT_CODE: &str = "20261124";
/// 优先主通道标记的有效期
const PREFER_TTL: Duration = Duration::from_secs(3600);

fn prefer_map() -> &'static Mutex<HashMap<String, Instant>> {
    static M: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 该账号是否已在「优先主通道」窗口内（此前主通道成功过，且未过期）。
pub fn prefers_agent(cred: &Cred) -> bool {
    let key = format!("{}:{}", cred.provider, cred.uid);
    let mut m = prefer_map().lock().unwrap_or_else(|e| e.into_inner());
    match m.get(&key) {
        Some(at) if *at > Instant::now() => true,
        Some(_) => {
            m.remove(&key);
            false
        }
        None => false,
    }
}

/// 主通道成功产出内容后，1 小时内该账号优先走主通道。
pub fn mark_agent_ok(cred: &Cred) {
    let key = format!("{}:{}", cred.provider, cred.uid);
    prefer_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key, Instant::now() + PREFER_TTL);
}

/// 请求里是否含图片：图片要先把二进制上传到 Trae 资源库，MVP 暂不支持，
/// 这类请求继续走辅助通道（4011 时由换号/冷却兜底）。
pub fn messages_supported(messages: &[Value]) -> bool {
    !messages.iter().any(|m| content_has_image(m.get("content")))
}

fn content_has_image(content: Option<&Value>) -> bool {
    match content {
        Some(Value::Array(parts)) => parts.iter().any(|p| {
            let ty = p.get("type").and_then(Value::as_str).unwrap_or("");
            matches!(ty, "image_url" | "image" | "input_image") || p.get("image_url").is_some()
        }),
        _ => false,
    }
}

/// 文本抽取：兼容 string / [{type:text,text}] / {text}。
fn part_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts.iter().map(part_text).filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n"),
        Value::Object(o) => o
            .get("text")
            .or_else(|| o.get("content"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        _ => String::new(),
    }
}

/// OpenAI messages → agent 任务的一段 prompt + system。
/// 图片请求已在 [`messages_supported`] 拦掉，这里只处理文本与工具调用记录。
pub fn flatten(messages: &[Value]) -> Option<(String, String)> {
    let mut blocks: Vec<String> = Vec::new();
    let mut system: Vec<String> = Vec::new();
    for m in messages {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("user").to_ascii_lowercase();
        let text = part_text(m.get("content").unwrap_or(&Value::Null));
        match role.as_str() {
            "system" | "developer" => {
                if !text.trim().is_empty() {
                    system.push(text);
                }
            }
            "user" => blocks.push(format!("User: {text}")),
            "assistant" => {
                let mut out = if text.is_empty() { "Assistant:".to_string() } else { format!("Assistant: {text}") };
                if let Some(calls) = m.get("tool_calls").and_then(Value::as_array) {
                    for c in calls {
                        let name = c.pointer("/function/name").and_then(Value::as_str).unwrap_or("");
                        let args = c.pointer("/function/arguments").cloned().unwrap_or(Value::Null);
                        let args = if let Some(s) = args.as_str() { s.to_string() } else { args.to_string() };
                        let id = c.get("id").and_then(Value::as_str).unwrap_or("");
                        out.push_str(&format!("\n[Assistant called tool {name} (call_id={id}) with arguments: {args}]"));
                    }
                }
                blocks.push(out);
            }
            "tool" | "function" => {
                let id = m.get("tool_call_id").and_then(Value::as_str).unwrap_or("");
                let name = m.get("name").and_then(Value::as_str).unwrap_or("");
                blocks.push(format!("Tool result (call_id={id}{}):\n{text}", if name.is_empty() { String::new() } else { format!(", name={name}") }));
            }
            other => blocks.push(format!("{other}: {text}")),
        }
    }
    if blocks.is_empty() {
        return None;
    }
    Some((blocks.join("\n\n"), system.join("\n\n")))
}

/// 请求声明的工具（函数体），处理 tool_choice=none / 指定函数。
fn offered_tools(tools: &[Value], tool_choice: Option<&Value>) -> Vec<Value> {
    if matches!(tool_choice, Some(Value::String(s)) if s == "none") {
        return Vec::new();
    }
    let only = match tool_choice {
        Some(Value::String(s)) if !matches!(s.as_str(), "auto" | "required" | "any" | "") => Some(s.clone()),
        Some(Value::Object(o)) => o
            .get("function")
            .and_then(|f| f.get("name"))
            .or_else(|| o.get("name"))
            .and_then(Value::as_str)
            .map(str::to_string),
        _ => None,
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for t in tools {
        let f = t.get("function").unwrap_or(t);
        let name = f.get("name").and_then(Value::as_str).unwrap_or("").trim().to_string();
        if name.is_empty() || !seen.insert(name.clone()) {
            continue;
        }
        if let Some(only) = &only {
            if &name != only {
                continue;
            }
        }
        out.push(f.clone());
    }
    out
}

/// 工具 → agent 的 MCP server "client"；返回 (mcp_tool_list, mcp_tool_name, 名字列表)。
fn tools_of(tools: &[Value], tool_choice: Option<&Value>) -> (Value, Value, Vec<String>) {
    let offered = offered_tools(tools, tool_choice);
    if offered.is_empty() {
        return (json!([]), json!({}), Vec::new());
    }
    let mut list = Vec::new();
    let mut names = Vec::new();
    for f in &offered {
        let name = f.get("name").and_then(Value::as_str).unwrap_or("").to_string();
        let schema = f.get("parameters").cloned().unwrap_or_else(|| json!({"type":"object","properties":{}}));
        let schema = if schema.is_string() { schema.as_str().unwrap_or("{}").to_string() } else { schema.to_string() };
        names.push(name.clone());
        list.push(json!({
            "name": name,
            "full_label": format!("client_{name}"),
            "description": f.get("description").and_then(Value::as_str).unwrap_or(""),
            "input_schema": schema,
        }));
    }
    (
        json!([{ "server_name": "client", "defer_loading_server_name": "client", "tools": list }]),
        json!({ "client": names }),
        names,
    )
}

fn tool_note(names: &[String]) -> String {
    if names.is_empty() {
        return String::new();
    }
    format!(
        "Available tools: {}.\nOnly these can be run in this conversation. Call one through run_mcp, with server_name \"client\" and tool_name exactly as written here. A call to any other name fails, even if an earlier turn made one.",
        names.join(", ")
    )
}

/// render_context.variables（对齐客户端）：保留会影响 agent 行为/提示词的字段，
/// 终端与工作区相关字段给空值（网关没有 IDE 工作区）。
fn variables_of(cred: &Cred, model: &str, prompt: &str, system: &str) -> Value {
    json!({
        "agent_name": "Agent", "agent_type": "solo_agent", "is_solo_mode": true,
        "is_in_chat_mode": false, "is_in_plan_v2": true, "finish_tool_name": "finish",
        "response_can_be_text": true, "native_function_call": true, "is_auto_mode": false,
        "powered_by": model, "date": "", "current_time": "", "user_timezone": "Asia/Shanghai",
        "workspace_folder": "", "workspace_folders": "", "workspace_rule": "", "global_rule": "",
        "left_turns": null, "enable_multi_agent_reader": false, "sub_agents": null,
        "parent_agent_instruction": null, "user_auto_run_prompt": null,
        "custom_agent_prompt": if system.is_empty() { Value::Null } else { json!(system) },
        "system_type": "Windows", "locale": "zh-cn", "language_settings": "zh-cn",
        "environment_context": "", "os_version": "Windows 11 Pro", "available_commands": null,
        "actived_environments": "", "supported_environments": "", "init_env_enabled": "true",
        "has_terminal_info": false, "max_terminals_count": 5, "available_terminals_count": 0,
        "available_terminals": "", "terminal_shell_type": "powershell7+",
        "memory_info": null, "project_chat_memory_folder": "", "chat_memory_folder": "",
        "project_id_for_chat_memory": "", "enable_chat_memory_with_history": false,
        "enable_todo_list": true, "empty_todo_list": true, "current_filename": "", "brand": "Trae",
        "hash_workspace": false, "hash_code": 0, "hash_file": 0, "hash_folder": 0,
        "is_command": false, "identifier": "", "is_inline_chat": false, "badge_clickable": true,
        "workspace_path": "", "file_path": null, "is_workspace_folder_changed": false,
        "is_worktree": false, "home_dir": "",
        "unique_user_id": cred.meta.get("deviceId").and_then(Value::as_str).unwrap_or(&cred.uid),
        "workspace_id": "", "user_data_dir": "", "skills_dir": null, "vm_session_base_dir": null,
        "work_dir": null, "upload_dir": null, "design_libraries_dir": null,
        "enable_terminal_tool": null, "enable_plan_mode": null, "language": "",
        "raw_input": prompt, "input": prompt, "doc_type": "", "sandbox_mode_enabled": "true",
        "sandbox_filesystem_config": "", "sandbox_network_config": null,
        "ralph_loop_context": null, "is_scheduled_task": null,
    })
}

/// 构造 agent-v3 任务请求体（未封包）。返回 None 表示该请求不适合走主通道。
pub fn build_body(
    cred: &Cred,
    model: &str,
    messages: &[Value],
    system: &str,
    tools: &[Value],
    tool_choice: Option<&Value>,
    reasoning_effort: Option<&str>,
) -> Option<Value> {
    if !messages_supported(messages) {
        return None;
    }
    let (prompt, sys) = flatten(messages)?;
    // system 单独参数与 messages 里的 system 合并（去重空段）
    let sys = if system.trim().is_empty() { sys } else if sys.is_empty() { system.to_string() } else { format!("{system}\n\n{sys}") };
    let (mcp_list, mcp_names, tool_names) = tools_of(tools, tool_choice);
    let prompt = [prompt, tool_note(&tool_names)].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n\n");
    let query = json!([{ "type": "text", "data": { "content": prompt } }]).to_string();
    let device_id = cred.meta.get("deviceId").and_then(Value::as_str).unwrap_or("");
    let mut body = json!({
        "agent_id": null, "tunnel_id": null, "is_custom_model": false, "provider": "",
        "conversation_id": uuid::Uuid::new_v4().to_string(),
        "session_id": uuid::Uuid::new_v4().simple().to_string()[..24],
        "user_id": cred.uid,
        "device_id": device_id,
        "ide_version": V3_CLIENT_VERSION, "plugin_channel": "stable_cn",
        "agent_type": "solo_agent", "function": "solo_agent",
        "config_name": model, "model_name": model, "config_source": 1,
        "agent_version": "v3", "mode_type": 2, "is_solo_mode": true,
        "session_type": "side_chat", "permission_profile_id": "auto_approval",
        "extra": { "auth_token": cred.token, "user_scope": "marscode" },
        "query": query,
        "user_input": {
            "id": uuid::Uuid::new_v4().simple().to_string()[..24],
            "messages": [{ "type": "text", "text_content": prompt }],
            "query": query,
        },
        "history_id_list": [], "missing_history": null, "available_tool_list": [],
        "mcp_tool_list": mcp_list, "mcp_tool_name": mcp_names,
        "render_context": {
            "variables": variables_of(cred, model, &prompt, &sys).to_string(),
            "references": {},
        },
        "request_seq": 1, "queue_id": null, "custom_agent_list": [], "custom_subagent_info": {},
        "extra_config": {
            "disable_parallel_agent": true, "enable_todo_list": true, "enable_core_memory": false,
            "enable_ask_user_question_tool_user_config": true, "enable_init_command_user_config": false,
            "enable_chat_memory_user_config": false, "enable_cloud_memory_client_config": false,
            "disable_exit_plan_mode_tool": true, "visible_session_ids": null, "hooks_configured": false,
        },
        "skill_list": [], "skill_list_changed": false, "access_type": 0,
        "is_remote_req": false, "mcp_folder_base_path": "",
        "enable_decouple_model_extra_config": true, "history_message_limit": 600,
        "raw_rules": [],
    });
    if !sys.trim().is_empty() {
        body["raw_rules"] = json!([{ "file_path": "SYSTEM_INSTRUCTIONS.md", "content": sys, "rule_type": "always_apply" }]);
    }
    if let Some(effort) = reasoning_effort.filter(|s| !s.trim().is_empty()) {
        body["reasoning_effort_level"] = json!(effort);
    }
    Some(body)
}

/// 封包：返回 (base64 body, pin hex, requested_at)。
pub fn seal(plain: &str) -> Result<(String, String, String), String> {
    use rand::RngCore;
    let mut key = hex_decode(TRAE_AGENT_KEY_HEX).ok_or("agent key 不是合法 hex")?;
    let mut salt = [0u8; 8];
    let mut nonce = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut salt);
    rand::thread_rng().fill_bytes(&mut nonce);
    for i in 0..8 {
        key[i] ^= salt[i];
    }
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .to_string();
    let ct = gcm_seal(&key, &nonce, plain.as_bytes(), at.as_bytes())?;
    let mut out = Vec::with_capacity(12 + ct.len());
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct);
    Ok((
        base64::engine::general_purpose::STANDARD.encode(out),
        hex_encode(&salt),
        at,
    ))
}

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok()).collect()
}

fn hex_encode(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// 主通道请求头（对齐客户端 v3 头集；封包头只在有 sealed 时发）。
pub fn headers(cred: &Cred, pin: &str, at: &str) -> Vec<(String, String)> {
    let trace = uuid::Uuid::new_v4().simple().to_string();
    let span = &uuid::Uuid::new_v4().simple().to_string()[..16];
    let device_id = cred.meta.get("deviceId").and_then(Value::as_str).unwrap_or("");
    let machine_id = cred.meta.get("machineId").and_then(Value::as_str).unwrap_or("");
    let os_name = cred.meta.get("osName").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
    let device_type = match os_name.as_str() {
        "darwin" | "macos" | "mac" => "mac",
        "linux" => "linux",
        _ => "windows",
    };
    let os_version = cred.meta.get("osVersion").and_then(Value::as_str).unwrap_or("Windows 11 Pro");
    vec![
        ("Content-Type".into(), "application/json".into()),
        ("Accept".into(), "text/event-stream".into()),
        ("User-Agent".into(), "TraeClient/TTNet".into()),
        ("Authorization".into(), format!("Cloud-IDE-JWT {}", cred.token)),
        ("X-Cloudide-Token".into(), cred.token.clone()),
        ("X-Ide-Token".into(), cred.token.clone()),
        ("X-Uid".into(), cred.uid.clone()),
        ("X-App-Id".into(), crate::protocol::TRAE_APP_ID.into()),
        ("App-Version".into(), V3_CLIENT_VERSION.into()),
        ("X-App-Version".into(), V3_CLIENT_VERSION.into()),
        ("X-Ide-Version".into(), V3_CLIENT_VERSION.into()),
        ("X-Ide-Version-Code".into(), V3_CLIENT_CODE.into()),
        ("X-App-Version-Code".into(), V3_CLIENT_CODE.into()),
        ("X-Ide-Version-Type".into(), "stable".into()),
        ("X-Plugin-Channel".into(), "stable_cn".into()),
        ("Package-Type".into(), "stable_cn".into()),
        ("X-Device-Id".into(), device_id.into()),
        ("X-Machine-Id".into(), machine_id.into()),
        ("X-Device-Type".into(), device_type.into()),
        ("X-Device-Cpu".into(), "Apple M1".into()),
        ("X-OS-Version".into(), os_version.into()),
        ("X-Device-Brand".into(), "PC".into()),
        ("Request-Traffic-Type".into(), "prod".into()),
        ("X-User-Region".into(), "CN".into()),
        ("X-Harness".into(), "1".into()),
        ("X-Bridge-Transport".into(), "aha".into()),
        ("X-Agent-Host-Type".into(), "0".into()),
        ("X-Lgw-Req-Sdk-Type".into(), "3".into()),
        ("X-Custom-Trace-Id".into(), trace.clone()),
        ("Traceparent".into(), format!("00-{trace}-{span}-01")),
        ("X-Flow-Traceparent".into(), format!("04-{trace}-{span}-01")),
        ("X-Request-Id".into(), format!("req_{}", uuid::Uuid::new_v4())),
        ("X-Trae-Request-Id".into(), uuid::Uuid::new_v4().to_string()),
        ("X-Request-Pin".into(), pin.into()),
        ("X-Requested-At".into(), at.into()),
        ("X-Requested-At-Ms".into(), chrono_millis().to_string()),
    ]
}

fn chrono_millis() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

/// 发起主通道任务，返回统一事件流。仅 CN 消费级账号调用。
pub async fn task_stream(cred: &Cred, body: &Value) -> Result<EventStream, String> {
    let plain = body.to_string();
    let (sealed, pin, at) = seal(&plain)?;
    let url = format!("{TRAE_CN_BILLING_BASE}{TRAE_AGENT_PATH}");
    let mut req = upstream::stream_client().post(&url).body(sealed);
    for (k, v) in headers(cred, &pin, &at) {
        req = req.header(k, v);
    }
    let resp = upstream::send_sse(req).await?;
    let declared: HashSet<String> = body
        .pointer("/mcp_tool_name/client")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    Ok(upstream::parse_trae_agent_sse(
        upstream::into_sse_stream(resp.bytes_stream()),
        declared,
    ))
}

pub type AgentStreamFut = std::pin::Pin<Box<dyn std::future::Future<Output = Result<EventStream, String>> + Send>>;

/// 辅助通道 → 主通道的**同请求内切换**。
///
/// 只有当辅助通道在「尚未产出任何内容」前返回 4011 时才切换：此时重放语义安全，
/// 用户不会看到半截内容 + 重复开头。主通道自己拒绝（同样 4011/额度/登录类）时，
/// 原 4011 照旧交给上层做冷却与换号；主通道若给出自己的业务码（如 4001），
/// 则把该业务码原样交给上层（不再谎报限流）。
pub fn with_agent_fallback<F>(helper: EventStream, cred: Cred, make_agent: F) -> EventStream
where
    F: Fn() -> AgentStreamFut + Send + 'static,
{
    use futures_util::StreamExt;

    struct St {
        cur: Option<EventStream>,
        pending: Option<AgentStreamFut>,
        make: Option<Box<dyn Fn() -> AgentStreamFut + Send>>,
        /// 已向客户端产出过内容（含思考/工具/用量）→ 不能再切通道
        produced: bool,
        /// 已切到主通道
        switched: bool,
        /// 主通道已开始（用于成功标记）
        agent_started: bool,
        /// 主通道已给出自己的错误（不再补发原 4011）
        agent_error: bool,
        /// 辅助通道的原始 4011 文案（主通道建流失败时回退）
        original: Option<String>,
        cred: Cred,
    }

    let st = St {
        cur: Some(helper),
        pending: None,
        make: Some(Box::new(make_agent)),
        produced: false,
        switched: false,
        agent_started: false,
        agent_error: false,
        original: None,
        cred,
    };

    Box::pin(futures_util::stream::unfold(st, |mut st| async move {
        loop {
            if let Some(fut) = st.pending.take() {
                match fut.await {
                    Ok(s) => {
                        st.cur = Some(s);
                        st.switched = true;
                        st.agent_started = true;
                        continue;
                    }
                    Err(e) => {
                        // 主通道建流失败：把原始 4011 还给上层（冷却/换号），并附上原因
                        let msg = st
                            .original
                            .take()
                            .map(|m| format!("{m}（主通道建流失败：{e}）"))
                            .unwrap_or(e);
                        st.cur = None;
                        return Some((Ok(StreamEvent::Error(msg, "4011".into())), st));
                    }
                }
            }
            let Some(cur) = st.cur.as_mut() else {
                // 主通道空流：若从未产出也从未报错，补发原始 4011
                if st.agent_started && !st.produced && !st.agent_error {
                    if let Some(msg) = st.original.take() {
                        return Some((Ok(StreamEvent::Error(msg, "4011".into())), st));
                    }
                }
                return None;
            };
            match cur.next().await {
                Some(Ok(ev)) => {
                    // 切换判定：仅在未产出内容前，且是辅助通道的 4011
                    if !st.produced && !st.switched {
                        if let StreamEvent::Error(msg, code) = &ev {
                            if code == "4011" || msg.contains("4011") {
                                st.original = Some(msg.clone());
                                st.cur = None;
                                st.pending = st.make.take().map(|f| f());
                                if st.pending.is_none() {
                                    // 没有可用的主通道请求（如图片/构造失败）：原样透传
                                    st.cur = Some(Box::pin(futures_util::stream::iter(vec![Ok(StreamEvent::Error(msg.clone(), code.clone()))])));
                                }
                                continue;
                            }
                        }
                    }
                    if matches!(
                        ev,
                        StreamEvent::Text(_) | StreamEvent::Reasoning(_) | StreamEvent::ToolCall { .. } | StreamEvent::Usage { .. } | StreamEvent::Done { .. }
                    ) {
                        st.produced = true;
                    }
                    if st.agent_started {
                        if matches!(ev, StreamEvent::Error(_, _)) {
                            st.agent_error = true;
                        } else {
                            // 主通道确实在出内容：给账号打 1 小时优先标记
                            mark_agent_ok(&st.cred);
                        }
                    }
                    return Some((Ok(ev), st));
                }
                Some(Err(msg)) => {
                    st.cur = None;
                    return Some((Err(msg), st));
                }
                None => {
                    st.cur = None;
                }
            }
        }
    }))
}

/// 便捷封装：按凭据/请求构造主通道请求体；不适合（含图片）时返回 None。
pub fn agent_request(
    cred: &Cred,
    model: &str,
    messages: &[Value],
    system: &str,
    tools: &[Value],
    tool_choice: Option<&Value>,
    effort: Option<&str>,
) -> Option<Value> {
    build_body(cred, model, messages, system, tools, tool_choice, effort)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_round_trip_uses_at_as_aad() {
        use credit_core::crypto::aes_gcm::gcm_decrypt;
        let (b64, pin, at) = seal("{\"hello\":1}").expect("seal");
        let key0 = hex_decode(TRAE_AGENT_KEY_HEX).unwrap();
        let salt = hex_decode(&pin).unwrap();
        let mut key = key0.clone();
        for i in 0..8 {
            key[i] ^= salt[i];
        }
        let blob = base64::engine::general_purpose::STANDARD.decode(b64).unwrap();
        assert!(blob.len() > 12 + 16);
        let pt = gcm_decrypt(&key, &blob[..12], &blob[12..], at.as_bytes()).expect("unseal");
        assert_eq!(String::from_utf8(pt).unwrap(), "{\"hello\":1}");
    }

    #[test]
    fn flatten_merges_system_and_keeps_tool_turns() {
        let msgs = vec![
            json!({"role":"system","content":"be nice"}),
            json!({"role":"user","content":"hi"}),
            json!({"role":"assistant","content":"","tool_calls":[{"id":"c1","function":{"name":"read","arguments":"{\"p\":1}"}}]}),
            json!({"role":"tool","tool_call_id":"c1","name":"read","content":"ok"}),
        ];
        let (prompt, sys) = flatten(&msgs).unwrap();
        assert_eq!(sys, "be nice");
        assert!(prompt.contains("User: hi"));
        assert!(prompt.contains("called tool read"));
        assert!(prompt.contains("Tool result (call_id=c1, name=read)"));
    }

    #[test]
    fn image_turns_stay_on_helper_channel() {
        let msgs = vec![json!({"role":"user","content":[{"type":"image_url","image_url":{"url":"data:image/png;base64,AA"}}]})];
        assert!(!messages_supported(&msgs));
        assert!(build_body(&Cred::default(), "m", &msgs, "", &[], None, None).is_none());
    }

    #[test]
    fn tools_go_as_client_mcp_server() {
        let tools = vec![json!({"type":"function","function":{"name":"read","description":"r","parameters":{"type":"object","properties":{"p":{"type":"string"}}}}})];
        let (list, names, order) = tools_of(&tools, None);
        assert_eq!(names["client"][0], "read");
        assert_eq!(order, vec!["read".to_string()]);
        assert_eq!(list[0]["server_name"], "client");
        assert_eq!(list[0]["tools"][0]["full_label"], "client_read");
    }

    #[tokio::test]
    async fn helper_4011_switches_to_agent_in_the_same_request() {
        use futures_util::StreamExt;
        let helper: EventStream = Box::pin(futures_util::stream::iter(vec![
            Ok(StreamEvent::Error("该账号被 Trae 辅助接口限流（4011） [error:4011]".into(), "4011".into())),
            Ok(StreamEvent::Done { finish: "stop".into() }),
        ]));
        let mut cred = Cred::default();
        cred.provider = "trae".into();
        cred.uid = "switch-test".into();
        let out = with_agent_fallback(helper, cred, || {
            Box::pin(async {
                Ok(Box::pin(futures_util::stream::iter(vec![
                    Ok(StreamEvent::Text("pong".into())),
                    Ok(StreamEvent::Done { finish: "stop".into() }),
                ])) as EventStream)
            })
        });
        let evs: Vec<_> = out.collect().await;
        assert!(matches!(&evs[0], Ok(StreamEvent::Text(t)) if t == "pong"), "4011 后应切主通道并直接出字: {evs:?}");
        assert_eq!(evs.len(), 2);
    }

    #[tokio::test]
    async fn agent_refusal_keeps_its_own_code() {
        use futures_util::StreamExt;
        let helper: EventStream = Box::pin(futures_util::stream::iter(vec![Ok(StreamEvent::Error(
            "辅助通道限流（4011）".into(),
            "4011".into(),
        ))]));
        let mut cred = Cred::default();
        cred.provider = "trae".into();
        cred.uid = "switch-refusal".into();
        let out = with_agent_fallback(helper, cred, || {
            Box::pin(async {
                Ok(Box::pin(futures_util::stream::iter(vec![Ok(StreamEvent::Error(
                    "主通道：模型配置不接受（4001）".into(),
                    "4001".into(),
                ))])) as EventStream)
            })
        });
        let evs: Vec<_> = out.collect().await;
        assert_eq!(evs.len(), 1, "只应保留主通道自己的拒绝: {evs:?}");
        match &evs[0] {
            Ok(StreamEvent::Error(msg, code)) => {
                assert_eq!(code, "4001");
                assert!(msg.contains("4001"));
            }
            other => panic!("期望 Error，得到 {other:?}"),
        }
    }

    #[tokio::test]
    async fn agent_build_failure_returns_original_4011_for_account_rotation() {
        use futures_util::StreamExt;
        let helper: EventStream = Box::pin(futures_util::stream::iter(vec![Ok(StreamEvent::Error(
            "辅助通道限流（4011）".into(),
            "4011".into(),
        ))]));
        let mut cred = Cred::default();
        cred.provider = "trae".into();
        cred.uid = "switch-fail".into();
        let out = with_agent_fallback(helper, cred, || {
            Box::pin(async { Err("connect timeout".to_string()) })
        });
        let evs: Vec<_> = out.collect().await;
        match &evs[0] {
            Ok(StreamEvent::Error(msg, code)) => {
                assert_eq!(code, "4011");
                assert!(msg.contains("主通道建流失败"));
            }
            other => panic!("期望回退后的 4011，得到 {other:?}"),
        }
    }

    #[test]
    fn prefer_window_opens_and_expires() {
        let mut cred = Cred::default();
        cred.provider = "trae".into();
        cred.uid = "u-pref".into();
        assert!(!prefers_agent(&cred));
        mark_agent_ok(&cred);
        assert!(prefers_agent(&cred));
    }
}