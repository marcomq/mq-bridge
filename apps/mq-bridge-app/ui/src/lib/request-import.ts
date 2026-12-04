/** Turns Postman collections and OpenAPI / AsyncAPI documents (JSON or YAML) into publisher requests. */
import { parse as parseYaml } from "yaml";
import type { HeaderRow, PublisherPreset } from "./workspace-config";

/** `tls`: the server needs TLS that its URL scheme cannot say (Kafka). */
export type ImportedRequest = PublisherPreset & { tls?: boolean };
export type RequestImportKind = "postman" | "openapi" | "asyncapi";
type Node = Record<string, any>;

const HTTP_METHODS = ["get", "post", "put", "delete", "patch", "head", "options", "trace"];

/** JSON or YAML; YAML is a superset of JSON, so one parser reads both. */
export function parseDocumentText(text: string): unknown {
  return parseYaml(text, { maxAliasCount: 1000 });
}

function asNode(value: unknown): Node {
  return value && typeof value === "object" && !Array.isArray(value) ? (value as Node) : {};
}

/** Follows local `$ref`s (`#/components/...`); an external or broken one resolves to `{}`. */
function resolver(root: Node) {
  return (value: unknown): Node => {
    let current: unknown = value;
    for (let depth = 0; depth < 32; depth += 1) {
      const ref = asNode(current).$ref;
      if (typeof ref !== "string") break;
      if (!ref.startsWith("#/")) return {};
      current = ref
        .slice(2)
        .split("/")
        .map((part) => decodeURIComponent(part).replace(/~1/g, "/").replace(/~0/g, "~"))
        .reduce<unknown>((node, part) => asNode(node)[part], root);
    }
    return asNode(current);
  };
}

type Resolve = ReturnType<typeof resolver>;

/** A sample for a JSON Schema: its example, default or first enum value, else a typed blank. */
function sampleFromSchema(resolve: Resolve, raw: unknown, depth = 0): unknown {
  const schema = resolve(raw);
  if (schema.example !== undefined) return schema.example;
  if (Array.isArray(schema.examples) && schema.examples.length > 0) return schema.examples[0];
  if (schema.default !== undefined) return schema.default;
  if (schema.const !== undefined) return schema.const;
  if (Array.isArray(schema.enum) && schema.enum.length > 0) return schema.enum[0];
  if (depth > 8) return null;
  if (Array.isArray(schema.allOf)) {
    return Object.assign({}, ...schema.allOf.map((part: unknown) => asNode(sampleFromSchema(resolve, part, depth + 1))));
  }
  const branch = (schema.oneOf ?? schema.anyOf)?.[0];
  if (branch) return sampleFromSchema(resolve, branch, depth + 1);
  const types = Array.isArray(schema.type) ? schema.type : [schema.type];
  const type = types.find((candidate: unknown) => candidate && candidate !== "null") ?? (schema.properties ? "object" : undefined);
  switch (type) {
    case "object":
      return Object.fromEntries(
        Object.entries(asNode(schema.properties)).map(([key, value]) => [key, sampleFromSchema(resolve, value, depth + 1)]),
      );
    case "array":
      return [sampleFromSchema(resolve, schema.items, depth + 1)];
    case "integer":
    case "number":
      return 0;
    case "boolean":
      return false;
    case "string":
      return "";
    default:
      return null;
  }
}

function formatPayload(value: unknown, mediaType: string): string {
  if (value === undefined || value === null) return "";
  if (typeof value === "string" && !/json/i.test(mediaType)) return value;
  return JSON.stringify(value, null, 2);
}

/** Whether `url` is complete enough to split into host and path. */
function isAbsolute(url: string) {
  return /^[a-z][a-z0-9+.-]*:\/\//i.test(url);
}

function joinUrl(base: string, path: string) {
  return `${base.replace(/\/+$/, "")}/${path.replace(/^\/+/, "")}`;
}

function substituteVariables(template: string, variables: unknown) {
  return Object.entries(asNode(variables)).reduce(
    (url, [name, variable]) => url.split(`{${name}}`).join(String(asNode(variable).default ?? "")),
    template,
  );
}

// ---------------------------------------------------------------- OpenAPI / Swagger

function openApiBaseUrl(document: Node, servers: unknown): string {
  if (document.swagger) {
    const scheme = Array.isArray(document.schemes) && document.schemes[0] ? String(document.schemes[0]) : "https";
    const host = String(document.host || "localhost");
    return `${scheme}://${host}${String(document.basePath || "")}`.replace(/\/+$/, "");
  }
  const server = asNode(Array.isArray(servers) ? servers[0] : undefined);
  const url = substituteVariables(String(server.url || ""), server.variables);
  // A relative server URL is relative to wherever the document is hosted, which is unknown here.
  return (isAbsolute(url) ? url : joinUrl("http://localhost", url)).replace(/\/+$/, "");
}

function parameterValue(resolve: Resolve, parameter: Node): unknown {
  if (parameter.example !== undefined) return parameter.example;
  const example = Object.values(asNode(parameter.examples))[0];
  if (example !== undefined) return resolve(example).value;
  if (parameter["x-example"] !== undefined) return parameter["x-example"];
  if (parameter.default !== undefined) return parameter.default;
  const schema = resolve(parameter.schema);
  return schema.example ?? schema.default ?? (Array.isArray(schema.enum) ? schema.enum[0] : undefined);
}

/** The request body's media type and sample, from OpenAPI 3 `requestBody` or a Swagger 2 `in: body` parameter. */
function requestBody(resolve: Resolve, document: Node, operation: Node, parameters: Node[]): { mediaType: string; payload: string } {
  const bodyParameter = parameters.find((parameter) => parameter.in === "body");
  if (bodyParameter) {
    const consumes = operation.consumes ?? document.consumes;
    const mediaType = Array.isArray(consumes) && consumes[0] ? String(consumes[0]) : "application/json";
    return { mediaType, payload: formatPayload(sampleFromSchema(resolve, bodyParameter.schema), mediaType) };
  }
  const content = asNode(resolve(operation.requestBody).content);
  const mediaTypes = Object.keys(content);
  const mediaType = mediaTypes.find((type) => type === "application/json")
    ?? mediaTypes.find((type) => /[+/]json$/i.test(type))
    ?? mediaTypes[0];
  if (!mediaType) return { mediaType: "", payload: "" };
  const media = asNode(content[mediaType]);
  const firstExample = Object.values(asNode(media.examples))[0];
  const value = media.example !== undefined
    ? media.example
    : firstExample !== undefined
      ? resolve(firstExample).value
      : sampleFromSchema(resolve, media.schema);
  return { mediaType, payload: formatPayload(value, mediaType) };
}

function parseOpenApiDocument(document: Node): ImportedRequest[] {
  if (!document.openapi && !document.swagger) return [];
  const resolve = resolver(document);
  const requests: ImportedRequest[] = [];
  for (const [path, rawPathItem] of Object.entries(asNode(document.paths))) {
    const pathItem = resolve(rawPathItem);
    for (const method of HTTP_METHODS) {
      const operation = asNode(pathItem[method]);
      if (!pathItem[method]) continue;
      // Operation parameters override path-level ones with the same name and location.
      const byKey = new Map<string, Node>();
      for (const raw of [...(pathItem.parameters ?? []), ...(operation.parameters ?? [])]) {
        const parameter = resolve(raw);
        byKey.set(`${parameter.in}:${parameter.name}`, parameter);
      }
      const parameters = [...byKey.values()];

      let resolvedPath = path;
      const query = new URLSearchParams();
      const headers: HeaderRow[] = [];
      for (const parameter of parameters) {
        const value = parameterValue(resolve, parameter);
        const name = String(parameter.name ?? "");
        if (parameter.in === "path" && value !== undefined) resolvedPath = resolvedPath.split(`{${name}}`).join(encodeURIComponent(String(value)));
        if (parameter.in === "query" && (value !== undefined || parameter.required)) query.append(name, String(value ?? ""));
        if (parameter.in === "header" && (value !== undefined || parameter.required)) {
          headers.push({ key: name, value: String(value ?? ""), enabled: true });
        }
      }
      const body = requestBody(resolve, document, operation, parameters);
      if (body.mediaType && !headers.some((header) => header.key.toLowerCase() === "content-type")) {
        headers.unshift({ key: "Content-Type", value: body.mediaType, enabled: true });
      }

      const base = openApiBaseUrl(document, operation.servers ?? pathItem.servers ?? document.servers);
      const search = query.toString();
      const url = `${joinUrl(base, resolvedPath)}${search ? `?${search}` : ""}`;
      requests.push({
        name: String(operation.summary || operation.operationId || `${method.toUpperCase()} ${path}`),
        payload: body.payload,
        headers,
        group: Array.isArray(operation.tags) && operation.tags[0] ? String(operation.tags[0]) : "",
        endpoint_type: "http",
        method: method.toUpperCase(),
        url,
        request_fields: { url },
      });
    }
  }
  return requests;
}

// ---------------------------------------------------------------- AsyncAPI

type Destination = { endpointType: string; fields: Record<string, string>; url: string; tls?: boolean };

/** Where a channel's messages go, by the server's protocol: a topic, queue or subject, not an HTTP path. */
function asyncApiDestination(server: Node, address: string): Destination {
  const protocol = String(server.protocol || "").toLowerCase();
  const host = String(server.host || server.url || "").replace(/^[a-z][a-z0-9+.-]*:\/\//i, "");
  const pathname = String(server.pathname || "");
  const topic = address.replace(/^\/+/, "");
  const withScheme = (scheme: string) => `${scheme}://${host}${pathname}`;
  switch (protocol) {
    case "kafka":
    case "kafka-secure":
      return { endpointType: "kafka", fields: { url: host, topic }, url: host, tls: protocol === "kafka-secure" };
    case "mqtt":
    case "secure-mqtt":
    case "mqtts":
      return { endpointType: "mqtt", fields: { url: withScheme(protocol === "mqtt" ? "mqtt" : "mqtts"), topic }, url: withScheme("mqtt") };
    case "amqp":
    case "amqps":
      return { endpointType: "amqp", fields: { url: withScheme(protocol), queue: topic }, url: withScheme(protocol) };
    case "nats":
      return { endpointType: "nats", fields: { url: withScheme("nats"), subject: topic.replace(/\//g, ".") }, url: withScheme("nats") };
    case "ws":
    case "wss": {
      const url = joinUrl(withScheme(protocol), topic);
      return { endpointType: "websocket", fields: { url }, url };
    }
    default: {
      const base = host ? withScheme(protocol === "https" ? "https" : "http") : "http://localhost";
      const url = joinUrl(base, topic);
      return { endpointType: "http", fields: { url }, url };
    }
  }
}

function pickPayloadExample(resolve: Resolve, rawMessage: unknown): string {
  const message = resolve(rawMessage);
  // AsyncAPI 2 allows `message: { oneOf: [...] }`; the first message stands for the rest.
  if (Array.isArray(message.oneOf)) return pickPayloadExample(resolve, message.oneOf[0]);
  const contentType = String(message.contentType || "application/json");
  const example = Array.isArray(message.examples) ? asNode(message.examples[0]).payload : undefined;
  const value = message.example ?? example ?? sampleFromSchema(resolve, message.payload);
  return formatPayload(value, contentType);
}

function parseAsyncApiDocument(document: Node): ImportedRequest[] {
  if (!document.asyncapi) return [];
  const resolve = resolver(document);
  const servers = Object.values(asNode(document.servers)).map(resolve);
  const requests: ImportedRequest[] = [];
  const push = (name: string, address: string, payload: string, serverRefs: unknown) => {
    if (!address) return;
    // A channel may name its servers; otherwise any server carries it.
    const named = Array.isArray(serverRefs) ? serverRefs.map((ref) => (typeof ref === "string" ? asNode(document.servers)[ref] : ref)) : [];
    const server = resolve(named[0] ?? servers[0]);
    const destination = asyncApiDestination(server, address);
    requests.push({
      name,
      payload,
      headers: [],
      endpoint_type: destination.endpointType,
      method: destination.endpointType === "http" ? "POST" : "",
      url: destination.url,
      request_fields: destination.fields,
      ...(destination.tls ? { tls: true } : {}),
    });
  };

  if (String(document.asyncapi).startsWith("3")) {
    for (const [operationName, rawOperation] of Object.entries(asNode(document.operations))) {
      const operation = resolve(rawOperation);
      const channel = resolve(operation.channel);
      const messages = Array.isArray(operation.messages) && operation.messages.length > 0
        ? operation.messages
        : Object.values(asNode(channel.messages));
      const payload = messages.map((message: unknown) => pickPayloadExample(resolve, message)).find(Boolean) ?? "";
      push(String(operation.summary || operation.title || operationName), String(channel.address ?? ""), payload, channel.servers);
    }
  } else {
    for (const [channelName, rawChannel] of Object.entries(asNode(document.channels))) {
      const channel = resolve(rawChannel);
      for (const direction of ["publish", "subscribe"] as const) {
        if (!channel[direction]) continue;
        const operation = resolve(channel[direction]);
        const name = String(operation.summary || operation.operationId || `${direction.toUpperCase()} ${channelName}`);
        push(name, channelName, pickPayloadExample(resolve, operation.message), channel.servers);
      }
    }
  }
  return requests;
}

// ---------------------------------------------------------------- Postman

/** Postman's `{{name}}`: the collection's value when it has one, else the app's `${name}` reference. */
function postmanText(text: unknown, variables: Map<string, string>): string {
  return String(text ?? "").replace(/\{\{\s*([^{}\s]+)\s*\}\}/g, (_, name: string) => variables.get(name) ?? `\${${name}}`);
}

function postmanBody(body: Node, variables: Map<string, string>): { payload: string; contentType: string } {
  switch (body.mode) {
    case "urlencoded":
    case "formdata": {
      const params = new URLSearchParams();
      for (const row of Array.isArray(body[body.mode]) ? body[body.mode] : []) {
        if (row?.disabled !== true && row?.type !== "file") params.append(postmanText(row?.key, variables), postmanText(row?.value, variables));
      }
      return { payload: params.toString(), contentType: "application/x-www-form-urlencoded" };
    }
    case "graphql":
      return {
        payload: JSON.stringify({ query: body.graphql?.query ?? "", variables: body.graphql?.variables || undefined }, null, 2),
        contentType: "application/json",
      };
    default:
      return {
        payload: postmanText(body.raw, variables),
        contentType: body.options?.raw?.language === "json" ? "application/json" : "",
      };
  }
}

function parsePostmanCollection(document: Node): ImportedRequest[] {
  if (!String(asNode(document.info).schema ?? "").includes("postman.com")) return [];
  const variables = new Map<string, string>(
    (Array.isArray(document.variable) ? document.variable : [])
      .filter((row: Node) => row?.key && row.value !== undefined && row.disabled !== true)
      .map((row: Node) => [String(row.key), String(row.value)]),
  );
  const requests: ImportedRequest[] = [];
  const walk = (items: unknown, folders: string[]) => {
    for (const item of Array.isArray(items) ? items : []) {
      const row = asNode(item);
      if (row.request) {
        const request = typeof row.request === "string" ? { url: row.request } : asNode(row.request);
        const url = postmanText(typeof request.url === "string" ? request.url : asNode(request.url).raw, variables);
        const headers: HeaderRow[] = (Array.isArray(request.header) ? request.header : []).map((header: Node) => ({
          key: postmanText(header?.key, variables),
          value: postmanText(header?.value, variables),
          enabled: header?.disabled !== true,
        }));
        const body = postmanBody(asNode(request.body), variables);
        if (body.contentType && body.payload && !headers.some((header) => header.key.toLowerCase() === "content-type")) {
          headers.push({ key: "Content-Type", value: body.contentType, enabled: true });
        }
        requests.push({
          name: String(row.name || `Postman request ${requests.length + 1}`),
          payload: body.payload,
          headers,
          group: folders.join(" / "),
          endpoint_type: "http",
          method: String(request.method || "GET").toUpperCase(),
          url,
          request_fields: { url },
        });
      }
      if (Array.isArray(row.item)) walk(row.item, row.name ? [...folders, String(row.name)] : folders);
    }
  };
  walk(document.item, []);
  return requests;
}

// ----------------------------------------------------------------

function parseRequestImport(raw: unknown): { kind: RequestImportKind | "unknown"; requests: ImportedRequest[] } {
  const document = asNode(raw);
  const parsers: Array<[RequestImportKind, (document: Node) => ImportedRequest[]]> = [
    ["postman", parsePostmanCollection],
    ["openapi", parseOpenApiDocument],
    ["asyncapi", parseAsyncApiDocument],
  ];
  for (const [kind, parse] of parsers) {
    const requests = parse(document);
    if (requests.length > 0) return { kind, requests };
  }
  return { kind: "unknown", requests: [] };
}

const KIND_LABELS: Record<RequestImportKind, string> = { postman: "Postman collection", openapi: "OpenAPI document", asyncapi: "AsyncAPI document" };

/** The confirmation an import asks first: how many entries it adds, by group (OpenAPI tag, Postman folder). */
export function describeImport(kind: RequestImportKind, requests: ImportedRequest[], noun: string): string {
  const groups = new Map<string, number>();
  for (const request of requests) groups.set(request.group || "", (groups.get(request.group || "") ?? 0) + 1);
  const lines = [`Add ${requests.length} ${noun}${requests.length === 1 ? "" : "s"} from this ${KIND_LABELS[kind]}?`];
  if (groups.size > 1) {
    const sorted = [...groups].sort((a, b) => b[1] - a[1]);
    lines.push("", ...sorted.slice(0, 10).map(([group, count]) => `${group || "Other"}: ${count}`));
    if (sorted.length > 10) lines.push(`… and ${sorted.length - 10} more groups`);
  }
  return lines.join("\n");
}

export function extractImportedRequests(text: string): { kind: RequestImportKind; requests: ImportedRequest[] } {
  const result = parseRequestImport(parseDocumentText(text));
  if (result.kind === "unknown") {
    throw new Error("Unsupported file. Use a Postman collection, or an OpenAPI or AsyncAPI document (JSON or YAML).");
  }
  return result as { kind: RequestImportKind; requests: ImportedRequest[] };
}
