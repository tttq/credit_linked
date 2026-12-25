(async () => {
  try {
    // Same read-only endpoint the Doubao web client uses for its own credit panel.
    // No reward/claim API is called here.
    const dev = localStorage.getItem("samantha_aha_web_device_id") || "";
    let webid = "";
    try { webid = JSON.parse(localStorage.getItem("samantha_web_web_id") || "{}").web_id || ""; } catch (_) {}
    const q = new URLSearchParams({
      aid: "582478", channel: "win", client_platform: "pc_client", device_platform: "web",
      doubao_device_platform: "web", pc_version: "2.35.12", runtime: "web", runtime_version: "3.41.0",
      web_platform: "web", language: "zh", pkg_type: "release_version", real_aid: "582478",
      region: "CN", sys_region: "CN", samantha_web: "1", "use-olympus-account": "1", version_code: "20800",
      device_id: dev, fp: dev, web_id: webid || dev, web_tab_id: crypto.randomUUID(),
      tz_name: Intl.DateTimeFormat().resolvedOptions().timeZone || "Asia/Shanghai",
      chromium_version: "147.0.7727.149", tea_uuid: dev
    });
    const r = await fetch("/alice/commerce/sale/subscription/quota/summary/?" + q.toString(), {
      method: "POST",
      headers: { "Content-Type": "application/json", "Agw-Js-Conv": "str", "Accept": "application/json, text/plain, */*" },
      body: "{}",
      credentials: "include"
    });
    const text = await r.text();
    if (!r.ok) return { ok: false, status: r.status, error: text.slice(0, 300) };
    let payload;
    try { payload = JSON.parse(text); } catch (_) { return { ok: false, status: r.status, error: "invalid json" }; }
    const code = payload && payload.code;
    if (code !== undefined && code !== 0) {
      return { ok: false, status: r.status, code: String(code), error: String(payload.message || payload.msg || "business error") };
    }
    return { ok: true, status: r.status, payload };
  } catch (e) {
    return { ok: false, error: String((e && e.message) || e) };
  }
})()