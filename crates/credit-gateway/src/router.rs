//! 账号路由：凭据解析 + 平台选择 + 故障自动换号。
//!
//! 路由语义：
//! - 请求 model = "平台/模型" → 显式平台
//! - 请求 model = 裸 id → 当前平台（settings 表 gw_platform 持久化）
//! - 平台内多账号：非 failed 账号优先；请求失败（AUTH/RATE）自动 failover 到下一个账号
//! - 路由规则（gw_rules）：按模型前缀把请求固定到指定平台/账号，UI 可管理

use std::sync::Arc;
use serde_json::Value;

use credit_core::adapters::Cred;
use credit_core::db::Store;

use crate::protocol::Platform;

/// 一条路由规则：把匹配的请求固定到指定账号
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RouteRule {
    pub id: String,
    /// 匹配模型前缀；"*" 匹配全部
    pub model_pattern: String,
    /// 目标平台（Platform::as_str）；空 = 不限
    pub platform: String,
    /// 目标账号 provider:uid；空 = 平台默认选号
    pub account: String,
    /// 权重（预留：同前缀多条规则时按权重选）
    pub weight: u32,
    pub enabled: bool,
    pub created_at: String,
}

/// 路由器：基于 Store 的平台选择 / 路由规则 / 平台内账号挑选
pub struct Router {
    pub store: Arc<Store>,
}

impl Router {
    /// 用共享 Store 构造路由器
    pub fn new(store: Arc<Store>) -> Self {
        Self { store }
    }

    // ---------- 当前平台 ----------

    /// 当前请求平台（settings 表 gw_platform；未设置回落 WorkBuddy）
    pub fn current_platform(&self) -> Platform {
        let v = self.store.get_setting("gw_platform", "workbuddy").unwrap_or_default();
        Platform::parse(&v).unwrap_or(Platform::WorkBuddy)
    }

    /// 当前平台的原始选择（保留 codearts-desktop / codearts 通道区分）
    pub fn current_platform_raw(&self) -> String {
        let v = self.store.get_setting("gw_platform", "workbuddy").unwrap_or_default();
        if Platform::parse(&v).is_some() { v } else { "workbuddy".into() }
    }

    /// 按原始字符串持久化（desktop/IDE 通道区分保留）
    pub fn set_current_platform_str(&self, s: &str) {
        if Platform::parse(s).is_some() {
            let _ = self.store.set_setting("gw_platform", s);
        }
    }

    /// 按枚举持久化当前平台
    pub fn set_current_platform(&self, p: Platform) {
        let _ = self.store.set_setting("gw_platform", p.as_str());
    }

    // ---------- 路由规则 ----------

    /// 全部路由规则（gw_rules 存 JSON 数组）
    pub fn list_rules(&self) -> Vec<RouteRule> {
        let raw = self.store.get_setting("gw_rules", "[]").unwrap_or_else(|_| "[]".into());
        serde_json::from_str(&raw).unwrap_or_default()
    }

    /// 规则写回 gw_rules（序列化失败静默忽略）
    fn save_rules(&self, rules: &[RouteRule]) {
        if let Ok(s) = serde_json::to_string(rules) {
            let _ = self.store.set_setting("gw_rules", &s);
        }
    }

    /// 新增规则（生成 id/created_at 后落库，返回保存后的规则）
    pub fn add_rule(&self, mut rule: RouteRule) -> RouteRule {
        rule.id = uuid::Uuid::new_v4().to_string();
        rule.created_at = credit_core::adapters::now_iso();
        let mut rules = self.list_rules();
        rules.push(rule.clone());
        self.save_rules(&rules);
        rule
    }

    /// 按 id 更新规则；不存在返回 false
    pub fn update_rule(&self, rule: RouteRule) -> bool {
        let mut rules = self.list_rules();
        if let Some(slot) = rules.iter_mut().find(|r| r.id == rule.id) {
            *slot = rule;
            self.save_rules(&rules);
            true
        } else {
            false
        }
    }

    /// 按 id 删除规则；返回是否确实删除
    pub fn delete_rule(&self, id: &str) -> bool {
        let mut rules = self.list_rules();
        let before = rules.len();
        rules.retain(|r| r.id != id);
        let changed = rules.len() != before;
        if changed {
            self.save_rules(&rules);
        }
        changed
    }

    /// 匹配第一条启用且模型前缀命中的规则
    pub fn match_rule(&self, model: &str) -> Option<RouteRule> {
        self.list_rules().into_iter().find(|r| {
            r.enabled && (r.model_pattern == "*" || model.starts_with(&r.model_pattern))
        })
    }

    // ---------- 账号解析 ----------

    /// 平台的全部可用账号凭据（status=failed 的沉底；企业路由只选租户账号）
    pub fn accounts_for(&self, platform: Platform) -> Vec<Cred> {
        let provider = platform.account_provider();
        let Ok(rows) = self.store.list_accounts() else { return Vec::new() };
        let full = self.store.list_accounts_full().unwrap_or_default();
        let mut creds: Vec<(Cred, bool)> = Vec::new();
        let accepted: Vec<&str> = if platform == Platform::CodeArts {
            vec!["codearts", "codearts-desktop"]
        } else {
            vec![provider]
        };
        for (p, _uid, _name, _secret, auth) in rows {
            if !accepted.contains(&p.as_str()) {
                continue;
            }
            let Ok(c) = serde_json::from_str::<Cred>(&auth) else { continue };
            // codearts 凭据在 meta（STS AK/SK），token 主字段为空是正常的
            let codearts_family = p.starts_with("codearts");
            // 豆包凭据走专用浏览器 Cookie，token 主字段为空是正常的；只要求 profileKey 存在。
            let doubao_cookie = p == "doubao"
                && c.meta.get("profileKey").and_then(Value::as_str).is_some_and(|k| !k.is_empty());
            if c.token.is_empty() && !codearts_family && !doubao_cookie {
                continue;
            }
            if platform == Platform::TraeEnterprise {
                let tenant = Self::is_enterprise_cred(&c);
                if !tenant {
                    continue;
                }
            }
            let failed = full.iter().find(|r| r.provider == p && r.uid == c.uid)
                .map(|r| r.status == "failed").unwrap_or(false);
            creds.push((c, failed));
        }
        // 用户手动「一键切换」选中的账号置顶（gw_account）；为空则纯自动排序
        let pref = self.store.get_setting("gw_account", "").unwrap_or_default();
        creds.sort_by_key(|(c, failed)| {
            let preferred = !pref.is_empty() && pref == format!("{}:{}", c.provider, c.uid);
            (!preferred, *failed)
        });
        creds.into_iter().map(|(c, _)| c).collect()
    }

    /// 显式选号（provider:uid）；必须先按目标平台确认它确实属于可路由的凭据。
    pub fn account_by_ref(&self, platform: Platform, r#ref: &str) -> Option<Cred> {
        let (p, u) = r#ref.split_once(':')?;
        let accepted: &[&str] = if platform == Platform::CodeArts {
            &["codearts", "codearts-desktop"]
        } else {
            &[platform.account_provider()]
        };
        if !accepted.contains(&p) { return None; }
        let full = self.store.list_accounts_full().ok()?;
        if full.iter().any(|a| a.provider == p && a.uid == u && a.status == "failed") {
            return None;
        }
        let rows = self.store.list_accounts().ok()?;
        let (_, _, _, _, auth) = rows.into_iter().find(|(ap, au, _, _, _)| ap == p && au == u)?;
        let cred = serde_json::from_str::<Cred>(&auth).ok()?;
        let doubao_cookie = p == "doubao"
            && cred.meta.get("profileKey").and_then(Value::as_str).is_some_and(|k| !k.is_empty());
        if (cred.token.is_empty() && !p.starts_with("codearts") && !doubao_cookie)
            || (platform == Platform::TraeEnterprise && !Self::is_enterprise_cred(&cred)) {
            return None;
        }
        Some(cred)
    }

    /// 凭据是否企业租户账号（决定 Trae 是否走企业网关）
    pub fn is_enterprise_cred(cred: &Cred) -> bool {
        cred.meta.get("enterpriseId").and_then(|e| e.as_str()).map(|s| !s.is_empty()).unwrap_or(false)
            || cred.meta.get("tobOnline").and_then(|e| e.as_bool()).unwrap_or(false)
    }
}
