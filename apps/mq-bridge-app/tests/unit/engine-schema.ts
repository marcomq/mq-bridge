import { readFileSync } from "node:fs";
import { join } from "node:path";
import type { Schema } from "../../ui/src/lib/forms/schema-model";
import { dropAliasBranches, forceRefOnlyEndpoints } from "../../ui/src/lib/schema-utils";

const engine = JSON.parse(readFileSync(join(__dirname, "../../../../mq-bridge.schema.json"), "utf8"));

/** The engine's checked-in schema, prepared as the consumer and publisher views prepare theirs. */
export function engineFormSchema(): Schema {
  const schema: Schema = {
    type: "object",
    properties: { endpoint: { $ref: "#/$defs/Endpoint" } },
    $defs: structuredClone(engine.$defs),
  };
  forceRefOnlyEndpoints(schema as any);
  dropAliasBranches(schema as any);
  return schema;
}
