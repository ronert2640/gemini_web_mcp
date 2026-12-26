(async () => {
  const status = document.getElementById("status")
  const retry = document.getElementById("retry")
  const theme = await Promise.resolve(window.magpie?.ready).catch(() => null)
  const zh = (theme?.lang || navigator.language).startsWith("zh")
  const service = window.magpie?.service
  if (!service || !URL.canParse(service, location.href) || new URL(service, location.href).origin !== location.origin) {
    status.textContent = zh ? "请在 Magpie 网页版打开。" : "Open this page in Magpie Web."
    return
  }

  const target = new URL(service, location.href)
  let attempt = 0
  let connected = false
  window.openGwmLogin = token => {
    if (connected || !/^[0-9a-f]{48}$/.test(token)) return
    connected = true
    location.replace(new URL("login/" + token, target))
  }
  retry.textContent = zh ? "重新检查" : "Check again"
  function connect() {
    if (connected) return
    const current = ++attempt
    retry.hidden = true
    status.textContent = zh ? "正在连接登录窗口…" : "Connecting to the sign-in window…"
    const script = document.createElement("script")
    script.src = "session.js?t=" + Date.now()
    script.onload = script.onerror = () => {
      script.remove?.()
      if (connected || current !== attempt) return
      retry.hidden = false
      status.textContent = zh
        ? "当前没有进行中的登录。若已登录，请关闭此页。若刚开始登录，请保留授权页并点「重新检查」。若授权已结束，请在「供应商」→ gemini-web-mcp 中重新发起登录。"
        : "No active sign-in. Close this page if you already signed in. Otherwise keep the authorization tab open and check again, or restart sign-in under Providers → gemini-web-mcp."
      if (current <= 2) setTimeout(() => { if (current === attempt) connect() }, current * 1000)
    }
    document.head.append(script)
  }
  retry.onclick = connect
  connect()
})()
