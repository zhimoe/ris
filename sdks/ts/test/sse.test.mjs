import test from "node:test";
import assert from "node:assert/strict";
import { RisClient } from "../dist/index.js";

function makeStream(chunks, { keepOpen = false } = {}) {
  const encoder = new TextEncoder();
  let cancelled = false;
  let idx = 0;

  const stream = new ReadableStream({
    pull(controller) {
      if (idx < chunks.length) {
        const chunk = chunks[idx++];
        controller.enqueue(typeof chunk === "string" ? encoder.encode(chunk) : chunk);
      } else if (!keepOpen) {
        controller.close();
      }
    },
    cancel() {
      cancelled = true;
    },
  });

  return {
    stream,
    get cancelled() {
      return cancelled;
    },
  };
}

function makeClient(stream) {
  return new RisClient({
    baseUrl: "http://127.0.0.1:0",
    fetch: async () =>
      new Response(stream, {
        status: 200,
        headers: { "Content-Type": "text/event-stream" },
      }),
  });
}

test("SSE parses LF frames and releases lock on normal EOF", async () => {
  const ev1 = { seq: 1, session_id: "s1", timestamp: 1, type: "turn_started" };
  const ev2 = { seq: 2, session_id: "s1", timestamp: 2, type: "turn_completed" };
  const { stream, cancelled } = makeStream([
    `event: agent\ndata: ${JSON.stringify(ev1)}\n\n`,
    `: keep-alive\n\nevent: agent\ndata: ${JSON.stringify(ev2)}\n\n`,
  ]);
  const client = makeClient(stream);
  const got = [];
  for await (const ev of client.streamEvents("s1", 0)) {
    got.push(ev);
  }
  assert.deepEqual(got, [ev1, ev2]);
  assert.equal(cancelled, false);
  assert.equal(stream.locked, false);
});

test("SSE parses CRLF frames including resync events", async () => {
  const ev1 = { seq: 1, session_id: "s1", timestamp: 1, type: "turn_started" };
  const { stream } = makeStream([
    `event: agent\r\ndata: ${JSON.stringify(ev1)}\r\n\r\n`,
    `event: resync\r\ndata: {"oldest_seq":42}\r\n\r\n`,
  ]);
  const client = makeClient(stream);
  const got = [];
  for await (const ev of client.streamEvents("s1", 0)) {
    got.push(ev);
  }
  assert.equal(got.length, 2);
  assert.deepEqual(got[0], ev1);
  assert.equal(got[1].type, "resync_required");
  assert.equal(got[1].oldest_seq, 42);
  assert.equal(stream.locked, false);
});

test("SSE handles CRLF and UTF-8 split across chunk boundaries", async () => {
  const ev1 = { seq: 1, session_id: "s1", timestamp: 1, type: "notice", message: "你好🚀" };
  const ev2 = { seq: 2, session_id: "s1", timestamp: 2, type: "notice", message: "second" };
  const encoder = new TextEncoder();
  const full1 = encoder.encode(`event: agent\r\ndata: ${JSON.stringify(ev1)}\r\n\r\n`);
  // Split right inside multi-byte emoji AND right between \r and \n.
  const splitUtf8 = full1.length - 10;
  const splitCrlf = full1.length - 1; // ends with \r, next chunk starts with \n
  const { stream } = makeStream([
    full1.slice(0, splitUtf8),
    full1.slice(splitUtf8, splitCrlf),
    full1.slice(splitCrlf),
    `event: agent\r`,
    `\ndata: ${JSON.stringify(ev2)}\r`,
    `\n\r`,
    `\n`,
  ]);
  const client = makeClient(stream);
  const got = [];
  for await (const ev of client.streamEvents("s1", 0)) {
    got.push(ev);
  }
  assert.deepEqual(got, [ev1, ev2]);
  assert.equal(stream.locked, false);
});

test("SSE cancels reader and releases lock on early break", async () => {
  const ev1 = { seq: 1, session_id: "s1", timestamp: 1, type: "turn_started" };
  const holder = makeStream(
    [`event: agent\ndata: ${JSON.stringify(ev1)}\n\n`],
    { keepOpen: true }
  );
  const client = makeClient(holder.stream);
  const got = [];
  for await (const ev of client.streamEvents("s1", 0)) {
    got.push(ev);
    break;
  }
  assert.deepEqual(got, [ev1]);
  assert.equal(holder.cancelled, true);
  assert.equal(holder.stream.locked, false);
});

test("SSE cancels reader, releases lock, and preserves original error", async () => {
  const holder = makeStream(
    [`event: agent\ndata: {invalid-json\r\n\r\n`],
    { keepOpen: true }
  );
  const client = makeClient(holder.stream);
  await assert.rejects(async () => {
    for await (const _ev of client.streamEvents("s1", 0)) {
      // should throw SyntaxError from JSON.parse
    }
  }, SyntaxError);
  assert.equal(holder.cancelled, true);
  assert.equal(holder.stream.locked, false);
});
