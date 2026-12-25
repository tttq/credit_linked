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
const LOGIN_PAGE: &str = "https://www.doubao.com/";
const BUDGET: Duration = Duration::from_secs(95);
const HELP: &str = "豆包网页只提供登录与额度查询；每日签到活动仅在豆包电脑版开放（客户端左下角头像 →“免费用豆包工作”）。";
type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;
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
pub(crate) async fn check_isolated_login(key: &str) -> Result<Value, PlatformError> {
    validate_profile_key(key)?;
    ensure_isolated_profile(key).await?;
    let cred = cred_for_key(key);
    timeout(BUDGET,drive(&cred,"state")).await.map_err(|_| PlatformError::Local("检查豆包登录超时；未提交领取".into()))?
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
    ensure_isolated_profile(&key).await?;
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
async fn drive_connected(ws_url: &str, action: &str, deadline: Instant, close_browser: bool) -> Result<Value, PlatformError> {
    let (mut ws, _) = connect_async(ws_url).await.map_err(|e| PlatformError::Local(format!("无法连接专用浏览器: {e}")))?;
    let mut ids = 0;
    let t = cdp(&mut ws, &mut ids, None, "Target.createTarget", json!({"url":"about:blank"})).await?;
    let tid = t.get("targetId").and_then(Value::as_str).ok_or_else(|| PlatformError::Local("无法创建专用页签".into()))?.to_string();
    let s = cdp(&mut ws, &mut ids, None, "Target.attachToTarget", json!({"targetId":tid,"flatten":true})).await?;
    let sid = s.get("sessionId").and_then(Value::as_str).ok_or_else(|| PlatformError::Local("无法连接专用页签".into()))?.to_string();
    cdp(&mut ws, &mut ids, Some(&sid), "Page.enable", json!({})).await?;
    cdp(&mut ws, &mut ids, Some(&sid), "Page.navigate", json!({"url":PAGE})).await?;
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
                if action == "claim" && state != "可签到" && !clicked && tick>=3 && tick%12==0 { let _=open_daily_entry(&mut ws,&mut ids,&sid).await; }
                if action == "claim" && state != "加载中" {
                    if !clicked && state == "可签到" {
                        if last_ready.elapsed() < Duration::from_secs(2) { tick+=1; sleep(Duration::from_millis(600)).await; continue; }
                        let label = v.get("cta").and_then(Value::as_str).unwrap_or("");
                        if !matches!(label, "立即签到" | "立即领取" | "签到领额度" | "今日签到" | "签到") { break; }
                        let tag = v.get("ref").and_then(Value::as_str).unwrap_or("");
                        if tag.is_empty() || v.get("ready").and_then(Value::as_bool) != Some(true) { break; }
                        clicked = true;
                        let ok = click_checked(&mut ws, &mut ids, &sid, label).await.unwrap_or(false);
                        if !ok { result = v.clone(); break; }
                        result = json!({"state":"结果未确认","message":"已点击官方签到按钮，未确认结果。请勿重复点击，先查看状态或官方客户端。"});
                        note = "clicked".into();
                    } else {
                        result = v.clone();
                        if clicked && matches!(state.as_str(), "签到成功" | "领取成功" | "今日已领" | "需要验证" | "需要登录") && tick >= 6 { break; }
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
    if action == "quota" {
        if result.get("loggedIn").and_then(Value::as_bool) == Some(true) {
            result = quota_snapshot(&mut ws, &mut ids, &sid).await?;
        } else {
            result = json!({"ok":false,"state":"需要登录","error":"豆包网页未登录"});
        }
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
async fn open_daily_entry(ws: &mut Socket, ids: &mut u32, sid: &str) -> Result<bool, PlatformError> {
    const ENTRY: &str = r#"(() => {
        if (!['www.doubao.com','doubao.com'].includes(location.hostname.toLowerCase())) return false;
        const clean=x=>String(x||'').replace(/\s+/g,' ').trim();
        const vis=e=>e.getClientRects().length>0 && getComputedStyle(e).visibility!=='hidden' && !e.disabled;
        const headings=[...document.querySelectorAll('h1,h2,h3,h4,[role=heading]')].filter(e=>vis(e)&&clean(e.innerText)==='每日签到');
        if(headings.length) return false;
        // User-like navigation only: choose an unambiguous visible link for Doubao's task hub.
        const controls=[...document.querySelectorAll('a,button,[role=button],[role=tab]')].filter(vis);
        const matches=controls.filter(e=>{const text=(e.innerText||'').trim();return /^(免费领额度|领额度|积分|积分中心|领积分)$/.test(text);});
        if(matches.length!==1) return false;
        if(matches[0].tagName==='A' && !/^https:\/\/(www\.)?doubao\.com\//.test(matches[0].href)) return false;
        matches[0].click(); return true;
    })()"#;
    let r=cdp(ws,ids,Some(sid),"Runtime.evaluate",json!({"expression":ENTRY,"returnByValue":true})).await?;
    let ok=r.pointer("/result/value").and_then(Value::as_bool)==Some(true);
    if ok { sleep(Duration::from_millis(1000)).await; }
    Ok(ok)
}
async fn click_checked(ws: &mut Socket, ids: &mut u32, sid: &str, label: &str) -> Result<bool, PlatformError> {
    // Only a visible, uniquely-labelled button inside the verified daily card; never click arbitrary page text.
    const CLICK: &str = r#"(() => {
        const clean = x => String(x || "").replace(/\s+/g, " ").trim();
        if (!new Set(["www.doubao.com", "doubao.com"]).has(location.hostname.toLowerCase())) return false;
        const label = __LABEL__;
        const goal = clean(label);
        const vis = e => e.getClientRects().length > 0 && getComputedStyle(e).visibility !== "hidden" && !e.disabled;
        const heads = [...document.querySelectorAll("h1,h2,h3,h4,[role=heading]")].filter(e => vis(e) && clean(e.textContent) === "每日签到");
        if (heads.length !== 1) return false;
        const card = heads[0].parentElement?.parentElement?.parentElement;
        if (!card || /仅支持在豆包电脑版|请完成.*验证|安全验证|滑动验证/.test(card.textContent || "")) return false;
        const matches = [...card.querySelectorAll("button,[role=button]")].filter(e => vis(e) && (clean(e.innerText) === goal || clean(e.getAttribute("aria-label")) === goal));
        if (matches.length !== 1) return false;
        matches[0].click();
        window.__credit_doubao_claim_clicked = true;
        return true;
    })()"#;
    let value=json!(label).to_string();
    if value.contains("</") || value.contains("\'\'\'") { return Ok(false); }
    let expr=CLICK.replace("__LABEL__", &value);
    let r=cdp(ws,ids,Some(sid),"Runtime.evaluate",json!({"expression":expr,"returnByValue":true})).await?;
    let clicked=r.pointer("/result/value").and_then(Value::as_bool)==Some(true);
    if clicked { sleep(Duration::from_millis(350)).await; }
    Ok(clicked)
}

