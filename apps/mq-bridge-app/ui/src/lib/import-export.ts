import { fetchConfigExport, saveWholeConfig } from "./config-api";
import { appShell, getAppState } from "./app-shell";
import {
  ensureWorkspaceCollections,
  isSensitiveConfig,
  sanitizeEnvVars,
  sanitizePublisherHistory,
  sanitizePresets,
  type PresetsByPublisher,
  type PublisherPreset,
} from "./workspace-config";
import { removeStoredJson, setStoredJson } from "./encrypted-json-storage";
import { hasEncryptedMessages, resolveStorageSecurity } from "./storage-security";
import { apiFetch } from "./api";
import { stringify as stringifyYaml } from "yaml";
import { parseDocumentText } from "./request-import";

export { extractImportedRequests, type ImportedRequest } from "./request-import";

// One selectable view in the config preview dialog; `editable` views can be applied back.
export type ConfigJsonVariant = { id: string; label: string; value: unknown; editable?: boolean };

const PUBLISHER_HISTORY_KEY = "mqb_publisher_history";

function getWorkspaceConfig() {
  return ensureWorkspaceCollections(appShell.config<Record<string, unknown>>());
}

function triggerDownload(filename: string, text: string, type: string) {
  const blob = new Blob([text], { type });
  const url = URL.createObjectURL(blob);
  const anchor = document.createElement("a");
  anchor.href = url;
  anchor.download = filename;
  anchor.click();
  URL.revokeObjectURL(url);
}

function isoDateCompact() {
  return new Date().toISOString().replace(/[:.]/g, "-");
}

/**
 * The saved config as the app's own `config.yml`: it imports back here and runs with
 * `mqb --config <file>`. Secrets stay behind; the header lists the variables they need.
 */
export function buildConfigFileText(config: Record<string, unknown>, secrets: string[], exportedAt = new Date()): string {
  const content: Record<string, unknown> = structuredClone(config);
  // The publish log holds message payloads: a record of use, not configuration.
  delete content.history;
  if (Object.keys(asObject(content.presets)).length === 0) delete content.presets;
  const header = [`# mq-bridge config, exported ${exportedAt.toISOString()}`];
  if (secrets.length > 0) {
    header.push(
      "#",
      "# Secrets are not exported. Each is a ${NAME} reference below; set them as",
      "# environment variables before `mqb --config <this file>`:",
      ...secrets.map((name) => `#   ${name}=`),
    );
  }
  return `${header.join("\n")}\n${stringifyYaml(content)}`;
}

export async function exportConfigFile() {
  const { config, secrets } = await fetchConfigExport(apiFetch);
  triggerDownload(`mq-bridge-config-${isoDateCompact()}.yml`, buildConfigFileText(config, secrets), "application/yaml");
}

// Route-level option fields shared between an mq-bridge `ConsumerConfig` and a
// native `RouteConfig`. App-only fields (id, name, comment, message_capture,
// response, output) are intentionally excluded.
const ROUTE_OPTION_FIELDS = [
  "enabled",
  "description",
  "concurrency",
  "batch_size",
  "commit_concurrency_limit",
  "startup_timeout_ms",
  "reconnect_interval_ms",
  "empty_batch_delay_ms",
  "allow_fault_injection",
] as const;

function resolveConsumerOutputEndpoint(
  output: unknown,
  publishers: Array<Record<string, unknown>>,
): Record<string, unknown> | null {
  const cfg = asObject(output);
  const mode = String(cfg.mode || "none");
  if (mode === "response") {
    // Mirrors the backend: a response output becomes a `static` endpoint that
    // emits the configured payload with metadata as response headers.
    const response = asObject(cfg.response);
    return {
      static: {
        body: typeof response.payload === "string" ? response.payload : "",
        raw: true,
        metadata: asObject(response.headers),
      },
    };
  }
  if (mode === "publisher") {
    const publisherId = cfg.publisher_id ? String(cfg.publisher_id) : "";
    const publisherName = cfg.publisher ? String(cfg.publisher) : "";
    const match = publishers.find(
      (entry) =>
        (publisherId && String(entry.id || "") === publisherId) ||
        (publisherName && String(entry.name || "") === publisherName),
    );
    const endpoint = match ? asObject(match.endpoint) : {};
    return Object.keys(endpoint).length > 0 ? structuredClone(endpoint) : null;
  }
  return null;
}

// A bare mq-bridge `Endpoint` dict, usable directly with
// `Publisher.from_config(endpoint, name)` in the Python binding.
export function buildPublisherEndpointDoc(publisher: Record<string, unknown>) {
  return structuredClone(asObject(publisher.endpoint));
}

// A single mq-bridge `Route` dict (`input`/`output` + options), usable directly
// with `Route.from_config(route, name)` in the Python binding.
export function buildConsumerRouteDoc(
  consumer: Record<string, unknown>,
  publishers: Array<Record<string, unknown>> = [],
) {
  const route: Record<string, unknown> = {
    input: structuredClone(asObject(consumer.endpoint)),
  };
  const output = resolveConsumerOutputEndpoint(consumer.output, publishers);
  if (output) {
    route.output = output;
  }
  for (const field of ROUTE_OPTION_FIELDS) {
    const value = consumer[field];
    if (value !== undefined && value !== null) {
      route[field] = structuredClone(value);
    }
  }
  return route;
}

// `from_config` mappings. `from_config(mapping, name)` selects a named entry
// from a config document, so the mappings are wrapped under `publishers`/`routes`
// keyed by the entry name — matching the Python binding's ConfigDocument.

// Usable with `Publisher.from_config(doc, name)` in the Python binding.
export function buildPublisherConfigDocument(publisher: Record<string, unknown>) {
  const name = String(publisher.name || "publisher");
  return { publishers: { [name]: buildPublisherEndpointDoc(publisher) } };
}

// A consumer's source endpoint as a publisher document, usable with
// `Publisher.from_config(doc, name)` (the endpoint-centric entry point).
export function buildConsumerPublisherDocument(consumer: Record<string, unknown>) {
  const name = String(consumer.name || "consumer");
  return { publishers: { [name]: buildPublisherEndpointDoc(consumer) } };
}

// A publisher's endpoint as a route's `output`, fed by a memory `input` channel,
// usable with `Route.from_config(doc, name)`. Send into the memory topic and the
// route forwards to the publisher endpoint.
export function buildPublisherConfigRouteDocument(publisher: Record<string, unknown>) {
  const name = String(publisher.name || "publisher");
  return {
    routes: {
      [name]: {
        input: { memory: { topic: `${name}.in` } },
        output: buildPublisherEndpointDoc(publisher),
      },
    },
  };
}

// Usable with `Route.from_config(doc, name)` in the Python binding.
export function buildConsumerConfigDocument(
  consumer: Record<string, unknown>,
  publishers: Array<Record<string, unknown>> = [],
) {
  const name = String(consumer.name || "consumer");
  return { routes: { [name]: buildConsumerRouteDoc(consumer, publishers) } };
}

function nextUniqueName(base: string, existing: Set<string>) {
  let index = 1;
  let candidate = base;
  while (existing.has(candidate)) {
    candidate = `${base}_${index++}`;
  }
  existing.add(candidate);
  return candidate;
}

function asObject(value: unknown): Record<string, unknown> {
  return value && typeof value === "object" && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : {};
}

function normalizeNamedArray<T extends { name?: unknown }>(value: unknown): Array<T & { name: string }> {
  if (!Array.isArray(value)) return [];
  return value
    .filter((row) => row && typeof row === "object")
    .map((row) => {
      const obj = row as Record<string, unknown>;
      return { ...(obj as T), name: String(obj.name || "") };
    })
    .filter((row) => row.name.trim().length > 0);
}

function mergeNamedEntries(
  currentRows: Array<Record<string, unknown>>,
  incomingRows: Array<Record<string, unknown>>,
) {
  const existingNames = new Set(currentRows.map((row) => String(row?.name || "")));
  const merged = [...currentRows];
  for (const raw of incomingRows) {
    const row = asObject(raw);
    const baseName = String(row.name || "imported");
    const name = existingNames.has(baseName)
      ? nextUniqueName(baseName, existingNames)
      : (existingNames.add(baseName), baseName);
    merged.push({ ...row, name });
  }
  return merged;
}

/** Settings that belong to this machine and its key store; an imported file never changes them. */
const MACHINE_LOCAL_KEYS = ["ui_addr", "metrics_addr", "config_security", "extract_secrets", "plugins"];

function mergeRoutes(current: unknown, incoming: unknown) {
  const merged = { ...asObject(current) };
  const names = new Set(Object.keys(merged));
  for (const [name, route] of Object.entries(asObject(incoming))) {
    merged[names.has(name) ? nextUniqueName(name, names) : (names.add(name), name)] = route;
  }
  return merged;
}

function incomingConfigOf(document: Record<string, unknown>) {
  const type = String(document.type || "");
  return type === "mqb-export" || type === "mqb-config" ? asObject(document.config) : document;
}

/** What importing `text` would add, asked before anything changes. */
export function describeConfigImport(text: string): string {
  const incoming = incomingConfigOf(asObject(parseDocumentText(text)));
  const count = (value: number, noun: string) => `${value} ${noun}${value === 1 ? "" : "s"}`;
  const publishers = normalizeNamedArray(incoming.publishers).length;
  const consumers = normalizeNamedArray(incoming.consumers).length;
  const routes = Object.keys(asObject(incoming.routes)).length;
  if (publishers + consumers + routes === 0 && Object.keys(incoming).length === 0) {
    throw new Error("The file is not an mq-bridge config.");
  }
  return [
    `Add ${count(publishers, "publisher")}, ${count(consumers, "consumer")} and ${count(routes, "route")}?`,
    "",
    "Other settings in the file replace the current ones; the UI and metrics addresses, the security mode and plugins of this machine stay.",
  ].join("\n");
}

/** Imports an app config, an mq-bridge `config.yml` (JSON or YAML) or an export bundle, adding to what is there. */
export async function importAppConfigFromJsonText(text: string) {
  const parsed = parseDocumentText(text);
  const currentConfig = asObject(structuredClone(getWorkspaceConfig()));
  const currentPublishers = normalizeNamedArray<Record<string, unknown>>(currentConfig.publishers);
  const currentConsumers = normalizeNamedArray<Record<string, unknown>>(currentConfig.consumers);
  const currentPresets = sanitizePresets(currentConfig.presets);
  const currentEnvVars = sanitizeEnvVars(currentConfig.env_vars);
  const currentHistory = sanitizePublisherHistory(currentConfig.history);

  const obj = asObject(parsed);
  const incomingConfig = incomingConfigOf(obj);

  const mergedPublishers = mergeNamedEntries(
    currentPublishers as Array<Record<string, unknown>>,
    normalizeNamedArray<Record<string, unknown>>(incomingConfig.publishers) as Array<Record<string, unknown>>,
  );
  const mergedConsumers = mergeNamedEntries(
    currentConsumers as Array<Record<string, unknown>>,
    normalizeNamedArray<Record<string, unknown>>(incomingConfig.consumers) as Array<Record<string, unknown>>,
  );

  const nextConfig: Record<string, unknown> = {
    ...currentConfig,
    ...incomingConfig,
    publishers: mergedPublishers,
    consumers: mergedConsumers,
    routes: mergeRoutes(currentConfig.routes, incomingConfig.routes),
    presets: currentPresets,
    env_vars: currentEnvVars,
    history: currentHistory,
  };
  for (const key of MACHINE_LOCAL_KEYS) {
    if (key in currentConfig) nextConfig[key] = currentConfig[key];
    else delete nextConfig[key];
  }

  const importedPresets = {
    ...sanitizePresets(incomingConfig.presets),
  };
  for (const [publisherName, rows] of Object.entries(sanitizePresets(obj.presets))) {
    importedPresets[publisherName] = [
      ...(importedPresets[publisherName] || []),
      ...rows,
    ];
  }
  let mergedPresets = sanitizePresets(nextConfig.presets);
  for (const [publisherName, rows] of Object.entries(importedPresets)) {
    mergedPresets = mergePresets(mergedPresets, publisherName, rows);
  }
  nextConfig.presets = mergedPresets;
  nextConfig.env_vars = {
    ...sanitizeEnvVars(nextConfig.env_vars),
    ...sanitizeEnvVars(incomingConfig.env_vars),
    ...sanitizeEnvVars(obj.envVars),
  };
  nextConfig.history = sanitizePublisherHistory(nextConfig.history);

  await saveImportedConfig(nextConfig);
  return {
    importedPublishers: normalizeNamedArray<Record<string, unknown>>(incomingConfig.publishers).length,
    importedConsumers: normalizeNamedArray<Record<string, unknown>>(incomingConfig.consumers).length,
    importedRoutes: Object.keys(asObject(incomingConfig.routes)).length,
  };
}

export async function resetAppConfigToDefaults() {
  const currentConfig = asObject(structuredClone(appShell.config<Record<string, unknown>>()));
  const normalizedCurrentConfig = ensureWorkspaceCollections(currentConfig);
  const nextConfig: Record<string, unknown> = {
    ...currentConfig,
    consumers: [],
    publishers: [],
    default_tab: "publishers",
    config_security: normalizedCurrentConfig.config_security,
    history: sanitizePublisherHistory({}),
  };
  delete nextConfig.routes;
  await saveImportedConfig(nextConfig);
}

function mergePresets(
  existing: PresetsByPublisher,
  publisherName: string,
  incoming: PublisherPreset[],
): PresetsByPublisher {
  const next = { ...existing };
  const currentRows = Array.isArray(next[publisherName]) ? next[publisherName] : [];
  next[publisherName] = [...currentRows, ...incoming];
  return next;
}

export async function replaceAppConfig(config: Record<string, unknown>) {
  await saveImportedConfig(config);
}

async function saveImportedConfig(config: Record<string, unknown>) {
  const normalizedConfig = ensureWorkspaceCollections(config);
  const refreshed = await saveWholeConfig(apiFetch, normalizedConfig);
  const nextConfig = { ...(refreshed as Record<string, unknown>) };
  delete nextConfig.routes;
  const history = sanitizePublisherHistory(nextConfig.history);
  nextConfig.history = history;
  const storageSecurity = resolveStorageSecurity(getAppState().storage_security, nextConfig);
  if (hasEncryptedMessages(storageSecurity)) {
    await setStoredJson(PUBLISHER_HISTORY_KEY, history, storageSecurity);
  } else if (storageSecurity.messagesEncrypted) {
    removeStoredJson(PUBLISHER_HISTORY_KEY);
  } else if (!isSensitiveConfig(nextConfig)) {
    await setStoredJson(PUBLISHER_HISTORY_KEY, history, storageSecurity);
  } else {
    removeStoredJson(PUBLISHER_HISTORY_KEY);
  }
  appShell.setConfig(nextConfig);
}
