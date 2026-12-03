/**
 * Requests to the app's own API (`/config`, `/publish`, …). In the browser they are HTTP; in the
 * desktop app they go through the `execute_ui_request` Tauri command, logged to the console as
 * `[mqb ipc] METHOD /path → status (ms)` so the traffic stays visible in the devtools.
 */
type BridgeResponse = {
  status: number;
  headers?: Record<string, string>;
  content_type?: string | null;
  body_json?: unknown;
  body_text?: string | null;
};
type Invoke = (command: string, args: Record<string, unknown>) => Promise<BridgeResponse>;

function tauriInvoke(): Invoke | undefined {
  const invoke = (globalThis as { __TAURI__?: { core?: { invoke?: unknown } } }).__TAURI__?.core?.invoke;
  return typeof invoke === "function" ? (invoke as Invoke) : undefined;
}

export function isDesktopShell(): boolean {
  return tauriInvoke() !== undefined;
}

async function bodyText(raw: BodyInit | null | undefined): Promise<string> {
  if (raw == null) return "";
  if (typeof raw === "string") return raw;
  if (raw instanceof Blob) return raw.text();
  return String(raw);
}

function toResponse(bridge: BridgeResponse): Response {
  const headers = new Headers(bridge.headers ?? {});
  if (bridge.content_type) headers.set("Content-Type", bridge.content_type);
  const body = bridge.body_json != null ? JSON.stringify(bridge.body_json) : (bridge.body_text ?? "");
  return new Response(body, { status: bridge.status || 200, headers });
}

export function apiFetch(input: RequestInfo | URL, init?: RequestInit): Promise<Response> {
  const invoke = tauriInvoke();
  if (!invoke) return init === undefined ? fetch(input) : fetch(input, init);
  return invokeUiRequest(invoke, input, init ?? {});
}

async function invokeUiRequest(invoke: Invoke, input: RequestInfo | URL, init: RequestInit): Promise<Response> {
  const request = input instanceof Request ? input : null;
  const url = new URL(request ? request.url : String(input), window.location.origin);
  const method = (init.method ?? request?.method ?? "GET").toUpperCase();
  const body = init.body ?? (request ? await request.clone().text() : null);
  const label = `${method} ${url.pathname}${url.search}`;
  const started = performance.now();
  try {
    const response = await invoke("execute_ui_request", {
      request: { method, path: url.pathname, query: url.search.slice(1), body_text: await bodyText(body) },
    });
    console.debug(`[mqb ipc] ${label} → ${response.status} (${Math.round(performance.now() - started)} ms)`);
    return toResponse(response);
  } catch (error) {
    // Rust returns errors as plain strings; wrap them so callers get a message.
    const message = typeof error === "string" ? error : (error as Error)?.message || "Tauri bridge invocation failed";
    console.error(`[mqb ipc] ${label} failed: ${message}`);
    throw new Error(message);
  }
}
