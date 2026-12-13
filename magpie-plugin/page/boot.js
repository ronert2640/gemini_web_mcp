(async () => {
  const DEFAULT_PORT = 14330
  const EXPECTED_SERVICE = "gwm-magpie-plugin"
  const bar = document.getElementById("bar")
  const msg = document.getElementById("msg")
  const hint = document.getElementById("hint")
  const actions = document.getElementById("actions")
  const retryBtn = document.getElementById("retryBtn")
  const directBtn = document.getElementById("directBtn")

  const setBar = (pct, bad) => {
    if (bar) bar.style.width = `${pct}%`
    if (bar?.parentElement) bar.parentElement.classList.toggle("bad", !!bad)
  }
  const say = (text, bad) => {
    if (!msg) return
    msg.textContent = text
    msg.classList.toggle("bad", !!bad)
  }
  const withTimeout = (promise, ms) =>
    Promise.race([promise, new Promise((resolve) => setTimeout(() => resolve(undefined), ms))])

  let lang = String(navigator.language || "zh").toLowerCase().startsWith("zh") ? "zh" : "en"
  let theme = ""
  let port = DEFAULT_PORT
  let service = ""
  let pageVisible = true

  setBar(20)
  try {
    const info = await withTimeout(window.magpie?.ready, 1500)
    if (info) {
      if (typeof info.lang === "string" && info.lang) {
        lang = info.lang.toLowerCase().startsWith("zh") ? "zh" : "en"
      }
      if (typeof info.dark === "boolean") {
        theme = info.dark ? "dark" : "light"
        document.documentElement.setAttribute("data-theme", theme)
      }
    }
  } catch {}

  try {
    if (typeof window.magpie?.visible === "boolean") pageVisible = window.magpie.visible
    window.magpie?.onVisibility?.((v) => {
      pageVisible = Boolean(v)
    })
  } catch {}

  try {
    const opts = await withTimeout(window.magpie?.options?.get?.(), 1000)
    const n = Number(opts?.port)
    if (Number.isInteger(n) && n > 0 && n < 65536) port = n
  } catch {}

  try {
    const s = window.magpie?.service
    if (typeof s === "string" && /^(https?:\/\/|\/)/.test(s)) {
      service = new URL(s, location.href).href
    }
  } catch {}

  const serviceBase = service ? (service.endsWith("/") ? service : `${service}/`) : ""

  let target = service || `http://127.0.0.1:${port}/`
  try {
    const u = new URL(target, location.href)
    u.searchParams.set("lang", lang)
    if (theme) u.searchParams.set("theme", theme)
    target = u.href
  } catch {}

  if (directBtn) {
    directBtn.href = target
    directBtn.textContent = lang === "zh" ? "直接打开" : "Open Directly"
  }
  if (retryBtn) {
    retryBtn.textContent = lang === "zh" ? "重试连接" : "Retry"
  }

  function resolveProbeUrls(file) {
    const urls = []
    const push = (u) => {
      if (u && !urls.includes(u)) urls.push(u)
    }
    try {
      const m = String(location.pathname || "").match(/^(\/_magpie\/plugin\/[^/]+\/)/)
      if (m) push(new URL(`${m[1]}_magpie/service/${file}`, location.origin).href)
    } catch {}
    try {
      if (serviceBase) {
        const svcUrl = new URL(file, serviceBase)
        if (svcUrl.origin === location.origin) push(svcUrl.href)
      }
    } catch {}
    try {
      push(new URL(`_magpie/service/${file}`, location.href).href)
    } catch {}
    try {
      if (serviceBase) push(new URL(file, serviceBase).href)
    } catch {}
    try {
      push(`http://127.0.0.1:${port}/${file}`)
    } catch {}
    return urls
  }

  const svgProbeUrls = resolveProbeUrls("health.svg")
  const jsonProbeUrls = resolveProbeUrls("health")

  const probeImage = (base, timeoutMs) =>
    new Promise((resolve) => {
      const started = Date.now()
      const img = new Image()
      let settled = false
      const finish = (ok, kind) => {
        if (settled) return
        settled = true
        clearTimeout(timer)
        img.onload = null
        img.onerror = null
        resolve({ ok, kind, ms: Date.now() - started })
      }
      const timer = setTimeout(() => finish(false, "timeout"), timeoutMs)
      img.onload = () => finish(true, "ok")
      img.onerror = () => finish(false, "error")
      img.src = `${base}${base.includes("?") ? "&" : "?"}t=${Date.now()}_${Math.random().toString(36).slice(2, 7)}`
    })

  const probeFetch = async (base, timeoutMs) => {
    const started = Date.now()
    const ctl = typeof AbortController === "function" ? new AbortController() : null
    const timer = setTimeout(() => {
      try {
        ctl?.abort()
      } catch {}
    }, timeoutMs)
    try {
      const url = `${base}${base.includes("?") ? "&" : "?"}t=${Date.now()}_${Math.random().toString(36).slice(2, 7)}`
      const res = await fetch(url, {
        cache: "no-store",
        credentials: "same-origin",
        signal: ctl?.signal,
      })
      clearTimeout(timer)
      if (res.ok) {
        const data = await res.json().catch(() => null)
        if (data?.service === EXPECTED_SERVICE) {
          return { ok: true, kind: "ok", ms: Date.now() - started }
        }
        return { ok: false, kind: "wrong_service", ms: Date.now() - started }
      }
      return { ok: false, kind: `http_${res.status}`, ms: Date.now() - started }
    } catch {
      clearTimeout(timer)
      const ms = Date.now() - started
      const kind = ctl?.signal?.aborted ? "timeout" : "blocked"
      return { ok: false, kind, ms }
    }
  }

  const probeOnce = async (timeoutMs = 2500) => {
    const tasks = [
      ...jsonProbeUrls.map((u) => probeFetch(u, timeoutMs)),
      ...svgProbeUrls.map((u) => probeImage(u, timeoutMs)),
    ]
    if (!tasks.length) return { ok: false, allFastBlocked: true }

    return new Promise((resolve) => {
      let pending = tasks.length
      let done = false
      const results = []
      for (const p of tasks) {
        p.then((r) => {
          if (done) return
          if (r.ok) {
            done = true
            resolve({ ok: true, allFastBlocked: false })
            return
          }
          results.push(r)
          pending -= 1
          if (pending === 0) {
            done = true
            const sawServerNotReady = results.some(
              (x) => x.kind === "timeout" || x.kind === "wrong_service" || (x.kind && x.kind.startsWith("http_")),
            )
            const allFast = results.every((x) => x.ms < 200)
            resolve({ ok: false, allFastBlocked: !sawServerNotReady && allFast })
          }
        })
      }
    })
  }

  const enterConsole = () => {
    setBar(100, false)
    if (hint) hint.hidden = true
    if (actions) actions.hidden = true
    say(lang === "zh" ? "控制台已就绪，正在进入…" : "Console ready, opening…", false)
    setTimeout(() => {
      try {
        location.replace(target)
      } catch {}
    }, 60)
  }

  let running = false
  let bgTimer = null

  const stopBgWatch = () => {
    if (bgTimer) {
      clearInterval(bgTimer)
      bgTimer = null
    }
  }

  const startConnectLoop = async () => {
    if (running) return
    running = true
    stopBgWatch()
    if (hint) hint.hidden = true
    if (actions) actions.hidden = true

    const maxAttempts = 15
    let fastBlockedStreak = 0
    for (let i = 1; i <= maxAttempts; i++) {
      const pct = Math.min(86, 24 + i * 4)
      setBar(pct, false)
      say(
        i === 1
          ? lang === "zh"
            ? "正在连接本地控制台…"
            : "Connecting to local console…"
          : lang === "zh"
            ? `正在等待本地控制台启动 (${i}/${maxAttempts})…`
            : `Waiting for local console (${i}/${maxAttempts})…`,
        false,
      )
      const res = await probeOnce(i <= 3 ? 2000 : 3000)
      if (res.ok) {
        running = false
        enterConsole()
        return
      }
      if (res.allFastBlocked) {
        fastBlockedStreak += 1
        if (fastBlockedStreak >= 2 && target) {
          running = false
          enterConsole()
          return
        }
      } else {
        fastBlockedStreak = 0
      }
      await new Promise((r) => setTimeout(r, i <= 5 ? 450 : 900))
    }

    running = false
    setBar(100, true)
    say(
      lang === "zh"
        ? `本地控制台暂未响应 (127.0.0.1:${port})`
        : `Local console unavailable (127.0.0.1:${port})`,
      true,
    )
    if (hint) {
      hint.textContent =
        lang === "zh"
          ? `GWM 本地网关可能仍在启动，或端口 ${port} 被占用。点击「重试连接」或「直接打开」。`
          : `The GWM local gateway may still be starting or port ${port} is busy. Click Retry or Open Directly.`
      hint.hidden = false
    }
    if (actions) actions.hidden = false

    bgTimer = setInterval(async () => {
      if (!pageVisible || running) return
      const res = await probeOnce(2500)
      if (res.ok) {
        stopBgWatch()
        enterConsole()
      }
    }, 3000)
  }

  retryBtn?.addEventListener("click", () => {
    startConnectLoop()
  })

  await startConnectLoop()
})()
