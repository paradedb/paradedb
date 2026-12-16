import {
  int4Column,
  int8BigIntColumn,
  rawColumn,
  textColumn,
} from "@prisma/orm-postgres/adapter/column-types";
import { field, model, sql } from "@prisma/orm-postgres/contract-builder";

// Models for the tables created by the External Indexes examples.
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
