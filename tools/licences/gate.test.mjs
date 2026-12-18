import assert from "node:assert/strict";
import { test } from "node:test";

import { allowed, check } from "./gate.mjs";

const notices = (...entries) =>
  "header\n\nPackages: Cargo.lock\n------------------\n\n" +
  entries.map(([pkg, licence]) => `${pkg}\n  Licence: ${licence}\n  Upstream: x\n`).join("") +
  "\nPackages: spikes/other\n----\n\nleft-pad 1.0.0\n  Licence: GPL-3.0-only\n";
const metadata = (...packages) => ({
  packages: [
    { name: "hex-server", version: "0.1.0", license: "MIT", source: null },
    ...packages.map(([name, version, license]) => ({ name, version, license, source: "registry" })),
  ],
});

test("SPDX expressions pass only when an allowed choice exists", () => {
  for (const ok of ["MIT", "MIT OR Apache-2.0", "MIT/Apache-2.0", "(MIT OR Apache-2.0) AND Unicode-3.0",
    "Apache-2.0 WITH LLVM-exception OR MIT", "GPL-3.0-only OR MIT"]) assert.ok(allowed(ok), ok);
  for (const bad of ["GPL-3.0-only", "MIT AND GPL-3.0-only", "(MIT OR Apache-2.0) AND MPL-2.0",
    "Apache-2.0 WITH Classpath-exception-2.0"]) assert.ok(!allowed(bad), bad);
  for (const malformed of ["", "MIT OR", "(MIT", "MIT Apache-2.0"]) assert.throws(() => allowed(malformed), malformed);
});

test("passes when the notices list exactly the locked packages", () => {
  const meta = metadata(["libc", "0.2.191", "MIT OR Apache-2.0"], ["filetime", "0.2.29", "MIT/Apache-2.0"]);
  assert.deepEqual(check(meta, notices(["libc 0.2.191", "MIT OR Apache-2.0"], ["filetime 0.2.29", "MIT OR Apache-2.0"])), []);
});

test("rejects a disallowed, missing or mislisted licence and a stale or missing notice", () => {
  const problems = check(
    metadata(["gpl", "1.0.0", "GPL-3.0-only"], ["nolicence", "1.0.0", null], ["libc", "0.2.192", "MIT"], ["toml", "1.0.0", "MIT"]),
    notices(["gpl 1.0.0", "GPL-3.0-only"], ["nolicence 1.0.0", "MIT"], ["libc 0.2.191", "MIT"], ["toml 1.0.0", "Apache-2.0"]),
  );
  assert.deepEqual(problems, [
    "gpl 1.0.0: licence not allowed: GPL-3.0-only",
    "nolicence 1.0.0: no SPDX licence in its metadata",
    "libc 0.2.192: missing from THIRD_PARTY_NOTICES",
    "toml 1.0.0: THIRD_PARTY_NOTICES lists Apache-2.0, metadata says MIT",
    "libc 0.2.191: listed but not in Cargo.lock",
  ]);
});

test("rejects notices without the workspace section", () => {
  assert.throws(() => check(metadata(), "Packages: crates/hex-sync\n"), /no "Packages: Cargo.lock" section/);
});
