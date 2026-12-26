import test from "node:test"
import assert from "node:assert/strict"
import { readFileSync } from "node:fs"
import { runInNewContext } from "node:vm"

const id = "gemini-web-mcp"
const testIds = ["gemini-4-carbon", "gemini-4-neon", "gemini-auto"]

// Test the exact script delivered by the optional, version-pinned nginx include.
function attach(provTest, progress = []) {
  const config = readFileSync(new URL("../docs/model-tests.nginx", import.meta.url), "utf8")
  const script = config.match(/<script>([\s\S]+?)<\/script>/)?.[1]
  assert.ok(script)
  const window = { provTest }
  const document = { querySelectorAll: () => [{ append: msg => progress.push(msg.trim()) }] }
  runInNewContext(script, { window, document })
  return window.provTest
}

test("native Magpie button serializes only GWM batches, retaining real failures, ordering and account identity", async () => {
  for (const every of [false, true]) {
    const calls = [], progress = []
    let active = 0
    const probe = attach(async (provider, body) => {
      assert.equal(provider, id)
      assert.equal(body.test.length, 1)
      assert.equal(body.every, every)
      assert.equal(body.typed, true)
      const [model] = body.test
      calls.push(model)
      assert.equal(++active, 1)
      await new Promise(resolve => setImmediate(resolve))
      active--
      const row = key => ({ id: key, results: [{ model, ok: model !== testIds[0], key }] })
      return every ? { keys: (calls.length % 2 ? ["a", "b"] : ["b", "a"]).map(row) } : { results: row("a").results }
    }, progress)
    const result = await probe(id, { typed: true, every, test: testIds })
    assert.deepEqual(calls, testIds)
    assert.deepEqual(progress, ["1/3", "2/3", "3/3"])
    for (const row of result.keys ?? [result]) {
      assert.deepEqual(row.results.map(r => r.model), testIds)
      assert.deepEqual(row.results.map(r => r.ok), [false, true, true])
      assert.ok(row.results.every(x => x.key === (row.id ?? "a")))
    }
  }
})

test("native Magpie stop and malformed responses never start a later request", async () => {
  for (const failure of ["stop", "missing", "mismatch", "changed account"]) {
    let n = 0
    const probe = attach(async (_, { test: [model] }) => {
      if (++n === 2) {
        if (failure === "stop") throw Object.assign(new Error("cancelled"), { stopped: true })
        if (failure === "missing") return { results: [] }
        if (failure === "mismatch") return { results: [{ model: "other" }] }
      }
      const results = [{ model, ok: true }]
      return failure === "changed account" ? { keys: [{ id: String(n), results }] } : { results }
    })
    await assert.rejects(probe(id, { test: testIds }), err => failure !== "stop" || err.stopped === true)
    assert.equal(n, 2)
  }
  for (const [name, body] of [["other", { test: testIds }], [id, {}], [id, { test: [] }], [id, { test: ["one"], account: "a" }]]) {
    const pass = attach(async (provider, given) => { assert.equal(provider, name); return given })
    assert.equal(await pass(name, body), body)
  }
})
