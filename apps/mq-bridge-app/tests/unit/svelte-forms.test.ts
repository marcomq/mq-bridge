// @vitest-environment jsdom

import { afterEach, describe, expect, test, vi } from "vitest";
// @ts-expect-error Svelte's client test runtime is only available from the client entrypoint path here.
import { flushSync, mount, unmount } from "../../node_modules/svelte/src/index-client.js";
import HeadersEditor from "../../ui/src/lib/forms/HeadersEditor.svelte";

function mountComponent<Props extends Record<string, unknown>>(component: any, props: Props) {
  const target = document.createElement("div");
  document.body.appendChild(target);
  const instance = mount(component, { target, props });
  flushSync();
  return { target, instance };
}

afterEach(() => {
  document.body.innerHTML = "";
});

describe("svelte form components", () => {
  test("HeadersEditor adds, updates, filters, and removes rows", async () => {
    const onChange = vi.fn();
    const { target, instance } = mountComponent(HeadersEditor, {
      title: "Custom Headers",
      description: "Manage request headers.",
      rows: [],
      onChange,
    });

    expect(target.querySelector(".mqb-empty-inline-note")?.textContent).toContain("No headers defined.");

    const addButton = Array.from(target.querySelectorAll("button"))
      .find((button) => button.textContent?.includes("Add Header")) as HTMLButtonElement | undefined;
    addButton?.click();
    flushSync();

    expect(onChange).toHaveBeenLastCalledWith([]);
    const inputs = target.querySelectorAll("input");
    expect(inputs).toHaveLength(2);

    const keyInput = inputs[0] as HTMLInputElement;
    const valueInput = inputs[1] as HTMLInputElement;
    keyInput.value = "x-request-id";
    keyInput.dispatchEvent(new Event("input", { bubbles: true }));
    flushSync();

    expect(onChange).toHaveBeenLastCalledWith([{ key: "x-request-id", value: "" }]);

    valueInput.value = "42";
    valueInput.dispatchEvent(new Event("input", { bubbles: true }));
    flushSync();

    expect(onChange).toHaveBeenLastCalledWith([{ key: "x-request-id", value: "42" }]);

    const deleteButton = Array.from(target.querySelectorAll("button"))
      .find((button) => button.textContent?.includes("Delete")) as HTMLButtonElement | undefined;
    deleteButton?.click();
    flushSync();

    expect(onChange).toHaveBeenLastCalledWith([]);
    expect(target.querySelector(".mqb-empty-inline-note")?.textContent).toContain("No headers defined.");
    unmount(instance);
  });

  test("HeadersEditor supports custom labels for environment variables", async () => {
    const onChange = vi.fn();
    const { target, instance } = mountComponent(HeadersEditor, {
      title: "Environment Variables",
      sectionLabel: "Environment Variables",
      keyPlaceholder: "Variable name",
      valuePlaceholder: "Value",
      addLabel: "Add Variable",
      emptyLabel: "No environment variables defined.",
      rows: [],
      onChange,
    });

    expect(target.querySelector("legend")?.textContent).toBe("Environment Variables");
    expect(target.querySelector(".section-label")?.textContent).toBe("Environment Variables");
    expect(target.querySelector(".mqb-empty-inline-note")?.textContent).toContain("No environment variables defined.");

    const addButton = Array.from(target.querySelectorAll("button"))
      .find((button) => button.textContent?.includes("Add Variable")) as HTMLButtonElement | undefined;
    addButton?.click();
    flushSync();

    const inputs = target.querySelectorAll("input");
    expect((inputs[0] as HTMLInputElement).placeholder).toBe("Variable name");
    expect((inputs[1] as HTMLInputElement).placeholder).toBe("Value");
    unmount(instance);
  });
});
