(() => {
const clean = x => String(x || "").replace(/\s+/g, " ").trim();
const host = location.hostname.toLowerCase();
if (!new Set(["www.doubao.com", "doubao.com"]).has(host)) {
  return {state: host === "sso.doubao.com" ? "需要登录" : /doubao\.com$/.test(host) ? "未知" : "加载中", message: "豆包官方页面尚未加载完成；未提交领取"};
}
const visible = e => e.getClientRects().length > 0 && getComputedStyle(e).visibility !== "hidden";
const body = clean(document.body?.innerText);
const heading = [...document.querySelectorAll("h1,h2,h3,h4,[role=heading]")].find(e => visible(e) && clean(e.innerText) === "每日签到");
const card = heading && heading.parentElement?.parentElement?.parentElement;
const dialogs = [...document.querySelectorAll("[role=dialog]")].filter(visible);
const buttons = [...document.querySelectorAll("button,[role=button]")].filter(visible);
const loginPrompt = /请先登录|登录后参与|请登录.*豆包|请完成登录|请先完成登录/.test(body)
  || (host === "www.doubao.com" && !heading && /请登录|登录\/注册/.test(body) && buttons.some(e => /^(登录|立即登录)$/.test(clean(e.innerText))));
// 登录后的网页会在左下角显示“用户xxxx”，头像菜单里也有“退出登录”。这比“每日签到”卡片可靠：
// 签到活动只在豆包电脑版开放，网页端没有签到卡片时不能据此判定为未登录。
const userMarker = [...document.querySelectorAll("span,div")].some(e => e.children.length === 0 && visible(e) && /^用户[\w\u4e00-\u9fa5*]{2,}$/.test(clean(e.textContent)));
const loggedIn = !loginPrompt && (userMarker || /退出登录/.test(body));
let state = "需要人工", cta = null, ref = null, message = "未找到“每日签到”区域，未提交领取";
if (loginPrompt) {
  state = "需要登录"; message = "请在专用浏览器完成豆包登录；未提交领取";
} else if (/仅支持在豆包电脑版|仅限电脑版|仅限.*客户端参与|请使用豆包电脑版/.test(body) || dialogs.some(e => /仅支持在豆包电脑版|仅限电脑版|请使用豆包电脑版/.test(clean(e.innerText)))) {
  state = "需要桌面端"; message = "官方页面提示：该活动仅支持豆包电脑版；网页端只能登录和查询额度";
} else if (card) {
  const cardButtons = [...card.querySelectorAll("button,[role=button]")].filter(visible).map(e => ({el: e, label: clean(e.innerText) || clean(e.getAttribute("aria-label"))}));
  const candidate = cardButtons.find(x => ["立即签到", "立即领取", "签到领额度", "今日签到", "签到"].includes(x.label));
  if (/请完成.*验证|安全验证|滑动验证/.test(card.innerText || "")) {
    state = "需要验证"; message = "官方页面要求人工验证；未提交领取";
  } else if (candidate) {
    state = "可签到"; cta = candidate.label; ref = "ok"; message = "官方页面存在可见签到入口（尚未点击）";
  } else if (cardButtons.some(x => ["已签到", "已领取", "明日再来"].includes(x.label)) || [...card.querySelectorAll("[data-testid],[data-e2e],[aria-label]")].some(e => visible(e) && /^(已签到|今日已领取|今日已领|明日再领)$/.test(clean(e.getAttribute("aria-label") || e.getAttribute("data-testid") || e.getAttribute("data-e2e"))))) {
    state = "今日已领"; message = "官方每日签到区域显示已领取";
  }
} else if (loggedIn) {
  state = "已登录"; message = "豆包网页已登录；每日签到活动仅在豆包电脑版开放，网页端可查询额度";
}
return {state, cta, ref, message, loggedIn};
})()