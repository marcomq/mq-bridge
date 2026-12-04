// @vitest-environment jsdom
// Every field the engine's YAML accepts must be editable in the form: as its own widget, or
// inside a YAML editor. Each endpoint and middleware gets a value with every field filled in,
// and every filled-in value must show up in some control.
import { afterEach, describe, expect, test, vi } from "vitest";
// @ts-expect-error Svelte's client test runtime is only available from the client entrypoint path here.
import { flushSync } from "../../node_modules/svelte/src/index-client.js";
import { mountSchemaForm, type FormOptions } from "../../ui/src/lib/forms/schema-form.svelte";
import { classify, flatUnion, isVisible, resolve, type Schema } from "../../ui/src/lib/forms/schema-model";
import { engineFormSchema } from "./engine-schema";

vi.mock("../../ui/src/lib/desktop-file-dialog", () => ({ pickFilePath: vi.fn() }));

// Keys with a dedicated editor, tested in schema-form.test.ts.
const SPECIAL = new Set(["basic_auth", "custom_headers", "env_vars", "mapping", "filter"]);

type Leaf = { path: string; value: string; kind: "text" | "choice" };

/** A value for `node` with every visible field set, and the leaves it contains. */
function sample(root: Schema, node: Schema, path: string[], mode: FormOptions["mode"], leaves: Leaf[], seen: string[] = []): unknown {
  const ref = typeof node?.$ref === "string" ? node.$ref : "";
  if (ref && seen.includes(ref)) return undefined;
  const nextSeen = ref ? [...seen, ref] : seen;
  const resolved = resolve(root, node);
  const kind = classify(root, node);
  const name = path.at(-1) ?? "";
  const text = () => {
    const value = `v${leaves.length}x`;
    leaves.push({ path: path.join("."), value, kind: "text" });
    return value;
  };
  if (SPECIAL.has(name)) return undefined;
  switch (kind.kind) {
    case "string": return text();
    case "integer": case "number": {
      const value = 7000 + leaves.length;
      leaves.push({ path: path.join("."), value: String(value), kind: "text" });
      return value;
    }
    case "boolean":
      leaves.push({ path: path.join("."), value: "", kind: "choice" });
      return true;
    case "select": {
      const option = kind.options.at(-1);
      if (!option) return undefined;
      leaves.push({ path: path.join("."), value: option.value, kind: "choice" });
      return option.value;
    }
    case "raw": return text();
    case "array": {
      const item = sample(root, kind.items, [...path, "0"], mode, leaves, nextSeen);
      return item === undefined ? undefined : [item];
    }
    case "map": {
      const item = sample(root, kind.values, [...path, "k"], mode, leaves, nextSeen);
      return item === undefined ? undefined : { k: item };
    }
    case "tagged": {
      const variant = kind.variants.find((candidate) => candidate.schema) ?? kind.variants[0];
      if (!variant) return undefined;
      if (!variant.schema) {
        leaves.push({ path: path.join("."), value: variant.name, kind: "choice" });
        return variant.name;
      }
      return { [variant.name]: sample(root, variant.schema, [...path, variant.name], mode, leaves, nextSeen) ?? {} };
    }
    case "object": case "optional": {
      const object = resolve(root, kind.schema);
      const result: Record<string, unknown> = {};
      const fill = (properties: Record<string, Schema>) => {
        for (const [key, child] of Object.entries(properties)) {
          if (!isVisible(resolve(root, child), mode) || key in result) continue;
          const value = sample(root, child, [...path, key], mode, leaves, nextSeen);
          if (value !== undefined) result[key] = value;
        }
      };
      fill(object.properties ?? {});
      const flat = flatUnion(root, object);
      const variant = flat?.variants.at(-1);
      if (flat && variant) {
        result[flat.tag] = variant.value;
        leaves.push({ path: [...path, flat.tag].join("."), value: variant.value, kind: "choice" });
        const { [flat.tag]: _tag, ...rest } = variant.schema.properties;
        fill(rest);
      }
      return result;
    }
  }
  return resolved.default;
}

function uncovered(root: Schema, data: Record<string, unknown>, leaves: Leaf[], mode: FormOptions["mode"]): string[] {
  const container = document.createElement("div");
  document.body.appendChild(container);
  mountSchemaForm(container, root, data, undefined, { mode });
  for (let pass = 0; pass < 20; pass += 1) {
    const closed = container.querySelectorAll<HTMLElement>('.mqb-form-toggle[aria-expanded="false"]');
    if (closed.length === 0) break;
    closed.forEach((toggle) => toggle.click());
    flushSync();
  }
  const controls = Array.from(container.querySelectorAll<HTMLInputElement | HTMLTextAreaElement | HTMLSelectElement>("input, textarea, select"));
  const yaml = controls.filter((control) => control instanceof HTMLTextAreaElement);
  const missing = leaves.filter((leaf) => {
    const id = `root.${leaf.path}`;
    if (leaf.kind === "text") return !controls.some((control) => control.value.includes(leaf.value));
    if (controls.some((control) => control.id === id)) return false;
    return !yaml.some((editor) => id.startsWith(`${editor.id}.`) || editor.id === id);
  });
  container.remove();
  return missing.map((leaf) => leaf.path);
}

afterEach(() => {
  document.body.innerHTML = "";
});

describe("every engine config field is editable in the form", () => {
  const root = engineFormSchema();
  const endpoint = classify(root, { $ref: "#/$defs/Endpoint" });
  const middleware = classify(root, { $ref: "#/$defs/Middleware" });

  test("the engine schema parses into endpoint and middleware choices", () => {
    expect(endpoint.kind === "tagged" && endpoint.variants.length).toBeGreaterThan(20);
    expect(middleware.kind === "tagged" && middleware.variants.length).toBeGreaterThan(10);
  });

  for (const mode of ["consumer", "publisher"] as const) {
    test(`all endpoint types, ${mode} form`, () => {
      if (endpoint.kind !== "tagged") throw new Error("Endpoint is not a union");
      const missing: string[] = [];
      let checked = 0;
      for (const variant of endpoint.variants) {
        const leaves: Leaf[] = [];
        const value = variant.schema ? sample(root, variant.schema, ["endpoint", variant.name], mode, leaves) ?? {} : null;
        missing.push(...uncovered(root, { endpoint: { [variant.name]: value } }, leaves, mode));
        checked += leaves.length;
      }
      expect(missing).toEqual([]);
      // Guards against a schema change that silently empties the walk.
      expect(checked).toBeGreaterThan(400);
    });
  }

  test("all middlewares", () => {
    if (middleware.kind !== "tagged") throw new Error("Middleware is not a union");
    const leaves: Leaf[] = [];
    const middlewares = middleware.variants.map((variant, index) =>
      variant.schema
        ? { [variant.name]: sample(root, variant.schema, ["endpoint", "middlewares", String(index), variant.name], "publisher", leaves) ?? {} }
        : variant.name,
    );
    expect(uncovered(root, { endpoint: { memory: { topic: "t" }, middlewares } }, leaves, "publisher")).toEqual([]);
  });
});
