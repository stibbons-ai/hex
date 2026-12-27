// Offline fixtures for gate.mjs: `node --test .github/self-hosted/gate.test.mjs`.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { decide, REPO } from "./gate.mjs";

const HEAD = "a".repeat(40);
const MAIN_SHA = "b".repeat(40);
const repo = { id: 1, full_name: REPO };
const fork = { id: 2, full_name: "mallory/hex" };
const daniel = { login: "dVelopment", id: 591304, type: "User" };
const reader = { login: "reader", id: 7, type: "User" };
const writer = { login: "writer", id: 8, type: "User" };
const igor = { login: "stibbons-igor-agent[bot]", id: 350647306, type: "Bot" };
const dorfl = { login: "stibbons-dorfl-agent[bot]", id: 350647359, type: "Bot" };
const otherBot = { login: "dependabot[bot]", id: 49699333, type: "Bot" };
const people = [daniel, reader, writer, igor, dorfl, otherBot];
const permissions = { dVelopment: "admin", reader: "read", writer: "write" };

function pr(over = {}) {
  return {
    number: 5,
    state: "open",
    user: daniel,
    base: { ref: "main", repo },
    head: { sha: HEAD, repo },
    ...over,
  };
}

// Fake GitHub API: users, collaborator permissions, and the current PR.
function fakeApi({ current = pr(), fail = [] } = {}) {
  const calls = [];
  const api = async (path) => {
    calls.push(path);
    if (fail.some((p) => path.includes(p))) throw new Error(`GitHub API 500 for ${path}`);
    if (path === `/repos/${REPO}/pulls/5`) return current;
    let m = path.match(/^\/users\/(.+)$/);
    if (m) {
      const u = people.find((p) => p.login === decodeURIComponent(m[1]));
      if (!u) throw new Error(`GitHub API 404 for ${path}`);
      return u;
    }
    m = path.match(new RegExp(`^/repos/${REPO}/collaborators/(.+)/permission$`));
    if (m) {
      const u = people.find((p) => p.login === decodeURIComponent(m[1]));
      if (!u) throw new Error(`GitHub API 404 for ${path}`);
      return { permission: permissions[u.login] ?? "none", user: u };
    }
    throw new Error(`unexpected ${path}`);
  };
  return { api, calls };
}

function baseEnv(GITHUB_EVENT_NAME, actor, triggering, env) {
  return {
    GITHUB_REPOSITORY: REPO,
    GITHUB_EVENT_NAME,
    GITHUB_REF: "refs/heads/main",
    GITHUB_SHA: MAIN_SHA,
    GITHUB_ACTOR: actor.login,
    GITHUB_ACTOR_ID: String(actor.id),
    GITHUB_TRIGGERING_ACTOR: triggering.login,
    SELF_HOSTED_LINUX_ENABLED: "true",
    ...env,
  };
}

function prEvent({ action = "synchronize", pull = pr(), sender = pull.user, actor = sender, triggering = actor, env = {} } = {}) {
  return {
    env: baseEnv("pull_request_target", actor, triggering, env),
    event: { action, pull_request: pull, sender, repository: repo },
  };
}

function pushEvent({ actor = daniel, triggering = actor, event = {}, env = {} } = {}) {
  return {
    env: baseEnv("push", actor, triggering, env),
    event: { ref: "refs/heads/main", after: MAIN_SHA, deleted: false, sender: actor, repository: repo, ...event },
  };
}

const run = (input, apiOpts) =>
  decide({ ...input, api: fakeApi({ current: input.event.pull_request, ...apiOpts }).api });

test("trusted human pull request runs the event's head commit", async () => {
  for (const action of ["opened", "synchronize", "reopened"]) {
    assert.deepEqual(await run(prEvent({ action })), { run: true, sha: HEAD });
  }
});

test("write collaborators can run pull requests and main pushes", async () => {
  assert.deepEqual(await run(prEvent({ pull: pr({ user: writer }) })), { run: true, sha: HEAD });
  assert.deepEqual(await run(pushEvent({ actor: writer })), { run: true, sha: MAIN_SHA });
});

test("allowlisted agent bot pull requests run", async () => {
  for (const bot of [igor, dorfl]) {
    assert.deepEqual(await run(prEvent({ pull: pr({ user: bot }) })), { run: true, sha: HEAD });
  }
});

test("trusted human re-run of a bot pull request runs", async () => {
  const input = prEvent({ pull: pr({ user: igor }), triggering: daniel });
  assert.deepEqual(await run(input), { run: true, sha: HEAD });
});

test("trusted push to main runs the pushed commit", async () => {
  assert.deepEqual(await run(pushEvent()), { run: true, sha: MAIN_SHA });
  assert.deepEqual(await run(pushEvent({ actor: igor })), { run: true, sha: MAIN_SHA });
});

test("disabled or missing switches skip everything", async () => {
  const off = ["false", "1", " true ", "", undefined];
  for (const SELF_HOSTED_LINUX_ENABLED of off) {
    for (const SELF_HOSTED_MACOS_ENABLED of off) {
      const env = { SELF_HOSTED_LINUX_ENABLED, SELF_HOSTED_MACOS_ENABLED };
      assert.equal((await run(prEvent({ env }))).run, false);
      assert.equal((await run(pushEvent({ env }))).run, false);
    }
  }
});

test("either switch activates, matching Actions' case-insensitive comparison", async () => {
  for (const value of ["true", "TRUE", "True"]) {
    for (const env of [
      { SELF_HOSTED_LINUX_ENABLED: value },
      { SELF_HOSTED_LINUX_ENABLED: undefined, SELF_HOSTED_MACOS_ENABLED: value },
      { SELF_HOSTED_LINUX_ENABLED: "false", SELF_HOSTED_MACOS_ENABLED: value },
    ]) {
      assert.equal((await run(prEvent({ env }))).run, true);
      assert.equal((await run(pushEvent({ env }))).run, true);
    }
  }
});

test("with only the macOS switch, the trust rule is unchanged", async () => {
  const env = { SELF_HOSTED_LINUX_ENABLED: undefined, SELF_HOSTED_MACOS_ENABLED: "true" };
  assert.deepEqual(await run(prEvent({ pull: pr({ user: writer }), env })), { run: true, sha: HEAD });
  assert.deepEqual(await run(prEvent({ pull: pr({ user: igor }), env })), { run: true, sha: HEAD });
  assert.deepEqual(await run(pushEvent({ env })), { run: true, sha: MAIN_SHA });
  assert.equal((await run(prEvent({ pull: pr({ head: { sha: HEAD, repo: fork } }), env }))).run, false);
  assert.equal((await run(prEvent({ pull: pr({ user: reader }), env }))).run, false);
});

test("CLI publishes only approvals, fails refusals that replace hosted checks, skips fork PRs", (t) => {
  const dir = mkdtempSync(join(tmpdir(), "self-hosted-gate-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const GITHUB_EVENT_PATH = join(dir, "event.json");
  const GITHUB_OUTPUT = join(dir, "output");
  const cli = ({ env, event }, status, log, output = "") => {
    writeFileSync(GITHUB_EVENT_PATH, JSON.stringify(event));
    writeFileSync(GITHUB_OUTPUT, "");
    const stub = `globalThis.fetch = async () => Response.json(${JSON.stringify(event.sender)})`;
    const result = spawnSync(process.execPath, ["--import", `data:text/javascript,${encodeURIComponent(stub)}`, "gate.mjs"], {
      cwd: new URL(".", import.meta.url),
      env: { ...env, GITHUB_EVENT_PATH, GITHUB_OUTPUT },
      encoding: "utf8",
    });
    assert.equal(result.status, status, result.stderr);
    assert.match(result.stdout, log);
    assert.equal(readFileSync(GITHUB_OUTPUT, "utf8"), output);
  };
  cli(pushEvent({ actor: igor, env: { GITHUB_RUN_ATTEMPT: "2" } }), 0, /approved/, `run=true\nsha=${MAIN_SHA}\nattempt=2\n`);
  cli(pushEvent({ actor: igor }), 1, /::error::.*attempt/);
  cli(pushEvent({ actor: igor, env: { GITHUB_RUN_ATTEMPT: "" } }), 1, /::error::.*attempt/);
  cli(pushEvent({ actor: otherBot, env: { SELF_HOSTED_LINUX_ENABLED: "TRUE" } }), 1, /::error::.*not trusted/);
  cli(pushEvent({ env: { SELF_HOSTED_LINUX_ENABLED: "false" } }), 0, /::notice::/);
  const macOnly = { SELF_HOSTED_LINUX_ENABLED: undefined, SELF_HOSTED_MACOS_ENABLED: "True" };
  cli(pushEvent({ actor: otherBot, env: macOnly }), 1, /::error::.*not trusted/);
  // Same-repository PRs into main skip hosted checks of enabled platforms: refusal fails.
  // (The CLI stub answers every API read with the sender, so the PR re-read refuses.)
  const readerPr = pr({ user: reader });
  cli(prEvent({ pull: readerPr }), 1, /::error::self-hosted CI skipped/);
  cli(prEvent({ pull: readerPr, env: macOnly }), 1, /::error::self-hosted CI skipped/);
  cli(prEvent({ pull: readerPr, env: { SELF_HOSTED_LINUX_ENABLED: "false" } }), 0, /::notice::/);
  const renovate = { login: "renovate[bot]", type: "Bot", id: 29139614 };
  for (const sender of [renovate, daniel]) {
    cli(prEvent({ pull: pr({ user: renovate }), sender }), 0, /::notice::.*Renovate runs hosted/);
  }
  // Forks keep every hosted check: refusal is only a notice.
  cli(prEvent({ pull: pr({ head: { sha: HEAD, repo: fork } }) }), 0, /::notice::/);
  cli(prEvent({ pull: pr({ user: reader, head: { sha: HEAD, repo: fork } }) }), 0, /::notice::/);
});

test("other repositories skip", async () => {
  assert.equal((await run(prEvent({ env: { GITHUB_REPOSITORY: "mallory/hex" } }))).run, false);
  const input = pushEvent();
  input.event.repository = fork;
  assert.equal((await run(input)).run, false);
});

test("unhandled events and pull request actions skip", async () => {
  for (const GITHUB_EVENT_NAME of ["pull_request", "workflow_dispatch", "workflow_call", "issue_comment"]) {
    assert.equal((await run(prEvent({ env: { GITHUB_EVENT_NAME } }))).run, false);
  }
  for (const action of ["edited", "labeled", "closed", "ready_for_review"]) {
    assert.equal((await run(prEvent({ action }))).run, false);
  }
});

test("pushes that are not a commit on main skip", async () => {
  assert.equal((await run(pushEvent({ env: { GITHUB_REF: "refs/heads/feature" }, event: { ref: "refs/heads/feature" } }))).run, false);
  assert.equal((await run(pushEvent({ event: { ref: "refs/tags/v1" } }))).run, false);
  assert.equal((await run(pushEvent({ event: { deleted: true } }))).run, false);
  assert.equal((await run(pushEvent({ event: { after: HEAD } }))).run, false);
});

test("fork heads, other bases and closed pull requests skip without reading the API", async () => {
  assert.equal((await run(prEvent({ env: { GITHUB_REF: "refs/heads/release" } }))).run, false);
  for (const pull of [
    pr({ head: { sha: HEAD, repo: fork } }),
    pr({ head: { sha: HEAD, repo: null } }),
    pr({ base: { ref: "main", repo: { ...repo, full_name: fork.full_name } } }),
    pr({ head: { sha: HEAD, repo: { id: 2, full_name: REPO } } }),
    pr({ base: { ref: "release", repo } }),
    pr({ state: "closed" }),
  ]) {
    const { api, calls } = fakeApi();
    assert.equal((await decide({ ...prEvent({ pull }), api })).run, false);
    assert.deepEqual(calls, []);
  }
});

test("a stale event skips: head moved, retargeted, closed or author changed", async () => {
  for (const current of [
    pr({ number: 6 }),
    pr({ head: { sha: "c".repeat(40), repo } }),
    pr({ base: { ref: "release", repo } }),
    pr({ state: "closed" }),
    pr({ head: { sha: HEAD, repo: fork } }),
    pr({ user: reader }),
  ]) {
    assert.equal((await run(prEvent(), { current })).run, false);
  }
});

test("any untrusted author, sender, actor or re-run trigger skips", async () => {
  const cases = [
    prEvent({ pull: pr({ user: reader }), sender: daniel }), // author without write
    prEvent({ sender: reader, actor: daniel }), // updater without write
    prEvent({ actor: reader, sender: daniel }), // actor without write
    prEvent({ triggering: reader }), // re-run by a reader
    prEvent({ pull: pr({ user: otherBot }) }), // bot outside the allowlist
    pushEvent({ actor: reader }),
    pushEvent({ triggering: otherBot }),
  ];
  for (const input of cases) assert.equal((await run(input)).run, false);
});

test("bot identity needs the allowlisted id, exact login and Bot type", async () => {
  const cases = [
    { ...igor, id: dorfl.id }, // swapped id
    { ...igor, login: "Stibbons-Igor-Agent[bot]" }, // case variant
    { ...igor, type: "User" }, // user posing as the bot: collaborator API says none
    { ...daniel, login: "dVelopment[bot]", type: "Bot" }, // suffix alone is not trust
    { ...daniel, type: "Organization" }, // even an admin grant cannot authorize a non-user
  ];
  for (const user of cases) {
    assert.equal((await run(prEvent({ pull: pr({ user }), sender: daniel }))).run, false);
  }
});

test("an actor whose login resolves to another id skips", async () => {
  const input = prEvent();
  input.env.GITHUB_ACTOR_ID = "42";
  assert.equal((await run(input)).run, false);
});

test("user lookup must return the exact login and a safe numeric id", async () => {
  for (const user of [{ ...daniel, login: "dvelopment" }, { ...daniel, id: 2 ** 53 }]) {
    const actor = { ...daniel, id: user.id };
    const api = async (path) => path.startsWith("/users/") ? user : { permission: "admin", user: actor };
    const input = pushEvent({ actor });
    assert.equal((await decide({ ...input, api })).run, false);
  }
});

test("collaborator answer for another user does not grant", async () => {
  const { api } = fakeApi();
  for (const user of [{ ...daniel, id: 1 }, { ...daniel, login: reader.login }]) {
    const lying = async (path) =>
      path.endsWith("/permission") ? { permission: "admin", user } : api(path);
    assert.equal((await decide({ ...prEvent(), api: lying })).run, false);
  }
});

test("malformed logins are rejected before any lookup", async () => {
  for (const login of ["../../orgs/x", "a b", "", "x".repeat(40), "dVelopment%2F"]) {
    const { api, calls } = fakeApi();
    const input = pushEvent({ triggering: { login } });
    assert.equal((await decide({ ...input, api })).run, false);
    if (login) assert.ok(!calls.some((p) => p.includes(encodeURIComponent(login))));
  }
});

test("API failures and unknown users fail closed by throwing", async () => {
  await assert.rejects(run(prEvent(), { fail: ["/pulls/5"] }));
  await assert.rejects(run(prEvent(), { fail: ["/permission"] }));
  await assert.rejects(run(pushEvent({ triggering: { login: "ghost" } })));
});

// Every platform keeps a result only while all readers agree on the variable names and on
// which events replace hosted checks (replacesHosted in gate.mjs).
test("workflows agree on the switches, the replaced events and the build and stale guards", () => {
  const workflow = (name) => readFileSync(new URL(`../workflows/${name}`, import.meta.url), "utf8");
  const SWITCHES = ["SELF_HOSTED_LINUX_ENABLED", "SELF_HOSTED_MACOS_ENABLED"];
  for (const [name, min] of [["hex-sync.yml", 3], ["self-hosted.yml", 6]]) {
    // Every vars read, so a typo that drops the _ENABLED suffix still fails.
    const vars = [...workflow(name).matchAll(/vars\.(\w+)/g)].map((m) => m[1]);
    assert.ok(vars.length >= min, `${name}: ${vars.length} enable reads`);
    for (const v of vars) assert.ok(SWITCHES.includes(v), `${name}: ${v}`);
  }
  // gate.mjs reads both from process.env; a renamed env key would skip every run.
  for (const v of SWITCHES) {
    assert.match(workflow("self-hosted.yml"), new RegExp(`^ +${v}: \\$\\{\\{ vars\\.${v} \\}\\}$`, "m"));
  }
  // Hosted checks skip exactly for enabled main pushes and same-repository PRs into main.
  const job = (file, id) => workflow(file).match(new RegExp(`^  ${id}:\\n((?:    .*\\n|\\n)*)`, "m"))?.[1];
  const hosted = (v) =>
    "    if: >-\n" +
    `      vars.${v} != 'true' || github.event_name == 'pull_request' &&\n` +
    "      (github.event.pull_request.head.repo.full_name != github.repository || github.base_ref != 'main' ||\n" +
    "       github.event.pull_request.user.login == 'renovate[bot]')\n";
  for (const [id, v, check] of [
    ["check-linux", SWITCHES[0], "check (ubuntu-latest)"],
    ["check-macos", SWITCHES[1], "check (macos-latest)"],
    ["msrv", SWITCHES[0], undefined],
  ]) {
    const body = job("hex-sync.yml", id);
    assert.ok(body?.includes(hosted(v)), `${id} if: guard changed`);
    assert.match(body, /^    needs: licences$/m);
    // Required check names (repository ruleset).
    if (check) assert.ok(body.startsWith(`    name: ${check}\n`), `${id} name changed`);
  }
  // accounts depends only on the unconditional, required licences gate:
  // a skipped job (if:, or needs: on a job the switch skips) reports success, continue-on-error
  // hides failures, and a rename leaves the ruleset waiting.
  const accounts = job("hex-sync.yml", "accounts");
  assert.ok(accounts?.startsWith("    name: accounts (${{ matrix.os }})\n"), "accounts missing or renamed");
  assert.match(accounts, /^        os: \[ubuntu-latest, macos-latest\]$/m, "accounts platforms changed");
  assert.match(accounts, /^    runs-on: \$\{\{ matrix\.os \}\}$/m, "accounts runs-on changed");
  const licences = job("hex-sync.yml", "licences");
  assert.ok(licences, "licences missing");
  assert.doesNotMatch(licences, /^    name:/m, "licences renamed");
  const policy = "bash .github/dependencies/check.sh";
  const base = "          BASE: ${{ github.event.pull_request.base.sha }}\n";
  assert.ok(licences.includes(`      - run: ${policy}\n        env:\n${base}          HEAD_SHA: \${{ github.sha }}\n`));
  const gate = job("self-hosted.yml", "gate");
  assert.ok(gate.includes("        if: steps.decide.outputs.run == 'true'\n        env:\n" + base +
    "          HEAD_SHA: ${{ steps.decide.outputs.sha }}\n        run: |\n"));
  assert.ok(gate.includes('          if [[ -n "$BASE" ]]; then\n' +
    '            GIT_TERMINAL_PROMPT=0 git fetch --no-tags --unshallow https://github.com/stibbons-ai/hex.git "$BASE" "$HEAD_SHA"\n' +
    '            BASE=$(git merge-base "$BASE" "$HEAD_SHA")\n          fi\n' +
    `          ${policy}\n`));
  for (const [id, body, runs] of [
    ["accounts", accounts, [
      "cargo build --locked -p hex-cli",
      "cargo test --locked -p hex-server --test walkthrough -- --ignored",
    ]],
    ["licences", licences, ["node --test tools/licences/gate.test.mjs", "node tools/licences/gate.mjs"]],
  ]) {
    if (id === "accounts") assert.match(body, /^    needs: licences$/m);
    else assert.doesNotMatch(body, /^    needs:/m, `${id} gained needs:`);
    // Job- and step-level conditions and softened failures.
    assert.doesNotMatch(body, /^ +(?:- )?(?:if|continue-on-error):/m, `${id} gained if: or continue-on-error:`);
    // Exact step lines, so a comment, an extra argument or a dropped flag fails.
    for (const cmd of runs) assert.ok(body.includes(`\n      - run: ${cmd}\n`), `${id} step changed: ${cmd}`);
  }
  // Each build job runs only when its switch is on, for the run attempt the gate approved.
  for (const [id, v] of [["linux", SWITCHES[0]], ["macos", SWITCHES[1]]]) {
    assert.ok(
      job("self-hosted.yml", id)?.includes(
        "    if: >-\n" +
          `      vars.${v} == 'true' && needs.gate.outputs.run == 'true' &&\n` +
          "      needs.gate.outputs.attempt != '' && needs.gate.outputs.attempt == github.run_attempt\n" +
          "    concurrency:\n",
      ),
      `${id} if: guard changed`,
    );
  }
  const stale = job("self-hosted.yml", "stale");
  assert.ok(stale, "stale job missing");
  assert.match(stale, /^    needs: \[gate, linux, macos\]$/m);
  // always() is load-bearing: linux is skipped on a stale partial re-run, which would otherwise skip stale too.
  assert.match(stale, /^    if: always\(\) && needs\.gate\.outputs\.run == 'true' && needs\.gate\.outputs\.attempt != github\.run_attempt$/m);
});

test("a malformed commit id fails closed", async () => {
  await assert.rejects(run(pushEvent({ env: { GITHUB_SHA: "main" }, event: { after: "main" } })));
  const pull = pr({ head: { sha: "HEAD", repo } });
  await assert.rejects(run(prEvent({ pull }), { current: pull }));
});
