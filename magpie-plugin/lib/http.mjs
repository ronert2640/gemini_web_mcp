import http from "node:http"
import https from "node:https"
import { Readable } from "node:stream"

/** Fetch via node:http(s) with timeout: 0 so Node 22 Undici's 300s headersTimeout/bodyTimeout never aborts >5m requests. */
export function longTimeoutFetch(url, init = {}) {
  const target = url instanceof URL ? url : new URL(typeof url === "string" ? url : url?.url || String(url))
  if (target.protocol !== "http:" && target.protocol !== "https:") {
    return Promise.reject(new TypeError(`Unsupported protocol: ${target.protocol}`))
  }
  const method = String(init?.method || "GET").toUpperCase()
  const signal = init?.signal
  const abortReason = () => signal?.reason ?? new DOMException("Aborted", "AbortError")
  if (signal?.aborted) return Promise.reject(abortReason())

  const reqHeaders = {}
  const srcHeaders = init?.headers
  if (srcHeaders) {
    if (srcHeaders instanceof Headers || typeof srcHeaders.forEach === "function") {
      srcHeaders.forEach((value, key) => { reqHeaders[key.toLowerCase()] = value })
    } else if (Array.isArray(srcHeaders)) {
      for (const [k, v] of srcHeaders) if (v !== undefined) reqHeaders[String(k).toLowerCase()] = v
    } else {
      for (const [k, v] of Object.entries(srcHeaders)) if (v !== undefined) reqHeaders[k.toLowerCase()] = v
    }
  }
  delete reqHeaders.host
  delete reqHeaders.connection
  delete reqHeaders["transfer-encoding"]

  let reqBody = null
  if (init?.body !== undefined && init?.body !== null && method !== "GET" && method !== "HEAD") {
    const b = init.body
    if (typeof b === "string") reqBody = Buffer.from(b, "utf8")
    else if (Buffer.isBuffer(b)) reqBody = b
    else if (b instanceof ArrayBuffer) reqBody = Buffer.from(b)
    else if (ArrayBuffer.isView(b)) reqBody = Buffer.from(b.buffer, b.byteOffset, b.byteLength)
    else return Promise.reject(new TypeError("Unsupported request body type"))
    reqHeaders["content-length"] = String(reqBody.byteLength)
  } else {
    delete reqHeaders["content-length"]
  }

  return new Promise((resolve, reject) => {
    let settled = false
    let resRef = null
    let req = null
    const cleanup = () => signal?.removeEventListener?.("abort", onAbort)
    const rejectOnce = (err) => {
      if (settled) return
      settled = true
      cleanup()
      reject(err)
    }
    const onAbort = () => {
      const err = abortReason()
      req?.destroy(err)
      resRef?.destroy(err)
      rejectOnce(err)
    }
    signal?.addEventListener?.("abort", onAbort, { once: true })

    const transport = target.protocol === "https:" ? https : http
    req = transport.request(target, { method, headers: reqHeaders, timeout: 0 }, (res) => {
      resRef = res
      const status = res.statusCode || 200
      const resHeaders = new Headers()
      for (const [k, v] of Object.entries(res.headers)) {
        if (Array.isArray(v)) for (const item of v) resHeaders.append(k, item)
        else if (v !== undefined) resHeaders.set(k, String(v))
      }
      const noBody = method === "HEAD" || status === 101 || status === 204 || status === 205 || status === 304
      res.once("end", cleanup)
      res.once("close", cleanup)
      let stream = null
      if (noBody) {
        res.resume()
      } else {
        res.once("error", cleanup)
        stream = Readable.toWeb(res)
      }
      if (settled) {
        res.destroy()
        return
      }
      settled = true
      resolve(new Response(stream, { status, statusText: res.statusMessage || "", headers: resHeaders }))
    })
    req.setTimeout(0)
    req.on("socket", (socket) => socket.setTimeout(0))
    req.on("error", (err) => {
      if (settled) {
        if (resRef && !resRef.destroyed) resRef.destroy(err)
      } else {
        rejectOnce(err)
      }
    })
    if (reqBody !== null) req.end(reqBody)
    else req.end()
  })
}
