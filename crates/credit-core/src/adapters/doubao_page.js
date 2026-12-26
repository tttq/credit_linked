(() => {
const clean = x => String(x || "").replace(/\s+/g, " ").trim();
const host = location.hostname.toLowerCase();
const visible = e => e.getClientRects().length > 0 && getComputedStyle(e).visibility !== "hidden";
if (!new Set(["www.doubao.com", "doubao.com"]).has(host)) {
  return {state: /doubao\.com$/.test(host) ? "需要登录" : "加载中", message: "豆包官方页面尚未加载完成；未提交领取"};
}
const body = clean(document.body?.innerText);
const card = document.querySelector('[data-reward-code="daily_signin"]');
const loginPrompt = /扫码登录|请先登录|登录后参与|请登录.*豆包|请完成登录|请先完成登录/.test(body)
  || (host === "www.doubao.com" && !card && /登录\/注册|登录后/.test(body));
if (loginPrompt && !card) {
  return {state: "需要登录", loggedIn: false, message: "请在专用浏览器完成豆包登录；未提交领取"};
}
if (!card) {
  if (/仅支持在豆包电脑版|仅限电脑版|仅限.*客户端参与|请使用豆包电脑版/.test(body)) {
    return {state: "需要桌面端", loggedIn: true, message: "官方页面提示：该活动仅支持豆包电脑版；网页端只能登录和查询额度"};
  }
  return {state: /每日签到/.test(body) ? "加载中" : "未知", loggedIn: true, message: "未找到“每日签到”卡片；未提交领取"};
}
// 已领取时组件把奖励文案收进勾选块，[class*=reward] 子节点可能读不到；直接读整张卡。
const rewardText = clean(card.innerText);
const pm = rewardText.match(/(\d[\d,]*)\s*额度/);
const points = pm ? Number(pm[1].replace(/,/g, "")) : undefined;
const rewarded = !!card.querySelector('[class*="rewarded"]');
const buttons = [...card.querySelectorAll("button,[role=button]")].filter(visible)
  .map(e => clean(e.innerText) || clean(e.getAttribute("aria-label")))
  .filter(Boolean);
if (/请完成.*验证|安全验证|滑动验证/.test(card.innerText || "")) {
  return {state: "需要验证", loggedIn: true, points, message: "官方页面要求人工验证；未提交领取"};
}
if (rewarded || buttons.some(x => ["已签到", "已领取", "明日再来"].includes(x))) {
  return {state: "今日已领", checked: true, claimable: false, loggedIn: true, points, message: "官方每日签到卡片显示今日已领取"};
}
const cta = buttons.find(x => ["立即签到", "立即领取", "签到领额度", "今日签到", "签到"].includes(x));
if (cta) {
  return {state: "可签到", checked: false, claimable: true, ready: true, loggedIn: true, points, cta, ref: "button", message: "官方页面存在可见签到入口（尚未点击）"};
}
return {state: "可签到", checked: false, claimable: true, ready: true, loggedIn: true, points, cta: "每日签到", ref: "card", message: "官方页面存在可点击的每日签到卡片（尚未点击）"};
})()
