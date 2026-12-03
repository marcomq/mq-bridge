// @vitest-environment jsdom

import { afterEach, describe, expect, test, vi } from "vitest";
import { apiFetch, isDesktopShell } from "../../ui/src/lib/api";

afterEach(() => {
  delete (globalThis as any).__TAURI__;
  vi.restoreAllMocks();
});

describe("apiFetch", () => {
  test("uses plain fetch outside the desktop app", async () => {
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(new Response("ok"));
    expect(isDesktopShell()).toBe(false);
    await apiFetch("/features");
    expect(fetchMock).toHaveBeenCalledWith("/features");
  });

  test("sends the request through execute_ui_request and logs it", async () => {
    const invoke = vi.fn().mockResolvedValue({ status: 201, content_type: "application/json", body_json: { ok: true } });
    (globalThis as any).__TAURI__ = { core: { invoke } };
    const debug = vi.spyOn(console, "debug").mockImplementation(() => {});

    const response = await apiFetch("/publish?id=a%20b", { method: "post", body: '{"x":1}' });

    expect(invoke).toHaveBeenCalledWith("execute_ui_request", {
      request: { method: "POST", path: "/publish", query: "id=a%20b", body_text: '{"x":1}' },
    });
    expect(response.status).toBe(201);
    expect(response.headers.get("Content-Type")).toBe("application/json");
    expect(await response.json()).toEqual({ ok: true });
    expect(debug.mock.calls[0][0]).toMatch(/^\[mqb ipc\] POST \/publish\?id=a%20b → 201 \(\d+ ms\)$/);
  });

  test("turns a Rust error string into an Error", async () => {
    (globalThis as any).__TAURI__ = { core: { invoke: vi.fn().mockRejectedValue("route missing") } };
    vi.spyOn(console, "error").mockImplementation(() => {});
    await expect(apiFetch("/config")).rejects.toThrow("route missing");
  });
});
