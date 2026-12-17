# Shared state for verify-recall. Source this file. Do not execute it.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$SCRIPT_DIR/../../../.." && pwd)"
GHOSTTY="$SCRIPT_DIR/ghostty.applescript"
RUN="${RECALL_VERIFY_RUN:-}"

die() { printf 'verify-recall: %s\n' "$*" >&2; exit 1; }

need_run() {
  [[ -n "$RUN" && -f "$RUN/state.env" ]] || die "RECALL_VERIFY_RUN is unset. Run: eval \"\$(verify-recall init)\""
  # shellcheck disable=SC1091
  source "$RUN/state.env"
}

save_state() {
  cat >"$RUN/state.env" <<EOF
RUN_ID=$(printf '%q' "$RUN_ID")
RUN_DIR=$(printf '%q' "$RUN_DIR")
STORAGE=$(printf '%q' "$STORAGE")
CONFIG_HOME=$(printf '%q' "$CONFIG_HOME")
PLACES_FILE=$(printf '%q' "$PLACES_FILE")
BINARY=$(printf '%q' "$BINARY")
REPO=$(printf '%q' "$REPO")
WINDOW_ID=$(printf '%q' "${WINDOW_ID:-}")
TITLE=$(printf '%q' "${TITLE:-}")
EVIDENCE=$(printf '%q' "${EVIDENCE:-}")
RECALL_PID=$(printf '%q' "${RECALL_PID:-}")
EOF
}

is_temp_path() {
  local real="$1" root
  for root in /tmp /private/tmp /var/folders /private/var/folders "$(python3 -c 'import os,tempfile; print(os.path.realpath(tempfile.gettempdir()))')"; do
    [[ "$real" == "$root" || "$real" == "$root"/* ]] && return 0
  done
  return 1
}

realpath_of() { python3 -c 'import os,sys; print(os.path.realpath(sys.argv[1]))' "$1"; }

redact() { sed "s|$HOME|\$HOME|g"; }

crate_version() {
  awk -F'"' '/^version = / { print $2; exit }' "$REPO/Cargo.toml"
}

isolated_env() {
  XDG_CONFIG_HOME="$CONFIG_HOME" RECALL_SESSION_PLACES="$PLACES_FILE" "$@"
}

first_line() {
  awk 'NF { print; exit }'
}

session_metadata() {
  local lines
  lines="$(find "$STORAGE" -path '*/.recall/metadata.json' -type f 2>/dev/null || true)"
  printf '%s\n' "$lines" | first_line
}

first_audio() {
  local lines
  lines="$(find "$STORAGE" -path '*/audio/*.m4a' -type f -size +0c 2>/dev/null || true)"
  printf '%s\n' "$lines" | first_line
}

# Ghostty's foreground pid is often login/bash running launch.sh.
# Recall is that pid after exec, or its child.
find_recall_pid() {
  local fg="${1:-}" pid ppid cmd
  [[ -n "$fg" && "$fg" != "0" ]] || return 1
  cmd="$(ps -p "$fg" -ww -o command= || true)"
  if [[ "$cmd" == *"$BINARY"* && "$cmd" == *"$STORAGE"* ]]; then
    printf '%s\n' "$fg"
    return 0
  fi
  while read -r pid ppid cmd; do
    [[ "$ppid" == "$fg" ]] || continue
    if [[ "$cmd" == *"$BINARY"* && "$cmd" == *"$STORAGE"* ]]; then
      printf '%s\n' "$pid"
      return 0
    fi
  done < <(ps -ax -ww -o pid=,ppid=,command=)
  return 1
}

prelaunch_ok() {
  local real ver got
  [[ -d "$STORAGE" ]] || die "storage missing: $STORAGE"
  real="$(realpath_of "$STORAGE")"
  is_temp_path "$real" || die "storage is not a temp path: $real"
  [[ "$real" != "$REPO"/* ]] || die "storage is inside the repo: $real"
  [[ -x "$BINARY" ]] || die "binary missing: $BINARY (run verify-recall build)"
  [[ "$BINARY" == "$REPO/target/debug/recall" ]] || die "binary is not the checkout debug build"
  ver="$(crate_version)"
  got="$("$BINARY" --version)"
  [[ "$got" == "recall $ver" ]] || die "version $got, want recall $ver"
  [[ "$PLACES_FILE" == "$RUN_DIR"/* ]] || die "places file is outside the run dir"
  [[ "$CONFIG_HOME" == "$RUN_DIR"/* ]] || die "config home is outside the run dir"
  [[ ! -e "$CONFIG_HOME/recall/config.toml" ]] || die "isolated config must be empty"
}
