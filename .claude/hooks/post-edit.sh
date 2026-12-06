#!/bin/sh
# PostToolUse hook for Edit|Write: format Rust, lint YAML.
# Exit 2 feeds stderr back to Claude so it can fix the problem.
cd "$CLAUDE_PROJECT_DIR" || exit 0

file=$(jq -r '.tool_input.file_path // empty' 2>/dev/null)

case "$file" in
  */.claude/worktrees/*) exit 0 ;;
  *.rs)
    if ! out=$(cargo fmt --all 2>&1); then
      printf 'cargo fmt failed:\n%s\n' "$(printf '%s\n' "$out" | tail -20)" >&2
      exit 2
    fi
    ;;
  *.yml|*.yaml)
    command -v yamllint >/dev/null || exit 0
    if ! out=$(yamllint -f parsable -d relaxed "$file" 2>&1); then
      printf 'yamllint errors:\n%s\n' "$(printf '%s\n' "$out" | tail -20)" >&2
      exit 2
    fi
    ;;
esac
exit 0
