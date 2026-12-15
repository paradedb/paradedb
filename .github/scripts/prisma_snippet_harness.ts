import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { client, db } from "./db.ts";

const [, , scripts, ...examples] = process.argv;

function fixture(...files: string[]) {
  execFileSync(
    "psql",
    [
      "-X",
      "-q",
      "-v",
      "ON_ERROR_STOP=1",
      ...files.flatMap((file) => ["-f", `${scripts}/${file}.sql`]),
    ],
    { stdio: ["ignore", "ignore", "inherit"] },
  );
}

try {
  for (const suffix of ["001", "013"]) {
    fixture(
      `verify/sql/reference__filtering-and-sorting__filtering__external-indexes__fence-${suffix}`,
    );
  }
  for (const file of examples) {
    console.log(`Testing ${file}`);
    const source = readFileSync(file, "utf8");
    const files = ["bootstrap_code_snippet_tables"];
    if (!source.includes("indexing.createIndexSql(")) {
      files.push("create_code_snippet_indexes");
    }
    if (file.includes("__synonyms__")) {
      const setup = file.includes("__getting-started__group-001")
        ? "-drop"
        : file.includes("__getting-started__group-002")
          ? "-table"
          : "";
      files.push("verify/fixtures/synonyms" + setup);
    }
    if (file.includes("__chunked-search__")) {
      const setup = file.includes("__group-001")
        ? "-drop"
        : file.includes("__group-002")
          ? "-table"
          : "";
      files.push("verify/fixtures/chunks" + setup);
    }
    fixture(...files);
    await import("./" + file);
  }
  console.log(`Prisma passed: ${examples.length}`);
} finally {
  await db.close();
  await client.end();
}
