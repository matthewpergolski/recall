#!/usr/bin/env bash
# Evidence capture and teardown for verify-recall. Invoked by verify-recall.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck disable=SC1091
source "$SCRIPT_DIR/common.sh"

helper_bin() {
  local candidate
  for candidate in \
    "$REPO/capture-helper/.build/debug/recall-capture" \
    "$REPO/capture-helper/.build/arm64-apple-macosx/debug/recall-capture" \
    "$REPO/capture-helper/.build/x86_64-apple-macosx/debug/recall-capture"
  do
    [[ -x "$candidate" ]] && { printf '%s\n' "$candidate"; return 0; }
  done
  return 1
}

cmd_sources() {
  need_run
  prelaunch_ok
  isolated_env "$BINARY" sources
  if bin="$(helper_bin)"; then
    "$bin" list-sources
  else
    swift run --package-path "$REPO/capture-helper" recall-capture list-sources
  fi
}

cmd_capture() {
  need_run
  local feature="${1:-}" meta session evidence extra
  [[ "$feature" == "record-take" ]] || die "capture supports record-take"
  meta="$(session_metadata || true)"
  [[ -n "$meta" ]] || die "capture found no session"
  session="$(dirname "$(dirname "$meta")")"
  evidence="$REPO/.cursor/skills/verify-recall/proof/$feature/$RUN_ID"
  mkdir -p "$evidence"
  EVIDENCE="$evidence"
  save_state
  [[ ! -s "$PLACES_FILE" ]] || die "session places file was written"
  extra="$(find "$REPO/sessions" -type f ! -name '.gitkeep' 2>/dev/null || true)"
  [[ -z "$extra" ]] || die "checkout sessions/ gained files"
  {
    printf 'feature record-take\nrun %s\n' "$RUN_ID"
    printf 'title %s\n' "$TITLE"
  } | redact >"$evidence/command.txt"
  isolated_env "$BINARY" --storage "$STORAGE" list | redact >"$evidence/list.txt"
  isolated_env "$BINARY" --storage "$STORAGE" show latest | redact >"$evidence/show.txt"
  python3 - "$meta" <<'PY' | redact >"$evidence/metadata.txt"
import json, sys
data = json.load(open(sys.argv[1]))
consent = data.get("consent") or {}
print("title=" + str(data.get("title")))
print("consent=" + str(consent.get("mode")))
print("status=" + str(data.get("status")))
PY
  head -n 1 "$session/meeting.md" | redact >"$evidence/meeting.txt"
  {
    find "$STORAGE" -print | sort | while IFS= read -r path; do
      if [[ -f "$path" ]]; then
        printf 'file %s %s\n' "$(stat -f '%z' "$path")" "$path"
      else
        printf 'dir %s\n' "$path"
      fi
    done
  } | redact >"$evidence/files.txt"
  if [[ -f "$RUN_DIR/doctor.txt" ]]; then
    redact <"$RUN_DIR/doctor.txt" >"$evidence/doctor.txt"
  fi
  printf 'places-file-empty yes\ncheckout-sessions-untouched yes\n' >"$evidence/isolation.txt"
  grep -q 'title=Verify take' "$evidence/metadata.txt" || die "metadata title is not Verify take"
  grep -q 'consent=noted' "$evidence/metadata.txt" || die "consent was not stored as noted"
  grep -q '^# Verify take' "$evidence/meeting.txt" || die "meeting heading is not Verify take"
  grep -E -q 'file [1-9][0-9]* .*\.m4a$' "$evidence/files.txt" || die "no non-empty m4a in files.txt"
  printf 'evidence %s\n' "$evidence"
}

kill_our_processes() {
  local storage="$1" self="$$" pid cmd
  while read -r pid cmd; do
    [[ "$pid" =~ ^[0-9]+$ ]] || continue
    [[ "$pid" == "0" || "$pid" == "1" || "$pid" == "$self" ]] && continue
    [[ "$cmd" == *"$storage"* ]] || continue
    kill "$pid" 2>/dev/null || true
  done < <(ps -ax -ww -o pid=,command=)
  sleep 0.4
  while read -r pid cmd; do
    [[ "$pid" =~ ^[0-9]+$ ]] || continue
    [[ "$pid" == "0" || "$pid" == "1" || "$pid" == "$self" ]] && continue
    [[ "$cmd" == *"$storage"* ]] || continue
    kill -9 "$pid" 2>/dev/null || true
  done < <(ps -ax -ww -o pid=,command=)
}

cmd_close() {
  need_run
  [[ -n "${WINDOW_ID:-}" ]] || return 0
  osascript "$GHOSTTY" close "$WINDOW_ID" || true
}

cmd_cleanup() {
  need_run
  local evidence="${EVIDENCE:-}" storage="$STORAGE" run_dir="$RUN_DIR" window="${WINDOW_ID:-}"
  if [[ -n "$window" ]]; then
    osascript "$GHOSTTY" close "$window" || true
    if [[ "$(osascript "$GHOSTTY" exists "$window")" == "yes" ]]; then
      die "Ghostty window $window is still open"
    fi
  fi
  kill_our_processes "$storage"
  rm -rf "$storage" "$run_dir"
  if [[ -n "$evidence" ]]; then
    [[ -d "$evidence" ]] || die "cleanup removed evidence at $evidence"
    [[ ! -d "$storage" ]] || die "storage still exists"
    printf 'cleanup ok\nevidence %s\n' "$evidence"
  else
    [[ ! -d "$storage" ]] || die "storage still exists"
    printf 'cleanup ok\nno evidence directory was set\n'
  fi
}

main() {
  local cmd="${1:-}"
  [[ -n "$cmd" ]] || die "proof.sh needs a command"
  shift
  case "$cmd" in
    sources) cmd_sources "$@" ;;
    capture) cmd_capture "$@" ;;
    close) cmd_close "$@" ;;
    cleanup) cmd_cleanup "$@" ;;
    *) die "unknown proof command: $cmd" ;;
  esac
}

main "$@"
