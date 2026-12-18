// Licence gate for the Rust workspace (README "Licences"). Fails unless every external package
// in the root Cargo.lock has an allowed licence and THIRD_PARTY_NOTICES lists exactly those
// packages, with the same versions and licences, in its "Packages: Cargo.lock" section.
// It checks the package list, not the reproduced licence texts. Node built-ins only.
//
//   node tools/licences/gate.mjs        (from the repository root; runs `cargo metadata --locked`)

import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

/** SPDX identifiers compatible with distributing hex under MIT. */
export const ALLOWED = new Set([
  "0BSD",
  "Apache-2.0",
  "Apache-2.0 WITH LLVM-exception",
  "BSD-2-Clause",
  "BSD-3-Clause",
  "BSL-1.0",
  "ISC",
  "MIT",
  "MIT-0",
  "Unicode-3.0",
  "Unlicense",
  "Zlib",
]);

/** The SPDX expression as listed in the notices: the legacy "A/B" form becomes "A OR B". */
export const normalize = (licence) => licence.split("/").map((s) => s.trim()).join(" OR ");

/** Whether an SPDX expression (OR, AND, WITH, parentheses) can be satisfied with ALLOWED licences. */
export function allowed(expression) {
  const tokens = normalize(expression).match(/\(|\)|[^\s()]+/g) ?? [];
  let i = 0;
  const term = () => {
    if (tokens[i] === "(") {
      i++;
      const value = or();
      if (tokens[i++] !== ")") throw new Error(`unbalanced licence expression: ${expression}`);
      return value;
    }
    let id = tokens[i++];
    if (id === undefined || ["AND", "OR", "WITH", ")"].includes(id)) {
      throw new Error(`malformed licence expression: ${expression}`);
    }
    if (tokens[i] === "WITH") id = `${id} WITH ${tokens[(i += 2) - 1]}`;
    return ALLOWED.has(id);
  };
  const and = () => {
    let value = term();
    while (tokens[i] === "AND") (i++, (value = term() && value));
    return value;
  };
  const or = () => {
    let value = and();
    while (tokens[i] === "OR") (i++, (value = and() || value));
    return value;
  };
  const value = or();
  if (i !== tokens.length) throw new Error(`malformed licence expression: ${expression}`);
  return value;
}

/** `name version` → licence, from the notices section headed "Packages: Cargo.lock". */
export function listedPackages(notices) {
  const section = notices.split(/^Packages: /m).find((s) => s.startsWith("Cargo.lock\n"));
  if (!section) throw new Error('THIRD_PARTY_NOTICES has no "Packages: Cargo.lock" section');
  const listed = new Map();
  for (const [, pkg, licence] of section.matchAll(/^(\S+ \S+)\n  Licence: (.+)$/gm)) listed.set(pkg, licence);
  return listed;
}

/** Every problem with `metadata` (cargo metadata JSON) against `notices`; empty when the gate passes. */
export function check(metadata, notices) {
  const problems = [];
  const listed = listedPackages(notices);
  const locked = new Set();
  for (const pkg of metadata.packages.filter((p) => p.source !== null)) {
    const key = `${pkg.name} ${pkg.version}`;
    locked.add(key);
    if (!pkg.license) problems.push(`${key}: no SPDX licence in its metadata`);
    else if (!allowed(pkg.license)) problems.push(`${key}: licence not allowed: ${pkg.license}`);
    if (!listed.has(key)) problems.push(`${key}: missing from THIRD_PARTY_NOTICES`);
    else if (pkg.license && listed.get(key) !== normalize(pkg.license)) {
      problems.push(`${key}: THIRD_PARTY_NOTICES lists ${listed.get(key)}, metadata says ${pkg.license}`);
    }
  }
  for (const key of listed.keys()) if (!locked.has(key)) problems.push(`${key}: listed but not in Cargo.lock`);
  return problems;
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const metadata = JSON.parse(
    execFileSync("cargo", ["metadata", "--locked", "--format-version", "1"], { maxBuffer: 64 << 20 }),
  );
  const problems = check(metadata, readFileSync("THIRD_PARTY_NOTICES", "utf8"));
  for (const problem of problems) console.error(`licence gate: ${problem}`);
  if (problems.length) process.exit(1);
  console.log(`licence gate: ${metadata.packages.filter((p) => p.source !== null).length} packages ok`);
}
