// @vitest-environment jsdom

import { afterEach, describe, expect, test, vi } from "vitest";
// @ts-expect-error Svelte's client test runtime is only available from the client entrypoint path here.
import { flushSync } from "../../node_modules/svelte/src/index-client.js";
import { mountSchemaForm, type FormOptions } from "../../ui/src/lib/forms/schema-form.svelte";
import { classify, shortDescription } from "../../ui/src/lib/forms/schema-model";

vi.mock("../../ui/src/lib/desktop-file-dialog", () => ({ pickFilePath: vi.fn().mockResolvedValue("/tmp/picked.jsonl") }));

const DEFS = {
  Endpoint: {
    type: "object",
    properties: { middlewares: { type: "array", items: { $ref: "#/$defs/Middleware" } } },
    oneOf: [
      { type: "object", properties: { memory: { $ref: "#/$defs/MemoryConfig" } }, required: ["memory"] },
      { type: "object", properties: { file: { $ref: "#/$defs/FileConfig" } }, required: ["file"] },
      { type: "object", properties: { http: { $ref: "#/$defs/HttpConfig" } }, required: ["http"] },
      { type: "object", properties: { http: { $ref: "#/$defs/HttpConfig" } }, required: ["http"] },
    ],
  },
  MemoryConfig: {
    type: "object",
    properties: { topic: { type: "string" }, url: { type: "string" }, capacity: { type: ["integer", "null"] } },
    anyOf: [{ required: ["topic"] }, { required: ["url"] }],
  },
  FileConfig: {
    type: "object",
    properties: { path: { type: "string" } },
    required: ["path"],
    anyOf: [
      {
        oneOf: [
          { type: "object", properties: { mode: { const: "consume" } }, required: ["mode"] },
          {
            type: "object",
            description: "Offsets per group.",
            properties: { mode: { const: "group_subscribe" }, group_id: { type: "string" } },
            required: ["mode", "group_id"],
          },
        ],
      },
      {},
    ],
  },
  HttpConfig: {
    type: "object",
    properties: {
      url: { type: "string" },
      password: { type: ["string", "null"], format: "password" },
      basic_auth: { type: ["array", "null"], items: { type: "string" } },
      tls: { $ref: "#/$defs/TlsConfig" },
    },
  },
  TlsConfig: {
    type: "object",
    properties: { required: { type: "boolean", description: "Use TLS." }, ca_file: { type: ["string", "null"] } },
  },
  Middleware: {
    oneOf: [
      { type: "object", properties: { metrics: { $ref: "#/$defs/Metrics" } }, required: ["metrics"] },
      { type: "object", properties: { filter: { $ref: "#/$defs/Filter" } }, required: ["filter"] },
      { type: "object", properties: { transform: { $ref: "#/$defs/Transform" } }, required: ["transform"] },
    ],
  },
  Metrics: { type: "object", additionalProperties: false },
  Filter: {
    oneOf: [
      { type: "string" },
      { type: "object", properties: { expression: { type: "string" }, on_error: { type: "string" } } },
    ],
  },
  Transform: {
    type: "object",
    properties: {
      schema: { description: "Inline JSON Schema." },
      mapping: { type: "object", additionalProperties: { anyOf: [{ type: "string" }, { $ref: "#/$defs/Rule" }] } },
    },
  },
  Rule: { type: "object", properties: { path: { type: "string" }, default: {} } },
};

const SCHEMA = {
  type: "object",
  properties: {
    name: { type: "string" },
    enabled: { type: "boolean" },
    endpoint: { $ref: "#/$defs/Endpoint" },
    batch_size: { type: "integer" },
    concurrency: { type: "integer" },
    env_vars: { type: "object", additionalProperties: { type: "string" } },
    ports: { type: "array", items: { type: "integer" } },
    mode: { oneOf: [{ const: "a", title: "Mode A", description: "First." }, { const: "b", description: "Second." }] },
  },
  required: ["endpoint"],
  $defs: DEFS,
};

function render(data: unknown, options: Partial<FormOptions> = {}) {
  const container = document.createElement("div");
  document.body.appendChild(container);
  const onChange = vi.fn();
  mountSchemaForm(container, SCHEMA, data, onChange, { mode: "publisher", ...options });
  const last = () => onChange.mock.calls.at(-1)?.[0];
  const byId = <T extends HTMLElement>(id: string) => container.querySelector<T>(`[id="${id}"]`);
  return { container, onChange, last, byId };
}

function type(input: HTMLInputElement | HTMLTextAreaElement, value: string, event = "input") {
  input.value = value;
  input.dispatchEvent(new Event(event, { bubbles: true }));
  flushSync();
}

function choose(select: HTMLSelectElement, value: string) {
  select.value = value;
  select.dispatchEvent(new Event("change", { bubbles: true }));
  flushSync();
}

function click(element: Element | null) {
  (element as HTMLElement).click();
  flushSync();
}

function openAdvanced(container: HTMLElement) {
  for (let pass = 0; pass < 3; pass += 1) {
    container.querySelectorAll<HTMLElement>('.mqb-form-toggle[aria-expanded="false"]').forEach((toggle) => click(toggle));
  }
}

afterEach(() => {
  document.body.innerHTML = "";
});

describe("schema model", () => {
  test("required-only anyOf keeps an object editable as fields", () => {
    expect(classify(SCHEMA, { $ref: "#/$defs/MemoryConfig" }).kind).toBe("object");
  });

  test("duplicate union branches collapse into one choice", () => {
    const kind = classify(SCHEMA, { $ref: "#/$defs/Endpoint" });
    expect(kind.kind === "tagged" && kind.variants.map((variant) => variant.name)).toEqual(["memory", "file", "http"]);
  });

  test("descriptions keep bullet lists and drop rustdoc sections", () => {
    expect(shortDescription("Can be:\n- one\n- two\nwrapped\n\n# Examples\n```x```")).toBe("Can be:\n- one\n- two wrapped");
  });
});

describe("schema form", () => {
  test("text, checkbox and number fields write back; cleared optional text is removed", () => {
    const { byId, last } = render({ name: "a", endpoint: { memory: { topic: "t" } } });
    type(byId<HTMLInputElement>("root.name")!, "renamed");
    expect(last().name).toBe("renamed");
    type(byId<HTMLInputElement>("root.name")!, "");
    expect("name" in last()).toBe(false);

    const enabled = byId<HTMLInputElement>("root.enabled")!;
    enabled.checked = true;
    enabled.dispatchEvent(new Event("change", { bubbles: true }));
    expect(last().enabled).toBe(true);

    type(byId<HTMLInputElement>("root.batch_size")!, "64");
    expect(last().batch_size).toBe(64);
  });

  test("advanced keys stay hidden until the toggle is opened", () => {
    const { container, byId } = render({ endpoint: { memory: { topic: "t" } } }, { advancedKeys: ["concurrency"] });
    expect(byId("root.batch_size")).not.toBeNull();
    expect(byId("root.concurrency")).toBeNull();
    openAdvanced(container);
    expect(byId("root.concurrency")).not.toBeNull();
  });

  test("the endpoint renders only the chosen type and switching resets its fields", () => {
    const { byId, last } = render({ endpoint: { memory: { topic: "t" }, middlewares: [] } });
    expect(byId<HTMLInputElement>("root.endpoint.memory.topic")?.value).toBe("t");
    expect(byId("root.endpoint.file.path")).toBeNull();
    choose(byId<HTMLSelectElement>("root.endpoint")!, "file");
    expect(last().endpoint).toEqual({ middlewares: [], file: { path: "" } });
    expect(byId("root.endpoint.file.path")).not.toBeNull();
  });

  test("selects show the chosen option's description", () => {
    const { container, byId } = render({ endpoint: { memory: {} }, mode: "b" });
    expect(byId<HTMLSelectElement>("root.mode")?.value).toBe("b");
    expect(container.textContent).toContain("Second.");
    expect(container.textContent).not.toContain("First.");
  });

  test("middlewares are added by type, have no YAML for unit structs, and can be removed", () => {
    const { container, last } = render({ endpoint: { memory: {}, middlewares: [] } });
    const picker = container.querySelector<HTMLSelectElement>("select.js-array-type-select")!;
    expect(picker.options[0].textContent).toBe("Add Middleware");
    choose(picker, "metrics");
    expect(last().endpoint.middlewares).toEqual([{ metrics: {} }]);
    const items = container.querySelector('[id="root.endpoint.middlewares-items"]')!;
    expect(items.children).toHaveLength(1);
    expect(items.querySelector("textarea")).toBeNull();
    click(items.querySelector(".mqb-array-item-delete"));
    expect(last().endpoint.middlewares).toEqual([]);
  });

  test("a filter stays a bare string unless on_error is set", () => {
    const { byId, last } = render({ endpoint: { memory: {}, middlewares: [{ filter: "x > 1" }] } });
    const expression = byId<HTMLInputElement>("root.endpoint.middlewares.0.filter.expression")!;
    expect(expression.value).toBe("x > 1");
    type(expression, "x > 2");
    expect(last().endpoint.middlewares[0].filter).toBe("x > 2");
    choose(byId<HTMLSelectElement>("root.endpoint.middlewares.0.filter.on_error")!, "drop");
    expect(last().endpoint.middlewares[0].filter).toEqual({ expression: "x > 2", on_error: "drop" });
  });

  test("a transform schema stores only parsed objects", () => {
    const { container, byId, last, onChange } = render({ endpoint: { memory: {}, middlewares: [{ transform: {} }] } });
    const editor = byId<HTMLTextAreaElement>("root.endpoint.middlewares.0.transform.schema")!;
    type(editor, "[1, 2]", "change");
    expect(onChange).not.toHaveBeenCalled();
    expect(container.querySelector(".mqb-json-error")?.textContent).toContain("mapping");
    type(editor, '{"type": "object"}', "change");
    expect(last().endpoint.middlewares[0].transform.schema).toEqual({ type: "object" });
  });

  test("editing a mapping path keeps the rule's other options", () => {
    const { container, last } = render({
      endpoint: { memory: {}, middlewares: [{ transform: { mapping: { out: { path: "a", default: 1 } } } }] },
    });
    const value = container.querySelector<HTMLInputElement>(".cons-response-header-value")!;
    expect(value.value).toBe("a");
    type(value, "b");
    expect(last().endpoint.middlewares[0].transform.mapping).toEqual({ out: { path: "b", default: 1 } });
  });

  test("tls toggles `required` and shows its options only when on", () => {
    const { container, byId, last } = render({ endpoint: { http: { url: "u" } } });
    openAdvanced(container);
    const toggle = byId<HTMLInputElement>("root.endpoint.http.tls.required")!;
    expect(byId("root.endpoint.http.tls.ca_file")).toBeNull();
    toggle.checked = true;
    toggle.dispatchEvent(new Event("change", { bubbles: true }));
    flushSync();
    expect(last().endpoint.http.tls).toEqual({ required: true });
    type(byId<HTMLInputElement>("root.endpoint.http.tls.ca_file")!, "/ca.pem");
    expect(last().endpoint.http.tls).toEqual({ required: true, ca_file: "/ca.pem" });
  });

  test("passwords are masked with a show toggle and basic auth writes a tuple", () => {
    const { container, byId, last } = render({ endpoint: { http: { password: "secret" } } });
    openAdvanced(container);
    const password = byId<HTMLInputElement>("root.endpoint.http.password")!;
    expect(password.type).toBe("password");
    click(container.querySelector(".mqb-password-field__toggle"));
    expect(byId<HTMLInputElement>("root.endpoint.http.password")!.type).toBe("text");

    const [user, pass] = Array.from(container.querySelectorAll<HTMLInputElement>(".ui_basic_auth input"));
    type(user, "alice");
    type(pass, "pw");
    expect(last().endpoint.http.basic_auth).toEqual(["alice", "pw"]);
  });

  test("env vars edit a string map", () => {
    const { container, last } = render({ endpoint: { memory: {} }, env_vars: { A: "1" } });
    expect(container.textContent).toContain("Environment Variables");
    type(container.querySelector<HTMLInputElement>(".cons-response-header-value")!, "2");
    expect(last().env_vars).toEqual({ A: "2" });
  });

  test("a flattened mode union is a select beside the object's fields", () => {
    const { container, byId, last } = render({ endpoint: { file: { path: "in.jsonl" } } }, { mode: "consumer" });
    expect(byId<HTMLInputElement>("root.endpoint.file.path")?.value).toBe("in.jsonl");
    choose(byId<HTMLSelectElement>("root.endpoint.file.mode")!, "group_subscribe");
    expect(last().endpoint.file).toEqual({ path: "in.jsonl", mode: "group_subscribe", group_id: "" });
    expect(container.textContent).toContain("Offsets per group.");
    type(byId<HTMLInputElement>("root.endpoint.file.group_id")!, "g1");
    choose(byId<HTMLSelectElement>("root.endpoint.file.mode")!, "consume");
    expect(last().endpoint.file).toEqual({ path: "in.jsonl", mode: "consume" });
  });

  test("a stored value the widget cannot show is edited as YAML", () => {
    const { byId, last, container } = render({ endpoint: { memory: { capacity: "${CAP}" } }, mode: "c" });
    openAdvanced(container);
    expect(byId<HTMLTextAreaElement>("root.endpoint.memory.capacity")?.tagName).toBe("TEXTAREA");
    expect(byId<HTMLTextAreaElement>("root.mode")?.value).toBe("c");
    type(byId<HTMLTextAreaElement>("root.endpoint.memory.capacity")!, "5", "change");
    expect(last().endpoint.memory.capacity).toBe(5);
  });

  test("a map editor keeps rows in place while a key is typed, and a cleared key keeps its value", () => {
    const { container, last } = render({ endpoint: { memory: {} }, env_vars: { B: "1", C: "2" } });
    click(Array.from(container.querySelectorAll("button")).find((button) => button.textContent === "Add Variable")!);
    const keys = () => Array.from(container.querySelectorAll<HTMLInputElement>(".cons-response-header-key"));
    type(keys()[2], "A");
    expect(keys().map((input) => input.value)).toEqual(["B", "C", "A"]);
    expect(last().env_vars).toEqual({ B: "1", C: "2", A: "" });

    type(keys()[0], "");
    expect(keys()).toHaveLength(3);
    expect(container.querySelector<HTMLInputElement>(".cons-response-header-value")!.value).toBe("1");
    expect(last().env_vars).toEqual({ C: "2", A: "" });
    type(keys()[0], "D");
    expect(last().env_vars).toEqual({ D: "1", C: "2", A: "" });
  });

  test("a number list never stores text", () => {
    const { byId, last, onChange } = render({ endpoint: { memory: {} }, ports: [1, 2] });
    type(byId<HTMLInputElement>("root.ports.1")!, "");
    expect(onChange).not.toHaveBeenCalled();
    type(byId<HTMLInputElement>("root.ports.1")!, "8");
    expect(last().ports).toEqual([1, 8]);
  });

  test("desktop file paths get a picker that opens for consumers and saves for publishers", async () => {
    const { pickFilePath } = await import("../../ui/src/lib/desktop-file-dialog");
    const consumer = render({ endpoint: { file: { path: "in.jsonl" } } }, { mode: "consumer", isDesktop: true });
    click(consumer.container.querySelector(".mqb-file-path-browse"));
    await Promise.resolve();
    expect(pickFilePath).toHaveBeenLastCalledWith("open", "in.jsonl");
    await Promise.resolve();
    expect(consumer.last().endpoint.file.path).toBe("/tmp/picked.jsonl");

    const browser = render({ endpoint: { file: { path: "x" } } }, { mode: "publisher", isDesktop: false });
    expect(browser.container.querySelector(".mqb-file-path-browse")).toBeNull();
  });
});
