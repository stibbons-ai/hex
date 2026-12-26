// Decides whether one event may run on the self-hosted Linux and macOS runners (README.md here).
// Runs on a GitHub-hosted runner from trusted main (the PR base for pull_request_target, the pushed commit for push); never reads PR code.
// Anything unexpected throws, so the workflow fails closed.
import { appendFileSync, readFileSync } from "node:fs";
import { pathToFileURL } from "node:url";

export const REPO = "stibbons-ai/hex";
const MAIN = "refs/heads/main";
const RENOVATE = "renovate[bot]";
const PR_ACTIONS = new Set(["opened", "synchronize", "reopened"]);
// GitHub App bot users, by numeric id. The collaborator API reports bots as "none".
const BOTS = new Map([
  [350647306, "stibbons-igor-agent[bot]"],
  [350647359, "stibbons-dorfl-agent[bot]"],
]);
const WRITERS = new Set(["admin", "write"]); // legacy `permission`: maintain maps to write
const SHA = /^[0-9a-f]{40}$/;
const LOGIN = /^[A-Za-z0-9](?:[A-Za-z0-9-]{0,38})(?:\[bot\])?$/;

const reject = (reason) => ({ run: false, reason });
// Either platform switch enables the gate; each build job re-checks its own switch.
const enabled = (env) =>
  [env.SELF_HOSTED_LINUX_ENABLED, env.SELF_HOSTED_MACOS_ENABLED].some((v) => v?.toLowerCase() === "true");

// hex-sync.yml skips the hosted checks of each enabled platform for exactly these events,
// so a refusal leaves them unchecked and must fail.
function replacesHosted({ env, event }) {
  if (!enabled(env) || env.GITHUB_REF !== MAIN) return false;
  if (env.GITHUB_EVENT_NAME === "push") return true;
  const pr = event.pull_request;
  return (
    env.GITHUB_EVENT_NAME === "pull_request_target" &&
    pr?.base?.ref === "main" &&
    pr.user?.login !== RENOVATE &&
    pr.head?.repo?.full_name === env.GITHUB_REPOSITORY
  );
}

// `api(path)` resolves to parsed JSON for a 2xx response and throws otherwise.
export async function decide({ env, event, api }) {
  if (env.GITHUB_REPOSITORY !== REPO || event.repository?.full_name !== REPO) {
    return reject("not stibbons-ai/hex");
  }
  if (!enabled(env)) return reject("no SELF_HOSTED_*_ENABLED switch is 'true'");
  if (env.GITHUB_REF !== MAIN) return reject("ref is not main");

  let sha;
  const people = [
    { login: env.GITHUB_ACTOR, id: env.GITHUB_ACTOR_ID },
    { login: env.GITHUB_TRIGGERING_ACTOR },
    event.sender,
  ];
  if (env.GITHUB_EVENT_NAME === "push") {
    if (event.ref !== MAIN || event.deleted || event.after !== env.GITHUB_SHA) {
      return reject("push is not a commit on main");
    }
    sha = event.after;
  } else if (env.GITHUB_EVENT_NAME === "pull_request_target") {
    const pr = event.pull_request;
    if (!PR_ACTIONS.has(event.action)) return reject("pull request action not handled");
    if (!samePr(pr)) return reject("pull request is not an open same-repository branch into main");
    if (pr.user?.login === RENOVATE) return reject("Renovate runs hosted");
    // Re-read: the event may be stale (re-run, later push, retarget, close).
    const now = await api(`/repos/${REPO}/pulls/${pr.number}`);
    if (!samePr(now) || now.number !== pr.number || now.head.sha !== pr.head.sha || now.user?.id !== pr.user?.id) {
      return reject("pull request changed since the event");
    }
    sha = pr.head.sha;
    people.push(pr.user);
  } else {
    return reject("event not handled");
  }
  if (!SHA.test(sha ?? "")) throw new Error("commit is not a full SHA");

  for (const person of people) {
    if (!(await trusted(person, api))) return reject("an actor, sender or author is not trusted");
  }
  return { run: true, sha };
}

function samePr(pr) {
  return (
    pr?.state === "open" &&
    pr.base?.ref === "main" &&
    pr.base.repo?.full_name === REPO &&
    pr.head?.repo?.full_name === REPO &&
    pr.head.repo.id === pr.base.repo.id
  );
}

// `person`: { login, id?, type? }; ids may be strings (env) or numbers (payload).
async function trusted(person, api) {
  const login = person?.login;
  if (typeof login !== "string" || !LOGIN.test(login)) return false;
  let id = person.id == null || person.id === "" ? undefined : Number(person.id);
  let type = person.type;
  if (type === undefined || id === undefined) {
    const user = await api(`/users/${encodeURIComponent(login)}`);
    if (user.login !== login || (id !== undefined && user.id !== id)) return false;
    ({ id, type } = user);
  }
  if (!Number.isSafeInteger(id)) return false;
  if (type === "Bot") return BOTS.get(id) === login;
  if (type !== "User") return false;
  const grant = await api(`/repos/${REPO}/collaborators/${encodeURIComponent(login)}/permission`);
  return grant.user?.id === id && grant.user.login === login && WRITERS.has(grant.permission);
}

function githubApi(token) {
  return async (path) => {
    const res = await fetch(`https://api.github.com${path}`, {
      headers: {
        accept: "application/vnd.github+json",
        authorization: `Bearer ${token}`,
        "x-github-api-version": "2022-11-28",
      },
      signal: AbortSignal.timeout(30_000),
    });
    if (!res.ok) throw new Error(`GitHub API ${res.status} for ${path}`);
    return res.json();
  };
}

if (import.meta.url === pathToFileURL(process.argv[1]).href) {
  const env = process.env;
  const event = JSON.parse(readFileSync(env.GITHUB_EVENT_PATH, "utf8"));
  const decision = await decide({ env, event, api: githubApi(env.GITHUB_TOKEN) });
  if (decision.run) {
    const attempt = env.GITHUB_RUN_ATTEMPT;
    if (!/^[1-9][0-9]*$/.test(attempt ?? "")) {
      console.log("::error::self-hosted CI skipped: invalid run attempt");
      process.exit(1);
    }
    appendFileSync(env.GITHUB_OUTPUT, `run=true\nsha=${decision.sha}\nattempt=${attempt}\n`);
    console.log(`self-hosted CI run approved for ${decision.sha}`);
  } else {
    // Fixed strings only: no payload text reaches the log (workflow-command injection).
    const failed = replacesHosted({ env, event });
    console.log(`::${failed ? "error" : "notice"}::self-hosted CI skipped: ${decision.reason}`);
    if (failed) process.exitCode = 1;
  }
}
