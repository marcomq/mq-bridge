import { flushSync, mount } from "svelte";
import SchemaForm from "./SchemaForm.svelte";
import { getPath, setPath, type FormMode, type Path, type Schema } from "./schema-model";

export type FormOptions = {
  mode: FormMode;
  /** Top-level keys edited elsewhere (request bar, dedicated tabs). */
  hiddenKeys?: string[];
  /** Top-level keys shown only after "Show advanced options". */
  advancedKeys?: string[];
  isDesktop?: boolean;
  publisherIds?: () => string[];
};

/** One mounted form: the schema stays raw (it is large and read-only), the data is deep state. */
export class FormState {
  schema = $state.raw<Schema>({});
  options = $state.raw<FormOptions>({ mode: "settings" });
  data = $state<Record<string, any>>({});
  generation = $state(0);
  onChange?: (data: any) => void;

  get(path: Path): any {
    return getPath(this.data, path);
  }

  set(path: Path, value: unknown): void {
    setPath(this.data, path, value);
    this.onChange?.($state.snapshot(this.data));
  }
}

const mounted = new WeakMap<HTMLElement, FormState>();

/** The form mounted in `container`, if any. */
export function formFor(container: HTMLElement | null): FormState | undefined {
  return container ? mounted.get(container) : undefined;
}

/** Renders `schema` for `data` into `container`, reusing the form already mounted there. */
export function mountSchemaForm(
  container: HTMLElement,
  schema: Schema,
  data: unknown,
  onChange: ((data: any) => void) | undefined,
  options: FormOptions,
): FormState {
  let form = mounted.get(container);
  if (!form) {
    form = new FormState();
    container.replaceChildren();
    mount(SchemaForm, { target: container, props: { form } });
    mounted.set(container, form);
  }
  form.onChange = undefined;
  form.schema = schema;
  form.options = options;
  form.data = structuredClone(data && typeof data === "object" ? data : {}) as Record<string, any>;
  form.generation += 1;
  form.onChange = onChange;
  flushSync();
  return form;
}
