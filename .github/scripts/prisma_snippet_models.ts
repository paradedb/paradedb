import { indexing } from "@paradedb/prisma-paradedb";
import {
  int4Column,
  int8BigIntColumn,
  rawColumn,
  textColumn,
} from "@prisma/orm-postgres/adapter/column-types";
import { field, model, sql } from "@prisma/orm-postgres/contract-builder";

// Models for reference examples outside the tutorial contract.
export const GeoItem = model("GeoItem", {
  fields: {
    id: field.column(int8BigIntColumn),
    description: field.column(textColumn),
    location: field.column(rawColumn(sql`point`)),
  },
}).sql({ table: "mock_items_geo" });

export const PathItem = model("PathItem", {
  fields: {
    id: field.column(int4Column),
    description: field.column(textColumn),
    path: field.column(rawColumn(sql`ltree`)),
  },
}).sql({ table: "mock_items_paths" });

export const Order = model("Order", {
  fields: {
    order_id: field.column(int4Column),
    product_id: field.column(int4Column),
    customer_name: field.column(textColumn),
  },
}).sql({ table: "orders" });

export const DocumentChunk = model("DocumentChunk", {
  fields: {
    id: field.column(int8BigIntColumn).id(),
    document_id: field.column(int8BigIntColumn).optional(),
    embedding: field.column(indexing.vector({ dimensions: 3 })),
  },
}).sql({ table: "document_chunks" });
