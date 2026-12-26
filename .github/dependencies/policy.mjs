// bun .github/dependencies/policy.mjs [base [head]] — omit base for locks only.
import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { dirname, join, relative } from "node:path";
import { isDeepStrictEqual } from "node:util";

const cratesIO = "registry+https://github.com/rust-lang/crates.io-index";
const git = (...args) => execFileSync("git", args, { encoding: "utf8", maxBuffer: 16 << 20 });
const paths = (...args) => git(...args).split("\0").slice(0, -1);
// pull_request_target must never check out the PR or follow its symlinks.
const read = (rev, path) => Bun.TOML.parse(rev ? git("cat-file", "blob", `${rev}:${path}`) : readFileSync(path, "utf8"));
const files = (rev) => rev ? paths("ls-tree", "-rz", "--name-only", rev) :
  paths("ls-files", "-z", "--cached", "--others", "--exclude-standard");
const manifests = (list, rev) => new Map(list.filter(p => /(^|\/)Cargo\.toml$/.test(p)).map(p => [p, read(rev, p)]));

export function sparsePath(crate) {
  if (!/^[a-zA-Z0-9_-]+$/.test(crate)) throw Error(`Invalid crate name: ${crate}`);
  const name = crate.toLowerCase();
  if (name.length <= 2) return `${name.length}/${name}`;
  if (name.length === 3) return `3/${name[0]}/${name}`;
  return `${name.slice(0, 2)}/${name.slice(2, 4)}/${name}`;
}

export function audit(name, locked, changed, releases, cutoff) {
  const missing = new Set(locked);
  let latest;
  for (const { vers, pubtime, yanked } of releases) {
    const time = Date.parse(pubtime);
    if (!Number.isFinite(time)) throw Error(`Missing publication time for ${vers}`);
    if (time > cutoff) continue;
    missing.delete(vers);
    const core = vers.split("+", 1)[0];
    if (changed.length && yanked === false && /^\d+\.\d+\.\d+$/.test(core) &&
        (!latest || Bun.semver.order(core, latest) > 0)) latest = core;
  }
  const errors = Array.from(missing, v => `${name} ${v}: locked release too recent or missing from crates.io`);
  for (const [path, version] of changed) {
    if (!latest || version !== latest) {
      errors.push(`${path}: ${name} ${version}: ${latest ? `expected ${latest}` : "no eligible stable release"}`);
    }
  }
  return errors;
}

function* tables(manifest) {
  for (const [target, section] of [["", manifest], ...Object.entries(manifest.target ?? {})]) {
    for (const kind of ["dependencies", "dev-dependencies", "build-dependencies"]) {
      yield [`${kind}:${target}`, section[kind] ?? {}];
    }
  }
  yield ["workspace", manifest.workspace?.dependencies ?? {}];
}

function workspace(path, manifests) {
  const explicit = manifests.get(path)?.package?.workspace;
  if (explicit) return join(dirname(path), explicit, "Cargo.toml");
  for (let dir = dirname(path); ; dir = dirname(dir)) {
    const root = join(dir, "Cargo.toml");
    const config = manifests.get(root)?.workspace;
    if (config) {
      const member = relative(dir, dirname(path));
      if (member && config.exclude?.some(pattern => new Bun.Glob(`${pattern}{,/**}`).match(member))) return;
      return root;
    }
    if (dir === ".") return;
  }
}

export function requirements(current, previous, moves = new Map()) {
  const changed = new Map();
  for (const [path, manifest] of current) {
    const original = moves.get(path) ?? path;
    const old = new Map(tables(previous.get(original) ?? {}));
    for (const [key, deps] of tables(manifest)) {
      for (const [alias, declaration] of Object.entries(deps)) {
        const root = declaration.workspace && workspace(path, current);
        if (isDeepStrictEqual(old.get(key)?.[alias], declaration) &&
            (!declaration.workspace || (moves.get(root) ?? root) === workspace(original, previous))) continue;
        const spec = declaration.workspace ? current.get(root)?.workspace?.dependencies?.[alias] : declaration;
        if (!spec) throw Error(`${path}: cannot resolve ${alias}`);
        if (spec.path || spec.git || (spec.registry && spec.registry !== "crates-io")) continue;
        const name = spec.package ?? alias;
        if (!changed.has(name)) changed.set(name, []);
        changed.get(name).push([path, typeof spec === "string" ? spec : spec.version]);
      }
    }
  }
  return changed;
}

async function main(base, head) {
  const current = files(head);
  if (!current.includes(".cargo/config.toml")) throw Error("Missing .cargo/config.toml; update your branch from main");
  if (read(head, ".cargo/config.toml").registry["global-min-publish-age"] !== "7 days") {
    throw Error("Expected a seven-day Cargo cooldown");
  }
  const cutoff = Date.now() - 7 * 86400000;
  const packages = manifests(current, head);
  const locked = new Map();
  const locks = current.filter(p => /(^|\/)Cargo\.lock$/.test(p));
  for (const path of packages.keys()) {
    const root = workspace(path, packages) ?? path;
    const lock = join(dirname(root), "Cargo.lock");
    if (!locks.includes(lock)) throw Error(`${path}: missing ${lock}`);
  }
  for (const path of locks) {
    for (const pkg of read(head, path).package) {
      if (!pkg.source) continue;
      if (pkg.source !== cratesIO) {
        console.warn(`not checked: ${pkg.name} ${pkg.version} (non-crates.io source)`);
        continue;
      }
      if (!locked.has(pkg.name)) locked.set(pkg.name, new Set());
      locked.get(pkg.name).add(pkg.version);
    }
  }
  let changed = new Map();
  if (base) {
    const diff = paths("diff", "-M", "--diff-filter=R", "--name-status", "-z", base, ...(head ? [head] : []),
      "--", "Cargo.toml", "**/Cargo.toml");
    const moves = new Map();
    for (let i = 0; i < diff.length; i += 3) moves.set(diff[i + 2], diff[i + 1]);
    changed = requirements(packages, manifests(files(base), base), moves);
  }
  const names = new Set([...locked.keys(), ...changed.keys()]);
  console.log(`${locks.length} locks, ${names.size} crates, ${changed.size} changed direct crates; cutoff ${new Date(cutoff).toISOString()}`);
  const queue = names.values();
  const errors = [];
  async function worker() {
    for (const name of queue) {
      try {
        const response = await fetch(`https://index.crates.io/${sparsePath(name)}`, { signal: AbortSignal.timeout(20000) });
        if (!response.ok) throw Error(`HTTP ${response.status}`);
        const releases = (await response.text()).trim().split("\n").map(line => JSON.parse(line));
        errors.push(...audit(name, locked.get(name), changed.get(name) ?? [], releases, cutoff));
      } catch (error) {
        errors.push(`${name}: cannot verify crates.io index: ${error.message}`);
      }
    }
  }
  await Promise.all(Array.from({ length: 8 }, worker));
  if (errors.length) {
    console.error(errors.sort().join("\n"));
    process.exitCode = 1;
  }
}

if (import.meta.main) await main(...process.argv.slice(2));
