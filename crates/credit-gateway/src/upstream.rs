//! 上游调用层：模型目录抓取 + chat SSE 流式转发。
//!
//! chat 一律流式（WorkBuddy 上游拒绝非流式，Trae SOLO 通道也是 stream-only），
//! 非流式响应由网关层聚合。SSE 解析用统一的"泵"结构：拉 chunk → 行缓冲 → 逐条吐事件。

use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_core::Stream;
use futures_util::StreamExt;
use serde_json::{json, Value};

use credit_core::adapters::Cred;
use credit_core::error::PlatformError;

use crate::protocol::*;

/// 上游 chat 产出的一条流事件
#[derive(Debug, Clone)]
pub enum StreamEvent {
    /// 正文文本增量
    Text(String),
    /// 思考/推理内容增量（reasoning_content）
    Reasoning(String),
    /// 工具调用增量（OpenAI `choices[].delta.tool_calls[]` 语义）
    ToolCall { index: u32, id: Option<String>, name: Option<String>, arguments: Option<String> },
    /// token 用量（input / output / total）
    Usage { input: u64, output: u64, total: Option<u64> },
    /// 流结束（finish_reason：stop / length / tool_calls …）
    Done { finish: String },
    /// 错误事件（消息, code）
    Error(String, String),
}

/// 平台无关的模型条目
#[derive(Debug, Clone, serde::Serialize)]
pub struct ModelInfo {
    pub id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credit_multiplier: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_images: Option<bool>,
}

/// 各平台统一的 chat 事件流类型（网关层消费）
pub type EventStream = std::pin::Pin<Box<dyn Stream<Item = Result<StreamEvent, String>> + Send>>;

/// 非流式请求客户端：整体超时 300s（普通 JSON 请求）
pub(crate) fn http_client() -> &'static reqwest::Client {
    static C: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    C.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(300))
            .connect_timeout(Duration::from_secs(20))
            .build()
            .expect("gateway http client")
    })
}

/// 流式（SSE）请求客户端：**不能用整体 timeout**——timeout 覆盖整个响应体读取，
/// 长回答/长时间思考会被拦腰截断（客户端表现为「只收到一点数据就断开」）。
/// 这里只限制连接与「两次读取之间的空闲」，长流可以有任意总时长。
pub(crate) fn stream_client() -> &'static reqwest::Client {
    static C: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    C.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(20))
            // 深度思考模型可能连续数分钟不吐字节；空闲超时给足余量避免长任务被拦腰掐断
            .read_timeout(Duration::from_secs(300))
            .build()
            .expect("gateway stream client")
    })
}

/// 字节流 → 统一 `Result<Bytes, String>`：让 SSE 泵不绑定具体 HTTP 客户端实现
pub(crate) fn into_sse_stream(
    stream: impl Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Send + 'static,
) -> std::pin::Pin<Box<dyn Stream<Item = Result<bytes::Bytes, String>> + Send>> {
    Box::pin(stream.map(|r| r.map_err(|e| e.to_string())))
}

/// 本机主机名（官方客户端在 infer-sse 请求里发 `Cosy-MachineHostname`）。
/// Windows 读 COMPUTERNAME，类 Unix 读 HOSTNAME；去掉非法 HTTP 头字符。
fn hostname() -> Result<String, ()> {
    let raw = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .map_err(|_| ())?;
    let clean: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '.' || *c == '_')
        .take(64)
        .collect();
    if clean.is_empty() { Err(()) } else { Ok(clean) }
}

/// 按字符截断到 n 个字符（超长补省略号；错误信息展示用）
fn truncate(s: &str, n: usize) -> String {
    // 按字符截断：按字节切片会在中文/emoji 边界 panic（panic 会中断整个响应）
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let t: String = s.chars().take(n).collect();
        format!("{t}…")
    }
}

/// 发送请求并校验 HTTP 2xx；非 2xx 读 body 截断后拼错误信息
pub(crate) async fn send_sse(req: reqwest::RequestBuilder) -> Result<reqwest::Response, String> {
    let resp = req.send().await.map_err(|e| format!("network: {e}"))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        let text = resp.text().await.unwrap_or_default();
        return Err(format!("upstream HTTP {status}: {}", truncate(&text, 400)));
    }
    Ok(resp)
}

// ============================ WorkBuddy ============================

/// WorkBuddy 模型目录：GET {chat_base}/v3/config
/// 模型清单去重收敛：同名变体只留一个；剔除实验/内部通道；客户端三档（fast/balanced/deep）必留。
fn dedupe_models(mut models: Vec<ModelInfo>) -> Vec<ModelInfo> {
    // 实验通道特征：id 含这些片段的直接剔除（它们是同一底层模型的内部变体）
    let variant_markers = ["-ctrl", "-exp", "exp1", "exp2", "preview-x", "-volc", "-lkeap", "-taiji", "-gf"];
    models.retain(|m| !variant_markers.iter().any(|k| m.id.contains(k)));
    // 同名去重（name 相同视为同一模型，保留 id 最短的——通常是"主干"版本）
    let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut out: Vec<ModelInfo> = Vec::new();
    for m in models {
        let key = m.name.to_lowercase();
        match seen.get(&key) {
            Some(&idx) => {
                if m.id.len() < out[idx].id.len() {
                    out[idx] = m;
                }
            }
            None => {
                seen.insert(key, out.len());
                out.push(m);
            }
        }
    }
    // 客户端三档置顶（fast/balanced/deep-model 若存在则排最前）
    let priority = ["fast-model", "balanced-model", "deep-model"];
    out.sort_by_key(|m| {
        priority.iter().position(|p| m.id == *p).unwrap_or(priority.len())
    });
    out
}

/// WorkBuddy 模型目录：GET {chat_base}/v3/config（code!=0 信封）；
/// 只保留 clients=cli 桶内的可用模型（剔除 disabled/auto 与缺窗口的）
pub async fn wb_fetch_models(cred: &Cred) -> Result<Vec<ModelInfo>, PlatformError> {
    let domain = cred.meta.get("domain").and_then(|d| d.as_str()).unwrap_or("");
    let global = wb_is_global(domain);
    let base = if global { wb_chat_base(domain) } else { WB_CN_CHAT_BASE };
    let url = format!("{base}/v3/config");
    let hs = wb_config_headers(&cred.token, &cred.uid, domain, global);
    let mut req = http_client().get(&url);
    for (k, v) in &hs {
        req = req.header(k, v);
    }
    let resp = req.send().await.map_err(|e| PlatformError::Network(e.to_string()))?;
    let status = resp.status().as_u16();
    let body: Value = resp.json().await.map_err(|e| PlatformError::Format(e.to_string()))?;
    if status != 200 {
        return Err(PlatformError::Format(format!("v3/config HTTP {status}")));
    }
    let code = body.get("code").and_then(|c| c.as_i64()).unwrap_or(-1);
    if code != 0 {
        return Err(PlatformError::business_of(&body));
    }
    let data = body.get("data").cloned().unwrap_or(Value::Null);
    let models = data.get("models").and_then(|m| m.as_array()).cloned().unwrap_or_default();
    let cli_ids: Option<std::collections::HashSet<String>> = data.get("agents").and_then(|a| a.as_array()).and_then(|agents| {
        agents.iter().find(|ag| ag.get("id").and_then(|i| i.as_str()) == Some("cli"))
            .and_then(|cli| cli.get("models"))
            .and_then(|m| m.as_array())
            .map(|arr| arr.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
    });
    let mut out = Vec::new();
    for m in models {
        let id = m.get("id").and_then(|i| i.as_str()).unwrap_or_default().to_string();
        if id.is_empty() || id == "auto" || m.get("disabled").and_then(|d| d.as_bool()).unwrap_or(false) {
            continue;
        }
        if let Some(set) = &cli_ids {
            if !set.contains(&id) {
                continue;
            }
        }
        let input = m.get("maxInputTokens").and_then(|v| v.as_u64()).unwrap_or(0);
        let output = m.get("maxOutputTokens").and_then(|v| v.as_u64()).unwrap_or(0);
        if input == 0 || output == 0 {
            continue;
        }
        out.push(ModelInfo {
            name: m.get("name").and_then(|n| n.as_str()).filter(|s| !s.is_empty()).unwrap_or(&id).to_string(),
            id,
            context_window: Some(input),
            max_tokens: Some(output),
            credit_multiplier: m.pointer("/credits/base").and_then(|v| v.as_f64()),
            supports_images: m.get("supportsImages").and_then(|v| v.as_bool()),
        });
    }
    // 去重收敛：剔除实验/内部通道变体，同名模型只留主干版本（三档置顶）
    out = dedupe_models(out);
    Ok(out)
}

/// WorkBuddy chat：POST {chat_base}/v2/chat/completions（OpenAI 线格式 SSE）
/// 上游额度/风控错误可能以 HTTP 200 + JSON 返回（如 14018 额度用尽），此处识别并透传。
pub async fn wb_chat_stream(cred: &Cred, body: Value, device: Option<(&str, &str, &str)>) -> Result<EventStream, String> {
    let domain = cred.meta.get("domain").and_then(|d| d.as_str()).unwrap_or("");
    let base = if wb_is_global(domain) { wb_chat_base(domain) } else { WB_CN_CHAT_BASE };
    let url = format!("{base}/v2/chat/completions");
    let enterprise = cred.meta.get("enterpriseId").and_then(|e| e.as_str());
    let hs = wb_chat_headers(&cred.token, &cred.uid, domain, enterprise, device);
    let mut req = stream_client().post(&url).json(&body);
    for (k, v) in &hs {
        req = req.header(k, v);
    }
    let resp = send_sse(req).await?;
    let is_sse = resp.headers().get("content-type").and_then(|v| v.to_str().ok())
        .map(|v| v.to_lowercase().contains("text/event-stream")).unwrap_or(false);
    if !is_sse {
        let text = resp.text().await.unwrap_or_default();
        let msg = serde_json::from_str::<Value>(&text).ok()
            .and_then(|v| {
                v.pointer("/error/data/msg").and_then(|m| m.as_str())
                    .or_else(|| v.pointer("/error/message").and_then(|m| m.as_str()))
                    .map(|s| s.to_string())
            })
            .unwrap_or_else(|| text.chars().take(300).collect());
        let quota = text.contains("14018") || msg.contains("额度") || msg.contains("quota");
        return Err(format!("WorkBuddy 上游返回错误{}: {msg}", if quota { "（额度不足）" } else { "" }));
    }
    Ok(parse_openai_sse(into_sse_stream(resp.bytes_stream())))
}

// ============================ Trae ============================

/// 模型 → function 映射缓存（由 trae_fetch_models 从官方 models 目录填充）。
/// Trae 的模型只在列出它的 function 下可调用，chat 请求必须带正确的 function。
fn trae_function_cache() -> &'static std::sync::Mutex<std::collections::HashMap<String, String>> {
    static C: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, String>>> = std::sync::OnceLock::new();
    C.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// 查询模型所属 function（未抓过模型目录时返回 None）
pub fn trae_model_function(model: &str) -> Option<String> {
    trae_function_cache().lock().ok()?.get(model).cloned()
}

/// 模型 → v5 agent_type 分组缓存（solo_agent_lite / solo_agent_remote）。
/// 由 trae_fetch_models 从官方目录填充：同一模型可同时出现在两组 — 都可用，lite 优先；
/// 只在 solo_agent_remote 的模型（deepseek-v4.1-flash-1214 / qwen3.8-flash / Kuka-T ...）
/// 用 lite 请求会被上游 403 4011 access_rejected，必须走 remote。
fn trae_agent_type_cache() -> &'static std::sync::Mutex<std::collections::HashMap<String, String>> {
    static C: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, String>>> = std::sync::OnceLock::new();
    C.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// 查询模型的 v5 agent_type（solo_agent_lite / solo_agent_remote）；未抓过目录返回 None。
pub fn trae_agent_type(model: &str) -> Option<String> {
    trae_agent_type_cache().lock().ok()?.get(model).cloned()
}

/// Trae 模型目录：GET {remote}/models?functions=...
pub async fn trae_fetch_models(cred: &Cred, intl: bool) -> Result<Vec<ModelInfo>, PlatformError> {
    let base = if intl { TRAE_AI_REMOTE_BASE } else { TRAE_CN_REMOTE_BASE };
    let functions = if intl {
        TRAE_DIRECTORY_FUNCTIONS_AI.join(",")
    } else {
        TRAE_DIRECTORY_FUNCTIONS_CN.join(",")
    };
    let url = format!("{base}/models?functions={functions}");
    let hs = trae_remote_headers(&cred.token, intl);
    let mut req = http_client().get(&url);
    for (k, v) in &hs {
        req = req.header(k, v);
    }
    let resp = req.send().await.map_err(|e| PlatformError::Network(e.to_string()))?;
    let status = resp.status().as_u16();
    let body: Value = resp.json().await.map_err(|e| PlatformError::Format(e.to_string()))?;
    if status != 200 {
        return Err(PlatformError::Format(format!("remote models HTTP {status}")));
    }
    // 兼容两种结构：旧 = data.list[] 直接模型行；新 = data.list[].function → models[]（按功能分组）
    let list = body.pointer("/data/list").and_then(|l| l.as_array()).cloned().unwrap_or_default();
    let mut rows: Vec<Value> = Vec::new();
    let mut grouped = false;
    // 模型 → 所属 function 映射：模型只在列出它的 function 下可调用（对话必须带对 function）
    let mut fn_map: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for entry in &list {
        if let Some(models) = entry.get("models").and_then(|m| m.as_array()) {
            grouped = true;
            let fname = entry.get("function").and_then(|f| f.as_str()).unwrap_or("").to_string();
            for m in models {
                let name = m.get("name").and_then(|n| n.as_str()).unwrap_or("");
                if !name.is_empty() && !fname.is_empty() {
                    fn_map.entry(name.to_string()).or_insert_with(|| fname.clone());
                }
            }
            rows.extend(models.iter().cloned());
        }
    }
    if !fn_map.is_empty() {
        if let Ok(mut cache) = trae_function_cache().lock() {
            for (k, v) in fn_map { cache.insert(k, v); }
        }
    }
    // v5 agent_type 分组：记录 solo_agent_lite / solo_agent_remote 两组各有哪些模型。
    // lite 优先：同时出现在两组的模型走 lite；只在 remote 组的（deepseek-v4.1-flash-1214、
    // qwen3.8-flash、Kuka-T、doubao-seed-2.2-turbo）必须 remote，否则 4011 access_rejected。
    {
        let mut lite: Vec<String> = Vec::new();
        let mut remote: Vec<String> = Vec::new();
        for entry in &list {
            let fname = entry.get("function").and_then(|f| f.as_str()).unwrap_or("");
            let Some(models) = entry.get("models").and_then(|m| m.as_array()) else { continue };
            for m in models {
                let name = m.get("name").and_then(|n| n.as_str()).unwrap_or("");
                if name.is_empty() { continue; }
                match fname {
                    "solo_agent_lite" => lite.push(name.to_string()),
                    "solo_agent_remote" => remote.push(name.to_string()),
                    _ => {}
                }
            }
        }
        if !lite.is_empty() || !remote.is_empty() {
            if let Ok(mut c) = trae_agent_type_cache().lock() {
                for n in remote { c.insert(n, "solo_agent_remote".to_string()); }
                for n in lite { c.insert(n, "solo_agent_lite".to_string()); }
            }
        }
    }
    if !grouped {
        rows = list;
    }
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for row in rows {
        let id = row.get("name").and_then(|n| n.as_str()).unwrap_or_default().to_string();
        if id.is_empty() || !seen.insert(id.clone()) {
            continue;
        }
        let context = row.get("context_window_tokens").cloned().unwrap_or(Value::Null);
        let dev_ctx = context.get("dev").and_then(|v| v.as_u64());
        let max_ctx = if row.get("max_mode").and_then(|v| v.as_bool()).unwrap_or(false) {
            context.get("max").and_then(|v| v.as_u64())
        } else {
            None
        };
        // max_mode 的 max 是「最大上下文窗口」档位，不是输出 token 上限。
        // 历史缺陷：把 max(=1000000) 当 max_tokens 下发，客户端（pi-ai discovery）
        // 存为输出上限后，切换模型时 compaction-basic 以
        // maxTokens(1000000) >= contextWindow(116000) 计算预算，直接报
        // 「leaving no message budget」导致无法切换模型。
        // 现在窗口取两档较大值；输出上限一律不下发，客户端按自身默认上限请求。
        let ctx = match (dev_ctx, max_ctx) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, b) => b,
        };
        let features = row.get("features").cloned().unwrap_or(Value::Null);
        let multimodal = row.get("multimodal").and_then(|v| v.as_bool());
        let rate = features.pointer("/consumption_rate/data/rate").and_then(|v| v.as_f64());
        out.push(ModelInfo {
            name: row.get("display_name").and_then(|n| n.as_str()).filter(|s| !s.is_empty()).unwrap_or(&id).to_string(),
            id,
            context_window: ctx,
            // max_mode 的 max 是上下文档位而非输出上限（见上注释），不下发 max_tokens；
            // 否则 discovery 客户端会把它当输出 cap 存下来，compaction 预算直接溢出。
            max_tokens: None,
            credit_multiplier: rate,
            supports_images: multimodal,
        });
    }
    Ok(out)
}

/// Trae chat：POST {chat}/api/agent/v3/llm_utils_chat（自定义 SSE 事件流）
pub async fn trae_chat_stream(cred: &Cred, intl: bool, enterprise: bool, body: Value) -> Result<EventStream, String> {
    let base = if enterprise {
        TRAE_ENTERPRISE_HOST.to_string()
    } else if intl {
        TRAE_AI_CHAT_BASE.to_string()
    } else {
        TRAE_CN_CHAT_BASE.to_string()
    };
    let url = format!("{base}/api/agent/v3/llm_utils_chat");
    // SOLO 通道需要 x-uid 头；meta 里没有时用凭据 uid 补上
    let mut meta = cred.meta.clone();
    if meta.get("uid").and_then(|v| v.as_str()).unwrap_or("").is_empty() {
        meta["uid"] = Value::String(cred.uid.clone());
    }
    let hs = trae_chat_headers(&cred.token, &meta);
    let mut req = stream_client().post(&url).json(&body);
    for (k, v) in &hs {
        req = req.header(k, v);
    }
    let resp = send_sse(req).await?;
    Ok(parse_trae_sse(into_sse_stream(resp.bytes_stream())))
}

// ============================ SSE 解析 ============================

/// 事件来源（决定缓冲与解析分支）
#[derive(Debug, Clone, Copy, PartialEq)]
enum SseKind {
    OpenAi,
    Trae,
    /// Trae CN SOLO agent-v3 任务通道（thought/tool_call/turn_completion）
    TraeAgent,
    /// Trae CN v5 generate（output_text_delta / reasoning_delta / tool_call_delta / request_completion）
    TraeV5,
    /// 豆包网页 samantha/chat/completion（event_type 2001/2003/2008/10040）
    DoubaoSamantha,
    /// 豆包桌面端主端点 chat/completion（event: SSE_ACK / STREAM_CHUNK / CHUNK_DELTA / SSE_REPLY_END）
    DoubaoMain,
}

/// agent-v3 的 tool_call 聚合：参数按分片拼接，turn_completion 时统一产出
#[derive(Debug, Clone, Default)]
struct AgentCall {
    /// 聚合键（id，缺 id 时 `name:<工具名>`）
    key: String,
    id: String,
    name: String,
    pieces: Vec<Value>,
}

/// Trae v5 的 tool_call_delta 聚合：args 按字符串分片直接拼接
#[derive(Debug, Clone, Default)]
struct V5Call {
    key: String,
    id: String,
    name: String,
    args: String,
}

/// SSE 泵：拉 chunk → 缓冲 → 逐条吐事件
struct Pump {
    kind: SseKind,
    buf: Vec<u8>,
    queue: std::collections::VecDeque<StreamEvent>,
    stream: std::pin::Pin<Box<dyn Stream<Item = Result<bytes::Bytes, String>> + Send>>,
    done: bool,
    /// 已收到结束事件（finish_reason / [DONE]）：之后最多再等 2s 收尾（usage 等），
    /// 上游不关闭连接也不会让客户端一直挂着（否则客户端会超时断开，表现为「只收到一点数据」）
    finished: bool,
    /// agent-v3：按 id/name 聚合的工具调用
    agent_calls: Vec<AgentCall>,
    /// agent-v3：是否已产出过正文（决定空流是否算失败）
    agent_text: bool,
    /// agent-v3：turn_completion 里的 task_completion
    agent_completed: Option<bool>,
    /// agent-v3：turn_completion 的 finish_reason（stop/length/content_filter）
    agent_finish: Option<String>,
    /// agent-v3：请求声明的工具名（把模型直接调用的 `client_<name>` 还原成 `<name>`）
    agent_declared: std::collections::HashSet<String>,
    /// agent-v3：是否已收到 turn_completion（之后的事件忽略）
    agent_done: bool,
    /// 豆包：已累计的正文/思考（用于把「全量快照」换算成增量）
    doubao_text: String,
    doubao_think: String,
    doubao_done: bool,
    /// 豆包主端点：10040 思考容器的 block_id，用于把子块判成 reasoning
    doubao_thinking_ids: std::collections::HashSet<String>,
    /// Trae v5：聚合中的工具调用
    v5_calls: Vec<V5Call>,
    /// Trae v5：request_completion 的 finish_reason
    v5_finish: Option<String>,
    /// Trae v5：是否已收到 request_completion（之后的事件忽略）
    v5_done: bool,
    /// Trae v5：本次请求声明的工具名（mcp_codex_ 前缀已剥），未声明的调用是 Trae 内部工具
    v5_declared: std::collections::HashSet<String>,
}

impl Pump {
    /// 构造泵：绑定解析分支与原始字节流
    fn new(kind: SseKind, stream: impl Stream<Item = Result<bytes::Bytes, String>> + Send + 'static) -> Self {
        Self {
            kind,
            buf: Vec::new(),
            queue: Default::default(),
            stream: Box::pin(stream),
            done: false,
            finished: false,
            agent_calls: Vec::new(),
            agent_text: false,
            agent_completed: None,
            agent_finish: None,
            agent_declared: Default::default(),
            agent_done: false,
            doubao_text: String::new(),
            doubao_think: String::new(),
            doubao_done: false,
            doubao_thinking_ids: Default::default(),
            v5_calls: Vec::new(),
            v5_finish: None,
            v5_done: false,
            v5_declared: Default::default(),
        }
    }
    fn feed(&mut self, chunk: &[u8]) {
        self.buf.extend_from_slice(chunk);
    }
    /// 队列优先，否则解析下一帧
    fn pop(&mut self) -> Option<StreamEvent> {
        if let Some(ev) = self.queue.pop_front() {
            return Some(ev);
        }
        loop {
            let (name, data) = self.next_block()?;
            match self.kind {
                SseKind::OpenAi => {
                    let evs: Vec<StreamEvent> = self.decode_openai(&data);
                    let mut it = evs.into_iter();
                    if let Some(first) = it.next() {
                        self.queue.extend(it);
                        return Some(first);
                    }
                }
                SseKind::Trae => {
                    // Trae 的 output 帧可能同时带思考与正文：一次解析出多个事件，
                    // 其余入队，保证顺序且不丢内容。
                    let evs = decode_trae_event(&name, &data);
                    let mut it = evs.into_iter();
                    if let Some(first) = it.next() {
                        self.queue.extend(it);
                        return Some(first);
                    }
                }
                SseKind::TraeAgent => {
                    let evs = self.decode_agent(&name, &data);
                    let mut it = evs.into_iter();
                    if let Some(first) = it.next() {
                        self.queue.extend(it);
                        return Some(first);
                    }
                }
                SseKind::TraeV5 => {
                    let evs = self.decode_trae_v5(&name, &data);
                    let mut it = evs.into_iter();
                    if let Some(first) = it.next() {
                        self.queue.extend(it);
                        return Some(first);
                    }
                }
                SseKind::DoubaoSamantha => {
                    let evs = self.decode_doubao(&name, &data);
                    let mut it = evs.into_iter();
                    if let Some(first) = it.next() {
                        self.queue.extend(it);
                        return Some(first);
                    }
                }
                SseKind::DoubaoMain => {
                    let evs = self.decode_doubao_main(&name, &data);
                    let mut it = evs.into_iter();
                    if let Some(first) = it.next() {
                        self.queue.extend(it);
                        return Some(first);
                    }
                }
            }
        }
    }
    /// 取下一个完整 SSE 块（空行分隔）；流已结束则处理残余
    fn next_block(&mut self) -> Option<(String, String)> {
        loop {
            if let Some(pos) = find_block_end(&self.buf) {
                let block = String::from_utf8_lossy(&self.buf[..pos.0]).to_string();
                self.buf.drain(..pos.1);
                if let Some(ev) = parse_event_block(&block) {
                    return Some(ev);
                }
                continue;
            }
            return None;
        }
    }
    /// OpenAI data 帧 → 事件列表（[DONE] 视为 stop 结束）
    fn decode_openai(&self, data: &str) -> Vec<StreamEvent> {
        if data == "[DONE]" {
            return vec![StreamEvent::Done { finish: "stop".into() }];
        }
        let Ok(v) = serde_json::from_str::<Value>(data) else { return Vec::new() };
        parse_openai_chunk(&v)
    }
    /// 豆包网页事件 → 统一事件。
    ///
    /// 网页帧形如 `data: {"event_type":2001,"event_data":"{...}"}`：
    /// 2001/2003 是正文（`message.content` 里再套一层 `{"text":...}`），
    /// 2008/10040 是深度思考，2005 是错误，2003 是结束。
    /// 同一段文字可能以 delta 或全量快照重复出现，用累计串做后缀去重。
    fn decode_doubao(&mut self, event: &str, data: &str) -> Vec<StreamEvent> {
        if self.doubao_done { return Vec::new(); }
        if data == "[DONE]" {
            self.doubao_done = true;
            return vec![StreamEvent::Done { finish: "stop".into() }];
        }
        let Ok(v) = serde_json::from_str::<Value>(data) else {
            return vec![StreamEvent::Error("豆包返回了无法解析的 SSE 数据".into(), "format".into())];
        };
        if event == "gateway-error" {
            let code = v.get("code").and_then(|c| c.as_i64()).map(|c| c.to_string()).unwrap_or_default();
            let msg = v.get("message").or_else(|| v.get("msg")).and_then(|m| m.as_str()).unwrap_or("豆包网关错误");
            return vec![StreamEvent::Error(format!("豆包: {msg}"), code)];
        }
        let event_type = v.get("event_type").and_then(|t| t.as_i64()).unwrap_or(0);
        let event_data = match v.get("event_data") {
            Some(Value::String(s)) => serde_json::from_str::<Value>(s).unwrap_or(Value::Null),
            Some(x) => x.clone(),
            None => Value::Null,
        };
        if event_type == 2005 {
            let raw = event_data.get("message").or_else(|| event_data.get("msg"))
                .and_then(|m| m.as_str())
                .unwrap_or("豆包拒绝了本次请求");
            let msg = if raw.to_ascii_lowercase().contains("tourist") {
                "豆包当前是游客态（网页会话未真正登录），请重新登录豆包账号"
            } else {
                raw
            };
            let code = event_data.get("code").and_then(|c| c.as_i64()).map(|c| c.to_string()).unwrap_or_default();
            self.doubao_done = true;
            return vec![StreamEvent::Error(format!("豆包: {msg}"), code)];
        }
        if event_type == 2003 {
            self.doubao_done = true;
            return vec![StreamEvent::Done { finish: "stop".into() }];
        }
        if event_type != 2001 { return Vec::new(); }
        let msg = event_data.get("message").cloned().unwrap_or(Value::Null);
        let content_type = msg.get("content_type").and_then(|c| c.as_i64()).unwrap_or(0);
        let content = match msg.get("content") {
            Some(Value::String(s)) => serde_json::from_str::<Value>(s).unwrap_or(Value::Null),
            Some(x) => x.clone(),
            None => Value::Null,
        };
        let is_delta = event_data.get("is_delta").and_then(|d| d.as_bool()).unwrap_or(true);
        let mut out = Vec::new();
        let mut push = |acc: &mut String, piece: &str, reasoning: bool| {
            if piece.is_empty() { return; }
            let fresh = if is_delta || !piece.starts_with(acc.as_str()) {
                acc.push_str(piece);
                piece.to_string()
            } else {
                let suffix = piece[acc.len()..].to_string();
                *acc = piece.to_string();
                suffix
            };
            if fresh.is_empty() { return; }
            out.push(if reasoning { StreamEvent::Reasoning(fresh) } else { StreamEvent::Text(fresh) });
        };
        match content_type {
            2008 | 10040 => {
                let think = content.get("think").and_then(|t| t.as_str()).unwrap_or("");
                push(&mut self.doubao_think, think, true);
                if content_type == 2008 {
                    let text = content.get("text").and_then(|t| t.as_str()).unwrap_or("");
                    push(&mut self.doubao_text, text, false);
                }
            }
            2001 | 2003 | 10000 => {
                let text = content.get("text").and_then(|t| t.as_str()).unwrap_or("");
                push(&mut self.doubao_text, text, false);
            }
            _ => {}
        }
        if event_data.get("is_finish").and_then(|f| f.as_bool()) == Some(true) {
            self.doubao_done = true;
            out.push(StreamEvent::Done { finish: "stop".into() });
        }
        out
    }

    /// 豆包主端点 chat/completion 的 SSE 事件 → 统一事件。
    /// 帧形如 `id: / event: / data:`；STREAM_CHUNK 的 patch_op 常发全量快照，
    /// 用累计正文长度换算增量，避免重复输出。
    fn decode_doubao_main(&mut self, event: &str, data: &str) -> Vec<StreamEvent> {
        if self.doubao_done { return Vec::new(); }
        if data == "[DONE]" {
            self.doubao_done = true;
            return vec![StreamEvent::Done { finish: "stop".into() }];
        }
        let Ok(v) = serde_json::from_str::<Value>(data) else { return Vec::new(); };
        let mut out = Vec::new();
        let mut push = |acc: &mut String, piece: &str, reasoning: bool| {
            if piece.is_empty() { return; }
            let fresh = if !piece.starts_with(acc.as_str()) {
                acc.push_str(piece);
                piece.to_string()
            } else {
                let suffix = piece[acc.len()..].to_string();
                *acc = piece.to_string();
                suffix
            };
            if !fresh.is_empty() {
                out.push(if reasoning { StreamEvent::Reasoning(fresh) } else { StreamEvent::Text(fresh) });
            }
        };
        match event {
            "STREAM_ERROR" => {
                let code = v.get("error_code").map(|c| match c {
                    Value::Number(n) => n.to_string(),
                    Value::String(s) => s.clone(),
                    _ => String::new(),
                }).unwrap_or_default();
                let raw = v.get("error_msg").and_then(|m| m.as_str()).unwrap_or("豆包拒绝了本次请求");
                let msg = match code.as_str() {
                    "710012001" => "豆包网页登录已过期，请重新登录豆包账号".into(),
                    "710022002" => "豆包当前访问频繁（710022002），请稍后再试".into(),
                    "710022004" => "豆包要求安全验证（710022004），请在专用窗口完成验证".into(),
                    _ => format!("豆包: {raw}"),
                };
                self.doubao_done = true;
                return vec![StreamEvent::Error(msg, code)];
            }
            "SSE_REPLY_END" => {
                self.doubao_done = true;
                let finish = if v.get("end_type").and_then(|e| e.as_i64()) == Some(2) { "length" } else { "stop" };
                return vec![StreamEvent::Done { finish: finish.into() }];
            }
            "CHUNK_DELTA" => {
                if let Some(text) = v.get("text").and_then(|t| t.as_str()) {
                    push(&mut self.doubao_text, text, false);
                }
            }
            "STREAM_MSG_NOTIFY" | "STREAM_CHUNK" => {
                let mut blocks: Vec<Value> = Vec::new();
                if let Some(b) = v.pointer("/content/content_block").and_then(Value::as_array) { blocks.extend(b.iter().cloned()); }
                if let Some(ops) = v.get("patch_op").and_then(Value::as_array) {
                    for op in ops {
                        if let Some(b) = op.pointer("/patch_value/content_block").and_then(Value::as_array) {
                            blocks.extend(b.iter().cloned());
                        }
                    }
                }
                for b in blocks {
                    let btype = b.get("block_type").and_then(Value::as_i64).unwrap_or(0);
                    let bid = b.get("block_id").and_then(Value::as_str).unwrap_or("");
                    if btype == 10040 {
                        if !bid.is_empty() { self.doubao_thinking_ids.insert(bid.to_string()); }
                        continue;
                    }
                    if btype != 10000 { continue; }
                    let parent = b.get("parent_id").and_then(Value::as_str).unwrap_or("");
                    let reasoning = !parent.is_empty() && self.doubao_thinking_ids.contains(parent);
                    let text = b.pointer("/content/text_block/text").and_then(Value::as_str).unwrap_or("");
                    let summary = b.pointer("/content/text_block/summary").and_then(Value::as_str).unwrap_or("");
                    let piece = if reasoning { text } else { if summary.is_empty() { text } else { "" } };
                    if reasoning { push(&mut self.doubao_think, piece, true); }
                    else { push(&mut self.doubao_text, piece, false); }
                }
            }
            _ => {}
        }
        out
    }
    /// agent-v3 事件 → 统一事件。tool_call 先聚合，turn_completion 时一次性产出，
    /// 与客户端一致（模型把工具参数按 key 分片发，拼完才是合法 JSON）。
    fn decode_agent(&mut self, event: &str, data: &str) -> Vec<StreamEvent> {
        if self.agent_done {
            return Vec::new();
        }
        if data == "[DONE]" {
            self.agent_done = true;
            return self.flush_agent();
        }
        let Ok(d) = serde_json::from_str::<Value>(data) else {
            return vec![StreamEvent::Error(
                format!("Trae 主通道的 [{event}] 事件不是有效 JSON（{} 字节）", data.len()),
                "format".into(),
            )];
        };
        match event {
            "error" => {
                let code = match d.get("code") {
                    Some(Value::Number(n)) => n.to_string(),
                    Some(Value::String(s)) => s.clone(),
                    _ => d.pointer("/error/code").and_then(|c| c.as_i64()).map(|c| c.to_string()).unwrap_or_default(),
                };
                let msg = d
                    .get("message")
                    .or_else(|| d.get("msg"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .or_else(|| d.pointer("/error/message").and_then(Value::as_str))
                    .unwrap_or("Trae 主通道返回错误");
                let code = if code.is_empty() { "-1".to_string() } else { code };
                vec![StreamEvent::Error(
                    format!("{msg} [event:error:{code}]"),
                    code,
                )]
            }
            "thought" | "output" | "message" => {
                let mut out = Vec::new();
                if let Some(r) = d.get("reasoning_content").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    out.push(StreamEvent::Reasoning(r.to_string()));
                }
                // thought 事件：thought = 正文；output/message：response/content = 正文
                let text = if event == "thought" {
                    d.get("thought").and_then(Value::as_str).unwrap_or("")
                } else {
                    d.get("response").or_else(|| d.get("content")).and_then(Value::as_str).unwrap_or("")
                };
                if !text.is_empty() {
                    self.agent_text = true;
                    out.push(StreamEvent::Text(text.to_string()));
                }
                out
            }
            "tool_call" => {
                let id = d
                    .get("toolcall_id")
                    .or_else(|| d.get("tool_call_id"))
                    .or_else(|| d.get("toolCallId"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let name = d
                    .get("tool_name")
                    .or_else(|| d.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if id.is_empty() && name.is_empty() {
                    return Vec::new();
                }
                let key = if id.is_empty() { format!("name:{name}") } else { id.clone() };
                let pos = match self.agent_calls.iter().position(|c| c.key == key) {
                    Some(p) => p,
                    None => {
                        self.agent_calls.push(AgentCall { key, id: id.clone(), ..Default::default() });
                        self.agent_calls.len() - 1
                    }
                };
                let call = &mut self.agent_calls[pos];
                if !name.is_empty() {
                    call.name = name;
                }
                if let Some(args) = d.get("arguments").or_else(|| d.get("args")) {
                    if !args.is_null() && args.as_str() != Some("") {
                        call.pieces.push(args.clone());
                    }
                }
                Vec::new()
            }
            "token_usage" => {
                let u = d.get("usage").filter(|u| u.is_object()).unwrap_or(&d);
                let input = u.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0);
                let output = u.get("completion_tokens").and_then(Value::as_u64).unwrap_or(0);
                let total = u.get("total_tokens").and_then(Value::as_u64);
                if input > 0 || output > 0 {
                    vec![StreamEvent::Usage { input, output, total }]
                } else {
                    Vec::new()
                }
            }
            "turn_completion" | "done" | "chat_done" => {
                self.agent_done = true;
                if let Some(done) = d.get("task_completion").and_then(Value::as_bool) {
                    self.agent_completed = Some(done);
                }
                let finish = d
                    .get("finish_reason")
                    .or_else(|| d.get("stop_reason"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                self.agent_finish = match finish.as_str() {
                    "length" | "max_tokens" => Some("length".into()),
                    "content_filter" => Some("content_filter".into()),
                    "" => None,
                    _ => Some("stop".into()),
                };
                self.flush_agent()
            }
            // task_created / agent_identity / model_config / history / metadata 等是簿记事件
            _ => Vec::new(),
        }
    }

    /// 收尾：产出聚合后的工具调用 + Done；整轮无正文无调用 → 明确错误
    fn flush_agent(&mut self) -> Vec<StreamEvent> {
        let mut out = Vec::new();
        let mut idx = 0u32;
        let calls = std::mem::take(&mut self.agent_calls);
        for c in calls {
            if c.name.is_empty() {
                continue;
            }
            let merged = merge_agent_args(&c.pieces);
            let (name, args) = unwrap_agent_call(&c.name, merged, &self.agent_declared);
            out.push(StreamEvent::ToolCall {
                index: idx,
                id: if c.id.is_empty() { None } else { Some(c.id) },
                name: Some(name),
                arguments: Some(serde_json::to_string(&args).unwrap_or_else(|_| "{}".into())),
            });
            idx += 1;
        }
        if idx == 0 && !self.agent_text {
            let why = if self.agent_completed == Some(false) {
                "Trae 主通道本轮未完成，且没有输出任何内容"
            } else {
                "Trae 主通道没有返回内容"
            };
            out.push(StreamEvent::Error(why.into(), "upstream".into()));
            return out;
        }
        let finish = if idx > 0 {
            "tool_calls".to_string()
        } else {
            self.agent_finish.clone().unwrap_or_else(|| "stop".into())
        };
        out.push(StreamEvent::Done { finish });
        out
    }

    /// Trae v5 事件 → 统一事件（output_text_delta / reasoning_delta /
    /// tool_call_delta / token_usage / request_completion / error）。
    fn decode_trae_v5(&mut self, event: &str, data: &str) -> Vec<StreamEvent> {
        if self.v5_done { return Vec::new(); }
        if data == "[DONE]" {
            self.v5_done = true;
            return self.flush_v5();
        }
        let Ok(d) = serde_json::from_str::<Value>(data) else { return Vec::new(); };
        match event {
            "output_text_delta" => {
                if let Some(s) = d.get("delta").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    self.agent_text = true;
                    return vec![StreamEvent::Text(s.to_string())];
                }
                Vec::new()
            }
            "reasoning_delta" => {
                if let Some(s) = d.get("delta").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    self.agent_text = true;
                    return vec![StreamEvent::Reasoning(s.to_string())];
                }
                Vec::new()
            }
            "tool_call_delta" => {
                let tcid = d.get("tool_call_id").or_else(|| d.get("id")).and_then(Value::as_str).unwrap_or("");
                let idx = d.get("index").and_then(Value::as_i64);
                let key = if !tcid.is_empty() { tcid.to_string() } else { format!("idx:{}", idx.unwrap_or(0)) };
                let pos = match self.v5_calls.iter().position(|c| c.key == key) {
                    Some(p) => p,
                    None => { self.v5_calls.push(V5Call { key, ..Default::default() }); self.v5_calls.len() - 1 }
                };
                let call = &mut self.v5_calls[pos];
                if !tcid.is_empty() { call.id = tcid.to_string(); }
                if let Some(n) = d.get("tool_name").or_else(|| d.get("name")).and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    call.name = n.to_string();
                }
                match d.get("arguments_delta").or_else(|| d.get("arguments")) {
                    Some(Value::String(s)) if !s.is_empty() => call.args.push_str(s),
                    Some(v) if !v.is_null() => call.args.push_str(&v.to_string()),
                    _ => {}
                }
                Vec::new()
            }
            "token_usage" => {
                let u = d.get("usage").filter(|u| u.is_object()).unwrap_or(&d);
                let input = u.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0);
                let output = u.get("completion_tokens").and_then(Value::as_u64).unwrap_or(0);
                let total = u.get("total_tokens").and_then(Value::as_u64);
                if input > 0 || output > 0 { vec![StreamEvent::Usage { input, output, total }] } else { Vec::new() }
            }
            "request_completion" => {
                self.v5_done = true;
                let fr = d.get("finish_reason").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
                self.v5_finish = Some(match fr.as_str() {
                    "length" | "max_tokens" => "length".into(),
                    "tool_use" | "tool_calls" => "tool_calls".into(),
                    _ => "stop".into(),
                });
                self.flush_v5()
            }
            "error" => {
                let code = match d.get("code") {
                    Some(Value::Number(n)) => n.to_string(),
                    Some(Value::String(s)) => s.clone(),
                    _ => d.pointer("/error/code").and_then(|c| c.as_i64()).map(|c| c.to_string()).unwrap_or_default(),
                };
                let msg = d.get("message").or_else(|| d.get("msg")).and_then(Value::as_str).filter(|s| !s.is_empty())
                    .or_else(|| d.pointer("/error/message").and_then(Value::as_str))
                    .unwrap_or("Trae v5 返回错误");
                let code = if code.is_empty() { "-1".to_string() } else { code };
                vec![StreamEvent::Error(format!("{msg} [v5:error:{code}]"), code)]
            }
            _ => Vec::new(),
        }
    }

    /// v5 收尾：产出聚合后的工具调用 + Done；整轮无正文无调用 → 明确错误
    fn flush_v5(&mut self) -> Vec<StreamEvent> {
        let mut out = Vec::new();
        let mut idx = 0u32;
        let mut dropped: Vec<String> = Vec::new();
        let calls = std::mem::take(&mut self.v5_calls);
        for c in calls {
            if c.name.is_empty() { continue; }
            let name = c.name.strip_prefix(crate::trae_v5::V5_MCP_PREFIX).unwrap_or(&c.name).to_string();
            // 未声明的工具调用是 Trae 自己的内部工具（ToolSearch / Task / …）——不能透传给客户端，
            // 否则 DSH 报 unknown tool "Task" / "ToolSearch"。
            if !self.v5_declared.contains(&name) {
                if !dropped.contains(&name) { dropped.push(name); }
                continue;
            }
            out.push(StreamEvent::ToolCall {
                index: idx,
                id: if c.id.is_empty() { None } else { Some(c.id) },
                name: Some(name),
                arguments: Some(Self::v5_args_json(&c.args)),
            });
            idx += 1;
        }
        if idx == 0 && !dropped.is_empty() {
            // 只回了内部工具调用（ToolSearch / Task …）：不要向客户端回「不可用」提示——
            // 那会写进对话历史、让模型反复纠结工具。这里静默结束空轮，由 trae_v5::chat_stream
            // 用 tool_results 自动续一轮，把模型引回已声明的 MCP 工具。
            let _ = dropped;
            out.push(StreamEvent::Done { finish: "stop".into() });
            return out;
        }
        if idx == 0 && !self.agent_text {
            out.push(StreamEvent::Error("Trae v5 没有返回内容".into(), "upstream".into()));
            return out;
        }
        let finish = if idx > 0 { "tool_calls".to_string() } else { self.v5_finish.clone().unwrap_or_else(|| "stop".into()) };
        out.push(StreamEvent::Done { finish });
        out
    }

/// v5 的 arguments 有两种流式形态：
/// 1) 完整 JSON 文本按字符分片（拼起来是合法 JSON）；
/// 2) 按 key 的 JSON 对象分片（`{"city":"杭"}{"city":"州"}`、`{"tool_names":["a"]}{"tool_names":["b"]}`）。
/// 先整体解析；失败再把连续 JSON 对象按「字符串拼接 / 数组追加 / 对象递归」合并。
fn v5_args_json(raw: &str) -> String {
    let text = raw.trim();
    if text.is_empty() { return "{}".to_string(); }
    if let Ok(v) = serde_json::from_str::<Value>(text) {
        if v.is_object() { return serde_json::to_string(&v).unwrap_or_else(|_| text.to_string()); }
    }
    let mut merged = serde_json::Map::new();
    let mut count = 0usize;
    let mut ok = true;
    for item in serde_json::Deserializer::from_str(text).into_iter::<Value>() {
        match item {
            Ok(Value::Object(obj)) => { Self::merge_v5_arg_object(&mut merged, &obj); count += 1; }
            _ => { ok = false; break; }
        }
    }
    if ok && count > 0 {
        return serde_json::to_string(&Value::Object(merged)).unwrap_or_else(|_| text.to_string());
    }
    text.to_string()
}

fn merge_v5_arg_object(dst: &mut serde_json::Map<String, Value>, delta: &serde_json::Map<String, Value>) {
    for (k, v) in delta {
        match (dst.get_mut(k), v) {
            (Some(Value::String(prev)), Value::String(s)) => prev.push_str(s),
            (Some(Value::Array(prev)), Value::Array(a)) => prev.extend(a.iter().cloned()),
            (Some(Value::Object(prev)), Value::Object(o)) => Self::merge_v5_arg_object(prev, o),
            _ => { dst.insert(k.clone(), v.clone()); }
        }
    }
}

    /// 流结束后的残余帧
    fn take_tail(&mut self) -> Option<StreamEvent> {
        if let Some(ev) = self.queue.pop_front() {
            return Some(ev);
        }
        if self.buf.is_empty() {
            return None;
        }
        let block = String::from_utf8_lossy(&self.buf).to_string();
        self.buf.clear();
        let (name, data) = parse_event_block(&block)?;
        let evs = match self.kind {
            SseKind::OpenAi => self.decode_openai(&data),
            SseKind::Trae => decode_trae_event(&name, &data),
            SseKind::TraeAgent => self.decode_agent(&name, &data),
            SseKind::TraeV5 => self.decode_trae_v5(&name, &data),
            SseKind::DoubaoSamantha => self.decode_doubao(&name, &data),
            SseKind::DoubaoMain => self.decode_doubao_main(&name, &data),
        };
        let mut it = evs.into_iter();
        let first = it.next();
        self.queue.extend(it);
        first
    }

}

/// 块边界：空行（\n\n / \r\n\r\n / \n\r\n / \r\n\n）。
/// 注意：必须做边界检查——旧实现 `buf[i-1]` 在 i==0 时越界 panic，
/// 而 panic 会直接杀死响应任务，客户端表现为「只收到一点数据就断开」。
fn find_block_end(buf: &[u8]) -> Option<(usize, usize)> {
    let mut i = 0;
    while i < buf.len() {
        if buf[i] != b'\n' {
            i += 1;
            continue;
        }
        // \n\n
        if i + 1 < buf.len() && buf[i + 1] == b'\n' {
            return Some((i, i + 2));
        }
        // \n\r\n
        if i + 2 < buf.len() && buf[i + 1] == b'\r' && buf[i + 2] == b'\n' {
            return Some((i, i + 3));
        }
        // \r\n\n（前一个字节是 \r）
        if i > 0 && buf[i - 1] == b'\r' && i + 1 < buf.len() && buf[i + 1] == b'\n' {
            return Some((i - 1, i + 2));
        }
        i += 1;
    }
    None
}

/// 解析单个 SSE 块 → (event 名, data 文本)；两者皆空返回 None
fn parse_event_block(block: &str) -> Option<(String, String)> {
    let mut event_name = String::new();
    let mut data = String::new();
    for line in block.lines() {
        if let Some(e) = line.strip_prefix("event:") {
            event_name = e.trim().to_string();
        } else if let Some(d) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(d.strip_prefix(' ').unwrap_or(d));
        }
    }
    if data.is_empty() && event_name.is_empty() {
        return None;
    }
    Some((event_name, data))
}

/// 工具参数归一化为字符串：上游可能给 string（增量片段）或已解析的 object。
///
/// **空串分片必须归一成 `None`**：Qoder 的 tool_call 首帧与收尾帧都会发
/// `"arguments": ""`（没有参数内容）。旧实现只把「非空字符串」匹配到第一支，
/// 空串落进 `other.to_string()` 兜底 → 变成字面量 `""`（两个引号）的分片，
/// 被拼进参数流后得到 `""{"name": "x"}""`，客户端必然 JSON 解析失败
/// （或经 sanitize 兜底成 `{}`，工具调用因缺必填字段而报错）。
fn tool_args_str(v: Option<&Value>) -> Option<String> {
    match v {
        Some(Value::String(s)) => {
            if s.is_empty() { None } else { Some(s.clone()) }
        }
        Some(Value::Null) | None => None,
        Some(other) => {
            let s = other.to_string();
            // `null` 等价于未提供；空对象/空数组不是合法「参数分片」，同样丢弃
            if s.is_empty() || s == "null" || s == "\"\"" { None } else { Some(s) }
        }
    }
}

/// OpenAI 线格式 chunk → 事件列表
pub fn parse_openai_chunk(v: &Value) -> Vec<StreamEvent> {
    let mut out = Vec::new();
    if let Some(err) = v.get("error") {
        let msg = err.get("message").and_then(|m| m.as_str()).unwrap_or("upstream error").to_string();
        let code = err.get("code").and_then(|c| {
            c.as_str().map(|s| s.to_string()).or_else(|| c.as_i64().map(|i| i.to_string()))
        }).unwrap_or_else(|| "upstream_error".into());
        return vec![StreamEvent::Error(msg, code)];
    }
    if let Some(code) = v.get("code").and_then(|c| c.as_i64()) {
        if code != 0 && v.get("choices").is_none() {
            let msg = v.get("message").or_else(|| v.get("msg")).and_then(|m| m.as_str()).unwrap_or("upstream refused").to_string();
            return vec![StreamEvent::Error(msg, code.to_string())];
        }
    }
    if let Some(choices) = v.get("choices").and_then(|c| c.as_array()) {
        for ch in choices {
            let delta = ch.get("delta").cloned().unwrap_or(Value::Null);
            for key in ["reasoning_content", "reasoning"] {
                if let Some(rc) = delta.get(key).and_then(|r| r.as_str()) {
                    if !rc.is_empty() {
                        out.push(StreamEvent::Reasoning(rc.to_string()));
                    }
                }
            }
            if let Some(c) = delta.get("content").and_then(|c| c.as_str()) {
                if !c.is_empty() {
                    out.push(StreamEvent::Text(c.to_string()));
                }
            }
            // 工具调用增量（Agent 客户端依赖）：delta.tool_calls[] 或兼容旧式 delta.function_call
            if let Some(tcs) = delta.get("tool_calls").and_then(|t| t.as_array()) {
                for tc in tcs {
                    let index = tc.get("index").and_then(|i| i.as_u64()).unwrap_or(0) as u32;
                    let id = tc.get("id").and_then(|i| i.as_str()).filter(|s| !s.is_empty()).map(|s| s.to_string());
                    let func = tc.get("function").cloned().unwrap_or(Value::Null);
                    let name = func.get("name").and_then(|n| n.as_str()).filter(|s| !s.is_empty()).map(|s| s.to_string());
                    let args = tool_args_str(func.get("arguments"));
                    if id.is_some() || name.is_some() || args.is_some() {
                        out.push(StreamEvent::ToolCall { index, id, name, arguments: args });
                    }
                }
            } else if let Some(func) = delta.get("function_call") {
                let name = func.get("name").and_then(|n| n.as_str()).filter(|s| !s.is_empty()).map(|s| s.to_string());
                let args = tool_args_str(func.get("arguments"));
                if name.is_some() || args.is_some() {
                    out.push(StreamEvent::ToolCall { index: 0, id: None, name, arguments: args });
                }
            }
            if let Some(fr) = ch.get("finish_reason").and_then(|f| f.as_str()) {
                if !fr.is_empty() {
                    out.push(StreamEvent::Done { finish: fr.to_string() });
                }
            }
        }
    }
    if let Some(u) = v.get("usage") {
        if u.is_object() {
            let input = u.get("prompt_tokens").and_then(|t| t.as_u64()).unwrap_or(0);
            let output = u.get("completion_tokens").and_then(|t| t.as_u64()).unwrap_or(0);
            let total = u.get("total_tokens").and_then(|t| t.as_u64());
            if input > 0 || output > 0 {
                out.push(StreamEvent::Usage { input, output, total });
            }
        }
    }
    out
}

/// Trae 事件（decodeTraeEvent 对齐）→ StreamEvent
/// Trae 的 output 帧可能同时带思考与正文，不能择一丢弃。返回的多个事件由 SSE 泵按序投递。
pub fn decode_trae_event(event_name: &str, data: &str) -> Vec<StreamEvent> {
    if data == "[DONE]" {
        return vec![StreamEvent::Done { finish: "stop".into() }];
    }
    let Ok(v) = serde_json::from_str::<Value>(data) else {
        return vec![StreamEvent::Error(format!("Trae 的 [{event_name}] SSE 事件不是有效 JSON（{} 字节）", data.len()), "format".into())];
    };
    let output = |v: &Value| {
        let mut events = Vec::new();
        if let Some(reasoning) = v.get("reasoning_content").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            events.push(StreamEvent::Reasoning(reasoning.to_string()));
        }
        if let Some(text) = v.get("response").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            events.push(StreamEvent::Text(text.to_string()));
        }
        events
    };
    match event_name {
        "request_wait_in_queue" => {
            let pos = v.get("position").and_then(|p| p.as_u64()).unwrap_or(0);
            vec![StreamEvent::Error(format!("上游排队中（第 {pos} 位），请稍后重试"), "queue".into())]
        }
        "progress_notice" | "metadata" | "timing_cost" => Vec::new(),
        "token_usage" => vec![StreamEvent::Usage {
            input: v.get("prompt_tokens").and_then(|t| t.as_u64()).unwrap_or(0),
            output: v.get("completion_tokens").and_then(|t| t.as_u64()).unwrap_or(0),
            total: v.get("total_tokens").and_then(|t| t.as_u64()),
        }],
        "done" => vec![StreamEvent::Done {
            finish: v.get("finish_reason").and_then(|f| f.as_str()).unwrap_or("stop").to_string(),
        }],
        "error" => {
            let code = match v.get("code") {
                Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_u64().map(|n| n.min(i64::MAX as u64) as i64)),
                Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
                _ => None,
            }.unwrap_or(-1);
            let msg = v.get("message").and_then(|m| m.as_str()).unwrap_or("");
            let readable = match code {
                1001 | 1002 | 1003 => "Trae 登录凭据无效或已过期".to_string(),
                1005 => "该模型需要付费套餐".to_string(),
                // 4011/4001 不能用“余额不足”代替；保留明确提示供真实原因排查。
                4011 => "该账号被 Trae 辅助接口限流（4011）".to_string(),
                4001 => "Trae 不接受本次请求参数或模型配置（4001）".to_string(),
                _ => format!("Trae 上游错误 code={code}: {msg}"),
            };
            vec![StreamEvent::Error(format!("{readable} [{event_name}:{code}]"), code.to_string())]
        }
        "output" => output(&v),
        "error_event" => Vec::new(),
        _ => {
            let mut events = output(&v);
            if events.is_empty() {
                if let Some(finish) = v.get("finish_reason").and_then(Value::as_str) {
                    events.push(StreamEvent::Done { finish: finish.to_string() });
                }
            }
            events
        }
    }
}

/// 流式请求的「早期断开自动重试」包装器。
///
/// 背景：上游在流式传输**中途**断开连接时，reqwest 统一报
/// `error decoding response body`（Kind::Decode，底层 hyper IO 错误），
/// 客户端表现为「本轮运行失败：上游在流式传输中途断开连接」。
/// 典型成因：并发会话冲突、上游超时、连接被对端重置。
///
/// 语义：**只在尚未向客户端产出任何内容之前**才自动重发。
/// 已经吐过正文的流重试会让客户端收到两份内容（工具调用重复执行），因此不能重试。
/// - 首个内容事件前失败 → 指数退避后重发（最多 [`STREAM_RETRY_MAX_ATTEMPTS`] 次）；
/// - 已产出内容后失败 → 原样把错误交给客户端；
/// - 其它错误（非中途断开）→ 原样透传。
///
/// `first` 是**已经建立成功**的上游流（建流阶段的失败由调用方按业务错误处理，
/// 以便保留换号/换平台的 failover 语义）；`make` 只负责中途断开后的重新发起。
pub fn retry_stream_with<F>(first: EventStream, make: F) -> EventStream
where
    F: FnMut() -> StreamBoxFuture + Send + 'static,
{
    struct St {
        make: Box<dyn FnMut() -> StreamBoxFuture + Send>,
        cur: Option<EventStream>,
        /// 已发起的请求次数（含首次）
        attempts: u32,
        /// 是否已向客户端产出过内容（内容一旦产出就不能再重试）
        produced: bool,
    }

    let st = St { make: Box::new(make), cur: Some(first), attempts: 1, produced: false };
    Box::pin(futures_util::stream::unfold(st, |mut st| async move {
        loop {
            let stream = st.cur.as_mut().expect("stream present");
            match stream.next().await {
                Some(Ok(ev)) => {
                    if matches!(
                        ev,
                        StreamEvent::Text(_) | StreamEvent::Reasoning(_) | StreamEvent::ToolCall { .. } | StreamEvent::Usage { .. }
                    ) {
                        st.produced = true;
                    }
                    return Some((Ok(ev), st));
                }
                Some(Err(msg)) => {
                    // 已产出内容 → 不能重试（会重复内容）
                    if st.produced {
                        return Some((Err(msg), st));
                    }
                    // 非「可重试」错误 ��� 不重试
                    // 可重试：① 流中途断开；② 账号当日额度耗尽（换号重发才能恢复）
                    if !msg.starts_with(STREAM_DISCONNECT_PREFIX) && !msg.starts_with(STREAM_QUOTA_PREFIX) {
                        return Some((Err(msg), st));
                    }
                    if st.attempts >= STREAM_RETRY_MAX_ATTEMPTS {
                        return Some((
                            Err(format!(
                                "{msg}（已自动重试 {} 次仍失败）",
                                STREAM_RETRY_MAX_ATTEMPTS.saturating_sub(1)
                            )),
                            st,
                        ));
                    }
                    eprintln!(
                        "[gateway] {}，自动重试 {}/{}",
                        if msg.starts_with(STREAM_QUOTA_PREFIX) { "账号额度耗尽，换号重发" } else { "上游流中途断开且尚未产出内容" },
                        st.attempts, STREAM_RETRY_MAX_ATTEMPTS - 1
                    );
                    // 指数退避 + 抖动，避免多个并发请求同时重试打爆上游
                    let backoff = 300u64 * (1u64 << (st.attempts.min(3) - 1));
                    let jitter = (uuid::Uuid::new_v4().as_u128() % 200) as u64;
                    tokio::time::sleep(Duration::from_millis(backoff + jitter)).await;
                    // **先丢弃旧流再重新申请**：旧流可能持有码道会话槽位租约，
                    // 若等新请求拿到槽位后才释放，多个并发重试会各自占着旧槽位去抢新槽位 → 自锁。
                    st.cur = None;
                    // 重新发起请求；失败则退化为普通错误（不再重试）
                    match (st.make)().await {
                        Ok(s) => {
                            st.cur = Some(s);
                            st.attempts += 1;
                        }
                        Err(e) => return Some((Err(e), st)),
                    }
                }
                None => return None, // 正常结束
            }
        }
    }))
}

/// 装箱的流请求 future（供重试闭包使用）
pub type StreamBoxFuture = std::pin::Pin<Box<dyn std::future::Future<Output = Result<EventStream, String>> + Send>>;

/// 「上游流中途断开」错误前缀（可重试标记；重试器据此判定是否值得重发）
pub const STREAM_DISCONNECT_PREFIX: &str = "上游在流式传输中途断开连接";
/// 「账号当日额度/计费次数耗尽」错误前缀。
///
/// 与「中途断开」共用同一套重试机制（都只在**尚未产出内容**时重发），
/// 但语义不同：断开是网络问题（同账号重试），额度耗尽必须**换账号**才能恢复。
pub const STREAM_QUOTA_PREFIX: &str = "账号额度已耗尽";

/// 流式请求的最大尝试次数（首次 + 重试）
pub const STREAM_RETRY_MAX_ATTEMPTS: u32 = 3;

/// 用泵驱动原始字节流 → 统一 EventStream（Done 后最多再等 2s 收尾）
fn pump_stream(kind: SseKind, stream: std::pin::Pin<Box<dyn Stream<Item = Result<bytes::Bytes, String>> + Send>>) -> EventStream {
    Box::pin(futures_util::stream::unfold(Pump::new(kind, stream), |mut p| async move {
        loop {
            if let Some(ev) = p.pop() {
                if matches!(ev, StreamEvent::Done { .. }) {
                    p.finished = true;
                }
                return Some((Ok(ev), p));
            }
            if p.done {
                return p.take_tail().map(|ev| (Ok(ev), p));
            }
            // 已收到结束事件：最多再等 2s 收尾（usage / 剩余帧），避免上游不关闭连接时客户端挂死
            let next = if p.finished {
                match tokio::time::timeout(Duration::from_millis(2000), p.stream.next()).await {
                    Ok(v) => v,
                    Err(_) => return p.take_tail().map(|ev| (Ok(ev), p)),
                }
            } else {
                p.stream.next().await
            };
            match next {
                Some(Ok(chunk)) => p.feed(&chunk),
                Some(Err(e)) => {
                    // 统一「中途断开」前缀（见 stream_error_message），便于上层自动重试
                    return Some((Err(stream_error_message(&e)), p));
                }
                None => {
                    p.done = true;
                    if let Some(ev) = p.take_tail() {
                        return Some((Ok(ev), p));
                    }
                    return None;
                }
            }
        }
    }))
}

/// OpenAI 线格式 SSE → EventStream
pub fn parse_openai_sse(stream: impl Stream<Item = Result<bytes::Bytes, String>> + Send + 'static) -> EventStream {
    pump_stream(SseKind::OpenAi, Box::pin(stream))
}

/// Trae 自定义 SSE → EventStream
pub fn parse_trae_sse(stream: impl Stream<Item = Result<bytes::Bytes, String>> + Send + 'static) -> EventStream {
    pump_stream(SseKind::Trae, Box::pin(stream))
}

/// 豆包网页 samantha SSE → 统一事件流
pub fn parse_doubao_sse(stream: impl Stream<Item = Result<bytes::Bytes, String>> + Send + 'static) -> EventStream {
    pump_stream(SseKind::DoubaoSamantha, Box::pin(stream))
}

/// 豆包桌面端主端点 SSE → 统一事件流。
pub fn parse_doubao_main_sse(stream: impl Stream<Item = Result<bytes::Bytes, String>> + Send + 'static) -> EventStream {
    pump_stream(SseKind::DoubaoMain, Box::pin(stream))
}

/// Trae CN 主通道（agent-v3 任务）SSE → 统一事件流。
/// `declared` 是本次请求声明的工具名，用于把 `client_<name>` 还原成 `<name>`。
pub fn parse_trae_agent_sse(
    stream: impl Stream<Item = Result<bytes::Bytes, String>> + Send + 'static,
    declared: std::collections::HashSet<String>,
) -> EventStream {
    let mut p = Pump::new(SseKind::TraeAgent, Box::pin(stream));
    p.agent_declared = declared;
    Box::pin(futures_util::stream::unfold(p, |mut p| async move {
        loop {
            if let Some(ev) = p.pop() {
                if matches!(ev, StreamEvent::Done { .. }) {
                    p.finished = true;
                }
                return Some((Ok(ev), p));
            }
            if p.done {
                return p.take_tail().map(|ev| (Ok(ev), p));
            }
            let next = if p.finished {
                match tokio::time::timeout(Duration::from_millis(2000), p.stream.next()).await {
                    Ok(v) => v,
                    Err(_) => return p.take_tail().map(|ev| (Ok(ev), p)),
                }
            } else {
                p.stream.next().await
            };
            match next {
                Some(Ok(chunk)) => p.feed(&chunk),
                Some(Err(e)) => return Some((Err(stream_error_message(&e)), p)),
                None => {
                    p.done = true;
                    if let Some(ev) = p.take_tail() {
                        return Some((Ok(ev), p));
                    }
                    return None;
                }
            }
        }
    }))
}

/// agent tool_call 参数分片合并：字符串按「完整前缀替换 / 否则追加」，其它值取最新。
/// Trae CN v5 generate SSE → 统一事件流（带本次声明的工具名，用于过滤内部工具调用）。
pub fn parse_trae_v5_sse(
    stream: impl Stream<Item = Result<bytes::Bytes, String>> + Send + 'static,
    declared: std::collections::HashSet<String>,
) -> EventStream {
    let mut p = Pump::new(SseKind::TraeV5, Box::pin(stream));
    p.v5_declared = declared;
    Box::pin(futures_util::stream::unfold(p, |mut p| async move {
        loop {
            if let Some(ev) = p.pop() {
                if matches!(ev, StreamEvent::Done { .. }) {
                    p.finished = true;
                }
                return Some((Ok(ev), p));
            }
            if p.done {
                return p.take_tail().map(|ev| (Ok(ev), p));
            }
            let next = if p.finished {
                match tokio::time::timeout(Duration::from_millis(2000), p.stream.next()).await {
                    Ok(v) => v,
                    Err(_) => return p.take_tail().map(|ev| (Ok(ev), p)),
                }
            } else {
                p.stream.next().await
            };
            match next {
                Some(Ok(chunk)) => p.feed(&chunk),
                Some(Err(e)) => return Some((Err(stream_error_message(&e)), p)),
                None => {
                    p.done = true;
                    if let Some(ev) = p.take_tail() {
                        return Some((Ok(ev), p));
                    }
                    return None;
                }
            }
        }
    }))
}

/// agent tool_call 参数分片合并：字符串按「完整前缀替换 / 否则追加」，其它值取最新。
fn merge_agent_args(pieces: &[Value]) -> Value {
    let mut order: Vec<String> = Vec::new();
    let mut acc: std::collections::HashMap<String, (String, Value)> = std::collections::HashMap::new();
    for p in pieces {
        let obj: Value = match p {
            Value::String(s) => match serde_json::from_str::<Value>(s) {
                Ok(v) => v,
                Err(_) => continue,
            },
            v => v.clone(),
        };
        let Some(map) = obj.as_object() else { continue };
        for (k, v) in map {
            let entry = acc.entry(k.clone()).or_insert_with(|| {
                order.push(k.clone());
                (String::new(), Value::Null)
            });
            if let Some(s) = v.as_str() {
                if s.is_empty() {
                    continue;
                }
                if entry.0.is_empty() || s.starts_with(entry.0.as_str()) {
                    entry.0 = s.to_string();
                } else {
                    entry.0.push_str(s);
                }
            } else {
                entry.1 = v.clone();
            }
        }
    }
    let mut out = serde_json::Map::new();
    for k in order {
        if let Some((s, raw)) = acc.remove(&k) {
            if !s.is_empty() {
                out.insert(k, Value::String(s));
            } else if !raw.is_null() {
                out.insert(k, raw);
            }
        }
    }
    Value::Object(out)
}

/// `run_mcp` 包装调用拆回真正被调用的工具（`client_<name>` → `<name>`）。
fn unwrap_agent_call(
    name: &str,
    args: Value,
    declared: &std::collections::HashSet<String>,
) -> (String, Value) {
    // 模型有时直接调 `client_<name>`（工具的 full_label），声明里有原名就还原
    if let Some(stripped) = name.strip_prefix("client_") {
        if declared.contains(stripped) {
            return (stripped.to_string(), args);
        }
    }
    if name != "run_mcp" || !args.is_object() {
        return (name.to_string(), if args.is_object() { args } else { json!({}) });
    }
    let mut inner = args
        .get("tool_name")
        .or_else(|| args.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if inner.is_empty() {
        return (name.to_string(), args);
    }
    if let Some(stripped) = inner.strip_prefix("client_") {
        if declared.is_empty() || declared.contains(stripped) {
            inner = stripped.to_string();
        }
    }
    let mut a = args.get("args").or_else(|| args.get("arguments")).cloned().unwrap_or_else(|| json!({}));
    if let Some(s) = a.as_str() {
        a = serde_json::from_str::<Value>(s).unwrap_or_else(|_| json!({ "arguments": s }));
    }
    if !a.is_object() {
        a = json!({});
    }
    (inner, a)
}
// ============================ 豆包（网页 samantha） ============================

/// 豆包桌面端主端点（对齐 dsh-connect-doubao-plus WIRE.md，2026-12-26 实测 200 SSE）。
const DOUBAO_MAIN_CHAT_URL: &str = "https://www.doubao.com/chat/completion";
/// 旧端点：仅在主通道 404 / 协议错误 / 参数拒绝时兜底。
const DOUBAO_LEGACY_CHAT_URL: &str = "https://www.doubao.com/samantha/chat/completion";
const DOUBAO_BRIEF_LIST_URL: &str = "https://www.doubao.com/alice/slot/action_bar_v3/brief_list";
const DOUBAO_DESKTOP_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/147.0.0.0 Safari/537.36 SamanthaDoubao/2.41.12";
const DOUBAO_CHAT_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/142.0.0.0 Safari/537.36";

/// 豆包网页会话缓存：Cookie 会随网页轮换，但 5 分钟内足够复用；
/// 过期或 401 时重新从专用登录配置读取（只读 Cookie，不落库）。
static DOUBAO_WEB_CACHE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, (credit_core::adapters::doubao_ui::DoubaoWebSession, Instant)>>> =
    std::sync::OnceLock::new();
/// 首次读会话要启动一次专用浏览器；并发请求只允许一个去启动，其余等缓存。
static DOUBAO_SESSION_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn doubao_cached_session(key: &str, ttl: Duration) -> Option<credit_core::adapters::doubao_ui::DoubaoWebSession> {
    let map = DOUBAO_WEB_CACHE.get_or_init(|| std::sync::Mutex::new(Default::default()));
    let g = map.lock().unwrap_or_else(|e| e.into_inner());
    g.get(key).filter(|(_, at)| at.elapsed() < ttl).map(|(s, _)| s.clone())
}

fn doubao_store_session(key: &str, session: credit_core::adapters::doubao_ui::DoubaoWebSession) {
    let map = DOUBAO_WEB_CACHE.get_or_init(|| std::sync::Mutex::new(Default::default()));
    let mut g = map.lock().unwrap_or_else(|e| e.into_inner());
    g.insert(key.to_string(), (session, Instant::now()));
}

pub fn invalidate_doubao_session(key: &str) {
    let map = DOUBAO_WEB_CACHE.get_or_init(|| std::sync::Mutex::new(Default::default()));
    let mut g = map.lock().unwrap_or_else(|e| e.into_inner());
    g.remove(key);
}

fn doubao_profile_key(cred: &Cred) -> Result<String, String> {
    cred.meta.get("profileKey").and_then(Value::as_str)
        .filter(|k| !k.is_empty())
        .map(|k| k.to_string())
        .ok_or_else(|| "豆包账号未绑定专用登录配置；请先在账号管理完成豆包登录".to_string())
}

async fn doubao_session(cred: &Cred) -> Result<credit_core::adapters::doubao_ui::DoubaoWebSession, String> {
    let key = doubao_profile_key(cred)?;
    if let Some(s) = doubao_cached_session(&key, Duration::from_secs(180)) {
        return Ok(s);
    }
    let _guard = DOUBAO_SESSION_LOCK.lock().await;
    if let Some(s) = doubao_cached_session(&key, Duration::from_secs(180)) {
        return Ok(s);
    }
    let s = credit_core::adapters::doubao_ui::web_session(&key).await
        .map_err(|e| format!("读取豆包网页会话失败：{e}"))?;
    doubao_store_session(&key, s.clone());
    Ok(s)
}

fn doubao_cookie_value(header: &str, name: &str) -> String {
    header.split(';').filter_map(|p| p.trim().split_once('='))
        .find(|(k, _)| *k == name).map(|(_, v)| v.to_string()).unwrap_or_default()
}

fn doubao_error_text(status: reqwest::StatusCode, body: &str) -> String {
    let trimmed = body.trim();
    let (code, msg) = serde_json::from_str::<Value>(trimmed).ok()
        .map(|v| {
            let code = v.get("code").or_else(|| v.get("error_code"))
                .and_then(|c| c.as_i64()).unwrap_or_default();
            let msg = v.get("msg").or_else(|| v.get("message")).and_then(|m| m.as_str())
                .unwrap_or("豆包请求失败").to_string();
            (code, msg)
        }).unwrap_or((0, truncate(trimmed, 300)));
    match code {
        710012001 => "豆包网页登录已过期，请在账号管理重新登录豆包".to_string(),
        710022002 => "豆包当前访问频繁（710022002），请稍后重试".to_string(),
        710022004 => "豆包要求安全验证（710022004），请打开豆包专用登录窗口完成验证后重试".to_string(),
        _ => format!("豆包 HTTP {}: {}", status.as_u16(), if msg.is_empty() { "请求失败" } else { &msg }),
    }
}

/// 豆包桌面端固定顺序 query（32 项，web_tab_id 每请求换新；对齐 WIRE.md）。
fn doubao_desktop_query(s: &credit_core::adapters::doubao_ui::DoubaoWebSession, tab: &str) -> String {
    let web_id = if s.web_id.is_empty() { s.device_id.as_str() } else { s.web_id.as_str() };
    let tea_uuid = if s.tea_uuid.is_empty() { web_id } else { s.tea_uuid.as_str() };
    let fp = format!("verify_{}", s.device_id);
    let pairs = [
        ("version_code", "20800"), ("language", "zh"), ("device_platform", "web"), ("doubao_device_platform", "desktop"),
        ("aid", "582478"), ("os", "windows"), ("real_aid", "582478"), ("pkg_type", "release_version"),
        ("device_id", s.device_id.as_str()), ("pc_version", "2.41.12"), ("doubao_pc_version", "2.41.12"),
        ("web_id", web_id), ("tea_uuid", tea_uuid), ("region", "CN"), ("sys_region", "CN"),
        ("samantha_web", "1"), ("web_platform", "desktop"), ("use-olympus-account", "1"), ("runtime", "web"),
        ("runtime_version", "3.50.4"), ("client_platform", "pc_client"), ("chromium_version", "147.0.7727.149"),
        ("channel", "win"), ("fp", fp.as_str()), ("web_tab_id", tab), ("device_access_capabilities", "2"),
        ("include_self", "true"), ("aggregate_by_pc_uuid", "true"),
        ("device_classes", "1"), ("device_classes", "2"), ("device_classes", "3"),
    ];
    let mut base = reqwest::Url::parse("https://www.doubao.com/").expect("static url");
    { let mut q = base.query_pairs_mut(); for (k, v) in pairs { q.append_pair(k, v); } }
    base.query().unwrap_or("").to_string()
}

/// 桌面端有序请求头（curl_cffi chrome146 顺序；不生成 a_bogus/msToken 签名）。
fn doubao_desktop_headers(s: &credit_core::adapters::doubao_ui::DoubaoWebSession) -> Vec<(String, String)> {
    let csrf = doubao_cookie_value(&s.cookie_header, "passport_csrf_token");
    let mut hs = vec![
        ("User-Agent".into(), DOUBAO_DESKTOP_UA.into()),
        ("Referer".into(), "chrome://doubao-chat/".into()),
        ("accept".into(), "*/*".into()),
        ("accept-language".into(), "zh-CN,zh;q=0.9".into()),
        ("sec-ch-ua".into(), "\"Chromium\";v=\"147\", \"Not.A/Brand\";v=\"8\"".into()),
        ("sec-ch-ua-mobile".into(), "?0".into()),
        ("sec-ch-ua-platform".into(), "\"Windows\"".into()),
        ("sec-fetch-dest".into(), "empty".into()),
        ("sec-fetch-mode".into(), "cors".into()),
        ("sec-fetch-site".into(), "same-origin".into()),
        ("agw-js-conv".into(), "str".into()),
        ("x-flow-trace".into(), format!("{}-01", uuid::Uuid::new_v4().simple())),
        ("last-event-id".into(), "undefined".into()),
        ("cookie".into(), s.cookie_header.clone()),
        ("content-type".into(), "application/json".into()),
        ("accept-encoding".into(), "identity".into()),
    ];
    if !csrf.is_empty() { hs.push(("x-tt-passport-csrf-token".into(), csrf)); }
    hs
}

/// 豆包模型清单：静态兜底 23 个官方预设（brief_list 实测）。
pub fn doubao_models() -> Vec<ModelInfo> {
    let mut out: Vec<ModelInfo> = crate::protocol::DOUBAO_MODEL_CATALOG.iter().map(|(id, name, _, _, _, _, _)| ModelInfo {
        id: (*id).into(), name: (*name).into(),
        context_window: Some(256_000), max_tokens: None, credit_multiplier: None, supports_images: Some(false),
    }).collect();
    // 兼容历史别名（旧客户端/旧配置仍选 doubao / doubao-deep-think）
    out.push(ModelInfo { id: "doubao".into(), name: "豆包（自动）".into(), context_window: Some(256_000),
        max_tokens: None, credit_multiplier: None, supports_images: Some(false) });
    out.push(ModelInfo { id: "doubao-deep-think".into(), name: "豆包 · 深度思考".into(), context_window: Some(256_000),
        max_tokens: None, credit_multiplier: None, supports_images: Some(false) });
    out
}

/// 从官方 brief_list 动态刷新模型目录（30 分钟缓存，失败保留静态清单）。
pub async fn doubao_fetch_models(cred: &Cred) -> Result<Vec<ModelInfo>, PlatformError> {
    let session = doubao_session(cred).await.map_err(|e| PlatformError::Local(e))?;
    let mut url = reqwest::Url::parse(DOUBAO_BRIEF_LIST_URL).map_err(|e| PlatformError::Local(e.to_string()))?;
    url.set_query(Some(&doubao_desktop_query(&session, &uuid::Uuid::new_v4().to_string())));
    let mut req = http_client().post(url);
    for (k, v) in doubao_desktop_headers(&session) { req = req.header(k, v); }
    let resp = req.json(&json!({"language_code":"zh","bot_id":"7338286299411103781"})).send().await
        .map_err(|e| PlatformError::Network(e.to_string()))?;
    if !resp.status().is_success() { return Ok(doubao_models()); }
    let v: Value = resp.json().await.map_err(|e| PlatformError::Format(e.to_string()))?;
    let mut out = Vec::new();
    for e in v.pointer("/data/entry_list").and_then(Value::as_array).into_iter().flatten() {
        let items = e.pointer("/active_switch_conf/menu_conf_v2/model_list/item_list")
            .or_else(|| e.pointer("/active_switch_conf/menu_conf/model_list/item_list")).and_then(Value::as_array);
        for m in items.into_iter().flatten() {
            let name = m.get("name").and_then(Value::as_str).unwrap_or("");
            let key = m.get("model_item_key").and_then(Value::as_str).unwrap_or("");
            if name.is_empty() || key.is_empty() { continue; }
            let id = crate::protocol::DOUBAO_MODEL_CATALOG.iter()
                .find(|(_, _, k, _, _, _, _)| *k == key)
                .map(|(id, _, _, _, _, _, _)| (*id).to_string())
                .unwrap_or_else(|| format!("doubao-{}", key));
            out.push(ModelInfo { id, name: name.to_string(), context_window: Some(256_000),
                max_tokens: None, credit_multiplier: None, supports_images: Some(false) });
        }
    }
    if out.is_empty() { Ok(doubao_models()) } else { Ok(out) }
}

/// 豆包桌面主端点对话：主 `/chat/completion` 失败（404/参数/协议）自动回退旧 `/samantha/chat/completion`。
pub async fn doubao_main_chat_stream(
    cred: &Cred, messages: &[Value], system: &str, model: &str, reasoning_effort: Option<&str>,
) -> Result<EventStream, String> {
    let session = doubao_session(cred).await?;
    let url = format!("{}?{}", DOUBAO_MAIN_CHAT_URL, doubao_desktop_query(&session, &uuid::Uuid::new_v4().to_string()));
    let body = crate::protocol::doubao_main_chat_body(messages, system, model, reasoning_effort);
    let mut req = stream_client().post(url);
    for (k, v) in doubao_desktop_headers(&session) { req = req.header(k, v); }
    let resp = req.json(&body).send().await.map_err(|e| format!("豆包网络错误：{e}"))?;
    let status = resp.status();
    let is_sse = resp.headers().get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok()).unwrap_or("").contains("text/event-stream");
    let legacy_body = crate::protocol::doubao_chat_body(messages, system, model);
    let cred_copy = cred.clone();
    let fallback = move || {
        let cred = cred_copy.clone();
        let body = legacy_body.clone();
        Box::pin(async move { doubao_chat_stream(&cred, body).await }) as StreamBoxFuture
    };
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        if let Ok(k) = doubao_profile_key(&cred) { invalidate_doubao_session(&k); }
        return Err(doubao_error_text(status, &resp.text().await.unwrap_or_default()));
    }
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        if text.contains("710012001") || text.contains("登录已过期") {
            if let Ok(k) = doubao_profile_key(&cred) { invalidate_doubao_session(&k); }
            return Err(doubao_error_text(status, &text));
        }
        // 404 / 5xx / 参数错误：旧端点兜底（与插件 fallback_mode=auto 一致）
        return fallback().await;
    }
    if !is_sse {
        let text = resp.text().await.unwrap_or_default();
        if text.contains("710012001") || text.contains("登录已过期") {
            if let Ok(k) = doubao_profile_key(&cred) { invalidate_doubao_session(&k); }
            return Err(doubao_error_text(status, &text));
        }
        return fallback().await;
    }
    // 主端点返回了 SSE 但首帧即参数/协议错误时，无内容地切到旧端点。
    let main = parse_doubao_main_sse(into_sse_stream(resp.bytes_stream())).map(|ev| match ev {
        Ok(StreamEvent::Error(msg, code))
            if matches!(code.as_str(), "710020202" | "710010702" | "format") =>
        Err(format!("{STREAM_DISCONNECT_PREFIX}（主端点不兼容，回退旧端点）：{msg}")),
        other => other,
    });
    Ok(retry_stream_with(Box::pin(main), fallback))
}

/// 豆包旧端点对话：同一账号的 Cookie 会话 → samantha SSE → OpenAI 事件流。
pub async fn doubao_chat_stream(cred: &Cred, body: Value) -> Result<EventStream, String> {
    let session = doubao_session(cred).await?;
    let mut url = reqwest::Url::parse(DOUBAO_LEGACY_CHAT_URL).map_err(|e| e.to_string())?;
    let web_id = if session.web_id.is_empty() { &session.device_id } else { &session.web_id };
    let tea_uuid = if session.tea_uuid.is_empty() { web_id } else { &session.tea_uuid };
    let web_tab_id = uuid::Uuid::new_v4().to_string();
    {
        let mut q = url.query_pairs_mut();
        for (k, v) in [
            ("aid", "582478"), ("real_aid", "582478"),
            ("device_id", session.device_id.as_str()), ("tea_uuid", tea_uuid),
            ("web_id", web_id), ("device_platform", "web"), ("language", "zh"),
            ("region", "CN"), ("sys_region", "CN"),
            ("pkg_type", "release_version"), ("version_code", "20800"),
            ("pc_version", "2.1.7"), ("chromium_version", "147.0.7727.149"),
            ("client_platform", "pc_client"), ("runtime", "web"),
            ("runtime_version", "3.5.4"), ("samantha_web", "1"),
            ("use-olympus-account", "1"), ("fp", session.fp.as_str()),
            ("web_tab_id", web_tab_id.as_str()),
        ] { q.append_pair(k, v); }
        if !session.ms_token.is_empty() { q.append_pair("msToken", &session.ms_token); }
    }
    let csrf = doubao_cookie_value(&session.cookie_header, "passport_csrf_token");
    let mut req = stream_client().post(url)
        .header("Accept", "text/event-stream")
        .header("Content-Type", "application/json")
        .header("Agw-Js-Conv", "str")
        .header("Origin", "https://www.doubao.com")
        .header("Referer", "https://www.doubao.com/chat/")
        .header("User-Agent", DOUBAO_CHAT_UA)
        .header("Accept-Language", "zh-CN,zh;q=0.9")
        .header("Cookie", session.cookie_header.as_str());
    if !csrf.is_empty() { req = req.header("x-tt-passport-csrf-token", csrf); }
    let resp = req.json(&body).send().await.map_err(|e| format!("豆包网络错误：{e}"))?;
    let status = resp.status();
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        if let Ok(k) = doubao_profile_key(cred) { invalidate_doubao_session(&k); }
        return Err(doubao_error_text(status, &resp.text().await.unwrap_or_default()));
    }
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        if body.contains("710012001") || body.contains("登录已过期") {
            if let Ok(k) = doubao_profile_key(cred) { invalidate_doubao_session(&k); }
        }
        return Err(doubao_error_text(status, &body));
    }
    let is_sse = resp.headers().get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok()).unwrap_or("").contains("text/event-stream");
    if !is_sse {
        let body = resp.text().await.unwrap_or_default();
        if body.contains("710012001") || body.contains("登录已过期") {
            if let Ok(k) = doubao_profile_key(cred) { invalidate_doubao_session(&k); }
        }
        return Err(doubao_error_text(status, &body));
    }
    Ok(parse_doubao_sse(into_sse_stream(resp.bytes_stream())))
}

// ============================ ZCode（智谱） ============================

/// 智谱模型清单。
///
/// **首选：服务端按账号下发的 `builtinModels`**（`/api/v1/client/configs` 的 `data.builtinModels`）。
/// 2026-11-21 实测：该列表已按账号权益过滤（无权益的 GLM-5.2 / GLM-5-Turbo 不在其中），
/// 并带 `contextWindow` / `maxCompletionTokens` / `capabilities.vision` / `reasoning` 元数据。
/// 用它做模型源可以**避免把无权益模型暴露给调用方**（每次 3006 都是无谓的上游请求
/// 与潜在风控信号）。
///
/// 回落清单（服务端不可达时）：官方客户端 builtin 目录声明
/// GLM-5.3-Flash / GLM-5.2 / GLM-5-Turbo / GLM-5.3，按账号权益放开。
pub async fn zcode_fetch_models(cred: &Cred) -> Result<Vec<ModelInfo>, PlatformError> {
    if let Ok(list) = credit_core::adapters::zcode::fetch_builtin_models(cred).await {
        if !list.is_empty() {
            return Ok(list.into_iter().map(|m| ModelInfo {
                id: m.model_id,
                name: m.name,
                context_window: m.context_window,
                max_tokens: m.max_completion_tokens,
                credit_multiplier: None,
                supports_images: m.supports_images,
            }).collect());
        }
    }
    let mut out = Vec::new();
    for (id, name, ctx) in [
        ("GLM-5.3-Flash", "GLM-5.3-Flash", 200_000u64),
        ("GLM-5.2", "GLM-5.2", 128_000),
        ("GLM-5-Turbo", "GLM-5-Turbo", 128_000),
        // Coding Plan 档模型（账号带 coding plan 权益时可用）
        ("GLM-5.3", "GLM-5.3", 200_000),
    ] {
        out.push(ModelInfo { id: id.into(), name: name.into(), context_window: Some(ctx), max_tokens: None, credit_multiplier: None, supports_images: None });
    }
    Ok(out)
}

/// 环境变量里的智谱开放平台 API Key（不含账号 meta；供「没有 ZCode 账号也能用」判断）
pub fn zcode_env_api_key() -> Option<String> {
    for k in ["ZCODE_API_KEY", "ZHIPU_API_KEY", "BIGMODEL_API_KEY"] {
        if let Ok(v) = std::env::var(k) {
            let v = v.trim().to_string();
            if !v.is_empty() {
                return Some(v);
            }
        }
    }
    None
}

/// 取 ZCode 的智谱开放平台 API Key（若有）。
///
/// 来源优先级：
/// 1. 账号凭据 `meta.apiKey`（账号管理里显式填的 key）；
/// 2. 环境变量 `ZCODE_API_KEY` / `ZHIPU_API_KEY`（本机快速启用）。
///
/// 这是**官方支持、无渠道风控**的长期稳定通道，优先于 ZCode 套餐通道。
fn zcode_api_key(cred: &Cred) -> Option<String> {
    let from_meta = cred.meta.get("apiKey").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    if !from_meta.is_empty() {
        return Some(from_meta);
    }
    zcode_env_api_key()
}

/// 网关内部 OpenAI 线格式 body → 智谱开放平台 v4 请求体。
///
/// 只做两件事：
/// - `system` 字符串折进 `messages` 首条（v4 接口只认 messages 里的 system 角色）；
/// - `reasoning_effort` → `thinking`（v4 用 thinking.type 控制思考链）。
fn zcode_apikey_body(body: &Value) -> Value {
    let mut out = body.clone();
    if let Some(o) = out.as_object_mut() {
        let system = o.remove("system").and_then(|v| v.as_str().map(|s| s.to_string())).unwrap_or_default();
        if !system.trim().is_empty() {
            if let Some(msgs) = o.get_mut("messages").and_then(|m| m.as_array_mut()) {
                msgs.insert(0, json!({ "role": "system", "content": system }));
            }
        }
        if let Some(v) = o.remove("reasoning_effort") {
            let eff = v.as_str().unwrap_or("").to_string();
            o.insert("thinking".into(), if matches!(eff.as_str(), "off" | "none") {
                json!({ "type": "disabled" })
            } else {
                json!({ "type": "enabled" })
            });
        }
        o.insert("stream".into(), Value::Bool(true));
    }
    out
}

/// ZCode Start Plan 的防封控制器：冷却 + 节流。
///
/// 依据（对官方客户端与线上配置的逆向结论）：
/// - Start Plan 的模型请求是否要人机验证由服务端 `captcha.skip_model_request` 决定；
///   若为 `false` 而我们不带验证码头直连，就会被判"非官方客户端"并累积风控。
/// - 被拒（`3012`）后继续高频试探只会加深风控，必须**冷却**。
/// - 上游判定也看行为分布：常驻进程连发与官方客户端"一次一两轮"差异极大，
///   因此给 Start Plan 加最小请求间隔（带抖动），默认 1500ms，
///   可用 `ZCODE_STARTPLAN_MIN_INTERVAL_MS` 覆盖（0 = 关闭）。
// const ZCODE_STARTPLAN_COOLDOWN: Duration = Duration::from_secs(30 * 60); // 已移至 credit_core
#[allow(dead_code)]
fn zcode_startplan_min_interval() -> Duration {
    let ms = std::env::var("ZCODE_STARTPLAN_MIN_INTERVAL_MS").ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(1500);
    Duration::from_millis(ms)
}

// 以下函数已移至 credit_core::adapters::zcode_client_simulator 模块中
// - zcode_startplan_in_cooldown
// - zcode_startplan_mark_blocked
// - zcode_startplan_pace
// - zcode_startplan_acquire
// - zcode_captcha_param
// 请直接使用 credit_core::adapters::zcode_client_simulator::*

/// ZCode 直连智谱开放平台（**API Key 通道**）：`POST {ZCODE_CHAT_BASE}{ZCODE_CHAT_PATH}`。
///
/// 为什么这条最稳：智谱开放平台 `/api/paas/v4/chat/completions` 是**公开标准接口**，
/// 走 `Authorization: Bearer <API Key>`，没有 ZCode 那套「仅官方客户端」渠道校验
/// （`code=3012` / `code=11128 Illegal API invocation from an unapproved channel`），
/// 也不受 Start Plan 账号风控封禁影响。只要 API Key 有余额就能一直用。
///
/// 入参仍是网关内部的 OpenAI 线格式（model/messages/system/stream/max_tokens/tools），
/// 这里只把 `system` 折进 messages 首条、`reasoning_effort` 映射成 `thinking` 后直接转发。
pub async fn zcode_apikey_chat_stream(api_key: &str, body: Value) -> Result<EventStream, String> {
    let out = zcode_apikey_body(&body);

    let url = format!("{}{}", ZCODE_CHAT_BASE, ZCODE_CHAT_PATH);
    let mut req = stream_client()
        .post(&url)
        .header("Authorization", format!("Bearer {api_key}"))
        .header("Content-Type", "application/json")
        .header("Accept", "text/event-stream")
        .json(&out);
    // 官方 SDK 的渠道标识（智谱开放平台不需要，但带上无副作用，便于排障）
    req = req.header("User-Agent", "ZCode/3.18.2");
    let resp = req.send().await.map_err(|e| format!("ZCode(API Key) 请求失败（{url}）：{e}"))?;
    let st = resp.status().as_u16();
    if st == 200 {
        return Ok(parse_openai_sse(into_sse_stream(resp.bytes_stream())));
    }
    let txt = resp.text().await.unwrap_or_default();
    let t = truncate(&txt, 300);
    if st == 401 || st == 403 {
        return Err(format!("ZCode(API Key) 鉴权失败（HTTP {st}）：API Key 无效或已过期，请重新填写。原始：{t}"));
    }
    if txt.contains("1113") || txt.contains("余额") || txt.contains("resource") {
        return Err(format!("ZCode(API Key) 余额不足或无可用资源包（HTTP {st}）：请到智谱开放平台充值。原始：{t}"));
    }
    if txt.contains("11128") {
        return Err(format!("ZCode(API Key) 渠道被拦截（HTTP {st}，code=11128）：该 Key 所属渠道未开通此模型。原始：{t}"));
    }
    Err(format!("ZCode(API Key) 返回 HTTP {st}：{t}"))
}

/// ZCode chat 通道（**套餐通道**；有 API Key 时优先走 API Key 通道）。
///
/// **① 首选：智谱开放平台 API Key 通道（官方标准接口，无渠道风控，长期最稳）**
///    `POST https://open.bigmodel.cn/api/paas/v4/chat/completions`
///    凭据 = API Key（环境变量 ZCODE_API_KEY）
///
/// **② 次选：Start Plan 专属端点（官方同款，通过客户端模拟器）**
///    `POST https://zcode.z.ai/api/v1/zcode-plan/anthropic/v1/messages`
///    凭据 = 本机 ZCode 的 `zcodejwttoken`（长效会话 JWT，无 exp）+ 动态 access_token
///
///    该端点有服务端「仅官方客户端」闸门（`code=3012` / HTTP 405）。
///    通过完整模拟官方客户端行为（请求头 + System 块 + 验证码）来绕过。
pub async fn zcode_chat_stream(cred: &Cred, body: Value) -> Result<EventStream, String> {
    // —— ⓪ 首选：智谱开放平台 API Key 通道（官方标准接口，无渠道风控，长期最稳）——
    if let Some(key) = zcode_api_key(cred) {
        return zcode_apikey_chat_stream(&key, body).await;
    }

    // —— ① Start Plan 专属端点（通过客户端模拟器）——
    
    // 1. 获取模拟器实例并加载凭据
    let simulator = credit_core::adapters::zcode_client_simulator::get_simulator();
    
    // 2. 确保已加载凭据（从本地客户端读取）
    {
        let mut sim = simulator.lock().map_err(|e| format!("Failed to lock simulator: {}", e))?;
        if sim.get_auth_info().is_none() {
            sim.load_from_local_client()
                .map_err(|e| format!("Failed to load ZCode credentials from local client: {}", e))?;
        }
    }
    
    // 3. 获取必要的认证信息
    let device_mid = simulator.lock().unwrap().get_device_mid();
    if device_mid.is_empty() {
        return Err("Device Mid not found in credentials".to_string());
    }
    
    // 4. 获取 fresh access_token（用于对话）- 从完整的 auth 对象获取
    let access_token = {
        // 先提取所有必要的数据
        let (jwt, device_mid, access_token_raw) = {
            let sim = simulator.lock().unwrap();
            let auth = sim.get_auth_info()
                .ok_or("No authentication data available")?;
            
            (
                auth.zcode_jwt.clone().ok_or("No zcodejwttoken")?,
                auth.device_mid.clone(),
                auth.access_token.clone()
            )
        }; // sim 在这里释放
        
        // 现在可以安全地调用 async 函数
        let mut meta = serde_json::Map::new();
        meta.insert("zcodeJwt".to_string(), json!(jwt));
        meta.insert("deviceMid".to_string(), json!(device_mid));
        
        let cred = credit_core::adapters::Cred {
            provider: "zcode".to_string(),
            token: access_token_raw,
            uid: "".to_string(),
            name: "".to_string(),
            refresh_token: None,
            expires_at: None,
            meta: serde_json::Value::Object(meta),
        };
        
        credit_core::adapters::zcode::fresh_bigmodel_token(&cred).await
            .map_err(|e| format!("Failed to get fresh access token: {}", e))?
    };
    
    // 5. 生成完整的官方请求头
    let mut headers = {
        let sim = simulator.lock().unwrap();
        sim.generate_request_headers(&access_token)
    };
    
    // 6. 添加验证码参数（如果可用）
    let has_captcha = credit_core::adapters::zcode_client_simulator::zcode_captcha_param(cred).is_some() 
        || std::env::var("ZCODE_CAPTCHA_VERIFY_PARAM").is_ok();
    
    if has_captcha {
        headers = {
            let sim = simulator.lock().unwrap();
            sim.add_captcha_headers(headers)
        };
        
        // 设置验证码区域
        let region = cred.meta.get("captchaRegion").and_then(|v| v.as_str())
            .map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
            .or_else(|| std::env::var("ZCODE_CAPTCHA_VERIFY_REGION").ok()
                .map(|s| s.trim().to_string()).filter(|s| !s.is_empty()));
        
        if let Some(region) = region {
            headers.push(("X-Aliyun-Captcha-Verify-Region".to_string(), region));
        }
    } else {
        // 检查是否需要验证码
        if let Some(true) = credit_core::adapters::zcode::model_request_needs_captcha(cred).await {
            return Err(
                "ZCode Start Plan 当前被服务端要求「模型请求人机验证」（captcha.skip_model_request=false）。\
                 直连请求缺少 `X-Aliyun-Captcha-Verify-Param` 会被判为非官方客户端并累积风控。\
                 \n出路：\
                 ① 在官方 ZCode 客户端里正常发一条消息（客户端会完成验证），\
                 再用可获取到的一次性 param 填入账号 meta.captchaVerifyParam 或环境变量 ZCODE_CAPTCHA_VERIFY_PARAM；\
                 ② 改用智谱开放平台 API Key（ZCODE_API_KEY，无渠道校验）；\
                 ③ 开通 bigmodel Coding Plan 权益。"
                    .to_string()
            );
        }
    }
    
    // 7. 转换消息格式（OpenAI → Anthropic）
    let msgs: Vec<Value> = body.get("messages").and_then(|m| m.as_array()).cloned().unwrap_or_default();
    let system = body.get("system").and_then(|s| s.as_str()).unwrap_or("").to_string();
    let (a_msgs, sys) = crate::protocol::to_anthropic_messages(&msgs, &system);
    
    // 8. 创建聊天请求体（使用模拟器构造官方格式）
    let model = body.get("model").and_then(|m| m.as_str()).unwrap_or("").to_string();
    let max_tokens = body.get("max_tokens").and_then(|v| v.as_u64()).map(|v| v as u32);
    let tools: Vec<Value> = body.get("tools").and_then(|t| t.as_array()).cloned().unwrap_or_default();
    let tool_choice = body.get("tool_choice").cloned();
    
    let a_body = {
        let sim = simulator.lock().unwrap();
        sim.create_chat_body(&a_msgs, &sys, &model, max_tokens,
                             if !tools.is_empty() { Some(&tools) } else { None },
                             tool_choice.as_ref())
    };
    
    // 9. 节流控制（避免高频请求触发风控）
    let uid_key = if cred.uid.is_empty() { 
        cred.token.chars().take(16).collect::<String>() 
    } else { 
        cred.uid.clone() 
    };
    
    if credit_core::adapters::zcode_client_simulator::zcode_startplan_in_cooldown(&uid_key) {
        eprintln!("[zcode] Start Plan 处于冷却期，等待...");
        credit_core::adapters::zcode_client_simulator::zcode_startplan_pace(&uid_key).await;
    }
    
    // 10. 发送请求到 Start Plan 端点
    let url = format!("{}{}", crate::protocol::ZCODE_PLAN_ANTHROPIC_BASE, crate::protocol::ZCODE_ANTHROPIC_PATH);
    let client = stream_client();
    let mut req = client.post(&url).json(&a_body);
    
    for (k, v) in &headers {
        req = req.header(k, v);
    }
    
    // 11. 并发控制（一次只允许一个请求）
    let slot = credit_core::adapters::zcode_client_simulator::zcode_startplan_acquire().await;
    
    let resp = match req.send().await {
        Ok(r) => r,
        Err(e) => return Err(format!("ZCode 对话端点请求失败（{url}）：{e}")),
    };
    
    let st = resp.status().as_u16();
    if st == 200 {
        let ev = parse_anthropic_sse(into_sse_stream(resp.bytes_stream()));
        // 把许可绑到流上：流读完/被丢弃前一直占着槽位
        return Ok(Box::pin(ev.map(move |x| {
            let _ = &slot;
            x
        })));
    }
    
    let txt = resp.text().await.unwrap_or_default();
    
    // 12. 错误处理
    if txt.contains("请完成安全验证") || txt.to_lowercase().contains("security verification")
        || txt.contains("X-Aliyun-Captcha") || txt.contains("captcha")
    {
        return Err(format!(
            "ZCode 渠道校验要求完成人机验证（阿里云验证码，HTTP {st}）：{txt}。\
             \n【机制】start-plan 模式下模型请求必须携带 `X-Aliyun-Captcha-Verify-Param`；\
             该参数由官方客户端渲染进程跑验证码生成，与设备指纹/行为绑定、一次一用\
             （服务端有 F008 复用检测），网关无法离线生成。\
             \n【出路】① 改用智谱开放平台 API Key（ZCODE_API_KEY，无任何渠道校验）；\
             ② 在官方 ZCode 客户端里正常发一条消息获取有效 param；\
             ③ 开通 bigmodel Coding Plan 走回退通道（不需要验证码头）。"
        ));
    }
    
    if txt.contains("3012") {
        credit_core::adapters::zcode_client_simulator::zcode_startplan_mark_blocked(&uid_key);
        eprintln!("[zcode] Start Plan 被拒（code=3012），进入冷却期");
        return Err(format!(
            "ZCode Start Plan 被拒（code=3012）：{}。\
             \n【原因】Start Plan 是**只允许官方 ZCode 客户端使用**的档位。\
             服务端实施严格的渠道校验（阿里云验证码凭证），第三方网关无法生成该凭证。\
             \n【可用方案】\
             ① 下载并使用 ZCode 官方客户端（https://zcode.z.ai）；\
             ② 在智谱开放平台购买 API Key（设置 ZCODE_API_KEY 环境变量）；\
             ③ 开通 bigmodel Coding Plan 权益。",
            truncate(&txt, 240)
        ));
    }
    
    if txt.contains("3006") {
        return Err(format!(
            "ZCode Start Plan 当前账号无权使用该模型（code=3006）：{txt}；\
             当前账号实测可用 GLM-5.3-Flash / GLM-5.3（GLM-5.2、GLM-5-Turbo 需更高档权益）。\
             也可改用 API Key 通道：设置 ZCODE_API_KEY 环境变量"
        ));
    }
    
    if txt.contains("1113") {
        return Err(format!(
            "ZCode 对话被拒（HTTP {st} code=1113 余额不足或无可用资源包）：{txt}。\
             请到智谱/ZCode 开通套餐，或改用 API Key 通道（ZCODE_API_KEY 环境变量）"
        ));
    }
    
    if txt.contains("401") || st == 401 {
        // 尝试刷新令牌
        let simulator = credit_core::adapters::zcode_client_simulator::get_simulator();
        
        // 重新加载凭据
        {
            let mut sim = simulator.lock().map_err(|e| format!("Failed to lock simulator: {}", e))?;
            match sim.load_from_local_client() {
                Ok(_) => {
                    eprintln!("[ZCode] Successfully reloaded credentials after 401 error");
                    // 重试逻辑由上层处理
                }
                Err(e) => {
                    eprintln!("[ZCode] Failed to reload credentials: {}", e);
                }
            }
        }
        
        return Err(format!(
            "ZCode 令牌被拒（HTTP {st}）：zcodejwttoken 可能已失效，请在 ZCode 客户端重新登录后「扫描本机」\n\
             | 已自动同步并尝试拉起本机 ZCode 客户端刷新令牌；若仍失败，请在 ZCode 客户端重新登录，再点账号管理的「扫描本机」"
        ));
    }
    
    // 其他错误
    Err(format!(
        "ZCode Start Plan 对话失败（HTTP {st}）：{txt}\n\n\
         【说明】当前配置为全部走 Start Plan 端点，不启用回退通道。\
         \n【可用方案】\
         ① 下载并使用 ZCode 官方客户端（https://zcode.z.ai）；\
         ② 在智谱开放平台购买 API Key（设置 ZCODE_API_KEY 环境变量）；\
         ③ 开通 bigmodel Coding Plan 权益。"
    ))
}

// 已移除 zcode_bigmodel_fallback - 不再使用回退通道
// 全部走 Start Plan 端点

// ============================ MiniMax ============================

/// MiniMax 模型清单：anthropic 兼容通道无 models 端点 → 静态已知清单。
/// OAuth token 会话验证 profile 已由 credit-core 的 verify 处理；此处直接给静态目录。
pub async fn minimax_fetch_models(_cred: &Cred) -> Result<Vec<ModelInfo>, PlatformError> {
    // 对齐官方客户端 first-run 目录（asar 逆向 minimax-model-catalog.js；M2.x 已 retired）
    Ok([
        ("MiniMax-M3.1-Flash", "M3.1-Flash", 512_000u64),
        ("MiniMax-M3", "MiniMax-M3", 512_000),
        // 兼容历史：部分账号仍可调 M2.5/M2.7
        ("MiniMax-M2.5", "MiniMax-M2.5", 200_000),
        ("MiniMax-M2.7", "MiniMax-M2.7", 200_000),
    ].into_iter().map(|(id, name, ctx)| ModelInfo {
        id: id.into(), name: name.into(), context_window: Some(ctx),
        max_tokens: None, credit_multiplier: None, supports_images: None,
    }).collect())
}

/// MiniMax chat：POST api.minimaxi.com/anthropic/v1/messages（Anthropic 线格式 SSE）
/// 凭据：OAuth mmoat token（部分会话可用）或 MiniMax API key。401 时报明确错误。
pub async fn minimax_chat_stream(cred: &Cred, body: Value) -> Result<EventStream, String> {
    let url = format!("{MINIMAX_API_BASE}{MINIMAX_ANTHROPIC_PATH}");
    // 轮次阶段：Anthropic 线格式里 tool 结果会变成 `user` 角色的 tool_result 块，
    // 所以判断「最后一条是否携带 tool_result」来区分迭代轮与新一轮。
    let phase = match body.get("messages").and_then(|m| m.as_array()).and_then(|a| a.last()) {
        Some(last) => {
            let has_tool_result = last
                .get("content")
                .and_then(|c| c.as_array())
                .map(|arr| arr.iter().any(|b| b.get("type").and_then(|t| t.as_str()) == Some("tool_result")))
                .unwrap_or(false);
            if has_tool_result { "iteration" } else { "initial" }
        }
        None => "initial",
    };
    let hs = crate::protocol::minimax_chat_headers_phase(&cred.token, phase);
    let mut req = stream_client().post(&url).json(&body);
    for (k, v) in &hs {
        req = req.header(k, v);
    }
    let resp = send_sse(req).await?;
    Ok(parse_anthropic_sse(into_sse_stream(resp.bytes_stream())))
}

/// 把上游流读取错误转成可读消息。
///
/// 上游（BoringSSL/hyper 栈）对「响应已开始、正文读取中途连接被对端掐断」
/// 统一报 `error decoding response body`（底层是 hyper IO 错误）。
/// 译成可读提示并打上统一前缀（`STREAM_DISCONNECT_PREFIX`），
/// 便于上层「早期断开自动重试」识别（见 `retry_stream_with`）。
fn stream_error_message(raw: &str) -> String {
    if raw.contains("error decoding response body") || raw.contains("decoding response") {
        format!("{STREAM_DISCONNECT_PREFIX}（并发会话冲突或上游超时）—— 请重试；原始错误：{raw}")
    } else {
        format!("stream: {raw}")
    }
}

/// Anthropic 线格式 SSE → EventStream（复用 OpenAI 帧格式；事件解码走 anthropic 分支）
pub fn parse_anthropic_sse(stream: impl Stream<Item = Result<bytes::Bytes, String>> + Send + 'static) -> EventStream {
    Box::pin(futures_util::stream::unfold(AnthropicPump::new(stream), |mut p| async move {
        loop {
            if let Some(ev) = p.pop() {
                return Some((Ok(ev), p));
            }
            if p.done {
                return p.take_tail().map(|ev| (Ok(ev), p));
            }
            match p.stream.next().await {
                Some(Ok(chunk)) => p.feed(&chunk),
                Some(Err(e)) => return Some((Err(stream_error_message(&e)), p)),
                None => {
                    p.done = true;
                    if let Some(ev) = p.take_tail() {
                        return Some((Ok(ev), p));
                    }
                    return None;
                }
            }
        }
    }))
}

/// Anthropic SSE 泵（帧格式与 OpenAI 相同：data: 行）。
/// 持有「content block index → tool_calls index」映射：工具参数分片按块归组，
/// 客户端才能把 input_json_delta 拼回对应 tool call（否则工具调用参数丢失）。
struct AnthropicPump {
    buf: Vec<u8>,
    queue: std::collections::VecDeque<StreamEvent>,
    stream: std::pin::Pin<Box<dyn Stream<Item = Result<bytes::Bytes, String>> + Send>>,
    done: bool,
    /// 已发出结束事件（message_delta stop_reason / message_stop）：之后不再重复 Done
    finished: bool,
    block_tool_index: std::collections::HashMap<u64, u32>,
    next_tool_index: u32,
}

impl AnthropicPump {
    fn new(stream: impl Stream<Item = Result<bytes::Bytes, String>> + Send + 'static) -> Self {
        Self {
            buf: Vec::new(),
            queue: Default::default(),
            stream: Box::pin(stream),
            done: false,
            finished: false,
            block_tool_index: Default::default(),
            next_tool_index: 0,
        }
    }
    fn feed(&mut self, chunk: &[u8]) {
        self.buf.extend_from_slice(chunk);
    }
    fn pop(&mut self) -> Option<StreamEvent> {
        if let Some(ev) = self.queue.pop_front() {
            return Some(ev);
        }
        loop {
            let block = self.next_block()?;
            let mut evs: Vec<StreamEvent> = Vec::new();
            for line in block.lines() {
                if let Some(data) = line.strip_prefix("data:") {
                    let d = data.trim();
                    if d.is_empty() { continue; }
                    evs.extend(self.decode(d));
                }
            }
            let mut it = evs.into_iter();
            if let Some(first) = it.next() {
                self.queue.extend(it);
                return Some(first);
            }
        }
    }
    fn next_block(&mut self) -> Option<String> {
        loop {
            let pos = find_block_end(&self.buf)?;
            let block = String::from_utf8_lossy(&self.buf[..pos.0]).to_string();
            self.buf.drain(..pos.1);
            if block.trim().is_empty() { continue; }
            return Some(block);
        }
    }
    /// data 帧解码：统一走 protocol 的映射解析；Done 只发一次（message_delta 与 message_stop 常同时出现）
    fn decode(&mut self, data: &str) -> Vec<StreamEvent> {
        if data == "[DONE]" {
            if self.finished { return Vec::new(); }
            self.finished = true;
            return vec![StreamEvent::Done { finish: "stop".into() }];
        }
        let Ok(v) = serde_json::from_str::<Value>(data) else { return Vec::new() };
        let evs = crate::protocol::anthropic_chunk_with_map(&v, &mut self.block_tool_index, &mut self.next_tool_index);
        let mut out = Vec::new();
        for ev in evs {
            if matches!(ev, StreamEvent::Done { .. }) {
                if self.finished { continue; }
                self.finished = true;
            }
            out.push(ev);
        }
        out
    }
    fn take_tail(&mut self) -> Option<StreamEvent> {
        if let Some(ev) = self.queue.pop_front() {
            return Some(ev);
        }
        if self.buf.is_empty() { return None; }
        let block = String::from_utf8_lossy(&self.buf).to_string();
        self.buf.clear();
        for line in block.lines() {
            if let Some(data) = line.strip_prefix("data:") {
                let d = data.trim();
                if !d.is_empty() {
                    if let Some(ev) = self.decode(d).into_iter().next() {
                        return Some(ev);
                    }
                }
            }
        }
        None
    }
}


// ============================ Qoder ============================

/// Qoder 静态兜底目录：live 目录不可用时至少保留常用模型。
/// `hmodel` 是 Qoder CN 客户端运行时实际使用的 model key，界面显示名为 HungerG。
fn qoder_static_models() -> Vec<ModelInfo> {
    let mut models: Vec<ModelInfo> = [
        ("auto", "Auto", 200_000u64),
        ("fast", "Fast", 200_000),
        ("qmodel_latest", "Qwen4-Max", 1_000_000),
        ("qmodel_latest_preview", "Qwen4-Max-Preview", 1_000_000),
        ("qmodel_38max", "Qwen3.8-Max", 180_000),
        ("qfmodel", "Qwen3.8-Flash", 180_000),
        ("dmodel", "DeepSeek-V4-Pro", 96_000),
        ("dfmodel", "DeepSeek-Flash", 180_000),
        ("gmodel", "GLM-5.3", 180_000),
        ("gfmodel", "GLM-5.3-Flash", 1_000_000),
        ("kmodel_latest", "Kimi-K3.1-Pro", 180_000),
        ("kmodel", "Kimi-K2.8-Preview", 180_000),
        ("jmodel", "Step-5-Preview", 1_000_000),
        ("mmodel", "MiniMax-M3.1-Flash", 180_000),
    ].into_iter().map(|(id, name, ctx)| ModelInfo {
        id: id.into(), name: name.into(), context_window: Some(ctx),
        max_tokens: None, credit_multiplier: None,
        supports_images: Some(true),
    }).collect();
    models.push(ModelInfo {
        id: "hmodel".into(),
        name: "HungerG".into(),
        context_window: Some(200_000),
        max_tokens: None,
        credit_multiplier: None,
        supports_images: None,
    });
    models
}

fn qoder_first_str<'a>(m: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|k| m.get(*k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()))
}

fn qoder_first_u64(m: &Value, keys: &[&str]) -> Option<u64> {
    keys.iter().find_map(|k| m.get(*k).and_then(|v| {
        v.as_u64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
    }))
}

fn qoder_first_bool(m: &Value, keys: &[&str]) -> Option<bool> {
    keys.iter().find_map(|k| m.get(*k).and_then(Value::as_bool))
}

/// 解析 Qoder live 目录，兼容原始 snake_case 与客户端转换后的 camelCase 结构。
pub fn parse_qoder_models(v: &Value) -> Vec<ModelInfo> {
    let arr = if let Some(arr) = v.as_array() {
        arr
    } else {
        let Some(arr) = v.get("app")
            .or_else(|| v.get("qcode"))
            .or_else(|| v.get("models"))
            .or_else(|| v.pointer("/data/models"))
            .or_else(|| v.pointer("/data/app"))
            .or_else(|| v.pointer("/data/list"))
            .or_else(|| v.pointer("/result/models"))
            .or_else(|| v.get("data").filter(|d| d.is_array()))
            .or_else(|| v.get("result").filter(|d| d.is_array()))
            .or_else(|| v.get("list").filter(|d| d.is_array()))
            .and_then(Value::as_array)
        else {
            return Vec::new();
        };
        arr
    };
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for m in arr {
        let enabled = qoder_first_bool(m, &["enable", "isEnabled", "is_enabled"]).unwrap_or(true);
        if !enabled { continue; }
        let Some(id) = qoder_first_str(m, &["key", "value", "modelKey", "model_key", "modelId", "model_id", "model"]) else { continue };
        if !seen.insert(id.to_string()) { continue; }
        let name = qoder_first_str(m, &["display_name", "displayName", "name", "model_name", "modelName"])
            .unwrap_or(id).to_string();
        out.push(ModelInfo {
            id: id.to_string(),
            name,
            context_window: qoder_first_u64(m, &["max_input_tokens", "maxInputTokens", "context_window", "contextWindow", "default_context_window", "defaultContextWindow"]),
            max_tokens: qoder_first_u64(m, &["max_output_tokens", "maxOutputTokens", "max_tokens", "maxTokens"]),
            credit_multiplier: qoder_first_u64(m, &["price_factor_milli", "priceFactorMilli"])
                .map(|v| v as f64 / 1000.0)
                .or_else(|| m.get("price_factor").or_else(|| m.get("priceFactor")).and_then(Value::as_f64)),
            supports_images: qoder_first_bool(m, &["is_vl", "isVl", "supports_images", "supportsImages"]),
        });
    }
    out
}

/// Qoder 模型清单：优先拉取账号 live 目录，失败时回退静态清单。
/// live 目录按账号权益返回，可包含静态快照之后新增的模型（如 HungerG/hmodel）。
pub async fn qoder_fetch_models(cred: &Cred) -> Result<Vec<ModelInfo>, PlatformError> {
    let fallback = qoder_static_models();
    let signed = match qoder_sign(&json!({
        "op": "models",
        "deviceToken": cred.token,
        "endpoint": "https://gateway.qoder.com.cn",
    })).await {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[qoder] live model catalog sign failed, using static fallback: {e}");
            return Ok(fallback);
        }
    };
    let Some(url) = signed.get("url").and_then(Value::as_str) else {
        return Ok(fallback);
    };
    let mut req = http_client().get(url);
    if let Some(headers) = signed.get("headers").and_then(Value::as_object) {
        for (k, v) in headers {
            if let Some(sv) = v.as_str() {
                req = req.header(k, sv);
            }
        }
    }
    let resp = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("[qoder] live model catalog request failed, using static fallback: {e}");
            return Ok(fallback);
        }
    };
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        let text = resp.text().await.unwrap_or_default();
        eprintln!("[qoder] live model catalog HTTP {status}, using static fallback: {}", truncate(&text, 200));
        return Ok(fallback);
    }
    let v: Value = match resp.json().await {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[qoder] live model catalog JSON invalid, using static fallback: {e}");
            return Ok(fallback);
        }
    };
    let mut models = parse_qoder_models(&v);
    if models.is_empty() {
        eprintln!("[qoder] live model catalog empty, using static fallback: {}", truncate(&v.to_string(), 1200));
        return Ok(fallback);
    }
    for m in fallback {
        if !models.iter().any(|x| x.id == m.id) {
            models.push(m);
        }
    }
    Ok(models)
}

/// Qoder 签名 sidecar 常驻进程（每进程一个，stdio 协议）
pub struct QoderSigner {
    #[allow(dead_code)] // 保留句柄防止子进程被 drop 关闭；stderr 由系统接管
    child: tokio::process::Child,
    stdin: tokio::process::ChildStdin,
    /// **常驻** BufReader：sidecar 是「一问一答」行协议，一次 read 可能带回多条响应。
    /// 若每次签名都新建 BufReader，多读到的字节会随 BufReader 一起被丢弃，
    /// 下一问就读到了错位的帧 → 表现为随机的 "sidecar json: expected value" 解析失败
    /// （高并发/高负载时更容易出现：多条响应被一次 TCP 读批量带回）。
    stdout: tokio::io::BufReader<tokio::process::ChildStdout>,
}

impl QoderSigner {
    /// 启动 sidecar 子进程并等待 ready 帧（stdio 管道接管）
    pub async fn spawn() -> Result<Self, PlatformError> {
        let exe = sidecar_script()?;
        let node_bin = find_node()?;
        let mut cmd = tokio::process::Command::new(&node_bin);
        cmd.arg(&exe)
            .arg("serve")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        // **注入真实机器身份**（sidecar 从 env 读，缺省会回落全零 UUID —— 极容易被识别）。
        // machine_id 来自 `<Qoder userData>/.auth/machine_id`；版本来自 `.qoder-app-status.json`。
        if let Some(mid) = credit_core::adapters::qoder_local::machine_id(false)
            .or_else(|| credit_core::adapters::qoder_local::machine_id(true))
        {
            cmd.env("QODER_MACHINE_ID", mid);
        }
        if let Some(ver) = credit_core::adapters::qoder_local::client_version(false)
            .or_else(|| credit_core::adapters::qoder_local::client_version(true))
        {
            cmd.env("QODER_VERSION", ver);
        }
        // Windows：node 是控制台子系统进程，GUI 应用里 spawn 会弹黑框 → 隐藏后台运行
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000);
        let child = cmd
            .spawn()
            .map_err(|e| PlatformError::Local(format!("sidecar spawn: {e}")))?;
        let mut c = child;
        let stdin = c.stdin.take().ok_or_else(|| PlatformError::Local("sidecar stdin".into()))?;
        let stdout = c.stdout.take().ok_or_else(|| PlatformError::Local("sidecar stdout".into()))?;
        // 常驻 BufReader：消费 ready 帧 {"ok":true,"ready":true}，并**保留**其后可能
        // 已到达的字节（一次 read 可能带回 ready + 首个响应）。此处新建局部 BufReader
        // 会把多余字节丢掉，之后的响应就错位了。
        let mut reader = tokio::io::BufReader::new(stdout);
        {
            use tokio::io::AsyncBufReadExt;
            let mut ready_line = String::new();
            reader.read_line(&mut ready_line).await
                .map_err(|e| PlatformError::Local(format!("sidecar ready: {e}")))?;
        }
        Ok(Self { child: c, stdin, stdout: reader })
    }

    /// 请求签名：发 JSON 行 → 收 JSON 行
    pub async fn sign(&mut self, req: &Value) -> Result<Value, PlatformError> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let line = serde_json::to_string(req).map_err(|e| PlatformError::Local(e.to_string()))?;
        self.stdin.write_all(line.as_bytes()).await
            .map_err(|e| PlatformError::Local(format!("sidecar write: {e}")))?;
        self.stdin.write_all(b"\n").await
            .map_err(|e| PlatformError::Local(format!("sidecar write: {e}")))?;
        self.stdin.flush().await
            .map_err(|e| PlatformError::Local(format!("sidecar write: {e}")))?;
        let mut resp_line = String::new();
        // 用常驻 BufReader 读（不新建）：保证与 sidecar 的行协议严格一一对应
        self.stdout.read_line(&mut resp_line).await
            .map_err(|e| PlatformError::Local(format!("sidecar read: {e}")))?;
        let resp: Value = serde_json::from_str(resp_line.trim())
            .map_err(|e| PlatformError::Local(format!("sidecar json: {e}")))?;
        if resp.get("ok").and_then(|o| o.as_bool()).unwrap_or(false) {
            Ok(resp)
        } else {
            Err(PlatformError::Local(format!("sidecar: {}", resp.get("error").and_then(|e| e.as_str()).unwrap_or("unknown"))))
        }
    }
}

/// 探测可用的 node 可执行文件（跨平台：node / nodejs）
fn find_node() -> Result<String, PlatformError> {
    if let Ok(p) = std::env::var("NODE_BIN") { return Ok(p); }
    for name in ["node", "nodejs"] {
        let mut cmd = std::process::Command::new(name);
        cmd.arg("--version");
        if let Ok(out) = credit_core::proc_util::hide_console(cmd).output() {
            if out.status.success() { return Ok(name.to_string()); }
        }
    }
    // GUI 进程 PATH 可能缺 node —— 探测常见安装位置
    let local = std::env::var("LOCALAPPDATA").unwrap_or_default();
    let mut candidates = vec![
        "C:/Program Files/nodejs/node.exe".to_string(),
        "D:/ProgramFiles/develop/nodejs/node.exe".to_string(),
        format!("{local}/Programs/nodejs/node.exe"),
        "C:/nvm4w/nodejs/node.exe".to_string(),
        "D:/ProgramFiles/develop/nvm/nodejs/node.exe".to_string(),
    ];
    // nvm 管理的版本目录（nodejs symlink 常指向它）
    if let Ok(entries) = std::fs::read_dir("D:/ProgramFiles/develop/nvm") {
        for e in entries.filter_map(|e| e.ok()) {
            if e.file_type().map(|t| t.is_dir()).unwrap_or(false)
                && e.file_name().to_string_lossy().starts_with('v') {
                    candidates.push(format!("D:/ProgramFiles/develop/nvm/{}/node.exe", e.file_name().to_string_lossy()));
                }
        }
    }
    for c in candidates {
        if std::path::Path::new(&c).exists() {
            let mut cmd = std::process::Command::new(&c);
            cmd.arg("--version");
            if let Ok(out) = credit_core::proc_util::hide_console(cmd).output() {
                if out.status.success() { return Ok(c); }
            }
        }
    }
    Err(PlatformError::Local("node.js not found; install Node.js or set NODE_BIN".into()))
}

/// 编译期嵌入 Qoder 签名器（开发运行 / 未打包资源时也能用；无需依赖 Node 之外的运行时文件布局）
const QODER_SIGNER_JS: &str = include_str!("../sidecar/qoder-signer.mjs");
/// 编译期嵌入 Qoder 签名 WASM（与 js 配套释放到临时目录）
const QODER_SIGNER_WASM: &[u8] = include_bytes!("../sidecar/qoder_auth_wasm_bg.wasm");

/// 定位 qoder-signer.mjs：环境变量 → 安装/资源目录 → 仓库布局 → 临时目录释放内嵌副本
fn sidecar_script() -> Result<std::path::PathBuf, PlatformError> {
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(p) = std::env::var("QODER_SIGNER") {
        candidates.push(std::path::PathBuf::from(p));
    }
    if let Ok(exe) = std::env::current_exe() {
        let dir = exe.parent().map(|p| p.to_path_buf());
        if let Some(d) = &dir {
            // ① 打包后 exe 同级 sidecar/；② Tauri 资源目录；③ 数组式 resources 的 _up_ 布局
            for rel in [
                "sidecar/qoder-signer.mjs",
                "resources/sidecar/qoder-signer.mjs",
                "_up_/crates/credit-gateway/sidecar/qoder-signer.mjs",
                "_up_/sidecar/qoder-signer.mjs",
            ] {
                candidates.push(d.join(rel));
            }
        }
        // ④ 从 exe 所在目录逐级向上找仓库布局（dev: target/debug → 项目根）
        let mut cur = dir;
        for _ in 0..6 {
            let Some(d) = cur else { break };
            candidates.push(d.join("crates/credit-gateway/sidecar/qoder-signer.mjs"));
            candidates.push(d.join("sidecar/qoder-signer.mjs"));
            cur = d.parent().map(|p| p.to_path_buf());
        }
    }
    // ⑤ 当前工作目录（本地启动项目时通常是仓库根）
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("crates/credit-gateway/sidecar/qoder-signer.mjs"));
        candidates.push(cwd.join("sidecar/qoder-signer.mjs"));
    }
    // ⑥ 编译期源码目录（本机编译出的程序直接命中）
    candidates.push(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("sidecar/qoder-signer.mjs"));

    for c in candidates {
        if c.exists() {
            return Ok(c);
        }
    }

    // ⑦ 兜底：把内嵌的 js+wasm 释放到临时目录（安装到其它机器、资源缺失时仍可用）
    let dir = std::env::temp_dir().join("credit-rs-sidecar");
    std::fs::create_dir_all(&dir)
        .map_err(|e| PlatformError::Local(format!("sidecar dir: {e}")))?;
    let js = dir.join("qoder-signer.mjs");
    let wasm = dir.join("qoder_auth_wasm_bg.wasm");
    let js_stale = std::fs::read(&js).map(|b| b != QODER_SIGNER_JS.as_bytes()).unwrap_or(true);
    if js_stale {
        std::fs::write(&js, QODER_SIGNER_JS)
            .map_err(|e| PlatformError::Local(format!("sidecar extract: {e}")))?;
    }
    let wasm_stale = std::fs::read(&wasm).map(|b| b != QODER_SIGNER_WASM).unwrap_or(true);
    if wasm_stale {
        std::fs::write(&wasm, QODER_SIGNER_WASM)
            .map_err(|e| PlatformError::Local(format!("sidecar extract: {e}")))?;
    }
    Ok(js)
}

/// Qoder 签名 sidecar 进程池槽数：单进程签名是串行的（毫秒级），多槽位轮转支撑本地网关并发。
const QODER_SIGNER_POOL: usize = 4;

/// 签名进程池槽位（惰性初始化；槽内 None = 尚未 spawn）
fn signer_slots() -> &'static [std::sync::Arc<tokio::sync::Mutex<Option<QoderSigner>>>] {
    static SLOTS: std::sync::OnceLock<Vec<std::sync::Arc<tokio::sync::Mutex<Option<QoderSigner>>>>> = std::sync::OnceLock::new();
    SLOTS.get_or_init(|| {
        (0..QODER_SIGNER_POOL)
            .map(|_| std::sync::Arc::new(tokio::sync::Mutex::new(None)))
            .collect()
    })
}

/// 从进程池轮转取一个常驻签名进程完成签名（旧实现每请求 spawn 一个 node 进程，
/// 高并发下进程创建开销大且频繁弹进程）；进程死亡时原地重建后重试一次。
async fn qoder_sign(req: &Value) -> Result<Value, String> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let slots = signer_slots();
    let idx = NEXT.fetch_add(1, Ordering::Relaxed) % slots.len();
    let slot = slots[idx].clone();
    let mut guard = slot.lock().await;
    if guard.is_none() {
        *guard = Some(QoderSigner::spawn().await.map_err(|e| e.to_string())?);
    }
    let signer = guard.as_mut().expect("signer slot must be filled");
    match signer.sign(req).await {
        Ok(v) => Ok(v),
        Err(e) => match QoderSigner::spawn().await {
            Ok(mut fresh) => {
                let out = fresh.sign(req).await.map_err(|e| e.to_string());
                *guard = Some(fresh);
                out
            }
            Err(_) => {
                *guard = None;
                Err(e.to_string())
            }
        },
    }
}

/// 由账号 uid 派生稳定的会话 UUID（同一账号所有请求复用一个上游会话）。
/// 码道 user-session-id：**每请求唯一**（对齐官方客户端行为——每个对话一个独立会话）。
///
/// 上游两条并发规则（2026-11-19/20 实测）：
/// ① 「并发会话数 ≤ 3」（TM.00001041）：瞬间建满会话会在请求阶段报错 → 已有退避重试兜底；
/// ② 同一 session id 的并发 turn：上游不报错而是 **200 后直接掐断在途流**
///    （reqwest 表现为 "error decoding response body"，单发不复现、并发必现）。
/// 因此不能按账号固定 session id（会把所有并发请求绑进同一会话互相掐），
/// 必须每请求独立：并发请求各占一个会话槽位互不干扰。
/// 多轮上下文不依赖 session（上游无 sessionId/agentId 概念，多轮靠完整 messages 重发）。
/// 华为码道 chat：POST {snap-access}/api/v2/chat/completions（OpenAI 兼容 SSE）。
/// 签名头集与 PromptCenter 门面不同：无 agent-type；x-auth-token 与 x-security-token 同值。
/// desktop/IDE 仅影响通道头（x-ot-client-type / ide-name / plugin-name）。
///
/// ## 会话池（2026-11-20 实测修正）
///
/// 上游对**账号**限制「并发会话数 ≤ 3」（`TM.00001041` / "并发会话数已达上限(3个)"）。
/// 实测该配额统计的是**已建立的会话总数**，且会话**不随请求结束自动释放**：
/// - 每请求生成新 `user-session-id` → 第 4 个请求起永久报 TM.00001041，
///   连**串行**请求也会失败（会话泄漏，越用越死）—— 这是此前「码道完全不可用」的根因；
/// - 复用同一 `user-session-id` 则不新增会话，配额不会被消耗光。
///
/// 因此改为**按账号维护一个有界的可复用会话池**（见 [`codearts_session_lease`]）：
/// 池大小 = 3（对齐上游上限），每槽位一个稳定 session id，轮转取用，
/// 且**同一槽位同一时刻只有一个在途请求**（池本身即并发闸门），
/// 既不泄漏会话配额，也不会出现同会话并发掐流。
///
/// 历史结论「必须每请求唯一 session id，否则同会话并发会掐流」在实测中成立，
/// 但代价是会话配额泄漏；「有界池 + 每槽位单飞」可同时满足两个约束。
pub async fn codearts_chat_stream(cred: &Cred, body: Value, desktop: bool) -> Result<EventStream, String> {
    let sts = cred.meta.get("security_token").and_then(|t| t.as_str()).unwrap_or("");
    let ak = cred.meta.get("access_key_id").and_then(|a| a.as_str()).unwrap_or("");
    let sk = cred.meta.get("secret_access_key").and_then(|a| a.as_str()).unwrap_or("");
    if ak.is_empty() || sk.is_empty() {
        return Err("码道凭据缺少 AK/SK —— 请重新扫描导入".into());
    }
    let host = "snap-access.cn-north-4.myhuaweicloud.com";
    let path = "/api/v2/chat/completions";
    let body_str = serde_json::to_string(&body).map_err(|e| e.to_string())?;
    let model = body.get("model").and_then(|m| m.as_str()).unwrap_or("").to_string();

    // 通道头（桌面 vs IDE 插件；凭据共用同一 STS 会话）
    let client_type = if desktop { "desktop" } else { "ide" };
    let ide_name = if desktop { "codearts_space" } else { "codemate_vscode" };
    let trace_hex: String = {
        let mut b = [0u8; 16];
        rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut b);
        b.iter().map(|x| format!("{x:02x}")).collect()
    };
    let span_hex: String = {
        let mut b = [0u8; 8];
        rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut b);
        b.iter().map(|x| format!("{x:02x}")).collect()
    };
    // 实测：网关校验 x-span-id 类头 max length 64 —— 各 trace 头各自独立，均在 64 内
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    let (y, mo, d) = credit_core::adapters::civil_from_days(now / 86400);
    let rem = now % 86400;
    let created = format!("{y:04}-{mo:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, (rem % 3600) / 60, rem % 60);

    // 取一个会话槽位（单飞：同一槽位同一时刻只有一个在途请求；流读完才释放）
    let lease = codearts_session_lease(&cred.uid).await;
    let session_id = lease.session_id.clone();

    // 业务头（content-type/host/x-sdk-date 由 sign_codearts 内部补全并纳入签名）
    //
    // 2026-11-20 对官方客户端取证（Electron app.asar @232615977 的 AiChannel 头 +
    // agent-kernel.exe 的 LLM 转发白名单 @51917479/@60507224）后的修正：
    // - **删掉 `x-span-id`**：官方两个客户端二进制里该头出现 0 次，是网关自造的特征。
    // - `x-snap-traceid` 官方是 `crypto.randomUUID()`（36 字符带连字符），
    //   旧实现用 hex32 且与 traceid/x-ot-trace-id 同值 —— 形状与语义都不对。
    //   这里改成真 UUID，并让 traceid / x-ot-trace-id 各自独立（官方也是互不相同）。
    let extra: Vec<(String, String)> = vec![
        ("x-security-token".into(), sts.to_string()),
        ("x-auth-token".into(), sts.to_string()),
        ("user-session-id".into(), session_id.clone()),
        ("x-snap-traceid".into(), uuid::Uuid::new_v4().to_string()),
        ("traceid".into(), trace_hex.clone()),
        ("x-ot-trace-id".into(), uuid::Uuid::new_v4().to_string()),
        ("x-ot-span-id".into(), span_hex),
        // 官方 kernel 的会话链路头：`x-ot-session-id` 与会话 id 同源，
        // `x-ot-parent-session-id` 指向上一层会话（无嵌套时与自身一致）。
        ("x-ot-session-id".into(), session_id.clone()),
        ("x-ot-parent-session-id".into(), session_id.clone()),
        ("x-ot-client-version".into(), "0.2.9".into()),
        ("x-ot-client-type".into(), client_type.into()),
        ("ide-name".into(), ide_name.into()),
        ("ide-version".into(), "0.2.9".into()),
        ("plugin-name".into(), ide_name.into()),
        ("plugin-version".into(), "0.2.9".into()),
        ("user-msg-id".into(), format!("msg_{}", uuid::Uuid::new_v4().simple())),
        ("created-time".into(), created),
        ("model-id".into(), model.clone()),
        ("model-name".into(), model),
    ];
    let host_of = host.to_string();
    // 共享流式 client（连接复用；旧实现每请求新建 Client 各自维护连接池，浪费且慢）
    let client = stream_client();
    let url = format!("https://{host}{path}");
    // 并发会话上限（TM.00001041）自动退避重试：Agent 并发调用时偶发，等前序会话结束后即可成功
    let mut last_err = String::new();
    for attempt in 0..4u32 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(500 * attempt as u64 + 300)).await;
        }
        let (auth, signed) = credit_core::adapters::codearts::sign_codearts(ak, sk, "POST", &host_of, path, "", &extra, &body_str, Some(sts));
        let mut req = client.post(&url).header("Content-Type", "application/json");
        for (k, v) in &signed {
            req = req.header(k, v);
        }
        req = req.header("Authorization", &auth).body(body_str.clone());
        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => return Err(format!("network: {e}")),
        };
        let status = resp.status().as_u16();
        if (200..300).contains(&status) {
            // 2xx：可能是 SSE，也可能是「HTTP 200 + 业务错误帧」——
            // 码道把业务错误塞在流首帧里（data:{"text":"[DONE]","error_code":"TM.000010051"}），
            // 由 pump_stream 解码成 Error 事件；此处只做 content-type 兜底判定。
            let ct = resp.headers().get("content-type").and_then(|v| v.to_str().ok())
                .map(|v| v.to_lowercase()).unwrap_or_default();
            if ct.contains("text/event-stream") || ct.is_empty() {
                // 租约随流存活：流读完/被丢弃时才归还槽位（避免同一 session 并发 turn）
                let stream = parse_openai_sse(into_sse_stream(resp.bytes_stream()));
                return Ok(hold_lease(stream, lease));
            }
            // 非 SSE 的 200：读 body 转成错误事件流（保持 EventStream 语义一致）
            let text = resp.text().await.unwrap_or_default();
            let msg = if text.contains("TM.00001041") {
                "码道并发会话数已达上限（3个）—— 上游会话配额已用尽，请稍后重试或改用其它平台".to_string()
            } else {
                format!("CodeArts chat 返回非 SSE（HTTP {status}）：{}", truncate(&text, 300))
            };
            return Ok(single_error_stream(msg, "codearts_bad_response"));
        }
        let text = resp.text().await.unwrap_or_default();
        let busy = text.contains("TM.00001041") || text.contains("并发会话数");
        last_err = format!("CodeArts chat HTTP {status}: {}", truncate(&text, 300));
        if !busy {
            return Err(last_err);
        }
        eprintln!("[codearts] 并发会话已满，退避重试 {}/4", attempt + 1);
    }
    Err(last_err)
}

/// 单条错误事件流（把一次性错误包装成 EventStream，便于上层统一处理）
fn single_error_stream(msg: String, code: &str) -> EventStream {
    let ev = StreamEvent::Error(msg, code.to_string());
    Box::pin(futures_util::stream::once(async move { Ok(ev) }))
}

/// 让事件流持有会话租约：流被读完或被丢弃（客户端断开）时才归还槽位。
///
/// 若提前归还，同一 session id 会出现并发 turn → 上游 200 后直接掐断在途流
/// （reqwest 表现为 "error decoding response body"）。
fn hold_lease(stream: EventStream, lease: CodeartsSessionLease) -> EventStream {
    Box::pin(futures_util::stream::unfold((stream, Some(lease)), |(mut s, lease)| async move {
        s.next().await.map(|item| (item, (s, lease)))
    }))
}

/// 码道会话槽位租约：持有期间该 session id 被独占（流读完才释放）。
struct CodeartsSessionLease {
    session_id: String,
    /// 归还租约的守卫（drop 时自动释放槽位）
    _guard: tokio::sync::OwnedSemaphorePermit,
}

/// 码道会话池：按账号维护 3 个稳定 session id 的槽位。
///
/// 上游「并发会话数 ≤ 3」统计的是**已建立会话总数**且不自动释放，
/// 所以会话 id 必须**有限且可复用**，不能每请求新建。
/// 每个槽位一个独立信号量：acquire 成功即独占该槽位 → 天然保证
/// 「同一会话不会有并发 turn」（避免上游 200 后掐流）。
///
/// 槽位数 = 3（对齐上游上限）；账号维度隔离（不同账号各用各的配额）。
fn codearts_session_pool(uid: &str) -> Arc<Vec<Arc<tokio::sync::Semaphore>>> {
    use std::sync::{Mutex, OnceLock};
    type SessionPool = Arc<Vec<Arc<tokio::sync::Semaphore>>>;
    static MAP: OnceLock<Mutex<std::collections::HashMap<String, SessionPool>>> = OnceLock::new();
    let map = MAP.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    let mut g = map.lock().unwrap();
    g.entry(uid.to_string())
        .or_insert_with(|| {
            Arc::new((0..CODEARTS_SESSION_POOL_SIZE)
                .map(|_| Arc::new(tokio::sync::Semaphore::new(1)))
                .collect())
        })
        .clone()
}

/// 码道会话池容量（对齐上游「并发会话数 ≤ 3」）
const CODEARTS_SESSION_POOL_SIZE: usize = 3;

/// 取一个会话槽位（阻塞等待空闲槽位；槽位耗尽时排队，不会超上游上限）
async fn codearts_session_lease(uid: &str) -> CodeartsSessionLease {
    let pool = codearts_session_pool(uid);
    // 轮转起点：用全局计数器打散，避免总是挤在第一个槽位
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let start = NEXT.fetch_add(1, Ordering::Relaxed) % pool.len();
    for i in 0..pool.len() {
        let idx = (start + i) % pool.len();
        let sem = pool[idx].clone();
        if let Ok(permit) = sem.acquire_owned().await {
            // 槽位 id 稳定派生：同一槽位永远用同一个 session id → 上游不新增会话
            let session_id = codearts_session_id(uid, idx);
            return CodeartsSessionLease { session_id, _guard: permit };
        }
    }
    // 理论不可达（acquire_owned 只在信号量关闭时失败）；兜底退化为自造 id
    CodeartsSessionLease {
        session_id: uuid::Uuid::new_v4().to_string(),
        _guard: pool[0].clone().acquire_owned().await.expect("semaphore open"),
    }
}

/// 槽位 → 稳定 session id（同一账号 + 同一槽位 → 同一个 id）
fn codearts_session_id(uid: &str, slot: usize) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(b"credit-rs/codearts/session/v1\0");
    h.update(uid.as_bytes());
    h.update(b"\0");
    h.update(slot.to_le_bytes());
    let d = h.finalize();
    let hex: String = d.iter().map(|b| format!("{b:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &hex[0..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..32])
}

/// 华为码道模型清单：GET {API_BASE}/v1/model/builtin（HWS 签名 + x-security-token）
pub async fn codearts_fetch_models(cred: &Cred, _desktop: bool) -> Result<Vec<ModelInfo>, PlatformError> {
    // 官方客户端 listBuiltinModels 形态：GET /v1/model/builtin + X-Security-Token + Agent-Type: PromptCenter
    let sts = cred.meta.get("security_token").and_then(|t| t.as_str()).unwrap_or("");
    let ak = cred.meta.get("access_key_id").and_then(|a| a.as_str()).unwrap_or("");
    let sk = cred.meta.get("secret_access_key").and_then(|a| a.as_str()).unwrap_or("");
    let base = "https://snap-access.cn-north-4.myhuaweicloud.com";
    let url = format!("{base}/v1/model/builtin");
    // header 名统一小写，与 sign_codearts 的 SignedHeaders 一致（HWS 按字节匹配）
    let extra_headers: Vec<(String, String)> = vec![
        ("x-security-token".into(), sts.to_string()),
        ("agent-type".into(), "PromptCenter".into()),
        ("x-language".into(), "zh-cn".into()),
    ];
    let body_str = "";
    // 用 credit-core 的 sign_codearts 构造 HWS 签名头
    let host = "snap-access.cn-north-4.myhuaweicloud.com";
    let (auth, signed) = credit_core::adapters::codearts::sign_codearts(ak, sk, "GET", host, "/v1/model/builtin", "", &extra_headers, body_str, Some(sts));
    // 复用带指纹仿真的共享客户端（旧实现每请求新建 client，既慢又指纹不一致）
    let client = http_client();
    let mut req = client.get(&url);
    for (k, v) in &signed { req = req.header(k, v); }
    req = req.header("Authorization", &auth);
    let resp = req.send().await.map_err(|e| PlatformError::Network(e.to_string()))?;
    let status = resp.status().as_u16();
    let v: Value = resp.json().await.map_err(|e| PlatformError::Format(e.to_string()))?;
    if status != 200 {
        return Err(PlatformError::Format(format!("builtin HTTP {status}: {}", serde_json::to_string(&v).unwrap_or_default().chars().take(200).collect::<String>())));
    }
    let mut out = Vec::new();
    // 官方响应：{"builtinModels": [{model_id, model_name, context_window, max_tokens, supports_images, ...}], "count": N}
    let arr = v.get("builtinModels").and_then(|m| m.as_array()).cloned().unwrap_or_default();
    for m in &arr {
        let id = m.get("model_id").and_then(|x| x.as_str()).unwrap_or("").to_string();
        if id.is_empty() { continue; }
        let name = m.get("model_name").and_then(|x| x.as_str()).unwrap_or(&id).to_string();
        out.push(ModelInfo {
            id, name,
            context_window: m.get("context_window").and_then(|x| x.as_u64()),
            max_tokens: m.get("max_tokens").and_then(|x| x.as_u64()),
            credit_multiplier: None,
            supports_images: m.get("supports_images").and_then(|x| x.as_bool()),
        });
    }
    Ok(out)
}
/// Qoder chat：sidecar 签名（常驻进程池）→ POST agent_chat_generation（SSE 双层信封 → OpenAI chunk）
///
/// 请求头分两部分（对齐官方客户端 `DFr` 中间件链，见 qoder-worker-runtime.obf.mjs）：
/// ① wasm 产出的签名/加密头（Authorization / Cosy-* / X-Model-* 等）；
/// ② **wasm 之外由 JS 叠加的身份/链路头**：umid 的 `Cosy-MachineCode/Token/Type`、
///    `Cosy-MachineOS`、`Cosy-MachineHostname`、W3C `traceparent`、`x-request-id`。
///    旧实现完全缺失第 ② 层，是明显的非官方特征，这里补齐。
pub async fn qoder_chat_stream(cred: &Cred, body: Value) -> Result<EventStream, String> {
    // 1. 签名（进程池轮转，不再每请求 spawn）
    let signed = qoder_sign(&json!({
        "deviceToken": cred.token,
        "endpoint": "https://gateway.qoder.com.cn",
        "bodyJson": body.to_string(),
        "modelKey": body.get("model").and_then(|m| m.as_str()).unwrap_or("mmodel"),
        "modelSource": "official",
    })).await?;
    let url = signed.get("url").and_then(|u| u.as_str()).ok_or("sidecar: no url")?.to_string();
    let body_str = signed.get("body").and_then(|b| b.as_str()).ok_or("sidecar: no body")?.to_string();
    let headers: Value = signed.get("headers").cloned().unwrap_or(json!({}));
    // 2. 发请求（上游响应是外层信封 SSE：data:{headers,body,statusCode}）
    //
    // 用 HeaderMap 的 insert 语义（而非 req.header 的 append）：
    // wasm 自己也会产出部分 Cosy-* 头，追加会造成**同名重复头**，反而是异常特征。
    use reqwest::header::{HeaderName, HeaderValue};
    let mut hm = reqwest::header::HeaderMap::new();
    if let Some(hs) = headers.as_object() {
        for (k, v) in hs {
            if let Some(sv) = v.as_str() {
                if let (Ok(name), Ok(val)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(sv)) {
                    hm.insert(name, val);
                }
            }
        }
    }
    let mut put = |k: &str, v: String| {
        if !v.is_empty() {
            if let (Ok(name), Ok(val)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(&v)) {
                hm.insert(name, val);
            }
        }
    };
    // 3. 补官方 JS 层身份/链路头（wasm 不产出这些）。
    //    注意：**不覆盖 Cosy-MachineToken** —— wasm 由 machineId 派生的 token 已能通过校验，
    //    换成 umid token 有失效风险（那是服务端下发、会轮换的物料）。
    if let Some((code, _token, ty)) = credit_core::adapters::qoder_local::umid_info(false)
        .or_else(|| credit_core::adapters::qoder_local::umid_info(true))
    {
        put("Cosy-MachineCode", code);
        put("Cosy-MachineType", ty);
    }
    // 官方 umid 层固定发：Cosy-MachineOS = "<arch>_<platform>"
    #[cfg(target_arch = "x86_64")]
    let machine_os = format!("x86_64_{}", if cfg!(windows) { "win32" } else { std::env::consts::OS });
    #[cfg(target_arch = "aarch64")]
    let machine_os = format!("aarch64_{}", if cfg!(windows) { "win32" } else { std::env::consts::OS });
    put("Cosy-MachineOS", machine_os);
    if let Ok(host) = hostname() {
        put("Cosy-MachineHostname", host);
    }
    // W3C traceparent + x-request-id（官方 trace 中间件每请求注入；request-id 与 body request_id 同值）
    let trace32: String = uuid::Uuid::new_v4().simple().to_string();
    let span16: String = uuid::Uuid::new_v4().simple().to_string()[..16].to_string();
    put("traceparent", format!("00-{trace32}-{span16}-01"));
    let req_id = body.get("request_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
    if !req_id.is_empty() {
        put("x-request-id", req_id.clone());
        put("x-qoder-request-id", req_id);
    }
    let req = stream_client().post(&url).headers(hm);
    let resp = req.body(body_str).send().await.map_err(|e| format!("network: {e}"))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        let text = resp.text().await.unwrap_or_default();
        return Err(format!("upstream HTTP {status}: {}", truncate(&text, 400)));
    }
    // 3. 双层信封解析：外层 SSE data:{...body:"<openai chunk json>"...} → 内层 OpenAI delta
    Ok(parse_qoder_envelope_sse(into_sse_stream(resp.bytes_stream())))
}

/// 仅做 Qoder 签名（诊断/测试用）：返回 sidecar 给出的 url/body/headers 原样。
#[doc(hidden)]
pub async fn qoder_sign_request(cred: &Cred, body: Value) -> Result<Value, String> {
    qoder_sign(&json!({
        "deviceToken": cred.token,
        "endpoint": "https://gateway.qoder.com.cn",
        "bodyJson": body.to_string(),
        "modelKey": body.get("model").and_then(|m| m.as_str()).unwrap_or("mmodel"),
        "modelSource": "official",
    })).await
}

/// Qoder 双层信封 SSE → EventStream
pub fn parse_qoder_envelope_sse(stream: impl Stream<Item = Result<bytes::Bytes, String>> + Send + 'static) -> EventStream {
    Box::pin(futures_util::stream::unfold(QoderPump::new(stream), |mut p| async move {
        loop {
            if let Some(ev) = p.pop() {
                return Some((Ok(ev), p));
            }
            if p.done {
                return p.take_tail().map(|ev| (Ok(ev), p));
            }
            match p.stream.next().await {
                Some(Ok(chunk)) => p.feed(&chunk),
                Some(Err(e)) => return Some((Err(stream_error_message(&e)), p)),
                None => {
                    p.done = true;
                    if let Some(ev) = p.take_tail() {
                        return Some((Ok(ev), p));
                    }
                    return None;
                }
            }
        }
    }))
}

/// Qoder 双层信封 SSE 泵（外层 data 帧 → 内层 OpenAI chunk 解码）
struct QoderPump {
    buf: Vec<u8>,
    stream: std::pin::Pin<Box<dyn Stream<Item = Result<bytes::Bytes, String>> + Send>>,
    done: bool,
    /// 已产出错误事件：后续 event:error 栈帧/兜底错误不再重复上报（只保留根因）
    errored: bool,
}

impl QoderPump {
    fn new(stream: impl Stream<Item = Result<bytes::Bytes, String>> + Send + 'static) -> Self {
        Self { buf: Vec::new(), stream: Box::pin(stream), done: false, errored: false }
    }
    fn feed(&mut self, chunk: &[u8]) {
        self.buf.extend_from_slice(chunk);
    }
    fn pop(&mut self) -> Option<StreamEvent> {
        loop {
            let pos = find_block_end(&self.buf)?;
            let block = String::from_utf8_lossy(&self.buf[..pos.0]).to_string();
            self.buf.drain(..pos.1);
            // 帧可能是 "event:error\ndata:{...}" 或纯 "data:{...}"；event 名参与错误判定
            let (event_name, data) = match parse_event_block(&block) {
                Some(x) => x,
                None => continue,
            };
            if event_name == "error" {
                if self.errored {
                    continue;
                }
                self.errored = true;
                let detail: String = data.chars().take(200).collect();
                return Some(StreamEvent::Error(
                    format!("Qoder 上游流错误：{detail}"),
                    "qoder_stream_error".into(),
                ));
            }
            if data.is_empty() { continue; }
            if let Some(ev) = decode_qoder_envelope(&data) {
                if matches!(ev, StreamEvent::Error(..)) {
                    if self.errored {
                        continue;
                    }
                    self.errored = true;
                }
                return Some(ev);
            }
        }
    }
    fn take_tail(&mut self) -> Option<StreamEvent> {
        if self.buf.is_empty() { return None; }
        let block = String::from_utf8_lossy(&self.buf).to_string();
        self.buf.clear();
        let (event_name, data) = parse_event_block(&block)?;
        if event_name == "error" {
            if self.errored {
                return None;
            }
            self.errored = true;
            return Some(StreamEvent::Error(
                format!("Qoder 上游流错误：{}", data.chars().take(200).collect::<String>()),
                "qoder_stream_error".into(),
            ));
        }
        if data.is_empty() { return None; }
        let ev = decode_qoder_envelope(&data);
        if let Some(StreamEvent::Error(..)) = &ev {
            if self.errored {
                return None;
            }
            self.errored = true;
        }
        ev
    }
}

/// Qoder 外层信封状态码 → 数字（statusCodeValue 优先，statusCode 字符串兜底）
fn qoder_http_status(envelope: &Value) -> Option<i64> {
    if let Some(v) = envelope.get("statusCodeValue").and_then(|s| s.as_i64()) {
        return Some(v);
    }
    let s = envelope.get("statusCode").and_then(|s| s.as_str()).unwrap_or("");
    Some(match s {
        "OK" => 200,
        "BAD_REQUEST" => 400,
        "UNAUTHORIZED" => 401,
        "FORBIDDEN" => 403,
        "NOT_FOUND" => 404,
        "TOO_MANY_REQUESTS" => 429,
        "INTERNAL_SERVER_ERROR" => 500,
        "BAD_GATEWAY" => 502,
        "SERVICE_UNAVAILABLE" => 503,
        _ => return None,
    })
}

/// Qoder 内层 body 归一化：把「终止标记」与「嵌套 SSE 文本」转成事件。
///
/// 上游有两种形态实测到：
/// ① body 就是终止标记 `[DONE]` —— 正常结束，不是错误；
/// ② body 是内层 SSE 文本（`data: {"choices":…}\n\ndata: [DONE]`）—— 需按帧解析。
///
/// 返回 None = body 形态未知，交给调用方按 JSON / 非 JSON 错误处理。
fn decode_qoder_inner_body(inner: &str) -> Option<StreamEvent> {
    let t = inner.trim();
    if t.is_empty() {
        return None;
    }
    // ① 终止标记
    if t == "[DONE]" {
        return Some(StreamEvent::Done { finish: "stop".into() });
    }
    // ② 裸 JSON（chunk / 错误对象）交给调用方按 JSON 处理。
    //    必须先判这个：正文内容里可能含 "data:" 字样（如 `data:image/png;base64,…`），
    //    若无条件按 SSE 解析会把正常 chunk 误判成空流并提前结束。
    if t.starts_with('{') || t.starts_with('[') {
        return None;
    }
    // ③ 内层 SSE 文本：只认「行首是 data:」的帧，逐帧解析取第一个可产出事件的帧
    if t.lines().any(|l| l.trim_start().starts_with("data:")) {
        for line in t.lines() {
            let Some(d) = line.trim_start().strip_prefix("data:") else { continue };
            let d = d.trim();
            if d.is_empty() {
                continue;
            }
            if d == "[DONE]" {
                return Some(StreamEvent::Done { finish: "stop".into() });
            }
            if let Ok(v) = serde_json::from_str::<Value>(d) {
                let evs = parse_openai_chunk(&v);
                if let Some(first) = evs.into_iter().next() {
                    return Some(first);
                }
            }
        }
        // 内层 SSE 解析不出事件（空流）→ 视为正常结束而非错误
        return Some(StreamEvent::Done { finish: "stop".into() });
    }
    None
}

/// 外层信封 data:{headers, body:"<json>", statusCode} → 内层 OpenAI chunk → 事件。
/// 关键修复：信封内是业务错误（如 invalid_model_error / 额度不足）时，此前会被静默丢弃，
/// 客户端只看到空流/502；现在显式转成 Error 事件，透出上游真实原因。
fn decode_qoder_envelope(data: &str) -> Option<StreamEvent> {
    // 外层 data 帧本身可能就是终止标记（`data: [DONE]`，非信封 JSON）：
    // 直接当正常结束，否则这一帧被丢弃、流结束时没有 Done 事件。
    if data.trim() == "[DONE]" {
        return Some(StreamEvent::Done { finish: "stop".into() });
    }
    let envelope: Value = serde_json::from_str(data).ok()?;
    let status = qoder_http_status(&envelope);
    let inner_str = envelope.get("body").and_then(|b| b.as_str()).unwrap_or("");
    if !inner_str.trim().is_empty() {
        // 内层 body 可能是 SSE 文本（`data: {...}\n\ndata: [DONE]`）而非裸 chunk JSON，
        // 也可能直接是终止标记 `[DONE]`。这两种都不是「JSON 解析失败」，
        // 此前一律报「上游返回非 JSON（HTTP 200）：[DONE]」——把正常结束当成致命错误。
        if let Some(ev) = decode_qoder_inner_body(inner_str) {
            return Some(ev);
        }
        match serde_json::from_str::<Value>(inner_str) {
            Ok(inner) => {
                // 业务错误帧：{code:"invalid_model_error", message:"Unsupported model ...", type:...}
                if inner.get("choices").is_none() {
                    if let Some(code) = inner.get("code").and_then(|c| c.as_str()) {
                        let msg = inner
                            .get("message")
                            .or_else(|| inner.get("msg"))
                            .and_then(|m| m.as_str())
                            .unwrap_or("Qoder 上游错误");
                        // 模型不支持时给出可执行提示（客户端可换模型/换平台）
                        let hint = if code == "invalid_model_error" {
                            "（该模型在当前 Qoder 账号不可用，请在 /v1/models 里选其它模型，或在账号路由页切换请求平台）"
                        } else {
                            ""
                        };
                        return Some(StreamEvent::Error(
                            format!("Qoder 上游错误（{code}）：{msg}{hint}"),
                            code.to_string(),
                        ));
                    }
                    // 其它错误结构（success=false 等）
                    if inner.get("success").and_then(|s| s.as_bool()) == Some(false) {
                        let msg = inner
                            .get("message")
                            .or_else(|| inner.get("msgInfo"))
                            .and_then(|m| m.as_str())
                            .unwrap_or("Qoder 上游内部错误");
                        return Some(StreamEvent::Error(format!("Qoder 上游错误：{msg}"), "qoder_error".into()));
                    }
                }
                // 复用 OpenAI chunk 解析（choices/delta 形状一致）
                let events = parse_openai_chunk(&inner);
                if let Some(ev) = events.into_iter().next() {
                    return Some(ev);
                }
                return None;
            }
            Err(_) => {
                // body 是 HTML/纯文本（网关错误页）
                return Some(StreamEvent::Error(
                    format!(
                        "Qoder 上游返回非 JSON（HTTP {}）：{}",
                        status.unwrap_or(200),
                        truncate(inner_str, 200)
                    ),
                    "qoder_bad_body".into(),
                ));
            }
        }
    }
    // body 为空且状态码非 2xx → 状态错误
    if let Some(st) = status {
        if !(200..300).contains(&st) {
            return Some(StreamEvent::Error(format!("Qoder 上游 HTTP {st}（空响应体）"), format!("qoder_http_{st}")));
        }
    }
    None
}

/// 诊断/测试用：解码一帧 Qoder 外层信封
#[doc(hidden)]
pub fn qoder_envelope_event(data: &str) -> Option<StreamEvent> {
    decode_qoder_envelope(data)
}

#[cfg(test)]
mod qoder_catalog_tests {
    use super::*;

    #[test]
    fn parses_live_hungerg_model() {
        let v = json!({
            "app": [{
                "key": "hmodel",
                "display_name": "HungerG",
                "enable": true,
                "max_input_tokens": 262144,
                "max_output_tokens": 32768,
                "is_vl": true,
                "price_factor": 0.5
            }]
        });
        let models = parse_qoder_models(&v);
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "hmodel");
        assert_eq!(models[0].name, "HungerG");
        assert_eq!(models[0].context_window, Some(262_144));
        assert_eq!(models[0].max_tokens, Some(32_768));
        assert_eq!(models[0].supports_images, Some(true));
        assert_eq!(models[0].credit_multiplier, Some(0.5));
    }

    #[test]
    fn filters_disabled_and_deduplicates_models() {
        let v = json!({
            "models": [
                {"key": "hmodel", "displayName": "HungerG", "isEnabled": true},
                {"key": "hmodel", "displayName": "duplicate", "isEnabled": true},
                {"key": "retired", "displayName": "Retired", "isEnabled": false}
            ]
        });
        let models = parse_qoder_models(&v);
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "hmodel");
        assert_eq!(models[0].name, "HungerG");
    }

    #[test]
    fn static_fallback_contains_hungerg() {
        let models = qoder_static_models();
        let h = models.iter().find(|m| m.id == "hmodel").unwrap();
        assert_eq!(h.name, "HungerG");
    }
}

#[cfg(test)]
mod stream_tests {
    use super::*;

    #[test]
    fn find_block_end_no_panic_on_leading_newline() {
        // 旧实现在 buf 以单个 '\n' 开头时 buf[i-1] 越界 panic
        assert_eq!(find_block_end(b"\ndata: {}"), None);
        assert_eq!(find_block_end(b"\n"), None);
        assert_eq!(find_block_end(b"\n\n"), Some((0, 2)));
        assert_eq!(find_block_end(b"data: {}\n\n"), Some((8, 10)));
        assert_eq!(find_block_end(b"data: {}\r\n\r\ndata: {}"), Some((9, 12)));
        assert_eq!(find_block_end(b"data: {}\n\r\ndata: {}"), Some((8, 11)));
    }

    #[tokio::test]
    async fn pump_finishes_even_if_upstream_never_closes() {
        use futures_util::StreamExt;
        // 先发一个 finish_reason 帧，然后流永远 pending（模拟上游不关闭连接）
        let first = bytes::Bytes::from_static(b"data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n");
        let s = futures_util::stream::once(async move { Ok::<_, String>(first) })
            .chain(futures_util::stream::pending());
        let mut ev = parse_openai_sse(s);
        let t0 = std::time::Instant::now();
        let mut done = false;
        while let Some(item) = ev.next().await {
            if let Ok(StreamEvent::Done { .. }) = item { done = true; }
            if t0.elapsed() > std::time::Duration::from_secs(10) { break; }
        }
        assert!(done, "应收到 Done 事件");
        assert!(t0.elapsed() < std::time::Duration::from_secs(8), "上游不关闭时也应在宽限时间内结束，实际 {:?}", t0.elapsed());
    }

    #[tokio::test]
    async fn pump_emits_all_text_chunks() {
        use futures_util::StreamExt;
        let chunks: Vec<bytes::Bytes> = vec![
            bytes::Bytes::from_static(b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"\xe4\xbd\xa0\"},\"finish_reason\":null}]}\n\n"),
            bytes::Bytes::from_static(b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"\xe5\xa5\xbd\"},\"finish_reason\":null}]}\n"),
            bytes::Bytes::from_static(b"\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"),
        ];
        let s = futures_util::stream::iter(chunks.into_iter().map(Ok::<_, String>));
        let mut ev = parse_openai_sse(s);
        let mut text = String::new();
        let mut done = false;
        while let Some(item) = ev.next().await {
            match item.expect("no stream error") {
                StreamEvent::Text(t) => text.push_str(&t),
                StreamEvent::Done { .. } => done = true,
                _ => {}
            }
        }
        assert_eq!(text, "你好");
        assert!(done, "应收到结束事件");
    }

    /// 码道会话池：同一账号同一槽位必须派生出**稳定** session id（跨进程重启也一致），
    /// 否则每次重启都会新建会话、泄漏上游「并发会话数 ≤ 3」配额。
    #[test]
    fn codearts_session_id_is_stable_and_slot_scoped() {
        let a0 = codearts_session_id("uid-a", 0);
        let a0_again = codearts_session_id("uid-a", 0);
        assert_eq!(a0, a0_again, "同一账号同一槽位必须稳定（否则每次重启泄漏会话）");
        assert_ne!(a0, codearts_session_id("uid-a", 1), "不同槽位必须是不同会话");
        assert_ne!(a0, codearts_session_id("uid-b", 0), "不同账号必须隔离");
        // 形如 uuid：36 字符、4 个连字符
        assert_eq!(a0.len(), 36);
        assert_eq!(a0.matches('-').count(), 4);
    }

    /// 渠道池容量必须对齐上游「并发会话数 ≤ 3」
    #[test]
    fn codearts_session_pool_size_matches_upstream_limit() {
        assert_eq!(CODEARTS_SESSION_POOL_SIZE, 3);
    }

    /// ZCode API Key 通道请求体转换：system 折进 messages 首条、reasoning_effort → thinking
    #[test]
    fn zcode_apikey_body_folds_system_and_maps_thinking() {
        let body = json!({
            "model": "GLM-5.3-Flash",
            "system": "你是助手",
            "messages": [{"role":"user","content":"hi"}],
            "reasoning_effort": "high",
            "max_tokens": 64,
        });
        let out = zcode_apikey_body(&body);
        // system 不再是顶层字段
        assert!(out.get("system").is_none(), "顶层 system 必须被折进 messages");
        // 首条是 system 角色且内容一致
        assert_eq!(out["messages"][0]["role"], "system");
        assert_eq!(out["messages"][0]["content"], "你是助手");
        assert_eq!(out["messages"][1]["role"], "user");
        // reasoning_effort 映射为 thinking.type，且不再保留原字段
        assert!(out.get("reasoning_effort").is_none());
        assert_eq!(out["thinking"]["type"], "enabled");
        // 强制流式
        assert_eq!(out["stream"], json!(true));
        assert_eq!(out["max_tokens"], json!(64));

        // off/none → disabled
        let off = zcode_apikey_body(&json!({"model":"m","system":"","messages":[],"reasoning_effort":"off"}));
        assert_eq!(off["thinking"]["type"], "disabled");
        assert!(off.get("system").is_none());
        // 空 system 不产生 system 消息
        assert_eq!(off["messages"].as_array().unwrap().len(), 0);
    }

    /// 中途断开自动重试：**未产出内容**时重试，第二次成功 → 客户端只看到完整内容。
    #[tokio::test]
    async fn retry_stream_resumes_when_disconnect_before_content() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        // 首次：立刻以「中途断开」失败
        let first = Box::pin(futures_util::stream::once(async {
            Err::<StreamEvent, String>(format!("{STREAM_DISCONNECT_PREFIX}：boom"))
        })) as EventStream;
        // 第二次：正常吐内容
        let calls = Arc::new(AtomicUsize::new(0));
        let calls2 = calls.clone();
        let out = retry_stream_with(first, move || {
            calls2.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                Ok(Box::pin(futures_util::stream::iter(vec![
                    Ok(StreamEvent::Text("hi".into())),
                    Ok(StreamEvent::Done { finish: "stop".into() }),
                ])) as EventStream)
            }) as StreamBoxFuture
        });
        let mut out = out;
        let mut text = String::new();
        let mut errs = 0;
        while let Some(item) = out.next().await {
            match item {
                Ok(StreamEvent::Text(t)) => text.push_str(&t),
                Ok(_) => {}
                Err(_) => errs += 1,
            }
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1, "应重发一次");
        assert_eq!(text, "hi", "重试后客户端应收到正常内容");
        assert_eq!(errs, 0, "重试成功后不应把错误透给客户端");
    }

    /// 中途断开自动重试：**已产出内容**后断开不能再重放（否则客户端收到重复内容）
    #[tokio::test]
    async fn retry_stream_does_not_replay_after_content_emitted() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let first = Box::pin(futures_util::stream::iter(vec![
            Ok(StreamEvent::Text("part".into())),
            Err(format!("{STREAM_DISCONNECT_PREFIX}：boom")),
        ])) as EventStream;
        let calls = Arc::new(AtomicUsize::new(0));
        let calls2 = calls.clone();
        let mut out = retry_stream_with(first, move || {
            calls2.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(Box::pin(futures_util::stream::empty()) as EventStream) }) as StreamBoxFuture
        });
        let mut text = String::new();
        let mut errs = 0;
        while let Some(item) = out.next().await {
            match item {
                Ok(StreamEvent::Text(t)) => text.push_str(&t),
                Ok(_) => {}
                Err(_) => errs += 1,
            }
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0, "已产出内容后不得重放");
        assert_eq!(text, "part");
        assert_eq!(errs, 1, "错误应透传给客户端");
    }

    /// 非「中途断开」类错误不应触发重试
    #[tokio::test]
    async fn retry_stream_ignores_non_disconnect_errors() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let first = Box::pin(futures_util::stream::once(async {
            Err::<StreamEvent, String>("upstream HTTP 400: bad model".into())
        })) as EventStream;
        let calls = Arc::new(AtomicUsize::new(0));
        let calls2 = calls.clone();
        let mut out = retry_stream_with(first, move || {
            calls2.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(Box::pin(futures_util::stream::empty()) as EventStream) }) as StreamBoxFuture
        });
        let mut errs = 0;
        while let Some(item) = out.next().await {
            if item.is_err() { errs += 1; }
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0, "业务错误不应重试");
        assert_eq!(errs, 1);
    }
}

#[cfg(test)]
mod agent_v3_tests {
    use super::*;

    #[test]
    fn merges_piecewise_tool_arguments() {
        // 实测：模型按 key 分片发，字符串可能是「完整前缀」或「增量」
        let pieces = vec![
            json!({"path": "/tmp"}),
            json!({"path": "/tmp/a.txt"}),
            json!({"limit": 10}),
        ];
        let v = merge_agent_args(&pieces);
        assert_eq!(v["path"], "/tmp/a.txt");
        assert_eq!(v["limit"], 10);
    }

    #[test]
    fn unwrap_run_mcp_and_client_prefix() {
        let mut declared = std::collections::HashSet::new();
        declared.insert("read".to_string());
        let (n, a) = unwrap_agent_call(
            "run_mcp",
            json!({"server_name":"client","tool_name":"client_read","args":{"path":"/x"}}),
            &declared,
        );
        assert_eq!(n, "read");
        assert_eq!(a["path"], "/x");
        let (n2, _) = unwrap_agent_call("client_read", json!({"path":"/x"}), &declared);
        assert_eq!(n2, "read");
    }

    #[test]
    fn agent_turn_emits_one_tool_call_and_done() {
        let stream = futures_util::stream::empty::<Result<bytes::Bytes, String>>();
        let mut p = Pump::new(SseKind::TraeAgent, Box::pin(stream));
        p.agent_declared.insert("read".into());
        let evs = p.decode_agent(
            "tool_call",
            r#"{"toolcall_id":"c1","tool_name":"client_read","arguments":{"path":"/tmp/a.txt"}}"#,
        );
        assert!(evs.is_empty(), "tool_call 只聚合，不立即下发");
        let evs = p.decode_agent("turn_completion", r#"{"task_completion":true}"#);
        assert_eq!(evs.len(), 2);
        match &evs[0] {
            StreamEvent::ToolCall { id, name, arguments, .. } => {
                assert_eq!(id.as_deref(), Some("c1"));
                assert_eq!(name.as_deref(), Some("read"));
                let a: Value = serde_json::from_str(arguments.as_deref().unwrap()).unwrap();
                assert_eq!(a["path"], "/tmp/a.txt");
            }
            other => panic!("期望 ToolCall，得到 {other:?}"),
        }
        assert!(matches!(&evs[1], StreamEvent::Done { finish } if finish == "tool_calls"));
    }

    #[test]
    fn agent_thought_carries_text_and_reasoning() {
        let stream = futures_util::stream::empty::<Result<bytes::Bytes, String>>();
        let mut p = Pump::new(SseKind::TraeAgent, Box::pin(stream));
        let evs = p.decode_agent("thought", r#"{"reasoning_content":"We need","thought":"pong"}"#);
        assert_eq!(evs.len(), 2);
        assert!(matches!(&evs[0], StreamEvent::Reasoning(r) if r == "We need"));
        assert!(matches!(&evs[1], StreamEvent::Text(t) if t == "pong"));
    }
}

#[cfg(test)]
mod doubao_tests {
    use super::*;

    #[test]
    fn body_keeps_single_user_raw_and_enables_deep_think_by_model() {
        let msgs = vec![json!({"role":"user","content":"你好"})];
        let b = crate::protocol::doubao_chat_body(&msgs, "", "doubao");
        let content: Value = serde_json::from_str(b.pointer("/messages/0/content").and_then(Value::as_str).unwrap()).unwrap();
        assert_eq!(content["text"], "你好");
        assert_eq!(b.pointer("/completion_option/use_deep_think").and_then(Value::as_bool), Some(false));
        let b2 = crate::protocol::doubao_chat_body(&msgs, "", "doubao-deep-think");
        assert_eq!(b2.pointer("/completion_option/use_deep_think").and_then(Value::as_bool), Some(true));
    }

    #[test]
    fn body_flattens_multi_turn_history() {
        let msgs = vec![
            json!({"role":"user","content":"记住 42"}),
            json!({"role":"assistant","content":"好的"}),
            json!({"role":"user","content":"数字是多少？"}),
        ];
        let b = crate::protocol::doubao_chat_body(&msgs, "只回答数字", "doubao");
        let content: Value = serde_json::from_str(b.pointer("/messages/0/content").and_then(Value::as_str).unwrap()).unwrap();
        let text = content["text"].as_str().unwrap();
        assert!(text.contains("System: 只回答数字"));
        assert!(text.contains("User: 记住 42"));
        assert!(text.contains("Assistant: 好的"));
        assert!(text.contains("User: 数字是多少？"));
    }

    #[test]
    fn decodes_delta_text_and_finish() {
        let empty = futures_util::stream::empty::<Result<bytes::Bytes, String>>();
        let mut p = Pump::new(SseKind::DoubaoSamantha, empty);
        let frame1 = json!({
            "event_type": 2001,
            "event_data": json!({
                "message": {"content_type": 2001, "content": json!({"text":"你"}).to_string()},
                "is_delta": true
            }).to_string()
        });
        let out1 = p.decode_doubao("message", &frame1.to_string());
        assert!(matches!(out1.as_slice(), [StreamEvent::Text(t)] if t == "你"));

        let frame2 = json!({
            "event_type": 2001,
            "event_data": json!({
                "message": {"content_type": 2001, "content": json!({"text":"好"}).to_string()},
                "is_delta": true, "is_finish": true
            }).to_string()
        });
        let out2 = p.decode_doubao("message", &frame2.to_string());
        assert!(out2.iter().any(|e| matches!(e, StreamEvent::Text(t) if t == "好")));
        assert!(out2.iter().any(|e| matches!(e, StreamEvent::Done { .. })));

        let frame3 = json!({"event_type": 2003, "event_data": "{}"});
        assert!(p.decode_doubao("message", &frame3.to_string()).is_empty());
    }

    #[test]
    fn decodes_snapshot_without_duplicating_prefix() {
        let empty = futures_util::stream::empty::<Result<bytes::Bytes, String>>();
        let mut p = Pump::new(SseKind::DoubaoSamantha, empty);
        for (text, delta) in [("你", true), ("你好", false), ("你好呀", false)] {
            let frame = json!({
                "event_type": 2001,
                "event_data": json!({
                    "message": {"content_type": 2001, "content": json!({"text":text}).to_string()},
                    "is_delta": delta
                }).to_string()
            });
            let _ = p.decode_doubao("message", &frame.to_string());
        }
        assert_eq!(p.doubao_text, "你好呀");
    }
}
