const docsIndexes: { table: string; build: (table: any) => any }[] = [];
import { drizzle as drizzlePostgres } from "drizzle-orm/postgres-js";
import postgres from "postgres";
import { indexing as paradeIndexing } from "@paradedb/drizzle-paradedb";
import {
  bigint as pgBigint,
  boolean as pgBoolean,
  customType as pgCustomType,
  jsonb as pgJsonb,
  integer as pgInteger,
  pgTable as definePgTable,
  serial as pgSerial,
  text as pgText,
  timestamp as pgTimestamp,
  varchar as pgVarchar,
} from "drizzle-orm/pg-core";

const connectionString =
  process.env.DATABASE_URL ??
  "postgres://postgres:postgres@localhost:5432/postgres";

const client = postgres(connectionString);
const db = drizzlePostgres({ client });

const int4range = pgCustomType({
  dataType() {
    return "int4range";
  },
});

function indexesFor(name: string, table: unknown) {
  return docsIndexes
    .filter((index) => index.table === name)
    .map((index) => index.build(table));
}

const mockItems = definePgTable(
  "mock_items",
  {
    id: pgInteger("id").primaryKey(),
    description: pgText("description"),
    rating: pgInteger("rating"),
    category: pgVarchar("category", { length: 255 }),
    inStock: pgBoolean("in_stock"),
    createdAt: pgTimestamp("created_at"),
    metadata: pgJsonb("metadata"),
    weightRange: int4range("weight_range"),
    embedding: paradeIndexing.vector("embedding", { dimensions: 8 }),
  },
  (table) => indexesFor("mock_items", table),
);

const orders = definePgTable("orders", {
  orderId: pgInteger("order_id").primaryKey(),
  productId: pgInteger("product_id").notNull(),
  customerName: pgVarchar("customer_name", { length: 255 }).notNull(),
});

const arrayDemo = definePgTable(
  "array_demo",
  {
    id: pgSerial("id").primaryKey(),
    categories: pgText("categories").array(),
  },
  (table) => indexesFor("array_demo", table),
);

const documentChunks = definePgTable(
  "document_chunks",
  {
    id: pgBigint("id", { mode: "bigint" }).primaryKey(),
    documentId: pgBigint("document_id", { mode: "bigint" }),
    embedding: paradeIndexing.vector("embedding", { dimensions: 3 }).notNull(),
  },
  (table) => indexesFor("document_chunks", table),
);

const synonymRule = pgCustomType({
  dataType() {
    return "pdb.synonym_rule";
  },
});

const shopSynonyms = definePgTable("shop_synonyms", {
  rule: synonymRule("rule").notNull(),
});

const synonyms = definePgTable("synonyms", {
  setName: pgText("set_name").notNull(),
  rule: synonymRule("rule").notNull(),
});

const mockItemsGeo = definePgTable("mock_items_geo", {
  id: pgInteger("id"),
  description: pgText("description"),
  location: pgCustomType({
    dataType() {
      return "point";
    },
  })("location"),
});

const mockItemsPaths = definePgTable("mock_items_paths", {
  id: pgInteger("id"),
  description: pgText("description"),
  path: pgCustomType({
    dataType() {
      return "ltree";
    },
  })("path"),
});

async function verifyDocsIndexes() {
  if (docsIndexes.length) {
    const { generateDrizzleJson, generateMigration } =
      await import("drizzle-kit/api-postgres");
    const before = await generateDrizzleJson({});
    const after = await generateDrizzleJson({
      mockItems,
      arrayDemo,
      documentChunks,
    });
    const statements = await generateMigration(before, after);
    const indexStatements = statements.filter((statement: string) =>
      /^CREATE (UNIQUE )?INDEX/i.test(statement),
    );
    if (indexStatements.length !== docsIndexes.length) {
      throw new Error(
        `Expected ${docsIndexes.length} index statements, got ${indexStatements.length}`,
      );
    }
    for (const statement of indexStatements) {
      if (!statement.includes("USING paradedb"))
        throw new Error(`Unexpected index DDL: ${statement}`);
      await client.unsafe(statement);
    }
    for (const table of new Set(docsIndexes.map((index) => index.table))) {
      const indexes =
        await client`SELECT indexrelid FROM pg_index JOIN pg_class ON oid = indexrelid JOIN pg_am ON pg_am.oid = relam WHERE amname = 'paradedb' AND indrelid = ${table}::regclass AND indisvalid AND indisready`;
      if (
        indexes.length !==
        docsIndexes.filter((index) => index.table === table).length
      )
        throw new Error(`Generated indexes on ${table} are missing or invalid`);
    }
  }
}
