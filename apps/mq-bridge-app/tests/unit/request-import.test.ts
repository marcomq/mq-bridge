import { readFileSync } from "node:fs";
import { join } from "node:path";
import { describe, expect, test } from "vitest";
import { describeImport, extractImportedRequests } from "../../ui/src/lib/request-import";

const fixture = (name: string) => readFileSync(join(__dirname, "../fixtures/import-export", name), "utf8");

describe("OpenAPI", () => {
  const yaml = `
openapi: 3.0.3
servers:
  - url: https://{region}.api.example/v2
    variables:
      region: { default: eu }
paths:
  /pets/{petId}:
    parameters:
      - { name: petId, in: path, required: true, schema: { type: integer, example: 7 } }
    put:
      tags: [pets]
      operationId: updatePet
      parameters:
        - { name: dryRun, in: query, schema: { type: boolean, default: true } }
        - { name: X-Trace, in: header, required: true, schema: { type: string } }
      requestBody:
        $ref: "#/components/requestBodies/Pet"
components:
  requestBodies:
    Pet:
      content:
        application/json:
          schema: { $ref: "#/components/schemas/Pet" }
  schemas:
    Pet:
      type: object
      properties:
        name: { type: string, example: Rex }
        tags: { type: array, items: { type: string } }
        owner: { $ref: "#/components/schemas/Owner" }
    Owner:
      type: object
      properties:
        id: { type: integer }
`;

  test("reads YAML, resolves servers, $refs and parameters, and builds a sample body", () => {
    const { kind, requests } = extractImportedRequests(yaml);
    expect(kind).toBe("openapi");
    expect(requests).toEqual([
      {
        name: "updatePet",
        group: "pets",
        endpoint_type: "http",
        method: "PUT",
        url: "https://eu.api.example/v2/pets/7?dryRun=true",
        request_fields: { url: "https://eu.api.example/v2/pets/7?dryRun=true" },
        headers: [
          { key: "Content-Type", value: "application/json", enabled: true },
          { key: "X-Trace", value: "", enabled: true },
        ],
        payload: JSON.stringify({ name: "Rex", tags: [""], owner: { id: 0 } }, null, 2),
      },
    ]);
  });

  test("puts a relative server under localhost instead of an undefined variable", () => {
    const [request] = extractImportedRequests(fixture("openapi.sample.json").replace("https://openapi.example", "/api")).requests;
    expect(request.url).toBe("http://localhost/api/orders");
  });

  test("an absolute server becomes the request URL", () => {
    const [request] = extractImportedRequests(fixture("openapi.sample.json")).requests;
    expect(request).toMatchObject({ name: "Create order", method: "POST", url: "https://openapi.example/orders" });
  });

  test("Swagger 2: host, basePath, schemes and a body parameter", () => {
    const { requests } = extractImportedRequests(JSON.stringify({
      swagger: "2.0",
      host: "petstore.example",
      basePath: "/v1",
      schemes: ["http"],
      consumes: ["application/json"],
      paths: {
        "/pets": {
          post: {
            summary: "Add pet",
            parameters: [{ in: "body", name: "body", schema: { type: "object", properties: { name: { type: "string", example: "Rex" } } } }],
          },
        },
      },
    }));
    expect(requests[0]).toMatchObject({ name: "Add pet", url: "http://petstore.example/v1/pets", payload: JSON.stringify({ name: "Rex" }, null, 2) });
    expect(requests[0].headers).toEqual([{ key: "Content-Type", value: "application/json", enabled: true }]);
  });
});

describe("AsyncAPI", () => {
  test("a 2.x MQTT channel becomes an MQTT topic, not an HTTP POST", () => {
    const { kind, requests } = extractImportedRequests(fixture("asyncapi.sample.json"));
    expect(kind).toBe("asyncapi");
    expect(requests[0]).toMatchObject({
      name: "Publish order created",
      endpoint_type: "mqtt",
      request_fields: { url: "mqtt://broker.local:1883", topic: "orders/created" },
      payload: JSON.stringify({ id: 42 }, null, 2),
    });
  });

  test("a 3.x Kafka operation resolves its channel, message and server", () => {
    const { requests } = extractImportedRequests(`
asyncapi: 3.0.0
servers:
  prod: { host: "kafka.example:9092", protocol: kafka }
channels:
  orders:
    address: orders.created
    messages:
      created: { $ref: "#/components/messages/Created" }
operations:
  sendOrder:
    action: send
    channel: { $ref: "#/channels/orders" }
components:
  messages:
    Created:
      payload: { type: object, properties: { id: { type: integer, example: 1 } } }
`);
    expect(requests[0]).toMatchObject({
      name: "sendOrder",
      endpoint_type: "kafka",
      request_fields: { url: "kafka.example:9092", topic: "orders.created" },
      payload: JSON.stringify({ id: 1 }, null, 2),
    });
  });
});

describe("Postman", () => {
  test("collection variables are filled in, unknown ones become env references, form bodies are encoded", () => {
    const { requests } = extractImportedRequests(JSON.stringify({
      info: { schema: "https://schema.getpostman.com/json/collection/v2.1.0/collection.json" },
      variable: [{ key: "host", value: "https://api.example" }],
      item: [{
        name: "Login",
        request: {
          method: "post",
          url: { raw: "{{host}}/login?token={{token}}" },
          body: { mode: "urlencoded", urlencoded: [{ key: "user", value: "a b" }, { key: "off", value: "x", disabled: true }] },
        },
      }],
    }));
    expect(requests[0]).toMatchObject({
      method: "POST",
      url: "https://api.example/login?token=${token}",
      payload: "user=a+b",
      headers: [{ key: "Content-Type", value: "application/x-www-form-urlencoded", enabled: true }],
    });
  });
});

test("an unknown document says which formats are supported", () => {
  expect(() => extractImportedRequests("just: yaml")).toThrow(/Postman collection, or an OpenAPI or AsyncAPI document/);
});

test("kafka-secure asks for TLS, which a Kafka URL cannot say", () => {
  const { requests } = extractImportedRequests(`
asyncapi: 2.6.0
servers: { prod: { url: "kafka.example:9093", protocol: kafka-secure } }
channels: { orders: { publish: { message: { payload: { type: string } } } } }
`);
  expect(requests[0]).toMatchObject({ endpoint_type: "kafka", tls: true, request_fields: { url: "kafka.example:9093", topic: "orders" } });
});

test("the import confirmation counts entries by group", () => {
  const requests = ["pets", "pets", "store", ""].map((group) => ({ name: "x", payload: "", headers: [], group }));
  expect(describeImport("openapi", requests, "publisher")).toBe(
    "Add 4 publishers from this OpenAPI document?\n\npets: 2\nstore: 1\nOther: 1",
  );
  expect(describeImport("postman", requests.slice(0, 1), "publisher")).toBe("Add 1 publisher from this Postman collection?");
});
