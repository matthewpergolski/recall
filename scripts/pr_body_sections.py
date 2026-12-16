"""Head SHA and How to test rules for a Recall pull request body."""

from __future__ import annotations

import re

_SECTION = re.compile(r"^## ([^\n]+)\s*$", re.M)
_HEAD_LINE = re.compile(r"(?mi)^[ \t>*-]*Head:\s*`?([0-9a-fA-F]{40})`?\s*$")
_TOP_BULLET = re.compile(r"^[ \t]*[-*][ \t]+([^:]+):\s*(.*)$")
_SKIP_RESULT = re.compile(
    r"(?i)^(not run|not needed|not tested|skipped|pending|todo|tbd|n/?a|none)\b"
)
_WHY_SPLIT = (" — ", " - ", " -- ")


def review_errors(text: str, head: str | None) -> list[str]:
    review = _section(text, "Review")
    if not review:
        return []
    errors: list[str] = []
    head_match = _HEAD_LINE.search(review)
    if not head_match:
        errors.append(
            "Head: line must be a full 40-character SHA. "
            "Fix: add `Head: `<sha>`` under Review."
        )
    elif head is not None and head_match.group(1).lower() != head.lower():
        found = head_match.group(1).lower()
        errors.append(
            f"Head: {found} must equal the PR head SHA {head.lower()}. "
            "Fix: put the current pull request head SHA on the Head: line."
        )
    return errors


def how_to_test_errors(text: str) -> list[str]:
    section = _section(text, "How to test")
    if not section:
        return []
    entries = _entries(section)
    errors = _end_to_end_errors(entries.get("end-to-end"))
    errors.extend(_mac_only_errors(entries.get("mac-only")))
    return errors


def _section(text: str, title: str) -> str:
    match = re.search(rf"^## {re.escape(title)}\s*$", text, re.M)
    if not match:
        return ""
    rest = text[match.end() :]
    nxt = _SECTION.search(rest)
    if nxt:
        rest = rest[: nxt.start()]
    return rest


def _entries(section: str) -> dict[str, list[str]]:
    entries: dict[str, list[str]] = {}
    current: str | None = None
    buf: list[str] = []
    for line in section.splitlines():
        match = _TOP_BULLET.match(line)
        indented = line.startswith((" ", "\t"))
        if match and not indented:
            if current is not None:
                entries[current] = buf
            current = match.group(1).strip().casefold()
            buf = [match.group(2)]
        elif current is not None:
            buf.append(line)
    if current is not None:
        entries[current] = buf
    return {key: "\n".join(lines).strip() for key, lines in entries.items()}


def _is_command(text: str) -> bool:
    stripped = text.strip()
    if re.fullmatch(r"(?i)not run\.?", stripped):
        return False
    return len(stripped) >= 2 and bool(re.search(r"[A-Za-z]", stripped))


def _end_to_end_errors(body: str | None) -> list[str]:
    if body is None:
        return [
            "End-to-end: line is missing. "
            "Fix: add one End-to-end line with the command you ran and the result you saw."
        ]
    commands = [item for item in re.findall(r"`([^`]+)`", body) if _is_command(item)]
    result = re.sub(r"`[^`]*`", " ", body)
    result = re.sub(r"\s+", " ", result).strip(" -—")
    errors: list[str] = []
    if not commands:
        errors.append(
            "End-to-end: line has no command. "
            "Fix: put the command you ran in backticks, then the result you saw."
        )
    if not result or _SKIP_RESULT.match(result):
        errors.append(
            "End-to-end: 'Not run' alone fails. "
            "Fix: record the command you ran and the result you saw. "
            "Put a step that can run only on a Mac on the Mac-only: list "
            "and name the step and why."
        )
    return errors


def _mac_only_errors(body: str | None) -> list[str]:
    if body is None:
        return []
    steps: list[str] = []
    for line in body.splitlines():
        item = re.sub(r"^[ \t]*[-*][ \t]+", "", line).strip()
        if item:
            steps.append(item)
    if not steps:
        return [
            "Mac-only: list has no steps. "
            "Fix: name each step and why it cannot run here."
        ]
    errors: list[str] = []
    for step in steps:
        if not _has_why(step):
            errors.append(
                f"Mac-only: {step!r} must name the step and why. "
                "Fix: use `<step>` — <why it needs a Mac>."
            )
    return errors


def _has_why(step: str) -> bool:
    for sep in _WHY_SPLIT:
        if sep in step:
            left, right = step.split(sep, 1)
            left = left.strip().strip("`").strip()
            return bool(left) and len(right.split()) >= 2
    return False
