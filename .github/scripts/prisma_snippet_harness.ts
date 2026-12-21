import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { db, indexName } from "./db.ts";

const [, , scripts, ...examples] = process.argv;

try {
  for (const file of examples) {
    const fixture = `${scripts}/verify/fixtures/${file.slice(0, -3)}.sql`;
    const args = ["-Xq", "-v", "ON_ERROR_STOP=1", "-f", fixture];
    if (readFileSync(file, "utf8").includes("indexName")) {
      args.push(
        "-c",
        `ALTER INDEX search_idx RENAME TO "${indexName().replaceAll('"', '""')}"`,
      );
    }
    execFileSync("psql", args, { stdio: ["ignore", "ignore", "inherit"] });
    try {
      await import("./" + file);
      console.error(`[SUCCESS] ${file}`);
    } catch (error) {
      console.error(`[FAIL] ${file}`, error);
      process.exitCode = 1;
    }
  }
} finally {
  await db.close();
}
