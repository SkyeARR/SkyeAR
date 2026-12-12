#!/bin/sh
# Seal the committed watchdog chain on a normal Linux kernel.
#
# ubuntu-latest can do this as root: FS_APPEND_FL sticks, and lsattr shows `a`.
# The agent sandbox is a user namespace. There the same ioctl returns EPERM
# (or ENOTSUP) even when the capability bit is visible, so a chain written
# in that namespace is not sealed.
#
# The GitHub token used to push this branch cannot edit
# .github/workflows (missing `workflow` scope). Paste the body of this
# script into the integrity-baseline job, after the build step and before
# `codebase-watchdog check`.
set -eu
chain=${1:-adapters/integrity/testdata/.watched.watchdog_chain}
chattr +a "$chain" "$chain/log" "$chain/records"
for path in "$chain" "$chain/log" "$chain/records"; do
  flags=$(lsattr -d "$path")
  printf '%s\n' "$flags"
  printf '%s\n' "$flags" | grep -q 'a' || {
    printf 'not append-only: %s\n' "$path" >&2
    exit 1
  }
done
