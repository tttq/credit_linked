//! 豆包：用私有浏览器中与当时 Doubao 账号匹配的会话打开官方“免费用豆包工作”活动页。
//! 活动页靠 UA 判断是否在豆包电脑版内，适配器只覆盖访问活动页所需的桌面 UA，
//! 签到仍由官方页面上的“立即签到”按钮触发；不伪造领取，也不直接调用奖励接口。
//! Cookie 不导出到磁盘。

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
            // 已登录后能读到官方“每日签到”卡片才算可用；活动页只认豆包电脑版 UA。
            Some("可签到" | "今日已领" | "已登录" | "需要桌面端" | "需要验证") => Ok(r),
            Some("需要登录") => Err(PlatformError::Auth),
            _ => Err(PlatformError::Local(r.get("message").and_then(Value::as_str).unwrap_or("尚无法确认豆包官方登录态；未提交领取").to_string())),
        }
    }
    async fn state(&self, c: &Cred) -> Result<CheckinState, PlatformError> {
        let r = crate::adapters::doubao_ui::run(c, "state").await?;
        let state = r.get("state").and_then(Value::as_str);
        if state == Some("需要登录") { return Err(PlatformError::Auth); }
        let checked = state == Some("今日已领") || r.get("checked").and_then(Value::as_bool) == Some(true);
        let claimable = state == Some("可签到") || r.get("claimable").and_then(Value::as_bool) == Some(true);
        Ok(CheckinState { checked, claimable, requires_manual: Some(!checked && !claimable),
            reward_amount: r.get("points").and_then(Value::as_f64), raw: r })
    }
    async fn claim(&self, c: &Cred, st: &CheckinState) -> Result<Receipt, PlatformError> {
        // 已领取也要带上今日奖励额，供本地签到账本累计；否则 already 记录金额为空，
        // 账号路由只能显示 0，用户会误以为没有签到额度。
        if st.checked { return Ok(Receipt { status: "already".into(), amount: st.reward_amount, message: None }); }
        if !st.claimable {
            let state = st.raw.get("state").and_then(Value::as_str).unwrap_or("");
            let message = st.raw.get("message").and_then(Value::as_str).map(str::to_owned);
            // 登录有效但活动页没有读到卡片：不冒充领取成功，交给用户确认活动页。
            if matches!(state, "已登录" | "需要桌面端") {
                return Ok(Receipt { status: "no-activity".into(), amount: None,
                    message: message.or_else(|| Some("豆包活动页未读到“每日签到”卡片；请刷新或确认活动页可访问".into())) });
            }
            return Ok(Receipt { status: "needs-action".into(), amount: None,
                message: message.or_else(|| Some("未找到官方每日签到入口，未提交领取；请核实当前账号的签到资格与页面提示".into())) });
        }
        let r = crate::adapters::doubao_ui::run(c, "claim").await?;
        match r.get("state").and_then(Value::as_str) {
            Some("签到成功" | "领取成功") => Ok(Receipt { status: "success".into(),
                amount: r.get("points").and_then(Value::as_f64),
                message: Some(r.get("message").and_then(Value::as_str).unwrap_or("官方每日签到已成功").to_string()) }),
            Some("今日已领") => Ok(Receipt { status: "already".into(),
                amount: r.get("points").and_then(Value::as_f64), message: None }),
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
