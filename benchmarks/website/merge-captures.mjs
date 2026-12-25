import { accessSync, mkdirSync, readFileSync, symlinkSync } from "node:fs";
import { dirname, join, resolve } from "node:path";

const { workloads } = JSON.parse(
  readFileSync(new URL("./website-vs-matrix.json", import.meta.url)),
);

const parts = {
  "hn-paradedb": { paradedb: workloads },
  "hn-postgres": { postgres: workloads },
  "hn-elasticsearch": { elasticsearch: workloads },
  joins: { paradedb: ["joins"], postgres: ["joins"] },
  vector: { paradedb: ["vector", "vector-recall.json"] },
};
const sharedMetadata = [
  "paradedb-workflow-commit.txt",
  "benchmarker-commit.txt",
];

const args = process.argv.slice(2);
if (args.length !== 3) {
  throw new Error(
    "Usage: merge-captures.mjs <artifact-directory> <run-directory> <benchmark-commit>",
  );
}
const [captures, output, benchmarkCommit] = args;
const artifact = (part) =>
  resolve(captures, `website-benchmark-captures-${part}`);
const read = (part, file) =>
  readFileSync(join(artifact(part), file), "utf8").trim();
const settings = (part) =>
  new Map(
    read(part, "settings.txt")
      .split("\n")
      .map((line) => line.split("=", 2)),
  );
const commonSettings = (settings) =>
  [...settings.entries()]
    .filter(([key]) => key !== "probe" && key !== "paradedb_version")
    .sort(([first], [second]) => first.localeCompare(second));

const vectorSettings = settings("vector");
const version = vectorSettings.get("paradedb_version");
if (!version) throw new Error("Missing ParadeDB version in vector capture");
const expected = JSON.stringify(commonSettings(vectorSettings));
const links = [];

for (const [part, engines] of Object.entries(parts)) {
  if (
    read(part, "paradedb-benchmark-commit.txt") !== benchmarkCommit ||
    sharedMetadata.some((file) => read(part, file) !== read("vector", file))
  ) {
    throw new Error(`Mismatched source revisions in ${part} capture`);
  }
  const manifest = settings(part);
  if (
    JSON.stringify(commonSettings(manifest)) !== expected ||
    (engines.paradedb && manifest.get("paradedb_version") !== version)
  ) {
    throw new Error(`Mismatched benchmark settings in ${part} capture`);
  }
  for (const [engine, names] of Object.entries(engines)) {
    for (const name of names) links.push([part, join(engine, name)]);
  }
}
for (const file of [
  "settings.txt",
  "paradedb-benchmark-commit.txt",
  ...sharedMetadata,
  "pdbench-commit.txt",
  "vector-calibration.json",
]) {
  links.push(["vector", file]);
}

for (const [part, file] of links) accessSync(join(artifact(part), file));
mkdirSync(output);
for (const [part, file] of links) {
  const target = join(output, file);
  mkdirSync(dirname(target), { recursive: true });
  symlinkSync(join(artifact(part), file), target);
}
