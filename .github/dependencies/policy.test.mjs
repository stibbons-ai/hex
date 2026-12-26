import { expect, test } from "bun:test";
import { audit, requirements, sparsePath } from "./policy.mjs";

const cutoff = Date.parse("2026-12-19T00:00:00Z");
const release = (vers, extra) => ({ vers, pubtime: new Date(cutoff).toISOString(), yanked: false, ...extra });
const index = [release("1.9.9"), release("1.10.0", { rust_version: "1.999" }),
  release("2.0.0", { pubtime: new Date(cutoff + 1000).toISOString() }),
  release("3.0.0-beta.1"), release("4.0.0", { yanked: true })];

test("transitive locks include the boundary but reject recent and unknown versions", () => {
  const errors = audit("demo", new Set(["1.10.0", "2.0.0", "5.0.0"]), [], index, cutoff);
  expect(errors).toHaveLength(2);
  expect(errors.join()).toContain("2.0.0");
  expect(errors.join()).toContain("5.0.0");
  expect(() => audit("demo", new Set(["1"]), [], [{}], cutoff)).toThrow();
});

test("highest stable non-yanked full minimum regardless of MSRV", () => {
  const check = (v, releases = index) => audit("demo", new Set(), [["Cargo.toml", v]], releases, cutoff);
  for (const v of ["1", "1.10", "=1.10.0", "^1.10.0", "1.9.9", "2.0.0", undefined]) {
    expect(check(v)[0]).toContain("expected 1.10.0");
  }
  expect(check("1.10.0")).toEqual([]);
  expect(check("2.0.0", index.slice(2))[0]).toContain("no eligible");
  expect(check("1.2.3", [release("1.2.3+build")])).toEqual([]);
});

test("moved declarations survive; changed features, inherited aliases and target tables count", () => {
  const root = "spike/Cargo.toml", member = "spike/member/Cargo.toml";
  const shared = { workspace: { dependencies: { alias: { package: "demo", version: "1" } } } };
  const deps = { legacy: "1", local: { path: "../local" }, feature: { version: "1" } };
  const old = new Map([[root, shared], ["old/Cargo.toml", { dependencies: deps }]]);
  const current = new Map([[root, shared], [member, {
    dependencies: { ...deps, alias: { workspace: true }, feature: { version: "1", features: ["std"] } },
    target: { unix: { "build-dependencies": { build: "2" } } }, "dev-dependencies": { dev: "3" },
  }]]);
  expect(Object.fromEntries(requirements(current, old, new Map([[member, "old/Cargo.toml"]])))).toEqual({
    demo: [[member, "1"]], feature: [[member, "1"]], build: [[member, "2"]], dev: [[member, "3"]],
  });
});

test("switching workspaces rechecks inherited minima", () => {
  const member = "inner/Cargo.toml", dependencies = { demo: { workspace: true } };
  const old = new Map([[member, { dependencies }], ["Cargo.toml", { workspace: { dependencies: { demo: "1" } } }]]);
  const current = new Map(old);
  current.set(member, { dependencies, package: { workspace: "../other" } });
  expect(() => requirements(current, old)).toThrow();
  current.set("other/Cargo.toml", { workspace: { dependencies: { demo: "2" } } });
  expect(requirements(current, old).get("demo")).toEqual([[member, "2"], ["other/Cargo.toml", "2"]]);
});

test("sparse index path is confined to crate names", () => {
  expect(["a", "ab", "Syn", "serde"].map(sparsePath)).toEqual(["1/a", "2/ab", "3/s/syn", "se/rd/serde"]);
  expect(() => sparsePath("../bad")).toThrow();
});
