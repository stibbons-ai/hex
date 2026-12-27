# Self-hosted CI

[`self-hosted.yml`](../workflows/self-hosted.yml) runs checks for trusted work on self-hosted,
disposable runner VMs, one job per VM:

| Job | Runner labels | Switch (repository variable) |
| --- | --- | --- |
| `linux` | `self-hosted, linux, x64, stibbons-linux` | `SELF_HOSTED_LINUX_ENABLED` |
| `macos` | `self-hosted, macos, arm64, stibbons-macos` | `SELF_HOSTED_MACOS_ENABLED` |

The switches are independent. An enabled platform runs **instead of** its hosted checks in
[`hex-sync.yml`](../workflows/hex-sync.yml) for pushes to `main` and for pull requests into
`main` from branches of this repository, except PRs authored by `renovate[bot]`. Those and
fork pull requests always use the hosted checks.

## What runs where

| Event | Linux | macOS |
| --- | --- | --- |
| Fork or Renovate pull request, any switch | hosted `check (ubuntu-latest)`, `msrv` | hosted `check (macos-latest)` |
| Same-repository PR into `main` or push to `main`, switch off | hosted | hosted |
| Same-repository PR into `main` or push to `main`, switch on | self-hosted `linux` | self-hosted `macos` |
| Every event above, either switch setting | hosted `accounts (ubuntu-latest)`, `licences` | hosted `accounts (macos-latest)` |

For a same-repository PR, `pull_request_target` runs the workflow from `main` against the
approved PR commit. A change to the self-hosted check commands takes effect on a `main`
push after merge; a green trusted PR run does not prove that the new commands ran.

Skipped hosted jobs report their required check names as successful. The self-hosted check
names (`gate`, `linux`, `macos`, `stale`) must therefore be required too; skipped, they pass.
`linux` runs `cargo fmt --all --check`, clippy and tests on stable, then `cargo test --workspace
--locked` on Rust 1.100.1, for the whole Rust workspace. `macos` runs the same stable commands;
MSRV stays on Linux. The runner images need neither passwordless `sudo` nor Node: the
walkthrough's distinct-user test (`accounts (ubuntu-latest)`, `accounts (macos-latest)`) and the
licence gate (`licences`) always run hosted, for every event and switch, and must be required.

## Trust rule

A hosted `gate` job runs [`gate.mjs`](gate.mjs) from the trusted commit (the base for
`pull_request_target`, the pushed commit for `push`); it never checks out pull request code and
has a read-only token. It approves one exact commit only when all hold, else both build jobs are
skipped. Any API error fails the gate. A refusal fails the gate when an enabled switch made
`hex-sync.yml` skip hosted checks for the event (a push to `main` or a same-repository PR into
`main` except Renovate); fork and Renovate PRs get a notice.

- Repository `stibbons-ai/hex`, ref `main`, `SELF_HOSTED_LINUX_ENABLED` or
  `SELF_HOSTED_MACOS_ENABLED` is `true` (case-insensitive, like Actions).
- `push`: a commit (not a deletion) on `main`. `pull_request_target`: actions `opened`,
  `synchronize` or `reopened`, the pull request is open, targets `main`, its head is a branch of
  this repository (no forks), and a fresh API read shows the same head commit, base and author.
- Every one of the pull request author, event sender, `github.actor` and
  `github.triggering_actor` (re-runs) is trusted: a user whose collaborator permission is
  `admin` or `write` (maintain counts as write), or one of the GitHub App bots
  `stibbons-igor-agent[bot]` (id 350647306) and `stibbons-dorfl-agent[bot]` (id 350647359),
  matched by type `Bot`, numeric id and exact login. Titles, author association and login
  suffixes are never trusted.

Except for Renovate, a same-repository PR from anyone else (e.g. another bot) fails `gate`
while a switch is on and has no hosted fallback for enabled platforms. Disable the switch to merge it.

Before compilation, hosted builds depend on `licences`, and `gate` checks the approved
commit's [dependency policy](../../docs/adr/0012-delay-new-crate-releases.md) using trusted
code and Git blobs, without checking out the PR. Both checks use checksum-pinned Bun on
hosted Ubuntu only. No VM installation or Actions cache. A failed check blocks dispatch.

Each build job checks its own switch again and requires approval from the current run attempt.
A partial retry that reuses the gate's approval skips every retried build job, and `stale`
fails the run. Use **Re-run all jobs** so the gate checks trust and PR freshness again.

Both build jobs request `permissions: {}`, pass no repository secrets and use no cache action.
Each fetches the approved SHA anonymously from the public repository, checks it out detached and
verifies `HEAD`. The x86-64 GNU/Linux image needs Bash, Git, curl, CA certificates, sha256sum
and a C linker (`cc`). The job prefers rustup in `~/.cargo/bin` or on PATH; otherwise it checks
the pinned rustup-init 1.29.4 SHA-256 before execution. The arm64 macOS image needs Bash, Git,
the Command Line Tools and rustup in `~/.cargo/bin`. Toolchain installs disable self-update and
rely on TLS and rustup manifest hashes, not an independent signature check.

## Operator rollout

1. Merge with both switches unset: `gate` is skipped and every hosted check runs.
2. GitHub's default event policy blocks `pull_request_target` in public repositories: every
   PR run of this workflow then ends in `startup_failure` with no jobs. Allow the event for
   `stibbons-ai/hex` only. Point the runner group's allowed workflows at
   `stibbons-ai/hex/.github/workflows/self-hosted.yml@refs/heads/main`, allow public
   repositories and public jobs, and make each runner controller provision for this workflow's
   `push` and `pull_request_target` runs of its job (`linux` or `macos`).
3. Add `gate`, `linux`, `macos` and `stale` to the `main` ruleset's required checks, keeping
   `check (ubuntu-latest)`, `check (macos-latest)`, `msrv`, `accounts (ubuntu-latest)`,
   `accounts (macos-latest)` and `licences`, and require branches to be up
   to date before merging: self-hosted jobs build the PR head, not GitHub's merge commit.
   For an existing runner setup, add the two `accounts` checks and `licences` at merge
   ([#84 rollout](https://github.com/stibbons-ai/hex/issues/84#issuecomment-7905190317)).
   Confirm on a PR with both switches off that all ten report success. Never set a switch
   before both: with only the hosted checks required, a self-hosted run that never starts
   leaves every required check green.
4. Verify the group restriction and disposable VM policy before setting one switch to `true`.
   Open a writer PR with a harmless comment change in `gate.mjs` and exercise each allowlisted
   App as PR author and updater. Save the run links. Confirm the platform's hosted checks are
   skipped and its self-hosted job passes for the approved PR head SHA.
5. Save the `gate` checkout and `Verify trusted gate commit` logs: both SHAs must match the
   event's main commit, not the PR head. Inspect each job's **Set up job → GITHUB_TOKEN
   Permissions**: only contents and pull requests read on `gate`, none on the build jobs
   (implicit metadata read may appear); no write or OIDC grants. Disable on any mismatch.
6. Check that a fork PR gets a "self-hosted CI skipped" notice, no self-hosted job and every
   hosted check. After the next merge verify the self-hosted job passes on the pushed SHA.
7. Update the same trusted PR while its build job is running. Verify the next approved job
   cancels the previous one and passes on the new SHA. Check two consecutive `main` pushes
   each get a result, even if the first is still queued when the second arrives. On an
   approved run where a build job failed, choose **Re-run failed jobs**. Confirm that it
   skips without starting a VM and `stale` fails the run.

Repeat 4–7 for the other platform.

## Disable

Delete the switch or set it to `false`. New runs then skip that platform's build job (and
`gate` when both are off) and run its hosted checks again. Cancel any queued self-hosted job,
then re-run `hex-sync` on open PRs whose hosted checks were skipped. Stopping a runner
controller alone leaves its jobs queued and PRs without a result for that platform.

## Limits

- A trusted writer can push a branch and open a pull request whose code runs on a self-hosted
  runner. Isolation relies on the disposable VM and its network rules, not on this gate.
- `pull_request_target` shares `main`'s Actions cache scope. Code with access to the runner
  runtime token could write poisoned entries that outlive the switches. No current workflow
  saves or restores Actions caches, even after rollback. Hosted builds pay for cold dependency
  downloads and compilation. Do not add cache consumers (including implicit setup-action
  caches) until cache isolation is proven. Old refs can still restore poisoned entries:
  update stale branches before running CI and avoid re-running old cache-enabled workflows.
- Approved jobs compete for cancellation only within their platform, grouped by PR. An older
  approved commit can still build before cancellation; gate completion order need not match
  push order. Each `main` push has a separate run ID and never cancels another push. Each
  platform has one VM at a time: `main` can still wait behind PRs, with no priority.
- `hex-sync.yml` and `self-hosted.yml` read the switches separately. Toggling one while an
  event is processed can leave that commit without a result for its platform, and both
  workflows then pass. Toggle only with no open trusted PR runs in flight, and re-run both
  workflows on open PRs afterwards.
- A PR retargeted to `main` gets no new run (`edited` is not handled); its self-hosted checks
  stay missing and block merging until a push or close and reopen.
- `stable` is whatever rustup resolves at run time, as on hosted runners.

## Tests

`node --test .github/self-hosted/gate.test.mjs`: offline fixtures for each approval and refusal
above, plus the workflow guards, Node built-ins only; CI job `self-hosted-gate` in `hex-sync.yml`.
