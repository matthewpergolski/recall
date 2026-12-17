## TL;DR

<!-- Two or three sentences. Say what a person can do after merge. Say why. -->

Replace this paragraph. Say what a person can do after merge.

## How it works

```mermaid
flowchart LR
  A[Change] --> B[Check]
```

<!-- One sentence about the diagram. -->

The diagram shows the change, then the check.

## Summary

<!-- Say what changed and why. Say what you left alone. -->

Replace this summary. Say what you left alone.

## Files changed

| Purpose | Files |
| --- | --- |
| Fill in one row per purpose | `path` |

## How to test

- Unit: `python3 -m unittest discover -s tests -p 'test_check_*.py' -q` — passed
- Smoke: `python3 scripts/pr_body_check .github/pull_request_template.md --head 0000000000000000000000000000000000000000` — printed `pr-body: ok`
- End-to-end: `python3 scripts/pr_body_check .github/pull_request_template.md --head 0000000000000000000000000000000000000000` — printed `pr-body: ok` and exited 0
- Mac-only:
  - `swift run --package-path capture-helper recall-capture list-sources` — needs macOS 14 and a microphone permission

## Review

<!-- Record findings here. Do not name an AI tool or model. -->

- none yet

Head: `0000000000000000000000000000000000000000`
