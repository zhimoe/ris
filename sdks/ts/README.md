# `@ris/sdk` — TypeScript HTTP/SSE SDK for RIS

Zero-dependency TypeScript client targeting Node >= 18 and modern browsers for the RIS Agent Runtime `/v1/*` API.

## Usage

```ts
import { RisClient } from "@ris/sdk";

const client = new RisClient({
  baseUrl: "http://127.0.0.1:8787",
  token: process.env.RIS_SERVER_TOKEN,
});

const session = await client.createSession({ mode: "default" });
const outcome = await client.submitMessage(
  session.meta.id,
  { text: "Analyze sales.xlsx", mode: "enqueue" },
  "req-001"
);

for await (const ev of client.streamEvents(session.meta.id, session.last_seq)) {
  if (ev.type === "resync_required") {
    const fresh = await client.getSession(session.meta.id);
    console.log("Resynced at seq", fresh.last_seq);
    break;
  }
  console.log(ev.seq, ev.type);
}
```
