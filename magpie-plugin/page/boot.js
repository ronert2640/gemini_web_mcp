(async () => {
  const status = document.getElementById("status")
  const theme = await window.magpie.ready
  const zh = theme.lang?.startsWith("zh")
  const service = window.magpie.service
  if (!service) {
    status.textContent = zh ? "请在 Magpie 网页版打开。" : "Open this page in Magpie Web."
    return
  }
  const target = new URL(service, location.href)
  if (target.origin !== location.origin) return
  window.openGwmLogin = token => {
    location.replace(new URL("login/" + token, target))
  }
  const script = document.createElement("script")
  script.src = "session.js?t=" + Date.now()
  script.onerror = () => {
    status.textContent = zh
      ? "请在提供商中选择 gemini-web-mcp，点击「在 Magpie 网页内登录」。"
      : "In Providers, select gemini-web-mcp and choose “Sign in inside Magpie Web”."
  }
  document.head.append(script)
})()
