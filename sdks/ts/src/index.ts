/**
 * Zero-dependency TypeScript HTTP/SSE client for the RIS Agent Runtime (`/v1/*`).
 */

export type PermissionMode = "plan" | "default" | "accept_edits" | "yolo";
export type SubmitMode = "start_or_steer" | "start_or_queue" | "enqueue" | "start_or_reject";
export type ApprovalChoice = "allow_once" | "allow_session" | "deny";
export type RunStatus =
  | "queued"
  | "running"
  | "waiting"
  | "completed"
  | "failed"
  | "cancelled"
  | "interrupted";

export interface CreateSessionRequest {
  title?: string;
  cwd?: string;
  provider?: string;
  model?: string;
  mode?: PermissionMode;
}

export interface SubmitRequest {
  text: string;
  mode?: SubmitMode;
  client_id?: string;
  idempotency_key?: string;
  output_schema?: Record<string, unknown>;
}

export type SubmitOutcome =
  | { result: "started"; turn_id: string }
  | { result: "steered"; queue_id: string }
  | { result: "queued"; queue_id: string }
  | { result: "rejected"; reason: string };

export interface QueuedInput {
  id: string;
  text: string;
  created_at: number;
  durable?: boolean;
  idempotency_key?: string;
  output_schema?: Record<string, unknown>;
}

export interface QueueState {
  steering: QueuedInput[];
  followups: QueuedInput[];
  revision: number;
}

export interface RunRecord {
  turn_id: string;
  session_id: string;
  status: RunStatus;
  trigger: string;
  text: string;
  idempotency_key?: string;
  output_schema?: Record<string, unknown>;
  parent_turn_id?: string;
  error?: string;
  side_effect_uncertain?: boolean;
  created_at: number;
  updated_at: number;
  completed_at?: number;
}

export interface ArtifactRecord {
  id: string;
  session_id: string;
  kind: "input" | "output";
  name: string;
  content_type: string;
  size_bytes: number;
  sha256: string;
  etag: string;
  source_turn_id?: string;
  created_at: number;
  expires_at?: number;
}

export interface SessionSnapshot {
  meta: {
    id: string;
    title: string;
    cwd: string;
    provider: string;
    model: string;
    mode: PermissionMode;
    created_at: number;
    updated_at: number;
  };
  items: unknown[];
  queue: QueueState;
  running: boolean;
  last_seq: number;
  pending: {
    approvals: Array<{
      request_id: string;
      call_id: string;
      tool: string;
      arguments: unknown;
      summary: string;
    }>;
    questions: Array<{
      request_id: string;
      question: string;
      options: string[];
      allow_free_text: boolean;
    }>;
  };
}

export interface AgentEvent {
  seq: number;
  session_id: string;
  turn_id?: string;
  timestamp: number;
  type: string;
  [key: string]: unknown;
}

export interface RuntimeDiagnostics {
  resident_actors: number;
  max_resident_actors: number;
  running_turns: number;
  max_concurrent_runs: number;
  total_persisted_sessions: number;
  total_evictions: number;
}

export class RisApiError extends Error {
  constructor(
    public readonly status: number,
    public readonly code: string | undefined,
    message: string
  ) {
    super(message);
    this.name = "RisApiError";
  }
}

export interface RisClientOptions {
  baseUrl: string;
  token?: string;
  fetch?: typeof globalThis.fetch;
}

export class RisClient {
  private readonly baseUrl: string;
  private readonly token?: string;
  private readonly fetchImpl: typeof globalThis.fetch;

  constructor(options: RisClientOptions) {
    this.baseUrl = options.baseUrl.replace(/\/+$/, "");
    this.token = options.token;
    this.fetchImpl = options.fetch ?? globalThis.fetch;
  }

  private headers(extra?: Record<string, string>): Record<string, string> {
    const h: Record<string, string> = { ...extra };
    if (this.token) {
      h["Authorization"] = `Bearer ${this.token}`;
    }
    return h;
  }

  private async requestJson<T>(
    method: string,
    path: string,
    body?: unknown,
    extraHeaders?: Record<string, string>
  ): Promise<T> {
    const headers = this.headers(
      body !== undefined ? { "Content-Type": "application/json", ...extraHeaders } : extraHeaders
    );
    const resp = await this.fetchImpl(`${this.baseUrl}${path}`, {
      method,
      headers,
      body: body !== undefined ? JSON.stringify(body) : undefined,
    });
    const text = await resp.text();
    if (!resp.ok) {
      let msg = text || resp.statusText;
      let code: string | undefined;
      try {
        const parsed = JSON.parse(text) as { error?: string; code?: string };
        if (parsed.error) msg = parsed.error;
        code = parsed.code;
      } catch {
        // non-JSON error body
      }
      throw new RisApiError(resp.status, code, msg);
    }
    return JSON.parse(text) as T;
  }

  async health(): Promise<{ status: string; name: string; version: string }> {
    return this.requestJson("GET", "/healthz");
  }

  async ready(): Promise<{ ready: boolean }> {
    return this.requestJson("GET", "/readyz");
  }

  async diagnostics(): Promise<RuntimeDiagnostics> {
    return this.requestJson("GET", "/v1/diagnostics");
  }

  async listSessions(): Promise<{ sessions: SessionSnapshot["meta"][] }> {
    return this.requestJson("GET", "/v1/sessions");
  }

  async createSession(req: CreateSessionRequest = {}): Promise<SessionSnapshot> {
    return this.requestJson("POST", "/v1/sessions", req);
  }

  async getSession(sessionId: string): Promise<SessionSnapshot> {
    return this.requestJson("GET", `/v1/sessions/${encodeURIComponent(sessionId)}`);
  }

  async deleteSession(sessionId: string): Promise<void> {
    await this.requestJson("DELETE", `/v1/sessions/${encodeURIComponent(sessionId)}`);
  }

  async submitMessage(
    sessionId: string,
    req: SubmitRequest,
    idempotencyKey?: string
  ): Promise<SubmitOutcome> {
    const extra: Record<string, string> = {};
    const key = idempotencyKey ?? req.idempotency_key;
    if (key) {
      extra["Idempotency-Key"] = key;
    }
    return this.requestJson(
      "POST",
      `/v1/sessions/${encodeURIComponent(sessionId)}/messages`,
      req,
      extra
    );
  }

  async cancel(sessionId: string): Promise<void> {
    await this.requestJson("POST", `/v1/sessions/${encodeURIComponent(sessionId)}/cancel`);
  }

  async approve(sessionId: string, requestId: string, choice: ApprovalChoice): Promise<void> {
    await this.requestJson(
      "POST",
      `/v1/sessions/${encodeURIComponent(sessionId)}/approvals/${encodeURIComponent(requestId)}`,
      { choice }
    );
  }

  async answerQuestion(sessionId: string, requestId: string, answer: string): Promise<void> {
    await this.requestJson(
      "POST",
      `/v1/sessions/${encodeURIComponent(sessionId)}/questions/${encodeURIComponent(requestId)}`,
      { answer }
    );
  }

  async listRuns(sessionId: string): Promise<RunRecord[]> {
    const resp = await this.requestJson<{ runs: RunRecord[] }>(
      "GET",
      `/v1/sessions/${encodeURIComponent(sessionId)}/runs`
    );
    return resp.runs;
  }

  async retryRun(
    sessionId: string,
    turnId: string,
    confirmSideEffects = false
  ): Promise<SubmitOutcome> {
    return this.requestJson(
      "POST",
      `/v1/sessions/${encodeURIComponent(sessionId)}/runs/${encodeURIComponent(turnId)}/retry`,
      { confirm_side_effects: confirmSideEffects }
    );
  }

  async editQueued(
    sessionId: string,
    queueId: string,
    text: string,
    expectedRevision?: number
  ): Promise<QueueState> {
    return this.requestJson(
      "PATCH",
      `/v1/sessions/${encodeURIComponent(sessionId)}/queue/${encodeURIComponent(queueId)}`,
      { text, expected_revision: expectedRevision }
    );
  }

  async removeQueued(
    sessionId: string,
    queueId: string,
    expectedRevision?: number
  ): Promise<void> {
    const qs =
      expectedRevision !== undefined ? `?expected_revision=${expectedRevision}` : "";
    await this.requestJson(
      "DELETE",
      `/v1/sessions/${encodeURIComponent(sessionId)}/queue/${encodeURIComponent(queueId)}${qs}`
    );
  }

  async clearQueue(sessionId: string, expectedRevision?: number): Promise<QueueState> {
    const qs =
      expectedRevision !== undefined ? `?expected_revision=${expectedRevision}` : "";
    return this.requestJson(
      "DELETE",
      `/v1/sessions/${encodeURIComponent(sessionId)}/queue${qs}`
    );
  }

  async listArtifacts(sessionId: string): Promise<ArtifactRecord[]> {
    const resp = await this.requestJson<{ artifacts: ArtifactRecord[] }>(
      "GET",
      `/v1/sessions/${encodeURIComponent(sessionId)}/artifacts`
    );
    return resp.artifacts;
  }

  async uploadArtifact(
    sessionId: string,
    name: string,
    data: Uint8Array | ArrayBuffer,
    options?: { kind?: "input" | "output"; contentType?: string; sourceTurnId?: string }
  ): Promise<ArtifactRecord> {
    const params = new URLSearchParams({ name });
    if (options?.kind) params.set("kind", options.kind);
    if (options?.sourceTurnId) params.set("source_turn_id", options.sourceTurnId);
    const resp = await this.fetchImpl(
      `${this.baseUrl}/v1/sessions/${encodeURIComponent(sessionId)}/artifacts?${params.toString()}`,
      {
        method: "POST",
        headers: this.headers({
          "Content-Type": options?.contentType ?? "application/octet-stream",
        }),
        body: data as BodyInit,
      }
    );
    const text = await resp.text();
    if (!resp.ok) {
      throw new RisApiError(resp.status, undefined, text || resp.statusText);
    }
    return JSON.parse(text) as ArtifactRecord;
  }

  async downloadArtifact(sessionId: string, artifactId: string): Promise<ArrayBuffer> {
    const resp = await this.fetchImpl(
      `${this.baseUrl}/v1/sessions/${encodeURIComponent(sessionId)}/artifacts/${encodeURIComponent(artifactId)}/content`,
      { headers: this.headers() }
    );
    if (!resp.ok) {
      throw new RisApiError(resp.status, undefined, await resp.text());
    }
    return resp.arrayBuffer();
  }

  /**
   * Stream session SSE events starting after `afterSeq`. Yields a synthetic
   * `{ seq: 0, type: "resync_required", oldest_seq }` event when the server
   * signals that the client must refetch a snapshot.
   */
  async *streamEvents(
    sessionId: string,
    afterSeq = 0,
    signal?: AbortSignal
  ): AsyncGenerator<AgentEvent, void, unknown> {
    const resp = await this.fetchImpl(
      `${this.baseUrl}/v1/sessions/${encodeURIComponent(sessionId)}/events?after_seq=${afterSeq}`,
      {
        headers: this.headers({
          Accept: "text/event-stream",
          "Last-Event-ID": String(afterSeq),
        }),
        signal,
      }
    );
    if (!resp.ok || !resp.body) {
      throw new RisApiError(resp.status, undefined, await resp.text());
    }
    const reader = resp.body.getReader();
    const decoder = new TextDecoder();
    let buffer = "";
    let pendingCr = false;
    let eventName = "agent";
    let dataLines: string[] = [];
    let completed = false;

    const processLine = (line: string): AgentEvent | null => {
      if (line === "") {
        const ev = dispatchSseEvent(eventName, dataLines, sessionId);
        eventName = "agent";
        dataLines = [];
        return ev;
      }
      if (line.startsWith(":")) {
        return null;
      }
      const colon = line.indexOf(":");
      const field = colon === -1 ? line : line.slice(0, colon);
      const val = colon === -1 ? "" : line.slice(colon + 1).replace(/^ /, "");
      if (field === "event") {
        eventName = val;
      } else if (field === "data") {
        dataLines.push(val);
      }
      return null;
    };

    const consumeText = (chunk: string): AgentEvent[] => {
      const out: AgentEvent[] = [];
      let i = 0;
      if (pendingCr) {
        pendingCr = false;
        if (chunk.startsWith("\n")) {
          i = 1;
        }
      }
      while (i < chunk.length) {
        const ch = chunk[i];
        if (ch === "\r") {
          const ev = processLine(buffer);
          buffer = "";
          if (ev) out.push(ev);
          if (i + 1 < chunk.length) {
            if (chunk[i + 1] === "\n") {
              i += 2;
            } else {
              i += 1;
            }
          } else {
            pendingCr = true;
            i += 1;
          }
        } else if (ch === "\n") {
          const ev = processLine(buffer);
          buffer = "";
          if (ev) out.push(ev);
          i += 1;
        } else {
          buffer += ch;
          i += 1;
        }
      }
      return out;
    };

    try {
      while (true) {
        const { value, done } = await reader.read();
        if (done) {
          completed = true;
          const tail = decoder.decode();
          if (tail) {
            for (const ev of consumeText(tail)) {
              yield ev;
            }
          }
          break;
        }
        const text = decoder.decode(value, { stream: true });
        for (const ev of consumeText(text)) {
          yield ev;
        }
      }
    } finally {
      if (!completed) {
        try {
          await reader.cancel();
        } catch {
          // Preserve original error when cancelling an aborted/errored stream.
        }
      }
      try {
        reader.releaseLock();
      } catch {
        // Ignore if already released.
      }
    }
  }
}

function dispatchSseEvent(
  eventName: string,
  dataLines: string[],
  sessionId: string
): AgentEvent | null {
  const data = dataLines.join("\n").trim();
  if (!data) return null;
  if (eventName === "resync") {
    const parsed = JSON.parse(data) as { oldest_seq?: number };
    return {
      seq: 0,
      session_id: sessionId,
      timestamp: Date.now(),
      type: "resync_required",
      oldest_seq: parsed.oldest_seq ?? 0,
    };
  }
  return JSON.parse(data) as AgentEvent;
}
