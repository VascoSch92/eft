#!/bin/sh
# Builds the docs into site/, or shows them while you write:
#   docs/build.sh serve
# uv gets what it needs: https://docs.astral.sh/uv/
set -eu
cd "$(dirname "$0")/.."
[ $# -gt 0 ] || set -- build --strict

# The page of the commands is made from the help that `cargo test` checks. The
# exit codes are the same for all, so the page says them once.
help=crates/eft/tests/snapshots/help__the_help_of_each_command.snap
{
  cat docs/commands-start.md
  awk '
    /^── eft.* --help ──$/ {
      if (open) print "```"
      sub(/^── /, ""); sub(/ ?--help ──$/, "")
      print "\n" (NF > 2 ? "###" : "##") " " $0 "\n\n```text"
      open = 1; codes = 0; next
    }
    /^Exit codes:$/ { codes = 1 }
    open && !codes
    END { if (!open) exit 1; print "```" }
  ' "$help"
} > docs/pages/harness/commands.md

exec uvx zensical==0.1.7 "$@"
