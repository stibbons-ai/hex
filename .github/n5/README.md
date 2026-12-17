# N5 Linux CI

[`n5-hex.yml`](../workflows/n5-hex.yml) runs Linux checks for trusted work on a self-hosted,
disposable runner VM (labels `self-hosted, linux, x64, stibbons-linux`, one job per VM). The
hosted [`hex-sync.yml`](../workflows/hex-sync.yml) still runs on every pull request, including
the required `check (ubuntu-latest)`, `check (macos-latest)` and `msrv`; macOS stays hosted.

## What runs where

| Event | Hosted (`hex-sync.yml`) | N5 (`n5-linux`) |
| --- | --- | --- |
| Pull request into `main` | all checks, unchanged | additionally, if trusted |
| Push to `main`, `N5_ENABLED` off | all checks | none |
| Push to `main`, `N5_ENABLED` on | `check (macos-latest)`, `n5-gate` | stable checks and MSRV |

`n5-linux` runs `cargo fmt --check`, clippy and tests on stable, then `cargo test --locked` on
Rust 1.100.1, for `crates/hex-sync`.

## Trust rule

A hosted `gate` job runs [`gate.mjs`](gate.mjs) from the trusted commit (the base for
`pull_request_target`, the pushed commit for `push`); it never checks out pull request code and
has a read-only token. It approves one exact commit only when all hold, else `n5-linux` is
skipped. Any API error or refused enabled push to `main` fails the gate; a refused PR gets a notice.

- Repository `stibbons-ai/hex`, ref `main`, repository variable `N5_ENABLED` is `true`
  (case-insensitive, like Actions).
- `push`: a commit (not a deletion) on `main`. `pull_request_target`: actions `opened`,
  `synchronize` or `reopened`, the pull request is open, targets `main`, its head is a branch of
  this repository (no forks), and a fresh API read shows the same head commit, base and author.
- Every one of the pull request author, event sender, `github.actor` and
  `github.triggering_actor` (re-runs) is trusted: a user whose collaborator permission is
  `admin` or `write` (maintain counts as write), or one of the GitHub App bots
  `stibbons-igor-agent[bot]` (id 350647306) and `stibbons-dorfl-agent[bot]` (id 350647359),
  matched by type `Bot`, numeric id and exact login. Titles, author association and login
  suffixes are never trusted.

`n5-linux` checks `N5_ENABLED` again and requires approval from the current run attempt.
A partial retry that reuses the gate's approval skips `n5-linux`, and `n5-stale` fails the run.
Use **Re-run all jobs** to retry N5 so the gate checks trust and PR freshness again.

`n5-linux` requests `permissions: {}`, passes no repository secrets and uses no cache action.
It fetches the approved SHA anonymously from the public repository, checks it out detached and
verifies `HEAD`. The x86-64 GNU/Linux image needs Bash, Git, curl, CA certificates, sha256sum
and a C linker (`cc`). The job prefers rustup in `~/.cargo/bin` or on PATH; otherwise it checks
the pinned rustup-init 1.29.4 SHA-256 before execution. Toolchain installs disable self-update
and rely on TLS and rustup manifest hashes, not an independent signature check.

## Operator rollout

1. Merge this workflow with `N5_ENABLED` unset: `gate` is skipped, nothing reaches N5.
2. Point the runner group's allowed workflows at
   `stibbons-ai/hex/.github/workflows/n5-hex.yml@refs/heads/main` (replacing `hex-sync.yml`),
   allow public repositories and public jobs, and make the runner controller provision for
   this workflow's `push` and `pull_request_target` runs.
3. Verify the group restriction and disposable VM policy before setting the repository Actions
   variable `N5_ENABLED` to `true`. Open a writer PR with a harmless comment change in `gate.mjs`
   and exercise each allowlisted App as PR author and updater. Save the run links. Confirm all
   three required hosted checks still run and `n5-linux` passes for the approved PR head SHA.
4. Save the `gate` checkout and `Verify trusted gate commit` logs: both SHAs must match the
   event's main commit, not the PR head. Inspect both jobs' **Set up job → GITHUB_TOKEN Permissions**:
   only contents and pull requests read on `gate`, neither on `n5-linux` (implicit metadata
   read may appear); no write or OIDC grants. Disable on any mismatch.
5. Check a fork or read-only PR gets an "N5 skipped" notice and no N5 execution. After the next
   merge verify `n5-linux` passes on the pushed SHA and macOS stays hosted.
6. Update the same trusted PR while its `n5-linux` job is running. Verify the next approved
   job cancels the previous one and passes on the new SHA. Check two consecutive `main`
   pushes each get a result, even if the first is still queued when the second arrives.
   On an approved run where `n5-linux` failed, choose **Re-run failed jobs**. Confirm that
   `n5-linux` skips without starting a VM and `n5-stale` fails the run.

## Disable

Delete `N5_ENABLED` or set it to `false`. New runs then skip `gate` and `n5-linux`,
and main pushes run Linux and MSRV on hosted runners again. Cancel any queued `n5-linux` job.
Stopping the runner controller alone leaves `n5-linux` queued and main without a Linux result.

## Limits

- A trusted writer can push a branch and open a pull request whose code runs on N5. Isolation
  relies on the disposable VM and its network rules, not on this gate.
- `pull_request_target` shares `main`'s Actions cache scope. Code with access to the runner
  runtime token could write poisoned entries that outlive `N5_ENABLED`. No current workflow
  saves or restores Actions caches, even after rollback. Hosted builds pay for cold dependency
  downloads and compilation. Do not add cache consumers (including implicit setup-action
  caches) until cache isolation is proven. Old refs can still restore poisoned entries:
  update stale branches before running CI and avoid re-running old cache-enabled workflows.
- Only approved `n5-linux` jobs compete for cancellation, grouped by PR. An older approved
  commit can still build before cancellation; gate completion order need not match push order.
  Each `main` push has a separate run ID and never cancels another push. The single VM serves
  one job at a time: `main` can still wait behind other PRs or pushes, with no priority.
- `N5_ENABLED` is read separately by `hex-sync.yml` and `n5-hex.yml`. Toggling it while a push
  is processed can leave that commit without a Linux result. A refused enabled main push
  (e.g. an untrusted re-run) fails visibly but has no hosted Linux fallback. Have a trusted
  writer re-run after correcting the cause or disabling N5.
- `stable` is whatever rustup resolves at run time, as on hosted runners.

## Tests

`node --test .github/n5/gate.test.mjs`: offline fixtures for each approval and refusal above,
Node built-ins only; CI job `n5-gate` in `hex-sync.yml`.
