//! MiniMax Code 适配器（OAuth2 Device Code + PKCE）。
//! device/code、token、/minimax-cloud/api/v1/signin/{status,claim}、
//! /matrix/api/v1/commerce/get_membership_info、profile。
//! 签到走 Code 桌面端的签名接口；OAuth 设备码/续期保留独立实现。

use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64URL;
use base64::Engine;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::adapters::*;
use crate::error::PlatformError;

/// OAuth2 Device Authorization 端点（发起设备码登录）
pub const DEVICE_CODE_URL: &str = "https://account.minimax.cn/oauth2/device/code";
/// OAuth2 token 端点（设备码轮询与 refresh_token 续期共用）
pub const TOKEN_URL: &str = "https://account.minimax.cn/oauth2/token";
/// 旧 OAuth CLI 业务域（保留供 OAuth 兼容调用，不用于桌面签到）。
pub const AGENT_BASE: &str = "https://agent.minimax.cn";
/// Code 桌面端业务域，与 CLI 的 agent 域不是同一个接口族。
pub const DESKTOP_BASE: &str = "https://code.minimax.cn";
/// 公共 OAuth client_id（本机 CLI 同款）
pub const CLIENT_ID: &str = "mcode-public";
/// 业务请求恒定 query 后缀（时区偏移/桌面端标识）
pub const SUFFIX: &str = "?timezone_offset=28800&is_desktop=1&client=desktop";

#[allow(dead_code)]
fn form(headers_token: Option<&str>, pairs: &[(&str, &str)]) -> (Vec<(String, String)>, Option<Value>) {
    let mut hs = vec![("Content-Type".to_string(), "application/x-www-form-urlencoded".to_string())];
    if let Some(t) = headers_token {
        hs.push(("Authorization".to_string(), format!("Bearer {t}")));
    }
    (hs, Some(json!(pairs.iter().map(|(k, v)| (*k, *v)).collect::<std::collections::HashMap<&str, &str>>())))
}

async fn post_form(url: &str, token: Option<&str>, pairs: &[(&str, &str)]) -> Result<Value, PlatformError> {
    // application/x-www-form-urlencoded 需要手写 body（reqwest .form 与 platform_fetch 的 json 冲突）
    let body = pairs.iter().map(|(k, v)| format!("{}={}", crate::adapters::trae::urlencoding_lite(k), crate::adapters::trae::urlencoding_lite(v))).collect::<Vec<_>>().join("&");
    let mut hs: Vec<(String, String)> = vec![("Content-Type".into(), "application/x-www-form-urlencoded".into())];
    if let Some(t) = token {
        hs.push(("Authorization".into(), format!("Bearer {t}")));
    }
    let hs: Vec<(&str, String)> = hs.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
    // post_form 直接用 platform_fetch 的 json 会错，改用原始 reqwest
    let client = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).timeout(std::time::Duration::from_secs(15)).build().unwrap();
    let mut req = client.post(url);
    for (k, v) in hs.iter() { req = req.header(*k, v); }
    let resp = req.body(body).send().await.map_err(|e| PlatformError::Network(e.to_string()))?;
    match resp.status().as_u16() {
        401 => return Err(PlatformError::Auth),
        429 => return Err(PlatformError::Rate),
        403 => return Err(PlatformError::Forbidden),
        _ => {}
    }
    let v: Value = resp.json().await.map_err(|e| PlatformError::Format(e.to_string()))?;
    Ok(v)
}

fn iso_from_unix_secs(secs: u64) -> String {
    let days = secs / 86400;
    let rem = secs % 86400;
    let (h, m, s) = (rem / 3600, rem % 3600 / 60, rem % 60);
    // civil_from_days (Howard Hinnant)
    let z = days as i64 + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mo <= 2 { y + 1 } else { y };
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

fn chrono_now_plus(secs: u64) -> String {
    // RFC3339 UTC now + secs（std-only：用 SystemTime 手算日期）
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs() + secs;
    iso_from_unix_secs(now)
}

fn value_u64(v: Option<&Value>) -> Option<u64> {
    match v? {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// OAuth token 响应里的绝对过期时间：兼容 expires_at / expiresAt / expire_time。
fn absolute_expiry_to_iso(v: &Value) -> Option<String> {
    if let Some(s) = v.as_str() {
        if crate::adapters::codearts::iso_to_epoch_ms(s).is_some() {
            return Some(s.to_string());
        }
        let raw = s.trim().parse::<u64>().ok()?;
        let ms = if raw > 4_294_967_295 { raw } else { raw.saturating_mul(1000) };
        return Some(iso_from_unix_secs(ms / 1000));
    }
    let raw = value_u64(Some(v))?;
    let ms = if raw > 4_294_967_295 { raw } else { raw.saturating_mul(1000) };
    Some(iso_from_unix_secs(ms / 1000))
}

/// token 响应的 access token 过期时间。
///
/// MiniMax OAuth 正常返回 `expires_in`（秒）；少数客户端/代理会返回绝对时间，
/// 这里一并兼容，避免续期后仍沿用旧的 `expires_at` 导致每次巡检都再次刷新。
fn token_response_expires_at(v: &Value) -> Option<String> {
    if let Some(secs) = value_u64(v.get("expires_in")) {
        return Some(chrono_now_plus(secs));
    }
    for key in ["expires_at", "expiresAt", "expire_time"] {
        if let Some(exp) = v.get(key).and_then(absolute_expiry_to_iso) {
            return Some(exp);
        }
    }
    v.get("expiresAtMs")
        .and_then(|v| value_u64(Some(v)))
        .map(|ms| iso_from_unix_secs(ms / 1000))
}

/// 把 OAuth token 响应合并进凭据。
///
/// 设备登录与 refresh 共用此函数，确保两条入口都保存：
/// 新 access token、轮换后的 refresh token、真实过期时间和刷新时间。
pub fn apply_token_response(mut cred: Cred, tok: &Value) -> Result<Cred, PlatformError> {
    if !cred.meta.is_object() {
        cred.meta = json!({});
    }
    if let Some(err) = tok.get("error").and_then(|e| e.as_str()) {
        return Err(PlatformError::Business {
            code: serde_json::json!(err),
            message: if err == "invalid_grant" {
                "MiniMax 授权已失效（refresh_token 已轮换作废），请重新登录 MiniMax Code 账号".into()
            } else {
                format!("MiniMax token 交换失败: {err}")
            },
        });
    }
    let at = tok.get("access_token").and_then(|t| t.as_str())
        .ok_or_else(|| PlatformError::Auth)?;
    let superseded_local = cred.meta.get("localFingerprint").cloned();
    cred.token = at.to_string();
    if let Some(r) = tok.get("refresh_token").and_then(|t| t.as_str()).filter(|r| !r.trim().is_empty()) {
        cred.refresh_token = Some(r.to_string());
    }

    let ttl = value_u64(tok.get("expires_in"));
    let expires_at = token_response_expires_at(tok).unwrap_or_else(|| {
        cred.meta.get("tokenTtlSecs").and_then(Value::as_u64)
            .map(chrono_now_plus)
            .unwrap_or_else(|| chrono_now_plus(3600))
    });
    cred.expires_at = Some(expires_at.clone());
    if let Some(ttl) = ttl {
        cred.meta["tokenTtlSecs"] = json!(ttl);
    }
    if let Some(ms) = crate::adapters::codearts::iso_to_epoch_ms(&expires_at) {
        cred.meta["expiresAtMs"] = json!(ms);
    }
    cred.meta["lastRefreshAtMs"] = json!(
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default().as_millis() as u64
    );
    if let Some(fp) = superseded_local.filter(|v| !v.is_null()) {
        cred.meta["supersededLocalFingerprint"] = fp;
    }
    Ok(cred)
}

/// 设备码登录起始上下文（device_code + 验证 URI + PKCE verifier）
pub struct MiniStart { pub device_code: String, pub verification_uri: String, pub interval_secs: u64, pub verifier: String }

/// 发起设备码登录：请求 device_code 与验证 URI（校验 origin 防钓鱼）
pub async fn start_device_login() -> Result<MiniStart, PlatformError> {
    let mut vb = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut vb);
    let verifier = B64URL.encode(vb);
    let challenge = B64URL.encode(Sha256::digest(verifier.as_bytes()));
    let v = post_form(DEVICE_CODE_URL, None, &[
        ("client_id", CLIENT_ID),
        ("scope", "agent.default"),
        ("audience", "agent-backend"),
        ("code_challenge", challenge.as_str()),
        ("code_challenge_method", "S256"),
    ]).await?;
    let uri = v.get("verification_uri_complete").or_else(|| v.get("verification_uri")).and_then(|u| u.as_str())
        .ok_or_else(|| PlatformError::Format("no verification_uri".into()))?;
    // origin 校验
    if !uri.starts_with("https://account.minimax.cn") {
        return Err(PlatformError::Network("verification uri origin mismatch".into()));
    }
    Ok(MiniStart {
        device_code: v.get("device_code").and_then(|d| d.as_str()).unwrap_or_default().to_string(),
        verification_uri: uri.to_string(),
        interval_secs: v.get("interval").and_then(|i| i.as_u64()).unwrap_or(3),
        verifier,
    })
}

/// 轮询结果：Pending（含下次轮询间隔）或 Ready（access_token + 完整响应）
pub enum MiniPoll { Pending { interval_secs: u64 }, Ready(Value, Value) }

/// 轮询 token 端点：authorization_pending/slow_down 视为未完成，继续等
pub async fn poll_device_login(st: &MiniStart) -> Result<MiniPoll, PlatformError> {
    let v = post_form(TOKEN_URL, None, &[
        ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
        ("client_id", CLIENT_ID),
        ("device_code", st.device_code.as_str()),
        ("code_verifier", st.verifier.as_str()),
    ]).await;
    match v {
        Err(PlatformError::Format(_)) | Err(PlatformError::Business { .. }) => {
            // 400 分支在 post_form 里表现为非 JSON 或业务错误；轮询端点 400 带 error 字段
            Ok(MiniPoll::Pending { interval_secs: st.interval_secs })
        }
        Err(e) => Err(e),
        Ok(v) => {
            if let Some(err) = v.get("error").and_then(|e| e.as_str()) {
                let mut interval = st.interval_secs;
                // RFC 8628 slow_down：按规范把轮询间隔加大 5s
                if err == "slow_down" { interval += 5; }
                return Ok(MiniPoll::Pending { interval_secs: interval });
            }
            let at = v.get("access_token").and_then(|t| t.as_str()).ok_or_else(|| PlatformError::Format("no access_token".into()))?;
            Ok(MiniPoll::Ready(Value::String(at.to_string()), v.clone()))
        }
    }
}

fn hex(bytes: &[u8]) -> String { bytes.iter().map(|b| format!("{b:02x}")).collect() }

/// The renderer passes -60 * getTimezoneOffset() (east positive).
#[cfg(unix)]
fn timezone_offset_secs() -> Option<String> {
    // macOS 与 Linux 的 struct tm 布局不同：macOS 在 tm_isdst 后有 tm_gmtoff，
    // 按 Linux 布局读数会把 tm_gmtoff 当成 minutes_west，算出 -6 而不是 +28800，
    // 服务端据此报 `1406010011 invalid timezone_id`。分别按目标平台布局读取。
    #[repr(C)]
    struct Tm {
        sec: i32, min: i32, hour: i32, mday: i32, mon: i32, year: i32,
        wday: i32, yday: i32, isdst: i32,
        #[cfg(target_os = "macos")]
        gmtoff: i64,
        #[cfg(not(target_os = "macos"))]
        _pad: [i32; 40],
    }
    extern "C" { fn tzset(); fn localtime_r(t: *const i64, out: *mut Tm) -> *mut Tm; }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_secs() as i64;
    let now_ptr: *const i64 = &now;
    unsafe { tzset(); }
    let mut zone = Tm { sec: 0, min: 0, hour: 0, mday: 0, mon: 0, year: 0, wday: 0, yday: 0, isdst: 0,
        #[cfg(target_os = "macos")] gmtoff: 0,
        #[cfg(not(target_os = "macos"))] _pad: [0; 40],
    };
    let ok = unsafe { !localtime_r(now_ptr, &mut zone).is_null() };
    #[cfg(target_os = "macos")]
    let seconds = zone.gmtoff;
    #[cfg(not(target_os = "macos"))]
    let seconds = { extern "C" { fn timezone() -> i64; } unsafe { timezone() } };
    (ok && (-19 * 3600..=22 * 3600).contains(&seconds)).then(|| seconds.to_string())
}

#[cfg(not(unix))]
fn timezone_offset_secs() -> Option<String> { None }

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// 当前已安装的 Code 3.1.30 renderer 的桌面请求流。
/// query 的顺序参与 yy 签名；不要把原 URL 或未编码 query 直接拿来签名。
fn numeric_device_id(value: &str) -> Option<String> {
    let v = value.trim();
    (!v.is_empty() && v.len() <= 20 && v.bytes().all(|b| b.is_ascii_digit())).then(|| v.to_string())
}

/// 桌面端公开参数。
///
/// 服务端把 `device_id` 当 int64 解析：旧实现回退成 8 位十六进制串，
/// `/commerce/get_membership_info` 会直接返回纯文本 400，前端只看到
/// “expected value at line 1 column 1”。这里按 3.1.30 客户端抓到的真实
/// 参数顺序生成；`device_id` 必须是 8 位数字（官方 tab_device_id），不能是 0。
fn default_device_id(seed: &str) -> String {
    // 官方桌面端的 tab_device_id 是 8 位数字（10000000..99999999），每个标签页随机生成。
    // 不能用 0，也不能用十六进制串：签到面板会退化成 scene=4/Broken。
    let digest = hex(&md5::compute(seed.as_bytes()).0);
    let n = u64::from_str_radix(&digest[..12], 16).unwrap_or(0);
    format!("{}", 10_000_000 + n % 90_000_000)
}

fn desktop_url_and_yy(path: &str, body: &str, ms: i64, fixed_device: Option<&str>, user_id: &str, seed: &str) -> Result<(String, String), PlatformError> {
    let device = fixed_device.and_then(numeric_device_id)
        .filter(|d| d.len() == 8)
        .or_else(|| crate::adapters::minimax_local::local_device_id().and_then(|d| numeric_device_id(&d)).filter(|d| d.len() == 8))
        .unwrap_or_else(|| default_device_id(seed));
    let offset = timezone_offset_secs().ok_or_else(|| PlatformError::Local("无法确定本地时区偏移".into()))?;
    let uid = numeric_device_id(user_id).unwrap_or_else(|| "0".to_string());
    // 2026-12-28 逆向 MiniMax Code 3.1.30（app.asar 模块 165776.mC + 198304 拦截器）：
    // 服务端用整套设备指纹给签到面板分桶；少了 uuid/os_name/browser_*/screen_* 或带了
    // 非官方的 timezone_id/region，claim 会回 claim_result=1 但不落地（下次 status 仍 scene=4）。
    // 参数顺序参与 yy 签名，必须与官方 URLSearchParams 顺序一致。
    let (os_name, browser_platform) = match std::env::consts::OS {
        "macos" => ("macOS", "MacIntel"),
        "windows" => ("Windows", "Win32"),
        _ => ("Linux", "Linux x86_64"),
    };
    let uuid = stable_uuid();
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(8);
    let mem_gb = system_memory_gb();
    let params: Vec<(&str, String)> = vec![
        ("device_platform", "web".into()), ("biz_id", "3".into()), ("app_id", "3001".into()),
        ("version_code", "22201".into()), ("unix", ms.to_string()), ("timezone_offset", offset),
        ("is_desktop", "1".into()), ("desktop_version", "3.1.30".into()),
        ("sys_language", "zh".into()), ("lang", "zh".into()),
        ("uuid", uuid), ("device_id", device),
        ("os_name", os_name.into()), ("browser_name", "Chrome".into()),
        ("device_memory", mem_gb.to_string()), ("cpu_core_num", cores.to_string()),
        ("browser_language", "zh-CN".into()), ("browser_platform", browser_platform.into()),
        ("user_id", uid), ("screen_width", "2560".into()), ("screen_height", "1600".into()),
        ("client", "desktop".into()),
    ];
    let query = params.iter().map(|(k,v)| format!("{k}={v}")).collect::<Vec<_>>().join("&");
    // 关键：官方 wQ(url, params) 返回的是 `/path?...`，yy 只对相对路径做 encodeURIComponent，
    // 不含 https://code.minimax.cn。带 origin 会被服务端判成无效面板（scene=4）。
    let path_query = format!("{path}?{query}");
    let url = format!("{DESKTOP_BASE}{path_query}");
    let yy = format!("{}_{}{}ooui", crate::adapters::trae::urlencoding_lite(&path_query), if body.is_empty() { "{}" } else { body }, hex(&md5::compute(ms.to_string()).0));
    Ok((url, hex(&md5::compute(yy).0)))
}

/// 与官方 localStorage `UNIQUE_USER_ID` 同形态的稳定 UUID（逐安装派生，不随请求变化）。
fn stable_uuid() -> String {
    let home = dirs::home_dir().map(|p| p.to_string_lossy().to_string()).unwrap_or_default();
    let s = hex(&md5::compute(format!("minimax-code-uuid\0{home}").as_bytes()).0);
    format!("{}-{}-{}-{}-{}", &s[0..8], &s[8..12], &s[12..16], &s[16..20], &s[20..32])
}

/// 物理内存 GB（对齐 navigator.deviceMemory；读不到回退 8）。
fn system_memory_gb() -> u64 {
    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = std::process::Command::new("sysctl").args(["-n", "hw.memsize"]).output() {
            if let Ok(bytes) = String::from_utf8_lossy(&out.stdout).trim().parse::<u64>() {
                return (bytes / (1024 * 1024 * 1024)).max(1);
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(s) = std::fs::read_to_string("/proc/meminfo") {
            if let Some(kb) = s.lines().find(|l| l.starts_with("MemTotal:")).and_then(|l| l.split_whitespace().nth(1)).and_then(|v| v.parse::<u64>().ok()) {
                return (kb / (1024 * 1024)).max(1);
            }
        }
    }
    8
}

/// 官方桌面端时间：`Date.parse(new Date().toString())` 截断到整秒（毫秒为 000）。
fn official_unix_ms(ms: i64) -> i64 { (ms / 1000) * 1000 }

/// 官方 3.1.30 renderer 发送的浏览器头（主进程共享鉴权并改为 Bearer）。
fn desktop_headers(token: &str, sec: &str, sig: &str, yy: &str) -> Vec<(String, String)> {
    let ua = match std::env::consts::OS {
        "macos" => "MiniMaxAgent Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) MiniMax/3.1.30 Chrome/148.0.7778.280 Safari/537.36",
        "windows" => "MiniMaxAgent Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) MiniMax/3.1.30 Chrome/148.0.7778.280 Safari/537.36",
        _ => "MiniMaxAgent Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) MiniMax/3.1.30 Chrome/148.0.7778.280 Safari/537.36",
    };
    vec![
        ("Authorization".into(), format!("Bearer {token}")),
        ("User-Agent".into(), ua.into()),
        ("Origin".into(), DESKTOP_BASE.into()),
        ("Referer".into(), format!("{DESKTOP_BASE}/")),
        ("Accept".into(), "application/json, text/plain, */*".into()),
        ("Content-Type".into(), "application/json".into()),
        ("x-timestamp".into(), sec.to_string()),
        ("x-signature".into(), sig.to_string()),
        ("yy".into(), yy.to_string()),
    ]
}

/// Signed desktop transport gives Result.data as JSON text; decode exactly once.
async fn desk_fetch_raw(method: reqwest::Method, url: &str, body: Option<Value>, headers: &[(String, String)]) -> Result<Value, PlatformError> {
    let mut req=reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).timeout(std::time::Duration::from_secs(15)).build().map_err(|e|PlatformError::Network(e.to_string()))?.request(method,url);
    for (k,v) in headers { req=req.header(k.as_str(),v.as_str()); }
    if let Some(body)=body { req=req.json(&body); }
    let r=req.send().await.map_err(|e|PlatformError::Network(e.to_string()))?;
    let status=r.status();
    match status.as_u16() { 401=>return Err(PlatformError::Auth), 429=>return Err(PlatformError::Rate), 403=>return Err(PlatformError::Forbidden), _=>{} }
    let bytes=r.bytes().await.map_err(|e|PlatformError::Network(e.to_string()))?;
    let mut v:Value=serde_json::from_slice(&bytes).map_err(|e|{
        let text=String::from_utf8_lossy(&bytes);
        let snippet=text.trim().chars().take(180).collect::<String>();
        PlatformError::Format(format!("MiniMax transport JSON (HTTP {status}): {e}; body={snippet}"))
    })?;
    if let Some(s)=v.get("data").and_then(Value::as_str) {
       let d:Value=serde_json::from_str(s).map_err(|e|PlatformError::Format(format!("MiniMax transport body: {e}")))?;
       if !status.is_success() { return Err(PlatformError::business_of(&v)); }
       v=json!({"Result":{"data":d,"base_resp":v.get("base_resp").cloned().unwrap_or(Value::Null),"code":v.get("code").cloned().unwrap_or(Value::Null),"msg":v.get("msg").cloned().unwrap_or(Value::Null)}});
    } else if let Some(d)=v.get("data").filter(|x|x.is_object()) {
       if !status.is_success() { return Err(PlatformError::business_of(&v)); }
       v=json!({"Result":{"data":d,"base_resp":v.get("base_resp").cloned().unwrap_or(Value::Null),"code":v.get("code").cloned().unwrap_or(Value::Null),"msg":v.get("msg").cloned().unwrap_or(Value::Null)}});
    } else if !status.is_success() { return Err(PlatformError::business_of(&v)); }
    Ok(v)
}

async fn desktop_request(c: &Cred, path: &str, body: &str, ms: i64) -> Result<Value, PlatformError> {
    desktop_request_with_token(c, &c.token, path, body, ms).await
}

async fn desktop_request_with_token(c: &Cred, bearer: &str, path: &str, body: &str, ms: i64) -> Result<Value, PlatformError> {
    let real_uid = c.meta.get("realUserId").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(&c.uid);
    let seed = format!("{}:{}", c.uid, c.meta.get("accountKey").and_then(Value::as_str).unwrap_or(""));
    let ms = official_unix_ms(ms);
    let (url, yy) = desktop_url_and_yy(path, body, ms, c.meta.get("deviceId").and_then(Value::as_str), real_uid, &seed)?;
    let sec = ms.div_euclid(1000).to_string();
    let sig_input = format!("{sec}I*7Cf%WZ#S&%1RlZJ&C2{body}");
    let sig = hex(&md5::compute(sig_input).0);
    let hs = desktop_headers(bearer, &sec, &sig, &yy);
    // Status has no body. Empty string is not JSON and must remain unset on the wire.
    let payload = if body.is_empty() { None } else { Some(serde_json::from_str::<Value>(body).map_err(|e| PlatformError::Format(e.to_string()))?) };
    // 官方 axios 对无 body 的接口用 GET（profile/signin status），有 body 的用 POST。
    let method = if body.is_empty() { reqwest::Method::GET } else { reqwest::Method::POST };
    let raw = desk_fetch_raw(method, &url, payload, &hs).await?;
    if let Some(mut d)=raw.get("data").cloned().filter(|d| d.is_object()) {
        if raw.pointer("/base_resp/status_code").and_then(Value::as_i64)!=Some(0) { return Err(PlatformError::business_of(&raw)); }
        if let Some(m)=d.as_object_mut() { m.entry("base_resp").or_insert_with(|| raw.get("base_resp").cloned().unwrap_or_else(|| json!({"status_code":0}))); }
        return Ok(d);
    }
    let unwrapped=raw.get("Result").filter(|r| r.is_object()).cloned().unwrap_or(raw);
    serde_json::from_value(unwrapped).map_err(|e| PlatformError::Format(format!("MiniMax response envelope: {e}")))

}

fn data_object(v: &Value) -> Result<&Value, PlatformError> {
    // SDK interceptors can already have returned the transport Result body.
    let body = v.get("Result").filter(|r| r.is_object()).unwrap_or(v);
    let status = body.pointer("/base_resp/status_code").and_then(Value::as_i64);
    if status != Some(0) { return Err(PlatformError::business_of(body)); }
    body.get("data").filter(|d| d.is_object()).ok_or_else(|| PlatformError::Format("MiniMax: signing response data missing".into()))
}

// Current signed desktop replies may return numeric display codes as decimal strings.
fn number(d: &Value, key: &str) -> Option<f64> {
    d.get(key).and_then(|x| x.as_f64().or_else(|| x.as_str().and_then(|s| s.parse::<f64>().ok()))).filter(|x| x.is_finite())
}
/// 今日签到奖励：面板 days 里 is_today 那天的 points（部分账号还有 bonus_points）。
fn today_points(d: &Value) -> Option<f64> {
    d.get("days")?.as_array()?.iter()
        .find(|day| day.get("is_today").and_then(Value::as_bool) == Some(true))
        .and_then(|day| number(day, "points").or_else(|| number(day, "bonus_points")))
}

fn valid_panel(d: &Value) -> Result<i64, PlatformError> {
    let bad = || PlatformError::Format("MiniMax: invalid sign-in panel".into());
    let scene=number(d, "scene").ok_or_else(bad)?; if scene.fract() != 0.0 || !(0.0..=4.0).contains(&scene) { return Err(bad()); }
    let days = d.get("days").and_then(Value::as_array).filter(|a| a.len() == 7).ok_or_else(bad)?;
    let mut nums = 0u8; let mut today = 0; let mut claimable = 0;
    for item in days {
        let n = number(item, "day_no").filter(|n| n.fract() == 0.0 && (1.0..=7.0).contains(n)).ok_or_else(bad)? as i64;
        nums |= 1 << (n - 1);
        for key in ["points", "bonus_points"] { if item.get(key).is_some() { if number(item,key).filter(|x| *x >= 0.0).is_none() { return Err(bad()); } } }
        let state=number(item, "status").ok_or_else(bad)?; if state.fract() != 0.0 || !(1.0..=4.0).contains(&state) { return Err(bad()); }
        if item.get("is_today").and_then(Value::as_bool).ok_or_else(bad)? { today += 1; }
        if state == 2.0 { claimable += 1; }
    }
    if nums != 127 || today != 1 || claimable > 1 { return Err(bad()); }
    days.iter().find(|d| d.get("is_today").and_then(Value::as_bool) == Some(true)).and_then(|v| number(v, "status")).map(|v| v as i64).ok_or_else(bad)
}

/// 官方 `isSigninPanelClaimable`（app.asar 581781.IT）只依据 days 中是否存在 status=2，
/// scene 只做面板合法性校验。scene=4 是请求参数不对时服务端给的分桶占位，
/// 对齐 3.1.30 完整参数后 claim 能真正落地并切回 scene=2。
fn state_from_panel(panel: &Value) -> Result<CheckinState, PlatformError> {
    let st = valid_panel(panel)?;
    Ok(CheckinState {
        checked: st == 3,
        claimable: st == 2,
        requires_manual: Some(false),
        reward_amount: today_points(panel),
        raw: panel.clone(),
    })
}

/// 领取后回读官方状态，确认奖励真的落地（防 claim_result=1 空回执误报成功）。
/// 返回 true = 已确认落地；false = 仍是可领取 / 面板不可用。
async fn claim_landed(c: &Cred, bearer: &str) -> bool {
    let Ok(v) = desktop_request_with_token(c, bearer, "/minimax-cloud/api/v1/signin/status", "", now_ms()).await else { return false };
    let Ok(panel) = data_object(&v) else { return false };
    let Ok(st) = valid_panel(panel) else { return false };
    let scene = number(panel, "scene").unwrap_or(-1.0) as i64;
    st == 3 || scene == 3
}

/// MiniMax Code 适配器（agent.minimax.cn 业务 API）
pub struct MiniMaxAdapter;

#[async_trait::async_trait]
impl Adapter for MiniMaxAdapter {
    fn provider(&self) -> &'static str { "minimax" }

    /// 校验 token：GET profile；base_resp.status_code!=0 → 业务错误
    async fn verify(&self, c: &Cred) -> Result<Value, PlatformError> {
        // 身份必须走 profile；不能把签到面板当成身份（旧实现导致 user_id/昵称永远取不到）。
        let v = desktop_request(c, "/matrix/api/v1/user/profile", "", now_ms()).await?;
        let body = v.get("data").filter(|d| d.is_object()).unwrap_or(&v);
        if body.pointer("/base_resp/status_code").and_then(Value::as_i64).is_some_and(|n| n != 0) {
            return Err(PlatformError::business_of(body));
        }
        Ok(body.clone())
    }

    /// 查签到状态：取 data.days 中 is_today 那天的记录作为 raw
    async fn state(&self, c: &Cred) -> Result<CheckinState, PlatformError> {
        let v = desktop_request(c, "/minimax-cloud/api/v1/signin/status", "", now_ms()).await;
        let v = v?;
        let panel = data_object(&v)?;
        state_from_panel(panel)
    }

    /// 领取签到：claim_result 1=成功 2=今日已领，其余按 pending 处理
    async fn claim(&self, c: &Cred, st: &CheckinState) -> Result<Receipt, PlatformError> {
        if st.checked {
            return Ok(Receipt { status: "already".into(), amount: st.reward_amount, message: Some("今日已领取".into()) });
        }
        if !st.claimable {
            let scene = st.raw.get("scene").and_then(Value::as_i64).unwrap_or(-1);
            let message = if scene == 4 {
                "MiniMax 签到面板当前不可用（官方返回 Broken），今日没有可领取的奖励"
            } else if scene == 3 {
                "MiniMax 本轮签到已完成，今日没有可领取的奖励"
            } else {
                "当前暂无可领取的签到活动（该平台此刻没有可领奖励，或今日已领完）"
            };
            return Ok(Receipt { status: "no-activity".into(), amount: None, message: Some(message.into()) });
        }
        // 桌面客户端发送真正空的 JSON 对象，不能把“没有数据”编码成请求 token。
        // 只接受 from state 的服务端面板；不要从历史缓存伪造可领取状态。
        valid_panel(&st.raw)?;
        // The Code main process takes the native process lease instead of a possibly
        // stale file token. Do not fall back to another account on mismatch.
        let bearer = crate::adapters::minimax_local::local_bearer_for(c).unwrap_or_else(|| c.token.clone());
        // HTTP 401 是服务端在受理领取前拒绝该 bearer，未产生领取副作用；
        // 若本机轮换的 token 与库内凭据不同，用库内凭据再试一次，避免误报“领取结果未确认”。
        let v = match desktop_request_with_token(c, &bearer, "/minimax-cloud/api/v1/signin/claim", "{}", now_ms()).await {
            Err(PlatformError::Auth) if bearer != c.token => {
                desktop_request_with_token(c, &c.token, "/minimax-cloud/api/v1/signin/claim", "{}", now_ms()).await?
            }
            other => other?,
        };
        let d = data_object(&v)?;
        let bad = || PlatformError::Format("MiniMax: invalid claim response".into());
        let id_ok = d.get("claim_id").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty());
        let day_ok = d.get("day_no").and_then(Value::as_i64).is_some_and(|n| (1..=7).contains(&n));
        let expire_ok = d.get("expire_at_ms").and_then(Value::as_f64).is_some_and(|n| n.is_finite());
        if d.get("points").and_then(Value::as_f64).filter(|n| n.is_finite() && *n >= 0.0).is_none() { return Err(bad()); }
        if !id_ok || !day_ok || !expire_ok { return Err(bad()); }
        valid_panel(d.get("panel").ok_or_else(bad)?)?;
        let Some(r)=number(d,"claim_result") else { return Ok(Receipt { status:"needs-action".into(), amount:None, message:Some("MiniMax 尚未返回可确认的领取回执，请查看官方签到面板，勿重复领取".into()) }); };
        match r as i64 {
            1 => {
                // 回执不能单独作为成功依据：scene=4 时会给 claim_result=1 但状态不落地。
                if claim_landed(c, &bearer).await || claim_landed(c, &c.token).await {
                    Ok(Receipt { status:"success".into(), amount:number(d,"points"), message:None })
                } else {
                    Ok(Receipt { status:"failed".into(), amount:None, message:Some("MiniMax 领取回执显示成功，但官方状态仍为可领取（积分未到账），未记为成功；请稍后重试或在官方客户端签到".into()) })
                }
            }
            2 => Ok(Receipt { status:"already".into(), amount:number(d,"points"), message:Some("今日已领过".into()) }),
            _ => Ok(Receipt { status:"needs-action".into(), amount:None, message:Some("MiniMax 未确认领取结果，请查看当日签到面板，勿重复领取".into()) }),
        }
    }

    /// 查会员额度（get_membership_info），剩余积分取 op_credit_summary
    async fn quota(&self, c: &Cred) -> Result<Quota, PlatformError> {
        let v = desktop_request(c, "/matrix/api/v1/commerce/get_membership_info", "{}", now_ms()).await?;
        // 该接口直接返回会员对象（没有 data 包装），不能复用 data_object。
        let body = v.get("data").filter(|d| d.is_object()).unwrap_or(&v);
        if body.pointer("/base_resp/status_code").and_then(Value::as_i64).is_some_and(|n| n != 0) {
            return Err(PlatformError::business_of(body));
        }
        // op_credit_summary.total_remaining_amount 可能是字符串（"799.884"）或数字
        let remaining = body.pointer("/op_credit_summary/total_remaining_amount").and_then(|r| match r {
            serde_json::Value::Number(n) => n.as_f64(),
            serde_json::Value::String(s) => s.parse::<f64>().ok(),
            _ => None,
        })
        .or_else(|| body.get("total_remains_credit").and_then(|r| r.as_f64()));
        Ok(Quota { remaining, parts: body.clone(), sampled_at: now_iso() })
    }

    /// refresh_token 续期；invalid_grant = RT 已轮换作废，需重新登录
    async fn refresh(&self, c: &Cred) -> Result<Cred, PlatformError> {
        let Some(rt) = &c.refresh_token else { return Err(PlatformError::Auth) };
        let v = post_form(TOKEN_URL, None, &[
            ("grant_type", "refresh_token"),
            ("refresh_token", rt.as_str()),
            ("client_id", CLIENT_ID),
            ("scope", "agent.default"),
            ("audience", "agent-backend"),
        ]).await?;
        apply_token_response(c.clone(), &v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cred() -> Cred {
        Cred {
            provider: "minimax".into(),
            uid: "user-1".into(),
            name: "MiniMax Code".into(),
            token: "mmoat_old".into(),
            refresh_token: Some("mmort_old".into()),
            expires_at: Some("2026-11-27T00:00:00Z".into()),
            meta: json!({}),
        }
    }

    #[test]
    fn desktop_envelope_supports_real_panel_numbers_and_fabrication_rejection() {
        let today=json!({"day_no":"1","is_today":true,"status":"3","points":"400"});
        let mut days:Vec<Value>=(2..=7).map(|n|json!({"day_no":n.to_string(),"is_today":false,"status":1,"points":"400","bonus_points":"0"})).collect();
        days.insert(0,today);
        let v=json!({"base_resp":{"status_code":0},"data":{"days":days,"scene":"4"}});
        let panel=data_object(&v).unwrap();
        assert_eq!(valid_panel(panel).unwrap(),3);
        let mut bad=panel.clone();bad["days"][0]["status"]=json!("2.5");assert!(valid_panel(&bad).is_err());
        let mut bad=panel.clone();bad["days"][0]["status"]=json!("3.5");assert!(valid_panel(&bad).is_err());
        let mut bad=panel.clone();bad["days"][0]["day_no"]=json!("1.5");assert!(valid_panel(&bad).is_err());
        let mut bad=panel.clone();bad["days"][0]["points"]=json!("NaN");assert!(valid_panel(&bad).is_err());
        let mut bad=panel.clone();bad.as_object_mut().unwrap().remove("days");assert!(valid_panel(&bad).is_err());
        let err=data_object(&json!({"base_resp":{"status_code":1406010011},"data":"{\"days\":[]}"})).unwrap_err().to_string();
        assert!(err.contains("1406010011"));
        let malformed_error=json!({"base_resp":{"status_code":1406010011},"data":"{}"});
        let error_envelope=data_object(&malformed_error);
        assert!(matches!(error_envelope,Err(PlatformError::Business{..})));
    }

    #[test]
    fn scene_broken_panel_with_claimable_today_is_claimable() {
        let today=json!({"day_no":"1","is_today":true,"status":"2","points":"400"});
        let mut days:Vec<Value>=(2..=7).map(|n|json!({"day_no":n.to_string(),"is_today":false,"status":1,"points":"400","bonus_points":"0"})).collect();
        days.insert(0,today);
        let panel=json!({"days":days,"scene":"4"});
        let st=state_from_panel(&panel).unwrap();
        // 官方 isSigninPanelClaimable 只依 status=2，scene 只做合法性校验
        assert!(st.claimable);
        assert!(!st.checked);
        assert_eq!(st.reward_amount, Some(400.0));
        let mut claimed=panel.clone();
        claimed["days"][0]["status"]=json!("3");
        let st=state_from_panel(&claimed).unwrap();
        assert!(st.checked && !st.claimable);
        let mut disabled=panel.clone();
        disabled["days"][0]["status"]=json!("4");
        assert!(!state_from_panel(&disabled).unwrap().claimable);
    }

    #[test]
    fn desktop_signature_uses_relative_path_and_8_digit_device() {
        let ms = 1_700_000_000_000_i64;
        let path = "/matrix/api/v1/commerce/get_membership_info";
        let (url, yy) = desktop_url_and_yy(path, "{}", ms, None, "580154009449562112", "seed").unwrap();
        let path_query = url.strip_prefix(DESKTOP_BASE).unwrap();
        assert!(path_query.starts_with(path));
        let device = path_query.split('&')
            .find_map(|kv| kv.strip_prefix("device_id="))
            .expect("device_id");
        assert_eq!(device.len(), 8, "官方 tab_device_id 是 8 位数字: {device}");
        assert!(device.chars().all(|c| c.is_ascii_digit()));
        let inner = format!("{}_{}{}ooui", crate::adapters::trae::urlencoding_lite(path_query), "{}", hex(&md5::compute(ms.to_string()).0));
        assert_eq!(yy, hex(&md5::compute(inner).0));
        assert!(!path_query.contains("https://"));
    }

    #[test]
    fn token_response_rotates_refresh_token_and_expiry() {
        let before = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let mut c = cred();
        c.meta["localFingerprint"] = json!("fp-old");
        let out = apply_token_response(c, &json!({
            "access_token": "mmoat_new",
            "refresh_token": "mmort_new",
            "expires_in": 86400
        })).unwrap();
        let after = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let exp = crate::adapters::codearts::iso_to_epoch_ms(out.expires_at.as_deref().unwrap()).unwrap() / 1000;
        assert_eq!(out.token, "mmoat_new");
        assert_eq!(out.refresh_token.as_deref(), Some("mmort_new"));
        assert!(((before + 86399) as i64..=(after + 86400) as i64).contains(&exp));
        assert_eq!(out.meta["tokenTtlSecs"], 86400);
        assert!(out.meta["lastRefreshAtMs"].is_u64());
        assert_eq!(out.meta["supersededLocalFingerprint"], "fp-old");
    }

    #[test]
    fn token_response_keeps_refresh_token_when_server_omits_it() {
        let mut c = cred();
        c.meta = Value::Null;
        let out = apply_token_response(c, &json!({
            "access_token": "mmoat_new",
            "expires_in": 3600
        })).unwrap();
        assert_eq!(out.refresh_token.as_deref(), Some("mmort_old"));
        assert!(out.meta.is_object());
    }

    #[test]
    fn token_response_accepts_absolute_expiry_and_previous_ttl() {
        let absolute = apply_token_response(cred(), &json!({
            "access_token": "mmoat_new",
            "expiresAtMs": 1_900_000_000_000_u64
        })).unwrap();
        let exp = crate::adapters::codearts::iso_to_epoch_ms(absolute.expires_at.as_deref().unwrap()).unwrap();
        assert!((1_900_000_000_000..1_900_000_000_999).contains(&exp));

        let mut c = cred();
        c.meta["tokenTtlSecs"] = json!(7200);
        let fallback = apply_token_response(c, &json!({ "access_token": "mmoat_new" })).unwrap();
        assert!(fallback.expires_at.is_some());
    }

    #[test]
    fn token_response_maps_invalid_grant() {
        let err = apply_token_response(cred(), &json!({ "error": "invalid_grant" })).unwrap_err();
        assert!(matches!(err, PlatformError::Business { code, .. } if code.as_str() == Some("invalid_grant")));
    }
}
