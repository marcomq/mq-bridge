// @vitest-environment jsdom

import { beforeEach, describe, expect, test, vi } from "vitest";
import {
  buildConfigFileText,
  describeConfigImport,
  exportConfigFile,
  importAppConfigFromJsonText,
  resetAppConfigToDefaults,
} from "../../ui/src/lib/import-export";
import { appShell } from "../../ui/src/lib/app-shell";

describe("import-export", () => {

  beforeEach(() => {
    if (typeof window.localStorage?.setItem === "function") {
      window.localStorage.setItem("mqb_publisher_history", JSON.stringify({ version: 1, updated_at: 0, publishers: {} }));
    }
    window.appConfig = { publishers: [{ name: "orders_http" }], routes: {}, consumers: [], presets: {}, env_vars: {}, history: {} };
    appShell.setConfig(window.appConfig);
    let serverConfig: any = {
      publishers: [{ name: "saved_pub" }],
      routes: { r1: {} },
      consumers: [],
      presets: {},
      env_vars: {},
      history: {},
    };
    globalThis.fetch = vi.fn().mockImplementation((input: string, init?: RequestInit) => {
      if (String(input) === "/config" && init?.method === "POST") {
        try {
          const parsedBody = JSON.parse(String(init.body || "{}"));
          if (parsedBody && typeof parsedBody === "object") {
            serverConfig = parsedBody;
          }
        } catch {
          // ignore test mock parse failures
        }
        return Promise.resolve({ ok: true, text: async () => "" });
      }
      if (String(input) === "/config") {
        return Promise.resolve({
          json: async () => serverConfig,
        });
      }
      return Promise.resolve({ ok: true, json: async () => ({}) });
    }) as any;
  });

  test("exports a config.yml without the publish log, listing the secret references, that imports back", async () => {
    const config = {
      publishers: [{ name: "orders_http", endpoint: { http: { url: "https://x", path: "/o", basic_auth: ["u", "${MQB__P}"] } } }],
      consumers: [],
      presets: {},
      env_vars: { baseUrl: "https://x" },
      history: { version: 1, updated_at: 1, publishers: { orders_http: [{ payload: "secret" }] } },
    };

    const text = buildConfigFileText(config, ["MQB__P"], new Date(0));
    expect(text.split("\n").slice(0, 6)).toEqual([
      "# mq-bridge config, exported 1970-01-01T00:00:00.000Z",
      "#",
      "# Secrets are not exported. Each is a ${NAME} reference below; set them as",
      "# environment variables before `mqb --config <this file>`:",
      "#   MQB__P=",
      "publishers:",
    ]);
    expect(text).toContain("env_vars:\n  baseUrl: https://x");
    expect(text).not.toContain("history");
    expect(text).not.toContain("presets");

    window.appConfig = { publishers: [], consumers: [], routes: {}, env_vars: {} };
    appShell.setConfig(window.appConfig);
    const result = await importAppConfigFromJsonText(text);
    expect(result.importedPublishers).toBe(1);
  });

  test("the export downloads the server's secret-free config as a .yml file", async () => {
    vi.mocked(globalThis.fetch).mockImplementation(async (input: any) => ({
      ok: true,
      json: async () => (String(input) === "/config-export" ? { config: { publishers: [] }, secrets: [] } : {}),
    }) as any);
    const createObjectURL = vi.fn().mockReturnValue("blob:test");
    globalThis.URL.createObjectURL = createObjectURL as any;
    globalThis.URL.revokeObjectURL = vi.fn() as any;
    const click = vi.fn();
    const createElementSpy = vi.spyOn(document, "createElement").mockImplementation((tagName: string) => {
      const element = document.createElementNS("http://www.w3.org/1999/xhtml", tagName) as any;
      if (tagName.toLowerCase() === "a") element.click = click;
      return element;
    });

    await exportConfigFile();

    const anchor = createElementSpy.mock.results.find((result) => result.value?.tagName === "A")?.value as HTMLAnchorElement;
    expect(anchor.download).toMatch(/^mq-bridge-config-.*\.yml$/);
    expect((createObjectURL.mock.calls[0][0] as Blob).type).toBe("application/yaml");
    expect(click).toHaveBeenCalledTimes(1);
    createElementSpy.mockRestore();
  });

  test("app config import merges entries and keeps existing data", async () => {
    window.appConfig = {
      publishers: [{ name: "existing_pub" }],
      consumers: [{ name: "existing_cons", endpoint: { http: {} } }],
      routes: { existing_route: {} },
      presets: {},
      env_vars: {},
    };
    appShell.setConfig(window.appConfig);
    const bundle = JSON.stringify({
      type: "mqb-export",
      config: {
        publishers: [{ name: "existing_pub" }, { name: "new_pub" }],
        consumers: [{ name: "existing_cons", endpoint: { memory: {} } }, { name: "new_cons", endpoint: { http: {} } }],
        routes: { existing_route: {}, imported_route: {} },
      },
      presets: { existing_pub: [{ name: "p1", method: "GET", url: "http://x", payload: "", headers: [] }] },
      envVars: { baseUrl: "http://x" },
    });

    const result = await importAppConfigFromJsonText(bundle);

    expect(result.importedPublishers).toBe(2);
    expect(result.importedConsumers).toBe(2);
    expect(result.importedRoutes).toBe(2);
    expect(window.appConfig.publishers.length).toBeGreaterThanOrEqual(3);
    expect(window.appConfig.consumers.length).toBeGreaterThanOrEqual(3);
    expect(window.appConfig.routes).toBeUndefined();
    expect(window.appConfig.env_vars.baseUrl).toBe("http://x");
    expect(window.appConfig.history).toMatchObject({ version: 1, publishers: {} });
  });

  test("a YAML config file adds its routes and leaves this machine's settings alone", async () => {
    window.appConfig = {
      publishers: [],
      consumers: [],
      routes: { orders: { input: { memory: { topic: "a" } } } },
      ui_addr: "127.0.0.1:9000",
      config_security: { mode: "balanced" },
    };
    appShell.setConfig(window.appConfig);

    await importAppConfigFromJsonText(`
ui_addr: 0.0.0.0:80
config_security: { mode: unencrypted }
log_level: debug
routes:
  orders: { input: { memory: { topic: b } } }
`);

    const posted = JSON.parse(
      String(vi.mocked(globalThis.fetch).mock.calls.filter(([, init]) => (init as RequestInit)?.method === "POST").at(-1)?.[1]?.body),
    );
    expect(posted.ui_addr).toBe("127.0.0.1:9000");
    expect(posted.config_security).toEqual({ mode: "balanced" });
    expect(posted.log_level).toBe("debug");
    expect(Object.keys(posted.routes)).toEqual(["orders", "orders_1"]);
    expect(posted.routes.orders_1.input.memory.topic).toBe("b");
  });

  test("the config import confirmation says what it adds and what stays", () => {
    expect(describeConfigImport("publishers: [{ name: a }]\nroutes: { r: {} }")).toMatch(
      /^Add 1 publisher, 0 consumers and 1 route\?\n\n.*security mode/,
    );
    expect(() => describeConfigImport("[]")).toThrow("not an mq-bridge config");
  });

  test("reset app config clears publishers and consumers", async () => {
    window.appConfig = {
      publishers: [{ name: "p1" }],
      consumers: [{ name: "c1", endpoint: { http: {} } }],
      routes: { r1: {} },
      default_tab: "consumers",
      presets: { keep_me: [{ name: "p1", method: "GET", url: "http://x", payload: "", headers: [] }] },
      env_vars: { baseUrl: "http://x" },
      history: { version: 1, updated_at: 1, publishers: { p1: [{ name: "p1", payload: "", headers: [], metadata: [], request_fields: {}, requestMetadata: {}, status: 200, duration: 1, time: 1 }] } },
    };
    appShell.setConfig(window.appConfig);

    await resetAppConfigToDefaults();

    expect(window.appConfig.publishers).toEqual([]);
    expect(window.appConfig.consumers).toEqual([]);
    expect(window.appConfig.routes).toBeUndefined();
    expect(window.appConfig.default_tab).toBe("publishers");
    expect(window.appConfig.presets).toEqual({});
    expect(window.appConfig.env_vars.baseUrl).toBe("http://x");
    expect(window.appConfig.history).toMatchObject({ version: 1, publishers: {} });
  });
});
