// @vitest-environment jsdom
// Structural endpoints and endpoint-taking middlewares against the engine's real schema:
// every nested endpoint is one publisher field, and switching types stays fast.
import { afterEach, describe, expect, test, vi } from "vitest";
// @ts-expect-error Svelte's client test runtime is only available from the client entrypoint path here.
import { flushSync } from "../../node_modules/svelte/src/index-client.js";
import { mountSchemaForm, type FormOptions } from "../../ui/src/lib/forms/schema-form.svelte";
import { classify } from "../../ui/src/lib/forms/schema-model";
import { engineFormSchema } from "./engine-schema";

vi.mock("../../ui/src/lib/desktop-file-dialog", () => ({ pickFilePath: vi.fn() }));

const SCHEMA = engineFormSchema();
const PUBLISHERS = ["big", "orders", "users"];

function render(endpoint: unknown, mode: FormOptions["mode"] = "publisher") {
  const container = document.createElement("div");
  document.body.appendChild(container);
  const onChange = vi.fn();
  mountSchemaForm(container, SCHEMA, { endpoint }, onChange, { mode, publisherIds: () => PUBLISHERS });
  for (let pass = 0; pass < 5; pass += 1) {
    container.querySelectorAll<HTMLElement>('.mqb-form-toggle[aria-expanded="false"]').forEach((toggle) => toggle.click());
    flushSync();
  }
  const field = <T extends HTMLElement = HTMLInputElement>(id: string) => {
    const element = container.querySelector<T>(`[id="root.endpoint.${id}"]`);
    if (!element) throw new Error(`no field root.endpoint.${id}`);
    return element;
  };
  const labels = () => Array.from(container.querySelectorAll("label span:first-child")).map((label) => label.textContent?.trim());
  return { container, field, labels, last: () => onChange.mock.calls.at(-1)?.[0].endpoint };
}

function type(input: HTMLInputElement, value: string) {
  input.value = value;
  input.dispatchEvent(new Event("input", { bubbles: true }));
  flushSync();
}

function expectPublisherField(input: HTMLInputElement, value: string) {
  expect(input.value).toBe(value);
  expect(Array.from(input.list?.options ?? []).map((option) => option.value)).toEqual(PUBLISHERS);
}

afterEach(() => {
  document.body.innerHTML = "";
});

describe("structural endpoints", () => {
  test("fanout is a list of publisher fields", () => {
    const { container, field, labels, last } = render({ fanout: [{ ref: "orders" }] });
    expectPublisherField(field("fanout.0"), "orders");
    expect(labels()).not.toContain("Ref");
    expect(container.querySelector("textarea")).toBeNull();

    (Array.from(container.querySelectorAll("button")).find((button) => button.textContent?.includes("Add Publisher")) as HTMLElement).click();
    flushSync();
    type(field("fanout.1"), "users");
    expect(last().fanout).toEqual([{ ref: "orders" }, { ref: "users" }]);
  });

  test("switch: cases, predicate cases and default name their publishers", () => {
    const { container, field, labels, last } = render({
      switch: {
        metadata_key: "kind",
        cases: { a: { ref: "orders" } },
        when: [{ if: "amount > 100", to: { ref: "big" } }],
        default: { ref: "users" },
      },
    });
    expectPublisherField(field("switch.cases.a"), "orders");
    expectPublisherField(field("switch.when.0.to"), "big");
    expectPublisherField(field("switch.default"), "users");
    expect(container.textContent).toContain("amount > 100 → big");
    expect(labels()).toEqual(expect.arrayContaining(["To", "Default"]));
    expect(labels()).not.toContain("Ref");

    type(field("switch.default"), "");
    expect("default" in last().switch).toBe(false);
    type(field("switch.when.0.to"), "orders");
    expect(last().switch.when).toEqual([{ if: "amount > 100", to: { ref: "orders" } }]);
  });

  test("sequence reads a list of endpoints in order", () => {
    const { field, last } = render({ sequence: { endpoints: [{ ref: "orders" }, { ref: "users" }] } }, "consumer");
    expectPublisherField(field("sequence.endpoints.1"), "users");
    type(field("sequence.endpoints.0"), "big");
    expect(last().sequence.endpoints).toEqual([{ ref: "big" }, { ref: "users" }]);
  });

  test("request names where to send and where to forward", () => {
    const { field, labels, last } = render({ request: { to: { ref: "orders" }, forward_to: { ref: "users" } } });
    expectPublisherField(field("request.to"), "orders");
    expectPublisherField(field("request.forward_to"), "users");
    expect(labels()).toEqual(expect.arrayContaining(["To", "Forward To"]));
    type(field("request.to"), "big");
    expect(last().request).toEqual({ to: { ref: "big" }, forward_to: { ref: "users" } });
  });

  test("reader is one publisher field", () => {
    const { field, labels, last } = render({ reader: { ref: "orders" } }, "consumer");
    expectPublisherField(field("reader"), "orders");
    expect(labels()).toContain("Publisher");
    type(field("reader"), "users");
    expect(last()).toEqual({ reader: { ref: "users" } });
  });
});

describe("middlewares that take an endpoint", () => {
  test("lookup: `from` is one field, entries are titled by their target", () => {
    const { container, field, labels, last } = render({
      memory: { topic: "t" },
      middlewares: [{ lookup: { from: { ref: "users" }, into: "customer", entries: [{ from: { ref: "orders" }, into: "order" }] } }],
    });
    expectPublisherField(field("middlewares.0.lookup.from"), "users");
    expectPublisherField(field("middlewares.0.lookup.entries.0.from"), "orders");
    expect(container.textContent).toContain("orders → order");
    expect(container.querySelector('[id="root.endpoint.middlewares.0.lookup.from.enabled"]')).toBeNull();
    expect(labels()).not.toContain("Ref");

    type(field("middlewares.0.lookup.from"), "");
    expect("from" in last().middlewares[0].lookup).toBe(false);
    type(field("middlewares.0.lookup.entries.0.from"), "big");
    expect(last().middlewares[0].lookup.entries[0].from).toEqual({ ref: "big" });
  });

  test("dlq names its publisher", () => {
    const { field, last } = render({ memory: { topic: "t" }, middlewares: [{ dlq: { endpoint: { ref: "orders" } } }] });
    expectPublisherField(field("middlewares.0.dlq.endpoint"), "orders");
    type(field("middlewares.0.dlq.endpoint"), "big");
    expect(last().middlewares[0].dlq).toEqual({ endpoint: { ref: "big" } });
  });
});

describe("speed", () => {
  test("switching through every endpoint type stays interactive", () => {
    const endpoint = classify(SCHEMA, { $ref: "#/$defs/Endpoint" });
    if (endpoint.kind !== "tagged") throw new Error("Endpoint is not a union");
    const { container } = render({ memory: { topic: "t" } });
    const select = container.querySelector<HTMLSelectElement>('[id="root.endpoint"]')!;
    const timings: Array<[string, number]> = [];
    for (const variant of endpoint.variants) {
      const started = performance.now();
      select.value = variant.name;
      select.dispatchEvent(new Event("change", { bubbles: true }));
      flushSync();
      timings.push([variant.name, performance.now() - started]);
    }
    // jsdom is several times slower than a browser; a browser stays well below a frame per type.
    expect(timings.filter(([, ms]) => ms > 100)).toEqual([]);
  });
});
