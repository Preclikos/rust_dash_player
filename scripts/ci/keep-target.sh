#!/usr/bin/env bash
# Keeps cargo's target directory between runs: checkout deletes everything that is
# not in git, so without this every job compiles all dependencies again. target
# becomes a link to a folder on the runner; checkout removes only the link.
# The folder is a cache, deleting it costs one slower build.
#
# This repository is public: a workflow that uses this must not run for pull
# requests, or their code could leave something behind for the next release.
set -euo pipefail
MAX_GB=${MAX_GB:-30}
store="$HOME/.cache/rustplayer-target/${1:?usage: keep-target.sh <name>}"
mkdir -p "$store"
size=$(($(du -sk "$store" | cut -f1) / 1048576))
if [ "$size" -ge "$MAX_GB" ]; then
  echo "$size GB, starting empty"
  rm -rf "$store"; mkdir -p "$store"
fi
cd "$(dirname "$0")/../.."
rm -rf target
ln -s "$store" target
echo "target -> $store ($size GB)"
