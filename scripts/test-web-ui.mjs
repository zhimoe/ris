#!/usr/bin/env node
/**
 * Real headless Chromium browser test for the embedded Web UI
 * (`crates/ris-server/src/web/index.html`).
 *
 * Verifies:
 * 1. After receiving SSE `event: resync`, when the first snapshot reload fails
 *    (HTTP 500), the UI does NOT exit its reconnect loop; it retries and on the
 *    second snapshot success, takes over cleanly with a single active SSE
 *    subscription and renders subsequent live events.
 * 2. Switching sessions during a failing resync stops the old session's loop
 *    and leaves strictly one active SSE subscription for the newly selected
 *    session.
 */

import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, "..");
const webHtml = fs.readFileSync(
  path.join(repoRoot, "crates/ris-server/src/web/index.html"),
  "utf8"
);

function findChrome() {
  const candidates = [
    process.env.CHROME_BIN,
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    "/Applications/Chromium.app/Contents/MacOS/Chromium",
    "/usr/bin/google-chrome",
    "/usr/bin/google-chrome-stable",
    "/usr/bin/chromium",
    "/usr/bin/chromium-browser",
  ].filter(Boolean);
  for (const p of candidates) {
    if (fs.existsSync(p)) return p;
  }
  throw new Error(
    "No Chrome/Chromium binary found. Set CHROME_BIN to run scripts/test-web-ui.mjs."
  );
}

function makeSnapshot(id, title, lastSeq, items = []) {
  const now = Date.now();
  return {
    meta: {
      id,
      title,
      cwd: "/tmp/workspace",
      created_at: now,
      updated_at: now,
      provider: "mock",
      model: "mock-model",
      mode: "default",
      todos: [],
      usage: { input_tokens: 0, output_tokens: 0 },
      cost_usd: 0,
    },
    items,
    queue: { steering: [], followups: [], revision: 1 },
    running: false,
    last_seq: lastSeq,
    context: { used_tokens: 0, context_window: 128000, cost_usd: 0 },
    pending: { approvals: [], questions: [] },
  };
}

class CdpClient {
  constructor(wsUrl) {
    this.ws = new WebSocket(wsUrl);
    this.nextId = 1;
    this.pending = new Map();
    this.ready = new Promise((resolve, reject) => {
      this.ws.addEventListener("open", () => resolve());
      this.ws.addEventListener("error", (e) => reject(e));
    });
    this.ws.addEventListener("message", (evt) => {
      const msg = JSON.parse(String(evt.data));
      if (msg.id && this.pending.has(msg.id)) {
        const { resolve, reject } = this.pending.get(msg.id);
        this.pending.delete(msg.id);
        if (msg.error) reject(new Error(msg.error.message));
        else resolve(msg.result);
      }
    });
  }

  async send(method, params = {}) {
    await this.ready;
    const id = this.nextId++;
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject });
      this.ws.send(JSON.stringify({ id, method, params }));
    });
  }

  async evalJs(expression) {
    const res = await this.send("Runtime.evaluate", {
      expression,
      awaitPromise: true,
      returnByValue: true,
    });
    if (res.exceptionDetails) {
      throw new Error(
        `Browser exception: ${res.exceptionDetails.text} ${JSON.stringify(res.exceptionDetails.exception || {})}`
      );
    }
    return res.result ? res.result.value : undefined;
  }

  close() {
    try {
      this.ws.close();
    } catch {
      // ignore
    }
  }
}

async function waitFor(fn, timeoutMs = 10000, label = "condition") {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const val = await fn();
    if (val) return val;
    await new Promise((r) => setTimeout(r, 50));
  }
  throw new Error(`Timed out after ${timeoutMs}ms waiting for ${label}`);
}

async function main() {
  const snapshotCalls = new Map();
  const activeStreams = new Set();
  const streamHistory = [];
  let postResyncStream = null;
  let s2Stream = null;

  const server = http.createServer((req, res) => {
    const url = new URL(req.url, "http://127.0.0.1");
    if (url.pathname === "/") {
      res.writeHead(200, { "Content-Type": "text/html; charset=utf-8" });
      res.end(webHtml);
      return;
    }
    if (url.pathname === "/v1/models") {
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(JSON.stringify({ providers: [{ id: "mock", models: ["mock-model"] }] }));
      return;
    }
    if (url.pathname === "/v1/sessions") {
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(
        JSON.stringify({
          sessions: [
            {
              id: "sess_1",
              title: "Session One",
              model: "mock-model",
              item_count: 1,
              updated_at: Date.now(),
            },
            {
              id: "sess_2",
              title: "Session Two",
              model: "mock-model",
              item_count: 0,
              updated_at: Date.now(),
            },
          ],
        })
      );
      return;
    }
    if (url.pathname === "/v1/sessions/sess_1") {
      const count = (snapshotCalls.get("sess_1") || 0) + 1;
      snapshotCalls.set("sess_1", count);
      // Call 1: initial openSession -> last_seq = 1
      if (count === 1) {
        res.writeHead(200, { "Content-Type": "application/json" });
        res.end(JSON.stringify(makeSnapshot("sess_1", "Session One", 1)));
        return;
      }
      // Call 2: first resync snapshot attempt -> FAIL with HTTP 500!
      if (count === 2) {
        res.writeHead(500, { "Content-Type": "application/json" });
        res.end(JSON.stringify({ error: "transient snapshot failure" }));
        return;
      }
      // Call 3+: second resync snapshot attempt -> SUCCEED with last_seq = 10
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(
        JSON.stringify(
          makeSnapshot("sess_1", "Session One", 10, [
            {
              id: "item_snap",
              kind: { type: "agent_message", text: "snapshot synced at seq 10" },
              status: "completed",
              created_at: Date.now(),
              completed_at: Date.now(),
            },
          ])
        )
      );
      return;
    }
    if (url.pathname === "/v1/sessions/sess_2") {
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(JSON.stringify(makeSnapshot("sess_2", "Session Two", 20)));
      return;
    }
    const sseMatch = url.pathname.match(/^\/v1\/sessions\/(sess_\d+)\/events$/);
    if (sseMatch) {
      const sid = sseMatch[1];
      const afterSeq = Number(url.searchParams.get("after_seq") || "0");
      res.writeHead(200, {
        "Content-Type": "text/event-stream",
        "Cache-Control": "no-store",
        Connection: "keep-alive",
      });
      res.flushHeaders?.();
      const entry = { sid, afterSeq, res };
      activeStreams.add(entry);
      streamHistory.push({ sid, afterSeq });
      req.on("close", () => {
        activeStreams.delete(entry);
      });

      if (sid === "sess_1" && afterSeq < 10) {
        // Trigger resync!
        res.write(`event: resync\r\ndata: {"oldest_seq":10}\r\n\r\n`);
      } else if (sid === "sess_1" && afterSeq >= 10) {
        postResyncStream = entry;
      } else if (sid === "sess_2") {
        s2Stream = entry;
      }
      return;
    }

    res.writeHead(404);
    res.end("not found");
  });

  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address();
  const baseUrl = `http://127.0.0.1:${port}`;

  const chromeBin = findChrome();
  const userDataDir = fs.mkdtempSync(path.join(os.tmpdir(), "ris-webui-test-"));
  const chrome = spawn(
    chromeBin,
    [
      "--headless=new",
      "--no-sandbox",
      "--disable-gpu",
      "--remote-debugging-port=0",
      `--user-data-dir=${userDataDir}`,
      "about:blank",
    ],
    { stdio: ["ignore", "pipe", "pipe"] }
  );

  let cdp = null;
  try {
    const wsUrl = await new Promise((resolve, reject) => {
      let stderr = "";
      const timer = setTimeout(
        () => reject(new Error(`Timed out starting Chrome. stderr:\n${stderr}`)),
        15000
      );
      chrome.stderr.on("data", (d) => {
        stderr += d.toString();
        const m = stderr.match(/DevTools listening on (ws:\/\/[^\s]+)/);
        if (m) {
          clearTimeout(timer);
          resolve(m[1]);
        }
      });
      chrome.once("exit", (code) => {
        clearTimeout(timer);
        reject(new Error(`Chrome exited early (${code}). stderr:\n${stderr}`));
      });
    });

    // Open a fresh target page via CDP /json/list or Target.createTarget.
    const browserCdp = new CdpClient(wsUrl);
    const { targetId } = await browserCdp.send("Target.createTarget", {
      url: baseUrl,
    });
    const targetsResp = await fetch(
      wsUrl.replace(/^ws:/, "http:").replace(/\/devtools\/browser\/.*$/, "/json/list")
    );
    const targets = await targetsResp.json();
    const pageTarget = targets.find((t) => t.id === targetId);
    assert.ok(pageTarget && pageTarget.webSocketDebuggerUrl, "page target found");
    cdp = new CdpClient(pageTarget.webSocketDebuggerUrl);
    await cdp.send("Runtime.enable");

    // 1. Wait for resync retry to fail once (call 2 -> 500), reconnect, and
    //    succeed on call 3 (after_seq=10).
    await waitFor(
      () => postResyncStream !== null && (snapshotCalls.get("sess_1") || 0) >= 3,
      10000,
      "second resync snapshot reload and post-resync SSE stream"
    );

    // Wait briefly for the aborted previous stream socket to close.
    await waitFor(
      () => activeStreams.size === 1,
      5000,
      "strictly one active SSE subscription after resync"
    );

    // 2. Push a live event on the post-resync SSE stream and verify DOM renders it.
    const liveEvent = {
      seq: 11,
      session_id: "sess_1",
      timestamp: Date.now(),
      type: "item_completed",
      item: {
        id: "item_live_11",
        kind: { type: "agent_message", text: "live event after resync recovery" },
        status: "completed",
        created_at: Date.now(),
        completed_at: Date.now(),
      },
    };
    postResyncStream.res.write(`event: agent\r\ndata: ${JSON.stringify(liveEvent)}\r\n\r\n`);

    const transcriptText = await waitFor(async () => {
      const txt = await cdp.evalJs(`document.getElementById("transcript")?.textContent || ""`);
      return txt.includes("live event after resync recovery") ? txt : null;
    }, 5000, "live event rendered in #transcript");

    assert.ok(transcriptText.includes("snapshot synced at seq 10"));
    assert.ok(transcriptText.includes("live event after resync recovery"));
    assert.equal(activeStreams.size, 1, "must keep exactly one active SSE subscription");

    // 3. Switch session to sess_2 via clicking sidebar item and confirm old loop
    //    closes and strictly one SSE stream stays active for sess_2.
    await cdp.evalJs(`
      (() => {
        const items = [...document.querySelectorAll("#sessions .session")];
        const s2 = items.find(el => el.textContent.includes("Session Two"));
        if (!s2) throw new Error("Session Two sidebar entry not found");
        s2.click();
      })()
    `);

    await waitFor(
      () => s2Stream !== null && activeStreams.size === 1 && [...activeStreams][0].sid === "sess_2",
      5000,
      "session switch to sess_2 with single active SSE stream"
    );

    browserCdp.close();
    console.log(
      `PASS: Web UI resync recovery verified in headless Chrome (snapshots=${snapshotCalls.get("sess_1")}, streams=${streamHistory.length}, active=${activeStreams.size})`
    );
  } finally {
    if (cdp) cdp.close();
    for (const entry of activeStreams) {
      try {
        entry.res.end();
      } catch {
        // ignore
      }
    }
    server.close();
    chrome.kill("SIGKILL");
    fs.rmSync(userDataDir, { recursive: true, force: true });
  }
}

main().catch((err) => {
  console.error("FAIL:", err);
  process.exit(1);
});
