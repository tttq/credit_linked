//! 豆包专用浏览器：登录、读状态和点击均发生在官方网页，隔离于系统浏览器与
//! 本应用凭据库。不导入原生客户端 Cookie，不记录会话或页面抓包，不直接调用奖励接口。
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::process::{Child, Command};
use tokio::time::{sleep, timeout, Instant};
use tokio_tungstenite::{connect_async, tungstenite::Message, MaybeTlsStream, WebSocketStream};
use crate::adapters::Cred;
use crate::error::PlatformError;
// Start from the official landing page; explore the visible task entry instead of a guessed direct route.
const PAGE: &str = "https://www.doubao.com/chat/";
const ACTIVITY_PAGE: &str = "https://www.doubao.com/pc/agent-explore?enter_method=fixed_entry";
const LOGIN_PAGE: &str = "https://www.doubao.com/";
// 官方桌面端活动页用 UA 判定是否在豆包电脑版内；不带头会只显示“该活动仅支持在豆包电脑版参与”。
// 仅用于访问同源官方页面，不伪造任何领取请求。
const DESKTOP_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/142.0.0.0 Safari/537.36 SamanthaDoubaoWork/3.7.0";
const HTTP_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/142.0.0.0 Safari/537.36";
const BUDGET: Duration = Duration::from_secs(95);
const HELP: &str = "请先在官方“免费用豆包工作”页面确认每日签到入口；未确认前不会提交领取。";
type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

/// 豆包网页对话所需的同源会话材料。
///
/// Cookie 只在本进程内传给网关 HTTP 客户端，不返回 UI、不写日志、不落库；
/// device_id / tea_uuid / fp / msToken 是网页请求的普通参数（不是凭据）。
#[derive(Debug, Clone)]
pub struct DoubaoWebSession {
    pub cookie_header: String,
    pub device_id: String,
    pub web_id: String,
    pub tea_uuid: String,
    pub fp: String,
    pub ms_token: String,
}

/// 从已登录的豆包专用配置中读取网页对话会话。
///
/// 只读 Cookie + localStorage；不点击页面、不提交签到、不修改账号数据。
pub async fn web_session(key: &str) -> Result<DoubaoWebSession, PlatformError> {
    validate_profile_key(key)?;
    ensure_isolated_profile(key).await?;
    let cred = cred_for_key(key);
    let v = timeout(Duration::from_secs(45), drive(&cred, "web_session"))
        .await
        .map_err(|_| PlatformError::Local("读取豆包网页会话超时；请确认专用登录窗口仍已登录".into()))??;
    let get = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let cookie_header = get("cookie");
    let device_id = get("device_id");
    let fp = get("fp");
    if cookie_header.is_empty() || device_id.is_empty() || fp.is_empty() {
        return Err(PlatformError::Local("豆包网页会话不完整；请打开专用窗口重新登录后再试".into()));
    }
    // 有 sessionid 不等于登录有效：游客态也会发 sessionid。必须问一次 passport，
    // 否则网关会拿游客额度聊天，签到/深度思考却报“tourist reach limited”。
    if !passport_valid(&cookie_header).await? {
        return Err(PlatformError::Local("豆包网页登录已过期，请打开专用窗口重新扫码登录".into()));
    }
    Ok(DoubaoWebSession {
        cookie_header,
        device_id,
        web_id: get("web_id"),
        tea_uuid: get("tea_uuid"),
        fp,
        ms_token: get("ms_token"),
    })
}
pub(crate) async fn run(cred: &Cred, action: &str) -> Result<Value, PlatformError> {
    if !matches!(action, "state" | "claim" | "quota") { return Err(PlatformError::Local("未知的豆包操作".into())); }
    let key = cred.meta.get("profileKey").and_then(Value::as_str);
    if cred.provider != "doubao" || key.and_then(|k| validate_profile_key(k).ok()).is_none() || cred.uid != format!("web:{}", key.unwrap_or("")) {
        return Err(PlatformError::Local("豆包账号未绑定专用登录配置；请先在专用浏览器登录完成绑定".into()));
    }
    timeout(BUDGET, drive(cred, action)).await.map_err(|_| PlatformError::Local("豆包官方页面操作超时；如已点击领取请先核实状态，勿自动重试".into()))?
}
/// 仅由调用方登记返回的专用配置 ID，绝不返回 Cookie/Storage 或客户端凭据。
/// 交互式检查官方网页登录：这个模式使用独立可见窗口（不得调用按操作超时后清空的自动领取驱动）。
pub(crate) async fn ensure_isolated_profile(key: &str) -> Result<(), PlatformError> {
    let root = dirs::data_dir().unwrap_or_else(std::env::temp_dir).join("credit-rs").join("doubao-web");
    #[cfg(unix)] { use std::os::unix::fs::PermissionsExt as _; tokio::fs::create_dir_all(&root).await.map_err(|e| PlatformError::Local(e.to_string()))?; tokio::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).await.map_err(|e| PlatformError::Local(e.to_string()))?; }
    let final_path = profile_for(&Cred { provider: "doubao".into(), meta: json!({"profileKey": key}), ..Default::default() });
    let name = final_path.file_name().map(|x| x.to_string_lossy().to_string()).unwrap_or_else(|| "profile".into());
    let pending_path = final_path.with_file_name(format!("{name}-pending"));
    if let Ok(meta)=tokio::fs::symlink_metadata(&final_path).await {
        if meta.file_type().is_symlink() { return Err(PlatformError::Local("登录配置路径不可用，请换一个新的绑定".into())); }
    }
    if tokio::fs::try_exists(&pending_path).await.map_err(|e| PlatformError::Local(e.to_string()))? {
        tokio::fs::rename(&pending_path, &final_path).await.map_err(|_| PlatformError::Local("未找到本机刚创建的专用登录配置，请先前往“官网登录 / 刷新绑定”".into()))?;
    }
    if let Ok(meta)=tokio::fs::symlink_metadata(&final_path).await { if !meta.is_dir() { return Err(PlatformError::Local("登录配置路径不可用".into())); } }
    Ok(())
}
/// 只读浏览器 Cookie 判断是否登录：不导航、不刷新页面，避免轮询把用户正在
/// 操作的登录页反复跳走。豆包登录成功后一定会有 sessionid / sessionid_ss。
pub(crate) async fn check_isolated_login(key: &str) -> Result<Value, PlatformError> {
    validate_profile_key(key)?;
    ensure_isolated_profile(key).await?;
    let cred = cred_for_key(key);
    timeout(Duration::from_secs(20), drive(&cred, "validate"))
        .await.map_err(|_| PlatformError::Local("检查豆包登录超时；未提交领取".into()))?
}

/// 登录轮询专用：只检查已经打开的可见窗口，绝不为了探测而新建浏览器/页签。
pub(crate) async fn check_isolated_login_if_open(key: &str) -> Result<Option<Value>, PlatformError> {
    validate_profile_key(key)?;
    let profile = profile_for(&cred_for_key(key));
    let devtools = profile.join("DevToolsActivePort");
    let Some(url) = live_devtools(&devtools).await else { return Ok(None); };
    Ok(Some(validate_url(&url).await?))
}

/// 关闭这个账号的专用登录窗口。只发 Browser.close，不触碰系统浏览器。
pub async fn close_isolated_login(key: &str) -> Result<(), PlatformError> {
    validate_profile_key(key)?;
    let profile = profile_for(&cred_for_key(key));
    let devtools = profile.join("DevToolsActivePort");
    let Some(url) = live_devtools(&devtools).await else {
        let _ = tokio::fs::remove_file(&devtools).await;
        return Err(PlatformError::Local("没有找到正在运行的豆包登录窗口".into()));
    };
    let (mut ws, _) = connect_async(&url).await.map_err(|e| PlatformError::Local(format!("无法连接豆包登录窗口: {e}")))?;
    let mut ids = 0;
    // Chrome 往往在回包前就断开连接，socket 错误不代表窗口没关。
    let _ = cdp(&mut ws, &mut ids, None, "Browser.close", json!({})).await;
    let _ = ws.close(None).await;
    let _ = tokio::fs::remove_file(&devtools).await;
    Ok(())
}
/// 只读官方网页的额度汇总接口（与网页客户端同源、同 Cookie），不调用任何领取接口。
pub(crate) async fn quota(key: &str) -> Result<Value, PlatformError> {
    validate_profile_key(key)?;
    ensure_isolated_profile(key).await?;
    let cred = cred_for_key(key);
    timeout(BUDGET, drive(&cred, "quota")).await.map_err(|_| PlatformError::Local("读取豆包额度超时".into()))?
}
fn cred_for_key(key: &str) -> Cred {
    let uid = format!("web:{key}");
    Cred{provider:"doubao".into(),uid,name:"豆包".into(),meta:json!({"profileKey":key,"channel":"official-web"}),..Default::default()}
}
pub(crate) async fn prepare_isolated_login() -> Result<Value, PlatformError> {
    let mut key = [0u8; 16]; rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut key);
    let key: String = key.iter().map(|b| format!("{b:02x}")).collect();
    prepare_isolated_profile(&key).await
}

/// 绑定已有账号时复用原来的 profileKey，不能每次登录都新建一套配置。
pub(crate) async fn prepare_isolated_profile(key: &str) -> Result<Value, PlatformError> {
    validate_profile_key(key)?;
    ensure_isolated_profile(key).await?;
    Ok(json!({"uid":format!("web:{key}"), "profileKey":key, "name":"豆包网页"}))
}
pub async fn start_isolated_login() -> Result<Value, PlatformError> {
    let prepared = prepare_isolated_login().await?;
    launch_isolated_login(&prepared).await?;
    Ok(prepared)
}
pub(crate) async fn launch_isolated_login(prepared: &Value) -> Result<(), PlatformError> {
    let key = prepared.get("profileKey").and_then(Value::as_str).unwrap_or_default().to_string();
    validate_profile_key(&key)?;
    // 窗口已经开着就复用，不要第二次拉起同一 user-data-dir（Chrome 会单例转发后退出）。
    let profile = profile_for(&cred_for_key(&key));
    if live_devtools(&profile.join("DevToolsActivePort")).await.is_some() { return Ok(()); }
    let uid = format!("web:{key}");
    let cred = Cred { provider:"doubao".into(), uid, name:"豆包".into(), meta:json!({"profileKey":key}), ..Default::default() };
    drive(&cred, "login").await?;
    Ok(())
}
fn validate_profile_key(key: &str) -> Result<(), PlatformError> {
    if (16..=128).contains(&key.len()) && key.bytes().all(|b| b.is_ascii_hexdigit()) { Ok(()) } else { Err(PlatformError::Local("豆包网页配置 ID 无效".into())) }
}
fn profile_for(cred: &Cred) -> PathBuf {
    let key = cred.meta.get("profileKey").and_then(Value::as_str).unwrap_or("");
    let id: String = Sha256::digest(format!("{}:{}", cred.provider, key)).iter().take(16).map(|b| format!("{b:02x}")).collect();
    dirs::data_dir().unwrap_or_else(std::env::temp_dir).join("credit-rs").join("doubao-web").join(id)
}
fn chrome_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(p) = std::env::var_os("CREDIT_DOUBAO_CHROME") { out.push(PathBuf::from(p)); }
    for root in dirs::data_local_dir().and_then(|p| p.parent().map(|x| x.to_path_buf())).or_else(|| dirs::home_dir().map(|p| p.join("Applications"))).into_iter()
        .chain(["/Applications", "/Users/Shared", "/opt"].into_iter().map(PathBuf::from)) {
        for name in ["Google Chrome.app/Contents/MacOS/Google Chrome", "Microsoft Edge.app/Contents/MacOS/Microsoft Edge", "Chromium.app/Contents/MacOS/Chromium", "Google Chrome Beta.app/Contents/MacOS/Google Chrome Beta", "Microsoft Edge Beta.app/Contents/MacOS/Microsoft Edge Beta"] { out.push(root.join(name)); }
    }
    out
}
struct Browser(Child);
impl Drop for Browser { fn drop(&mut self) { let _ = self.0.start_kill(); } }

fn has_doubao_session(cookies: &[Value]) -> bool {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default().as_secs() as f64;
    cookies.iter().any(|c| {
        let name = c.get("name").and_then(Value::as_str).unwrap_or("");
        let domain = c.get("domain").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
        let value = c.get("value").and_then(Value::as_str).unwrap_or("");
        let expires = c.get("expires").and_then(Value::as_f64).unwrap_or(-1.0);
        matches!(name, "sessionid" | "sessionid_ss")
            && !value.is_empty()
            && (domain == "doubao.com" || domain.ends_with(".doubao.com"))
            && (expires < 1.0 || expires > now)
    })
}

fn cookie_header(cookies: &[Value]) -> String {
    let mut jar: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    for c in cookies {
        let name = c.get("name").and_then(Value::as_str).unwrap_or("");
        let value = c.get("value").and_then(Value::as_str).unwrap_or("");
        let domain = c.get("domain").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
        if name.is_empty() || value.is_empty() { continue; }
        if domain != "doubao.com" && !domain.ends_with(".doubao.com") { continue; }
        jar.insert(name.to_string(), value.to_string());
    }
    jar.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("; ")
}

async fn passport_valid(cookie: &str) -> Result<bool, PlatformError> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| PlatformError::Local(e.to_string()))?;
    let info = client.get("https://www.doubao.com/passport/account/info")
        .header("Cookie", cookie)
        .header("User-Agent", HTTP_UA)
        .header("Referer", PAGE)
        .send().await
        .map_err(|e| PlatformError::Local(format!("检查豆包登录状态失败：{e}")))?;
    let status = info.status();
    let info_text = info.text().await.unwrap_or_default();
    let Ok(v) = serde_json::from_str::<Value>(&info_text) else {
        // 非 JSON（登录页 HTML、网关错误页）不能当成“已登录”。
        return Ok(false);
    };
    if !status.is_success() { return Ok(false); }
    // 已登录响应一定带 data（用户资料）；只有 code=0 但没有 data 的响应也不可信。
    if v.get("data").is_none() { return Ok(false); }
    let expired = v.pointer("/data/name").and_then(Value::as_str) == Some("session_expired")
        || v.pointer("/data/error_code").and_then(Value::as_i64) == Some(710012001)
        || v.get("code").and_then(Value::as_i64) == Some(710012001);
    Ok(!expired)
}

async fn cookie_snapshot(ws: &mut Socket, ids: &mut u32) -> Result<Value, PlatformError> {
    let r = cdp(ws, ids, None, "Storage.getCookies", json!({})).await?;
    let cookies = r.get("cookies").and_then(Value::as_array).cloned().unwrap_or_default();
    if has_doubao_session(&cookies) {
        Ok(json!({
            "state": "已登录", "loggedIn": true, "selectorVersion": 3,
            "message": "豆包网页已登录；签到中心会读取官方“每日签到”卡片"
        }))
    } else {
        Ok(json!({
            "state": "需要登录", "loggedIn": false, "selectorVersion": 3,
            "message": "豆包网页未登录；请在这个专用窗口完成登录"
        }))
    }
}

async fn validate_url(url: &str) -> Result<Value, PlatformError> {
    let (mut ws, _) = connect_async(url).await.map_err(|e| PlatformError::Local(format!("无法连接豆包专用浏览器: {e}")))?;
    let mut ids = 0;
    let login = cookie_snapshot(&mut ws, &mut ids).await?;
    if login.get("loggedIn").and_then(Value::as_bool) != Some(true) {
        let _ = ws.close(None).await;
        return Ok(login);
    }
    let all = cdp(&mut ws, &mut ids, None, "Storage.getCookies", json!({})).await?
        .get("cookies").and_then(Value::as_array).cloned().unwrap_or_default();
    let valid = passport_valid(&cookie_header(&all)).await?;
    let _ = ws.close(None).await;
    Ok(if valid {
        json!({"state":"已登录","loggedIn":true,"selectorVersion":3,"message":"豆包网页已登录"})
    } else {
        json!({"state":"需要登录","loggedIn":false,"selectorVersion":3,"message":"豆包网页登录已过期，请在这个专用窗口重新登录"})
    })
}
async fn drive(cred: &Cred, action: &str) -> Result<Value, PlatformError> {
    let exe = chrome_candidates().into_iter().find(|p| p.is_file()).ok_or_else(|| PlatformError::Local("豆包需要本机 Chrome / Edge，可设 CREDIT_DOUBAO_CHROME 指定独立浏览器".into()))?;
    let profile = profile_for(cred);
    tokio::fs::create_dir_all(&profile).await.map_err(|e| PlatformError::Local(format!("无法建立豆包专用配置目录: {e}")))?;
    if action == "login" {
        let key = cred.meta.get("profileKey").and_then(Value::as_str).unwrap_or("");
        ensure_isolated_profile(key).await?;
        // No timer, CDP, or automatic shutdown while the user authenticates in this private profile.
        let mut interactive = Command::new(&exe);
        // Use the already selected browser executable, not arbitrary global browser flags.
        // Keep a local DevTools endpoint so a later refresh can reuse this logged-in window
        // instead of starting a second Chrome on a locked profile.
        interactive.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
            .args(["--remote-debugging-address=127.0.0.1", "--remote-debugging-port=0"])
            .arg(format!("--user-data-dir={}", profile.display())).arg(LOGIN_PAGE);
        interactive.spawn().map_err(|e| PlatformError::Local(format!("无法启动独立登录窗口: {e}")))?;
        return Ok(json!({}));
    }
    let devtools = profile.join("DevToolsActivePort");
    // A visible login window launched by this version exposes a local CDP port.
    // Reuse it (and leave it open) so verification works while the user is still logged in there.
    if let Some(url) = live_devtools(&devtools).await {
        let deadline = Instant::now() + BUDGET;
        return drive_connected(&url, action, deadline, false).await;
    }
    let _ = tokio::fs::remove_file(&devtools).await;
    let mut command = Command::new(&exe);
    command.kill_on_drop(true).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
    // The executable is resolved above; launch without a shell.
    command.args(["--headless=new", "--remote-debugging-address=127.0.0.1", "--remote-debugging-port=0", "--window-size=480,560"]);
    command.arg(format!("--user-data-dir={}", profile.display()));
    command.arg("about:blank");
    let child = command.spawn().map_err(|e| PlatformError::Local(format!("无法启动专用浏览器: {e}")))?;
    let mut browser = Browser(child);
    let mut ws_url = None;
    let deadline = Instant::now() + Duration::from_secs(25);
    while Instant::now() < deadline {
        if let Ok(data) = tokio::fs::read_to_string(&devtools).await {
            let mut lines = data.lines();
            if let (Some(port), Some(path)) = (lines.next(), lines.next()) {
                if port.parse::<u16>().is_ok() && path.starts_with("/devtools/browser/") { ws_url = Some(format!("ws://127.0.0.1:{port}{path}")); break; }
            }
        }
        if browser.0.try_wait().map_err(|e| PlatformError::Local(e.to_string()))?.is_some() {
            let mut detail = [0u8; 1024];
            let n = match browser.0.stderr.as_mut() { Some(e) => { use tokio::io::AsyncReadExt as _; e.read(&mut detail).await.unwrap_or(0) }, None => 0 };
            let text = String::from_utf8_lossy(&detail[..n]).to_string();
            crate::debug_log::debug_log("doubao-browser-launch", &text.lines().take(3).collect::<Vec<_>>().join(" | "));
            if tokio::fs::try_exists(profile.join("SingletonLock")).await.unwrap_or(false) {
                return Err(PlatformError::Local("豆包专用登录窗口仍在运行，当前版本无法接管该窗口；请关闭这个专用窗口（登录态已保存），再点击刷新".into()));
            }
            return Err(PlatformError::Local("专用浏览器启动时退出".into()));
        }
        sleep(Duration::from_millis(180)).await;
    }
    let ws_url = ws_url.ok_or_else(|| PlatformError::Local("等待专用浏览器启动超时".into()))?;
    let result = drive_connected(&ws_url, action, deadline, true).await;
    let _ = browser.0.kill().await;
    result
}
async fn live_devtools(path: &std::path::Path) -> Option<String> {
    let data = tokio::fs::read_to_string(path).await.ok()?;
    let mut lines = data.lines();
    let port: u16 = lines.next()?.trim().parse().ok()?;
    let dev_path = lines.next()?.trim();
    if !dev_path.starts_with("/devtools/browser/") { return None; }
    let addr = format!("127.0.0.1:{port}");
    match timeout(Duration::from_millis(600), tokio::net::TcpStream::connect(&addr)).await {
        Ok(Ok(_)) => Some(format!("ws://{addr}{dev_path}")),
        _ => None,
    }
}
async fn web_storage(ws: &mut Socket, ids: &mut u32, sid: &str) -> Result<Option<Value>, PlatformError> {
    const JS: &str = r#"(() => {
        const load = k => { try { return JSON.parse(localStorage.getItem(k) || "{}"); } catch (_) { return {}; } };
        const w = load("samantha_web_web_id");
        const t = load("__tea_cache_tokens_582478");
        return JSON.stringify({
            device_id: w.web_id || "",
            tea_uuid: t.user_unique_id || "",
            ms_token: localStorage.getItem("msToken") || ""
        });
    })()"#;
    let r = cdp(ws, ids, Some(sid), "Runtime.evaluate", json!({"expression":JS,"returnByValue":true})).await?;
    if r.get("exceptionDetails").is_some() { return Ok(None); }
    let Some(text) = r.pointer("/result/value").and_then(Value::as_str) else { return Ok(None) };
    Ok(serde_json::from_str::<Value>(text).ok())
}

async fn apply_desktop_ua(ws: &mut Socket, ids: &mut u32, sid: &str) -> Result<(), PlatformError> {
    cdp(ws, ids, Some(sid), "Network.enable", json!({})).await?;
    cdp(ws, ids, Some(sid), "Network.setUserAgentOverride", json!({
        "userAgent": DESKTOP_UA,
        "acceptLanguage": "zh-CN,zh;q=0.9",
        "platform": "MacIntel"
    })).await?;
    Ok(())
}

async fn drive_connected(ws_url: &str, action: &str, deadline: Instant, close_browser: bool) -> Result<Value, PlatformError> {
    let (mut ws, _) = connect_async(ws_url).await.map_err(|e| PlatformError::Local(format!("无法连接专用浏览器: {e}")))?;
    let mut ids = 0;
    // 登录态只读 Cookie：不创建页签、不导航，轮询不会打断用户操作。
    if action == "cookies" {
        let result = cookie_snapshot(&mut ws, &mut ids).await;
        if close_browser { let _ = cdp(&mut ws, &mut ids, None, "Browser.close", json!({})).await; }
        let _ = ws.close(None).await;
        return result;
    }
    if action == "validate" {
        let login = cookie_snapshot(&mut ws, &mut ids).await?;
        if login.get("loggedIn").and_then(Value::as_bool) != Some(true) {
            if close_browser { let _ = cdp(&mut ws, &mut ids, None, "Browser.close", json!({})).await; }
            let _ = ws.close(None).await;
            return Ok(login);
        }
        let all = cdp(&mut ws, &mut ids, None, "Storage.getCookies", json!({})).await?
            .get("cookies").and_then(Value::as_array).cloned().unwrap_or_default();
        let valid = passport_valid(&cookie_header(&all)).await?;
        if close_browser { let _ = cdp(&mut ws, &mut ids, None, "Browser.close", json!({})).await; }
        let _ = ws.close(None).await;
        return Ok(if valid {
            json!({"state":"已登录","loggedIn":true,"selectorVersion":3,"message":"豆包网页已登录"})
        } else {
            json!({"state":"需要登录","loggedIn":false,"selectorVersion":3,"message":"豆包网页登录已过期，请在这个专用窗口重新登录"})
        });
    }
    if action == "web_session" {
        let login = cookie_snapshot(&mut ws, &mut ids).await?;
        if login.get("loggedIn").and_then(Value::as_bool) != Some(true) {
            if close_browser { let _ = cdp(&mut ws, &mut ids, None, "Browser.close", json!({})).await; }
            let _ = ws.close(None).await;
            return Err(PlatformError::Local("豆包网页未登录；请先在专用窗口完成登录".into()));
        }
        let t = cdp(&mut ws, &mut ids, None, "Target.createTarget", json!({"url":PAGE})).await?;
        let tid = t.get("targetId").and_then(Value::as_str).ok_or_else(|| PlatformError::Local("无法创建豆包对话页".into()))?.to_string();
        let s = cdp(&mut ws, &mut ids, None, "Target.attachToTarget", json!({"targetId":tid,"flatten":true})).await?;
        let sid = s.get("sessionId").and_then(Value::as_str).ok_or_else(|| PlatformError::Local("无法连接豆包对话页".into()))?.to_string();
        cdp(&mut ws, &mut ids, Some(&sid), "Page.enable", json!({})).await?;
        let mut snap = json!({});
        let wait_until = Instant::now() + Duration::from_secs(20);
        while Instant::now() < wait_until {
            if let Ok(Some(v)) = web_storage(&mut ws, &mut ids, &sid).await {
                if v.get("device_id").and_then(Value::as_str).is_some_and(|s| !s.is_empty()) {
                    snap = v;
                    break;
                }
            }
            sleep(Duration::from_millis(400)).await;
        }
        let all = cdp(&mut ws, &mut ids, None, "Storage.getCookies", json!({})).await?
            .get("cookies").and_then(Value::as_array).cloned().unwrap_or_default();
        let mut jar: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
        for c in all {
            let name = c.get("name").and_then(Value::as_str).unwrap_or("");
            let value = c.get("value").and_then(Value::as_str).unwrap_or("");
            let domain = c.get("domain").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
            if name.is_empty() || value.is_empty() { continue; }
            if domain != "doubao.com" && !domain.ends_with(".doubao.com") { continue; }
            jar.insert(name.to_string(), value.to_string());
        }
        let cookie = jar.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("; ");
        let fp = jar.get("s_v_web_id").cloned().unwrap_or_default();
        let device_id = snap.get("device_id").and_then(Value::as_str).unwrap_or("").to_string();
        let tea_uuid = snap.get("tea_uuid").and_then(Value::as_str).unwrap_or("").to_string();
        let ms_token = snap.get("ms_token").and_then(Value::as_str).unwrap_or("").to_string();
        let out = json!({
            "cookie": cookie, "fp": fp,
            "device_id": device_id, "web_id": tea_uuid, "tea_uuid": tea_uuid,
            "ms_token": ms_token,
        });
        let _ = cdp(&mut ws, &mut ids, None, "Target.closeTarget", json!({"targetId":tid})).await;
        if close_browser { let _ = cdp(&mut ws, &mut ids, None, "Browser.close", json!({})).await; }
        let _ = ws.close(None).await;
        return Ok(out);
    }
    if action == "quota" {
        let login = cookie_snapshot(&mut ws, &mut ids).await?;
        if login.get("loggedIn").and_then(Value::as_bool) != Some(true) {
            if close_browser { let _ = cdp(&mut ws, &mut ids, None, "Browser.close", json!({})).await; }
            let _ = ws.close(None).await;
            return Ok(json!({"ok":false,"state":"需要登录","error":"豆包网页未登录"}));
        }
        let t = cdp(&mut ws, &mut ids, None, "Target.createTarget", json!({"url":PAGE})).await?;
        let tid = t.get("targetId").and_then(Value::as_str).ok_or_else(|| PlatformError::Local("无法创建专用页签".into()))?.to_string();
        let s = cdp(&mut ws, &mut ids, None, "Target.attachToTarget", json!({"targetId":tid,"flatten":true})).await?;
        let sid = s.get("sessionId").and_then(Value::as_str).ok_or_else(|| PlatformError::Local("无法连接专用页签".into()))?.to_string();
        cdp(&mut ws, &mut ids, Some(&sid), "Page.enable", json!({})).await?;
        let mut last = json!({"ok":false,"state":"需要登录","error":"豆包额度接口未返回数据"});
        while Instant::now() < deadline {
            sleep(Duration::from_millis(500)).await;
            // 页面刚导航时执行上下文会切换，Runtime.evaluate 可能短暂失败；重试到超时。
            let Ok(q) = quota_snapshot(&mut ws, &mut ids, &sid).await else { continue };
            let ready = q.get("ok").and_then(Value::as_bool) == Some(true)
                || q.get("status").and_then(Value::as_u64).is_some_and(|n| n >= 400);
            last = q;
            if ready { break; }
        }
        let _ = cdp(&mut ws, &mut ids, None, "Target.closeTarget", json!({"targetId":tid})).await;
        if close_browser { let _ = cdp(&mut ws, &mut ids, None, "Browser.close", json!({})).await; }
        let _ = ws.close(None).await;
        return Ok(last);
    }
    // 活动页只认豆包电脑版 UA；用同一登录态打开官方活动页读取“每日签到”卡片。
    if action == "state" {
        let login = cookie_snapshot(&mut ws, &mut ids).await?;
        if login.get("loggedIn").and_then(Value::as_bool) != Some(true) {
            if close_browser { let _ = cdp(&mut ws, &mut ids, None, "Browser.close", json!({})).await; }
            let _ = ws.close(None).await;
            return Ok(login);
        }
        // 必须先在 about:blank 上覆盖 UA，再导航活动页；否则首帧可能按普通浏览器
        // 渲染成“仅支持在豆包电脑版参与”，后续再改 UA 也不会自动恢复。
        let t = cdp(&mut ws, &mut ids, None, "Target.createTarget", json!({"url":"about:blank"})).await?;
        let tid = t.get("targetId").and_then(Value::as_str).ok_or_else(|| PlatformError::Local("无法创建豆包活动页".into()))?.to_string();
        let s = cdp(&mut ws, &mut ids, None, "Target.attachToTarget", json!({"targetId":tid,"flatten":true})).await?;
        let sid = s.get("sessionId").and_then(Value::as_str).ok_or_else(|| PlatformError::Local("无法连接豆包活动页".into()))?.to_string();
        cdp(&mut ws, &mut ids, Some(&sid), "Page.enable", json!({})).await?;
        apply_desktop_ua(&mut ws, &mut ids, &sid).await?;
        cdp(&mut ws, &mut ids, Some(&sid), "Page.navigate", json!({"url":ACTIVITY_PAGE})).await?;
        let mut result = json!({"state":"加载中","message":"豆包活动页加载中；未提交领取"});
        let mut desktop_retry = 0u8;
        while Instant::now() < deadline {
            if let Ok(Some(v)) = page(&mut ws, &mut ids, &sid).await {
                result = v;
                let state = result.get("state").and_then(Value::as_str).unwrap_or("");
                if state == "需要桌面端" && desktop_retry < 1 {
                    // 首帧仍可能按普通浏览器渲染；刷新 UA 后再导航一次活动页。
                    desktop_retry += 1;
                    apply_desktop_ua(&mut ws, &mut ids, &sid).await?;
                    cdp(&mut ws, &mut ids, Some(&sid), "Page.navigate", json!({"url":ACTIVITY_PAGE})).await?;
                    sleep(Duration::from_millis(1600)).await;
                    continue;
                }
                if matches!(state, "可签到" | "今日已领" | "需要登录" | "需要桌面端" | "需要验证") { break; }
            }
            sleep(Duration::from_millis(600)).await;
        }
        let _ = cdp(&mut ws, &mut ids, None, "Target.closeTarget", json!({"targetId":tid})).await;
        if close_browser { let _ = cdp(&mut ws, &mut ids, None, "Browser.close", json!({})).await; }
        let _ = ws.close(None).await;
        return Ok(result);
    }
    let t = cdp(&mut ws, &mut ids, None, "Target.createTarget", json!({"url":"about:blank"})).await?;
    let tid = t.get("targetId").and_then(Value::as_str).ok_or_else(|| PlatformError::Local("无法创建专用页签".into()))?.to_string();
    let s = cdp(&mut ws, &mut ids, None, "Target.attachToTarget", json!({"targetId":tid,"flatten":true})).await?;
    let sid = s.get("sessionId").and_then(Value::as_str).ok_or_else(|| PlatformError::Local("无法连接专用页签".into()))?.to_string();
    cdp(&mut ws, &mut ids, Some(&sid), "Page.enable", json!({})).await?;
    apply_desktop_ua(&mut ws, &mut ids, &sid).await?;
    cdp(&mut ws, &mut ids, Some(&sid), "Page.navigate", json!({"url":ACTIVITY_PAGE})).await?;
    let mut result = json!({"state":"需要人工","selectorVersion":2});
    let mut clicked = false;
    let mut tick = 0u32;
    let mut note = String::new();
    let mut last_ready = Instant::now();
    while Instant::now() < deadline {
        match page(&mut ws, &mut ids, &sid).await {
            Ok(Some(v)) => {
                let state = v.get("state").and_then(Value::as_str).unwrap_or("未知").to_string();
                if action == "quota" {
                    result = v.clone();
                    if v.get("loggedIn").and_then(Value::as_bool) == Some(true) || state == "需要登录" { break; }
                    tick += 1;
                    sleep(Duration::from_millis(600)).await;
                    continue;
                }
                if action == "state" {
                    result = v.clone();
                    if matches!(state.as_str(), "可签到" | "今日已领" | "已登录" | "需要桌面端" | "需要验证") { break; }
                    if matches!(state.as_str(), "需要登录" | "未知") && last_ready.elapsed()>=Duration::from_secs(5) { break; }
                }
                
                if state != "可签到" { last_ready = Instant::now(); }
                if action == "claim" && state != "加载中" {
                    if !clicked && state == "可签到" {
                        if last_ready.elapsed() < Duration::from_secs(2) { tick+=1; sleep(Duration::from_millis(600)).await; continue; }
                        let label = v.get("cta").and_then(Value::as_str).unwrap_or("");
                        let tag = v.get("ref").and_then(Value::as_str).unwrap_or("");
                        // 整张签到卡作为点击区域时，标签是“每日签到”、ref=card；
                        // 旧实现只接受按钮文案，导致页面提示可领却拒绝点击。
                        let cta_ok = matches!(label, "立即签到" | "立即领取" | "签到领额度" | "今日签到" | "签到")
                            || (label == "每日签到" && tag == "card");
                        if !cta_ok { break; }
                        if tag.is_empty() || v.get("ready").and_then(Value::as_bool) != Some(true) { break; }
                        clicked = true;
                        let ok = click_checked(&mut ws, &mut ids, &sid, label).await.unwrap_or(false);
                        if !ok { result = v.clone(); break; }
                        result = json!({"state":"结果未确认","message":"已点击官方签到按钮，未确认结果。请勿重复点击，先查看状态或官方客户端。"});
                        note = "clicked".into();
                    } else {
                        result = v.clone();
                        if state == "今日已领" {
                            if clicked {
                                result["state"] = json!("签到成功");
                                result["message"] = json!("官方每日签到卡片已变为“今日已领取”");
                            }
                            break;
                        }
                        if clicked && matches!(state.as_str(), "签到成功" | "领取成功" | "需要验证" | "需要登录") && tick >= 6 { break; }
                        if !clicked && matches!(state.as_str(), "需要登录" | "需要桌面端" | "需要验证") && last_ready.elapsed()>=Duration::from_secs(5) { break; }
                    }
                }
            }
            Err(e) => {
                if clicked { note="clicked".into(); result=json!({"state":"结果未确认","message":"点击后页面未就绪；请先查看官方客户端，未自动重试领取"}); break; }
                if tick < 10 && Instant::now() + Duration::from_secs(3) < deadline { let _ = cdp(&mut ws, &mut ids, Some(&sid), "Page.navigate", json!({"url":PAGE})).await; }
                note = e.to_string();
                if tick >= 8 { break; }
            }
            _ => {},
        }
        tick += 1;
        sleep(Duration::from_millis(600)).await;
    }
    if close_browser { let _ = cdp(&mut ws, &mut ids, None, "Browser.close", json!({})).await; }
    else { let _ = cdp(&mut ws, &mut ids, None, "Target.closeTarget", json!({"targetId":tid})).await; }
    let _ = ws.close(None).await;
    if action == "claim" && note == "clicked" {
        if matches!(result.get("state").and_then(Value::as_str), Some("签到成功" | "领取成功" | "今日已领" | "需要验证" | "需要登录")) { return Ok(result); }
        return Ok(json!({"state":"结果未确认","message":"已点击官方签到按钮，未确认结果。请勿重复点击，先查看状态或官方客户端。"}));
    }
    if action != "quota" {
        match result.get("state").and_then(Value::as_str) { Some("加载中") => result = manual("豆包官方页面未能在时限内加载；未提交领取"), None => result = manual("尚未找到可确认的官方页面元素，未提交领取"), Some("需要人工") if action == "claim" => result = manual("官方签到区域尚无法确认；未提交领取"), _ => {} }
    }
    Ok(result)
}
fn manual(message: &str) -> Value { json!({"state":"需要人工","message":format!("{message}。{HELP}")}) }
async fn cdp(ws: &mut Socket, ids: &mut u32, session: Option<&str>, method: &str, params: Value) -> Result<Value, PlatformError> {
    *ids += 1;
    let id = *ids;
    let mut msg = json!({"id":id,"method":method,"params":params});
    if let Some(s) = session { msg["sessionId"] = json!(s); }
    ws.send(Message::Text(msg.to_string())).await.map_err(|_| PlatformError::Local("专用浏览器连接中断".into()))?;
    loop {
        let reply = timeout(Duration::from_secs(8), ws.next()).await.map_err(|_| PlatformError::Local("专用浏览器响应超时；如已提交领取请勿重试".into()))?
            .ok_or_else(|| PlatformError::Local("专用浏览器已退出".into()))?;
        let Ok(Message::Text(text)) = reply else { continue };
        let Ok(v) = serde_json::from_str::<Value>(&text) else { continue; };
        if v.get("id").and_then(Value::as_u64) == Some(u64::from(id)) {
            if v.get("error").is_some() { return Err(PlatformError::Local(format!("专用浏览器 {method} 操作失败"))); }
            return Ok(v.get("result").cloned().unwrap_or(Value::Null));
        }
    }
}
async fn page(ws: &mut Socket, ids: &mut u32, sid: &str) -> Result<Option<Value>, PlatformError> {
    const INSPECT: &str = include_str!("doubao_page.js");
    let r = cdp(ws,ids,Some(sid),"Runtime.evaluate",json!({"expression":INSPECT,"returnByValue":true,"awaitPromise":false})).await?;
    if r.get("exceptionDetails").is_some() { return Err(PlatformError::Local("无法读取当前页面状态".into())); }
    Ok(r.pointer("/result/value").cloned().filter(|v| v.is_object()))
}
async fn quota_snapshot(ws: &mut Socket, ids: &mut u32, sid: &str) -> Result<Value, PlatformError> {
    const QUOTA: &str = include_str!("doubao_quota.js");
    let r = cdp(ws, ids, Some(sid), "Runtime.evaluate", json!({"expression":QUOTA,"returnByValue":true,"awaitPromise":true})).await?;
    if r.get("exceptionDetails").is_some() { return Err(PlatformError::Local("无法读取豆包额度".into())); }
    r.pointer("/result/value").cloned().filter(|v| v.is_object())
        .ok_or_else(|| PlatformError::Local("豆包额度返回格式异常".into()))
}
async fn click_checked(ws: &mut Socket, ids: &mut u32, sid: &str, label: &str) -> Result<bool, PlatformError> {
    // 活动页的签到卡是 data-reward-code="daily_signin"；未签到时里面是“立即签到”按钮。
    // 只在已确认的卡片内点击，绝不按页面文字盲点。
    const CLICK: &str = r#"(() => {
        const clean = x => String(x || "").replace(/\s+/g, " ").trim();
        if (!new Set(["www.doubao.com", "doubao.com"]).has(location.hostname.toLowerCase())) return false;
        const goal = clean(__LABEL__);
        const vis = e => e.getClientRects().length > 0 && getComputedStyle(e).visibility !== "hidden" && !e.disabled;
        const card = document.querySelector('[data-reward-code="daily_signin"]');
        if (!card) return false;
        if (card.querySelector('[class*="rewarded"]')) return true;
        if (/请完成.*验证|安全验证|滑动验证/.test(card.innerText || "")) return false;
        const buttons = [...card.querySelectorAll("button,[role=button]")].filter(vis);
        const matches = buttons.filter(e => clean(e.innerText) === goal || clean(e.getAttribute("aria-label")) === goal);
        if (matches.length === 1) {
            matches[0].click();
            window.__credit_doubao_claim_clicked = true;
            return true;
        }
        // 兜底：官方把整张卡片做成可点击区域时，点卡片本身（不是页面任意位置）。
        if (goal === "每日签到") {
            card.click();
            window.__credit_doubao_claim_clicked = true;
            return true;
        }
        return false;
    })()"#;
    let value=json!(label).to_string();
    if value.contains("</") || value.contains("'''") { return Ok(false); }
    let expr=CLICK.replace("__LABEL__", &value);
    let r=cdp(ws,ids,Some(sid),"Runtime.evaluate",json!({"expression":expr,"returnByValue":true})).await?;
    let clicked=r.pointer("/result/value").and_then(Value::as_bool)==Some(true);
    if clicked { sleep(Duration::from_millis(350)).await; }
    Ok(clicked)
}



#[cfg(test)]
mod cookie_tests {
    use super::*;

    #[tokio::test]
    #[ignore]
    async fn probe_real_profile_quota() {
        let key = std::env::var("DOUBAO_KEY").expect("DOUBAO_KEY");
        match quota(&key).await {
            Ok(v) => println!("quota: {}", serde_json::to_string(&v).unwrap_or_default()),
            Err(e) => panic!("quota failed: {e}"),
        }
    }

    #[tokio::test]
    #[ignore]
    async fn probe_real_profile_cookie() {
        let key = std::env::var("DOUBAO_KEY").expect("DOUBAO_KEY");
        match check_isolated_login(&key).await {
            Ok(v) => println!("cookie check: {v}"),
            Err(e) => panic!("cookie check failed: {e}"),
        }
    }

    #[test]
    fn detects_only_live_doubao_session_cookies() {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as f64;
        assert!(has_doubao_session(&[json!({"name":"sessionid","value":"x","domain":".doubao.com","expires":now+3600.0})]));
        assert!(!has_doubao_session(&[json!({"name":"sessionid","value":"","domain":".doubao.com","expires":now+3600.0})]));
        assert!(!has_doubao_session(&[json!({"name":"sessionid","value":"x","domain":".doubao.com","expires":now-1.0})]));
        assert!(!has_doubao_session(&[json!({"name":"sessionid","value":"x","domain":".example.com","expires":now+3600.0})]));
    }
}
