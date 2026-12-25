//! 豆包网页：用私有浏览器中与当时 Doubao 账号匹配的会话确认登录、读取官方额度；
//! 每日签到活动官方已限制为“仅豆包电脑版”，网页端不再提供签到卡片，因此本适配器
//! 不会伪造领取，也不会直接调用奖励接口。Cookie 不导出到磁盘。

use crate::adapters::*;
use crate::error::PlatformError;
use serde_json::Value;

pub struct DoubaoAdapter;

#[async_trait::async_trait]
impl Adapter for DoubaoAdapter {
    fn provider(&self) -> &'static str { "doubao" }
    async fn verify(&self, c: &Cred) -> Result<Value, PlatformError> {
        let Some(key)=c.meta.get("profileKey").and_then(Value::as_str) else { return Err(PlatformError::Local("尚未完成官网登录绑定".into())); };
        let r = crate::adapters::doubao_ui::check_isolated_login(key).await?;
        match r.get("state").and_then(Value::as_str) {
            // 网页登录成功即可，不要求网页里存在“每日签到”（该活动现在只在电脑版开放）。
            Some("可签到" | "今日已领" | "已登录" | "需要桌面端") => Ok(r),
            Some("需要登录") => Err(PlatformError::Auth),
            _ => Err(PlatformError::Local(r.get("message").and_then(Value::as_str).unwrap_or("尚无法确认豆包官方登录态；未提交领取").to_string())),
        }
    }
    async fn state(&self, c: &Cred) -> Result<CheckinState, PlatformError> {
        let r = crate::adapters::doubao_ui::run(c, "state").await?;
        let state = r.get("state").and_then(Value::as_str);
        if state == Some("需要登录") { return Err(PlatformError::Auth); }
        let checked = state == Some("今日已领");
        let claimable = state == Some("可签到");
        Ok(CheckinState { checked, claimable, requires_manual: Some(!checked && !claimable),
            reward_amount: r.get("points").and_then(Value::as_f64), raw: r })
    }
    async fn claim(&self, c: &Cred, st: &CheckinState) -> Result<Receipt, PlatformError> {
        if st.checked { return Ok(Receipt { status: "already".into(), amount: None, message: None }); }
        if !st.claimable {
            let state = st.raw.get("state").and_then(Value::as_str).unwrap_or("");
            let message = st.raw.get("message").and_then(Value::as_str).map(str::to_owned);
            // 网页已登录但网页端没有签到活动：这是“无活动”，不是“未登录/领取失败”。
            if matches!(state, "已登录" | "需要桌面端") {
                return Ok(Receipt { status: "no-activity".into(), amount: None,
                    message: message.or_else(|| Some("豆包网页已登录；每日签到仅在豆包电脑版开放（客户端左下角头像 →“免费用豆包工作”）".into())) });
            }
            return Ok(Receipt { status: "needs-action".into(), amount: None,
                message: message.or_else(|| Some("未找到官方每日签到入口，未提交领取；请核实当前账号的签到资格与页面提示".into())) });
        }
        let r = crate::adapters::doubao_ui::run(c, "claim").await?;
        match r.get("state").and_then(Value::as_str) {
            Some("签到成功" | "领取成功") => Ok(Receipt { status: "success".into(), amount: None, message: Some("官方页面提示领取成功；奖励以客户端为准".into()) }),
            Some("今日已领") => Ok(Receipt { status: "already".into(), amount: None, message: None }),
            _ => Ok(Receipt { status: "needs-action".into(), amount: None, message: r.get("message").and_then(Value::as_str).map(str::to_owned).or_else(|| Some("已尝试点击，但未确认领取结果。请查看官方客户端，不要重复点击".into())) }),
        }
    }
    async fn quota(&self, c: &Cred) -> Result<Quota, PlatformError> {
        let Some(key)=c.meta.get("profileKey").and_then(Value::as_str) else { return Err(PlatformError::Local("尚未完成官网登录绑定".into())); };
        let r = crate::adapters::doubao_ui::quota(key).await?;
        if r.get("ok").and_then(Value::as_bool) != Some(true) {
            let status = r.get("status").and_then(Value::as_u64).unwrap_or(0);
            let code = r.get("code").and_then(Value::as_str).unwrap_or("");
            if matches!(status, 401 | 403) || matches!(code, "1001" | "710012001") { return Err(PlatformError::Auth); }
            let err = r.get("error").and_then(Value::as_str).unwrap_or("官方额度接口未返回数据");
            return Err(PlatformError::Local(format!("读取豆包额度失败：{err}")));
        }
        let payload = r.get("payload").cloned().unwrap_or(Value::Null);
        let data = payload.get("data").cloned().unwrap_or(Value::Null);
        let remaining = amount(data.get("quota_remaining_amount")).or_else(|| remaining_from_usage(&data));
        Ok(Quota { remaining, parts: data, sampled_at: now_iso() })
    }
    async fn refresh(&self, c: &Cred) -> Result<Cred, PlatformError> { Ok(c.clone()) }
}

fn amount(v: Option<&Value>) -> Option<f64> {
    match v? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => {
            let digits: String = s.chars().filter(|c| !matches!(c, ',' | ' ' | '_')).collect();
            digits.parse().ok()
        }
        _ => None,
    }
}

/// 优先用官方汇总的剩余额度；旧响应没有该字段时按各额度窗口的 total-used 求和。
fn remaining_from_usage(data: &Value) -> Option<f64> {
    if let Some(rows) = data.get("quota_blance_usage").and_then(Value::as_array) {
        let vals: Vec<f64> = rows.iter().filter_map(|row| {
            let total = amount(row.get("total_amount"))?;
            let used = amount(row.get("used_amount")).unwrap_or(0.0);
            Some((total - used).max(0.0))
        }).collect();
        if !vals.is_empty() { return Some(vals.iter().sum()); }
    }
    let mut sum = 0.0;
    let mut found = false;
    for section in ["incentive_quota_section", "window_limit_section"] {
        if let Some(groups) = data.get(section).and_then(|s| s.get("window_limit_groups")).and_then(Value::as_array) {
            for group in groups {
                if let Some(limits) = group.get("window_limits").and_then(Value::as_array) {
                    for limit in limits {
                        if let Some(total) = amount(limit.get("total_amount")) {
                            let used = amount(limit.get("used_amount")).unwrap_or(0.0);
                            sum += (total - used).max(0.0);
                            found = true;
                        }
                    }
                }
            }
        }
    }
    found.then_some(sum)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reads_official_remaining_and_falls_back_to_usage() {
        let data = serde_json::json!({"quota_remaining_amount":"4,680","quota_blance_usage":[{"total_amount":"5,200","used_amount":"520"}]});
        assert_eq!(amount(data.get("quota_remaining_amount")), Some(4680.0));
        assert_eq!(remaining_from_usage(&data), Some(4680.0));
        let old = serde_json::json!({"incentive_quota_section":{"window_limit_groups":[{"window_limits":[{"total_amount":"1,200","used_amount":"200"}]}]}});
        assert_eq!(remaining_from_usage(&old), Some(1000.0));
    }
}
