#!/usr/bin/env python3
"""Fail when a commit range is not under the neutral Recall identity.

Allowed identity (author and committer):

  recall contributors <contributors@recall.invalid>

Fails when a commit has a Co-Authored-By, Reviewed-by, Assisted-by, Claude,
Cursor, Cursor Agent, Generated-by, or Made-with trailer, a "Generated with"
marker, or an AI model name/id in the author, committer, or message.
Signed-off-by must use the neutral identity when present. Hyphenated
branch-like `cursor-...` tokens and `cursor/` paths are not tool names
or model ids. `ai_tool_or_model_hits` is the shared denylist the PR
body check uses.

  python3 scripts/check_identity.py --commit-msg FILE

Also fails when a commit's added lines introduce a personal-looking email
address other than that neutral address. Generic placeholders such as
git@github.com and *@example.* are allowed in file text. Paths under
tests/ are skipped for the file-text scan so fixtures may use synthetic
addresses; author, committer, and trailers are still checked on every commit.

Usage:
  python3 scripts/check_identity.py [BASE..HEAD]
  python3 scripts/check_identity.py origin/main..HEAD

Exit 0 when clean, 1 when problems are found, 2 on usage/git errors.
"""

from __future__ import annotations

import argparse
import re
import subprocess
import sys
from pathlib import Path

import importlib.util

_GIT_ENV_PATH = Path(__file__).resolve().parent / "git_env.py"
_GIT_ENV_SPEC = importlib.util.spec_from_file_location("recall_scripts_git_env", _GIT_ENV_PATH)
if _GIT_ENV_SPEC is None or _GIT_ENV_SPEC.loader is None:
    raise RuntimeError(f"could not load {_GIT_ENV_PATH}")
_GIT_ENV = importlib.util.module_from_spec(_GIT_ENV_SPEC)
_GIT_ENV_SPEC.loader.exec_module(_GIT_ENV)

ALLOWED_NAME = "recall contributors"
ALLOWED_EMAIL = "contributors@recall.invalid"
ALLOWED = f"{ALLOWED_NAME} <{ALLOWED_EMAIL}>"

# Placeholders that docs and tests may show. Not a personal inbox.
_GENERIC_EMAIL = re.compile(
    r"^(?:"
    r"git@github\.com|"
    r"[A-Za-z0-9._%+\-]+@example\.(?:com|org|net|invalid)"
    r")$",
    re.I,
)
_EMAIL = re.compile(r"\b[A-Za-z0-9._%+\-]+@[A-Za-z0-9.\-]+\.[A-Za-z]{2,}\b")

# Trailer line. "Cursor Agent" keeps the space. Other keys are single tokens.
_TRAILER_LINE = re.compile(
    r"^(?P<key>Cursor Agent|[A-Za-z][A-Za-z0-9-]*)\s*:\s*(?P<value>.+?)\s*$",
    re.I | re.M,
)
# Keys that are never allowed, whatever the value is.
_FORBIDDEN_KEYS = {
    "co-authored-by",
    "reviewed-by",
    "assisted-by",
    "cursor",
    "cursor agent",
    "cursor-agent",
    "cursoragent",
    "claude",
    "generated-by",
    "made-with",
    "ai",
    "ai-assisted",
    "ai-assisted-by",
}
# Helped-by / Generated-by style keys. A subject such as "Fix:" does not match.
_ATTRIBUTION_KEY = re.compile(r"(?i)(?:-by|-with|agent|generated|assisted|cursor|claude|ai)$")
_AI_VALUE = re.compile(
    r"(?i)\b(?:"
    r"Claude|Anthropic|ChatGPT|OpenAI|Gemini|Copilot|Codex|"
    r"Cursor(?: Agent)?|cursoragent|Aider|Devin|Composer|Grok"
    r")\b"
)
# Standalone tool and model names for pull request bodies. A "-" or "/"
# after the capitalized product spelling is a branch token, not a name.
# Composer, Grok, and Cursor match only in that spelling so ordinary
# words ("cursor", "composer") stay allowed. Versioned ids stay on _MODEL_ID.
_AI_TOOL_NAME = re.compile(
    r"(?i)(?<![\w-])(?:"
    r"Claude|Anthropic|ChatGPT|OpenAI|Gemini|Copilot|Codex|"
    r"cursoragent|Aider|Devin|(?-i:Composer|Grok)|GPT|Llama|Mistral|"
    r"(?-i:Cursor)(?![\w/-])(?: Agent)?"
    r")(?![\w-])"
)
# Signed-off-by may exist only with the neutral identity.
_SIGNED_OFF = re.compile(
    r"^Signed-off-by:\s*(.+?)\s*$",
    re.I | re.M,
)
_TRAILER_VALUE = re.compile(r"^(.+?)\s*<([^>]+)>\s*$")

# Versioned / dotted model ids. No bare cursor-... alternative: branch
# names like cursor-pr-template-... must not false-positive as model ids.
_MODEL_ID = re.compile(
    r"(?i)\b(?:"
    r"gpt-[\w.\-]+|"
    r"o[1-9](?:-[\w.\-]+)+|"
    r"claude-[\w.\-]+|"
    r"gemini-[\w.\-]+|"
    r"composer-[\w.\-]+|"
    r"grok-[\w.\-]+|"
    r"llama-[\w.\-]+|"
    r"mistral-[\w.\-]+|"
    r"codex-[\w.\-]+"
    r")\b"
)
# AI product / model names that must not appear as author or committer.
_AI_IDENTITY_NAME = re.compile(
    r"(?i)\b(?:"
    r"Claude|Anthropic|ChatGPT|OpenAI|Gemini|Copilot|Codex|"
    r"Cursor Agent|cursoragent|Aider|Devin|Composer"
    r")\b"
)
_GENERATED_WITH = re.compile(r"Generated with", re.I)


def _run(repo: Path, *args: str) -> subprocess.CompletedProcess[str]:
    env = _GIT_ENV.scrub()
    return subprocess.run(
        ["git", *args],
        cwd=repo,
        capture_output=True,
        text=True,
        check=False,
        env=env,
    )


def identity_ok(name: str, email: str) -> bool:
    return name == ALLOWED_NAME and email.lower() == ALLOWED_EMAIL.lower()


def email_ok_in_text(email: str) -> bool:
    """True when an address may appear in added file lines."""
    low = email.lower()
    if low == ALLOWED_EMAIL.lower():
        return True
    return bool(_GENERIC_EMAIL.match(email))


def _parse_trailer_value(value: str) -> tuple[str, str] | None:
    match = _TRAILER_VALUE.match(value.strip())
    if not match:
        return None
    return match.group(1).strip(), match.group(2).strip()


def _model_hits(text: str) -> list[str]:
    return sorted({m.group(0) for m in _MODEL_ID.finditer(text)})


def ai_tool_or_model_hits(text: str) -> list[str]:
    """Distinct AI tool names, model names, and versioned model ids in text.

    A hyphenated token such as `cursor-...`, or a `cursor/` path, is not a
    name. The first spelling of each case-insensitive hit is kept.
    """
    found: dict[str, str] = {}
    for pattern in (_AI_TOOL_NAME, _MODEL_ID):
        for match in pattern.finditer(text):
            raw = match.group(0)
            found.setdefault(raw.casefold(), raw)
    return [found[key] for key in sorted(found)]


def check_commit(
    sha: str,
    author: str,
    email: str,
    committer: str,
    cemail: str,
    body: str,
) -> list[str]:
    """Return problem lines for one commit's identity, trailers, and models."""
    errors: list[str] = []
    short = sha[:7]
    if not identity_ok(author, email):
        errors.append(f"{short}: author {author} <{email}> (want {ALLOWED})")
    if not identity_ok(committer, cemail):
        errors.append(f"{short}: committer {committer} <{cemail}> (want {ALLOWED})")

    for field, value in (("author", author), ("committer", committer)):
        if _AI_IDENTITY_NAME.search(value):
            errors.append(f"{short}: {field} name has AI model/product token: {value!r}")
        for model in _model_hits(value):
            errors.append(f"{short}: {field} name has model id {model!r}")

    for model in _model_hits(body):
        errors.append(f"{short}: commit message has model id {model!r}")
    if _GENERATED_WITH.search(body):
        errors.append(f'{short}: commit message has "Generated with" attribution')

    for match in _TRAILER_LINE.finditer(body):
        key = match.group("key")
        value = match.group("value")
        key_norm = key.casefold()
        if key_norm == "signed-off-by":
            continue
        if key_norm in _FORBIDDEN_KEYS or key_norm.startswith("claude"):
            errors.append(
                f"{short}: forbidden trailer {key} "
                "(no Co-Authored-By, Reviewed-by, Assisted-by, "
                "Cursor Agent, Cursor, Generated-by, Made-with, or Claude trailers)"
            )
            continue
        if _ATTRIBUTION_KEY.search(key) and _AI_VALUE.search(value):
            errors.append(
                f"{short}: forbidden trailer {key} has AI or Cursor attribution: {value}"
            )

    for match in _SIGNED_OFF.finditer(body):
        value = match.group(1)
        parsed = _parse_trailer_value(value)
        if parsed is None:
            errors.append(f"{short}: Signed-off-by has no Name <email>: {value!r}")
            continue
        name, addr = parsed
        if not identity_ok(name, addr):
            errors.append(f"{short}: Signed-off-by {name} <{addr}> (want {ALLOWED})")
    return errors


def check_added_text(sha: str, path: str, text: str) -> list[str]:
    """Return problems for personal-looking emails in added lines."""
    errors: list[str] = []
    short = sha[:7]
    for line in text.splitlines():
        if not line.startswith("+") or line.startswith("+++"):
            continue
        for addr in _EMAIL.findall(line):
            if not email_ok_in_text(addr):
                errors.append(
                    f"{short}: added {path} has {addr} (only {ALLOWED_EMAIL} or generic examples)"
                )
    return errors


def check_range(repo: Path | str, rev_range: str) -> list[str]:
    """Check every commit in rev_range. Return problem lines (empty when clean)."""
    root = Path(repo)
    listed = _run(root, "rev-list", rev_range)
    if listed.returncode != 0:
        detail = listed.stderr.strip() or listed.stdout.strip()
        return [f"git rev-list failed for {rev_range!r}: {detail}"]
    shas = [line.strip() for line in listed.stdout.splitlines() if line.strip()]
    errors: list[str] = []
    for sha in shas:
        meta = _run(
            root,
            "show",
            "-s",
            "--format=%an%n%ae%n%cn%n%ce%n%B",
            sha,
        )
        if meta.returncode != 0:
            errors.append(f"{sha[:7]}: git show failed")
            continue
        parts = meta.stdout.split("\n", 4)
        if len(parts) < 5:
            errors.append(f"{sha[:7]}: could not parse commit metadata")
            continue
        author, email, committer, cemail, body = parts
        errors += check_commit(sha, author, email, committer, cemail, body)
        diff = _run(root, "show", "--format=", "--unified=0", sha)
        if diff.returncode != 0:
            errors.append(f"{sha[:7]}: git show diff failed")
            continue
        path = ""
        chunk: list[str] = []
        for line in diff.stdout.splitlines():
            if line.startswith("diff --git "):
                if path and chunk and not _skip_file_email_scan(path):
                    errors += check_added_text(sha, path, "\n".join(chunk))
                chunk = []
                # diff --git a/path b/path
                bits = line.split(" b/", 1)
                path = bits[1] if len(bits) == 2 else line
            elif line.startswith("+++ "):
                continue
            else:
                chunk.append(line)
        if path and chunk and not _skip_file_email_scan(path):
            errors += check_added_text(sha, path, "\n".join(chunk))
    return errors


def _skip_file_email_scan(path: str) -> bool:
    """True when added-line email rules do not apply (test fixtures)."""
    norm = path.replace("\\", "/").lstrip("./")
    return norm == "tests" or norm.startswith("tests/")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "range",
        nargs="?",
        default="origin/main..HEAD",
        help="git revision range (default: origin/main..HEAD)",
    )
    parser.add_argument(
        "--commit-msg",
        metavar="FILE",
        help="check one commit message file for trailers (commit-msg hook)",
    )
    parser.add_argument(
        "--repo",
        default=".",
        help="git repository path (default: .)",
    )
    args = parser.parse_args(argv)
    if args.commit_msg:
        try:
            message = Path(args.commit_msg).read_text(encoding="utf-8")
        except OSError as exc:
            print(f"identity: could not read commit message: {exc}", file=sys.stderr)
            return 2
        problems = check_commit(
            "0000000",
            ALLOWED_NAME,
            ALLOWED_EMAIL,
            ALLOWED_NAME,
            ALLOWED_EMAIL,
            message,
        )
        if not problems:
            print("identity: ok (commit message)")
            return 0
        print(f"identity: {len(problems)} problem(s) in commit message", file=sys.stderr)
        for line in problems:
            print(f"error: {line}", file=sys.stderr)
        print(
            f"Fix: use {ALLOWED} for author and committer; "
            "no Co-Authored-By, Reviewed-by, Assisted-by, Cursor, "
            "Generated-by, Made-with, or Claude trailers.",
            file=sys.stderr,
        )
        return 1
    problems = check_range(Path(args.repo), args.range)
    if not problems:
        print(f"identity: ok ({args.range})")
        return 0
    print(f"identity: {len(problems)} problem(s) in {args.range}", file=sys.stderr)
    for line in problems:
        print(f"error: {line}", file=sys.stderr)
    print(
        f"Fix: use {ALLOWED} for author and committer; "
        "no Co-Authored-By, Reviewed-by, Assisted-by, Cursor Agent, "
        "or Claude trailers, Generated with markers, or AI model names.",
        file=sys.stderr,
    )
    return 1


if __name__ == "__main__":
    sys.exit(main())
