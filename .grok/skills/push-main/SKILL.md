---
name: push-main
description: >-
  Push Recall to origin/main with a crate version evaluated from git, not memory.
  Use when the user says push to main, ship, release, bump version, what version
  is next, or runs /push-main.
---

# Push Recall to main

Finished work goes to `dev` through a pull request. `main` moves only after Matthew says yes to a batch on `dev`, named by its exact commit. Follow "Branches and releases" in `AGENTS.md` for both.

Ship that commit to `origin/main` and check `Cargo.toml` `version` from **`origin/main`**, not from conversation memory.

`recall --version` is `CARGO_PKG_VERSION`. Git history on `main` stayed `0.1.0` through resume, Parakeet, continue-session, and other user-facing commits. Installed freshness is still the embedded git commit; the crate version is what humans read. Bump rules live in `AGENTS.md` (Versioning). This skill only computes the number and runs the push.

## Mode

- Default `/push-main` or "what version would this be?" → **plan only**. Print the table. Do not commit or push.
- `/push-main push` → plan, then execute if checks pass and Matthew has said yes to the batch at the exact commit in the plan. No other request to push or ship counts as that yes.

Do not `cargo install`, do not run `recall update`, and do not push a different worktree's commits.

## 1. Identify the checkout

```sh
git fetch origin
git status -sb
git rev-parse --show-toplevel
git branch --show-current
git worktree list
```

Stop if:

- This is not the Recall repo.
- The checkout is not at the commit that will ship: the one Matthew approved or, before that yes, the one you will name in the question.
- That commit is not on `origin/dev`, or `origin/main` is not an ancestor of it.
- The checks on `dev` are not green at that commit.
- The working tree is not clean.

## 2. Evaluate version from git

Run this skill's script from the checkout you will ship:

```sh
python3 .grok/skills/push-main/scripts/next-version.py
```

Then classify the **intended** ship against `AGENTS.md` Versioning and re-run with `--kind`:

```sh
python3 .grok/skills/push-main/scripts/next-version.py --kind feature
python3 .grok/skills/push-main/scripts/next-version.py --kind patch
python3 .grok/skills/push-main/scripts/next-version.py --kind none
```

| `--kind` | When | Number |
|---|---|---|
| `feature` | Only when Matthew will add the `semver:minor` label | `next_feature` (minor, patch resets to 0) |
| `patch` | Default. `scripts/check_version_bump.py` accepts this bump | `next_patch` |
| `none` | No `src/` change, and the version is already correct | keep `released` |

`scripts/check_version_bump.py` allows only a patch +1 from the current `origin/main` tip unless the PR has `semver:minor` or `semver:major`. If that tip already has the version you chose, the check fails and names the next version the labels allow. Use `--kind patch` unless Matthew has said he will add one of those labels.

`released` is `origin/main`'s `Cargo.toml`. `working` is this checkout. After a feature ships, the next feature is the **new** `released` plus one minor (0.2.0 on main → next feature 0.3.0). All the work in one batch shares one bump.

`--kind` status:

- `needs_bump` — stop. The version must be right on `dev` before a release. Fix it with a pull request into `dev`.
- `already_bumped` — working tree already matches `proposed`; keep it.
- `mismatch` — stop and explain. Typical cases: worktree still at 0.1.0 after main is 0.2.0; or a bump that does not match the kind.
- `ok_no_bump` — `--kind none` and working equals released.

Do not invent 1.0. Do not add a changelog unless asked. Do not use git tags unless asked.

## 3. Plan table (always)

Print this before any commit:

- checkout path and the exact commit that would ship
- files that would ship vs `origin/main`
- `--kind` and script JSON (`released`, `working`, `proposed`, `status`)
- verify commands you will run
- the commits in the batch (`git log --oneline origin/main..HEAD`)

Ask Matthew for a yes to this batch and name the commit. Wait for that yes and for push mode before executing.

## 4. Verify

Follow **Verification** in `AGENTS.md` for the files in this ship (Rust, docs-only, and/or Swift helper). For capture/resume/TUI session-mode changes, also follow that file's Ghostty TUI smoke and feature-capture rules (temp `--storage`, short recording, delete temp session, do not touch other Ghostty tabs).

Run `./scripts/check.sh` at the commit that will ship, in every case.

Stop on failure.

## 5. Execute (push mode only)

1. `git push origin <approved commit>:main`. Push exactly that commit, also when `dev` has moved on. Do not squash, rebase, or force-push.
2. Report: `git log -1 --oneline`, `released` → `working`, and that the installed `~/.cargo/bin/recall` was **not** refreshed unless the user asked.

Do not commit `sessions/`, `memory-bank/`, `models/`, `tools/`, or build output.
