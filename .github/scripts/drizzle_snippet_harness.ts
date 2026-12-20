import {
  generateDrizzleJson,
  generateMigration,
} from "drizzle-kit/api-postgres";

const before = await generateDrizzleJson({});
const after = await generateDrizzleJson({ docsTable });
const statements = await generateMigration(before, after);
const indexes = statements.filter((statement) =>
  /^CREATE (UNIQUE )?INDEX/i.test(statement),
);
if (indexes.length !== 1 || !indexes[0].includes("USING paradedb")) {
  throw new Error("Expected one ParadeDB index from the documented table");
}
await client.unsafe(indexes[0]);
const valid = await client`
  SELECT indexrelid FROM pg_index i
  JOIN pg_class c ON c.oid = i.indexrelid
  JOIN pg_am a ON a.oid = c.relam
  WHERE a.amname = 'paradedb' AND i.indrelid = ${tableName}::regclass
    AND i.indisvalid AND i.indisready`;
if (valid.length !== 1) throw new Error("Missing or invalid index");
