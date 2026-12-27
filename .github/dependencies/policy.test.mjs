import { expect, test } from "bun:test";
import { execFileSync, spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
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

test("Renovate uses the workspace MSRV", () => {
  const root = Bun.TOML.parse(readFileSync("Cargo.toml", "utf8"));
  expect(JSON.parse(readFileSync("renovate.json", "utf8")).constraints.rust).toBe(root.workspace.package["rust-version"]);
});

test("CLI checks nested locks on pushes and changed minima only on PRs", () => {
  const cwd = mkdtempSync(join(tmpdir(), "cargo-policy-"));
  const write = (path, text) => writeFileSync(join(cwd, path), text);
  const git = (...args) => execFileSync("git", args, { cwd, encoding: "utf8" }).trim();
  const tree = () => {
    git("add", "-A");
    return git("write-tree");
  };
  const check = (status, message, ...args) => {
    const result = spawnSync(process.execPath, ["--preload", "./index.mjs", join(import.meta.dir, "policy.mjs"), ...args],
      { cwd, encoding: "utf8" });
    expect(result.stderr + result.stdout).toContain(message);
    expect(result.status).toBe(status);
  };
  try {
    git("init", "-q");
    mkdirSync(join(cwd, ".cargo"));
    write(".cargo/config.toml", '[registry]\nglobal-min-publish-age = "7 days"');
    write("Cargo.toml", '[workspace]\nexclude = ["spikes"]');
    write("Cargo.lock", '[[package]]\nname = "remote"\nversion = "1.0.0"\nsource = "git+https://example.org/repo"');
    const registry = time => write("index.mjs", `Date.now = () => ${time};
      globalThis.fetch = async () => new Response(${JSON.stringify(index.map(r => JSON.stringify(r)).join("\n"))});`);
    registry(cutoff + 7 * 86400000);
    const base = tree();
    check(0, "not checked: remote 1.0.0", "", base);
    mkdirSync(join(cwd, "spikes/new"), { recursive: true });
    write("spikes/new/Cargo.toml", '[package]\nname = "new"\n[dependencies]\ndemo = "1.9.9"');
    check(1, "spikes/new/Cargo.lock");
    const lock = version => write("spikes/new/Cargo.lock",
      `[[package]]\nname = "demo"\nversion = "${version}"\nsource = "registry+https://github.com/rust-lang/crates.io-index"`);
    lock("1.9.9");
    check(1, "expected 1.10.0", base, tree());
    const manifest = '[package]\nname = "new"\n[dependencies]\ndemo = "1.10.0"';
    write("spikes/new/Cargo.toml", manifest);
    lock("1.10.0");
    const approved = tree();
    check(0, "1 changed direct crates", base, approved);
    registry(cutoff + 7 * 86400000 + 1000);
    check(0, "0 changed direct crates", "", approved);
    check(1, "expected 2.0.0", base, approved);
    git("mv", "spikes/new", "spikes/moved");
    check(0, "0 changed direct crates", approved, tree());
    registry(cutoff + 7 * 86400000);
    git("mv", "spikes/moved", "spikes/new");
    lock("2.0.0");
    check(1, "locked release too recent", "", tree());
    write("index.mjs", "globalThis.fetch = async () => new Response(null, {status: 503});");
    check(1, "HTTP 503", "", approved);
    write(".cargo/config.toml", '[registry]\nglobal-min-publish-age = "1 day"');
    check(1, "seven-day Cargo cooldown");
  } finally {
    rmSync(cwd, { recursive: true, force: true });
  }
}, 60_000);
