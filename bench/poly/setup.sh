#!/usr/bin/env bash
set -euo pipefail
export LC_ALL=C GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE
poly=$(cd -- "$(dirname -- "$0")" && pwd -P)
repo=$(git -C "$poly" rev-parse --show-toplevel)
die() { echo "$*" >&2; exit 1; }
[[ $# == 1 && -n $1 ]] || die "Usage: setup.sh <dest-dir>"
for tool in python3 go node make; do command -v "$tool" > /dev/null || die "Missing $tool."; done

dest=$(python3 -c 'import os,sys; print(os.path.realpath(sys.argv[1]))' "$1")
case "$dest/" in "$repo/"*) die "Choose a fixture directory outside the source repository.";; esac
mkdir -p -- "$dest"
cd -- "$dest"
shopt -s dotglob nullglob
entries=(./*)
(( ${#entries[@]} == 0 )) || die "Destination is not empty. Use a fresh directory."

# base.tar.gz: a small courier tracker in Python, Go and JavaScript with a shared SQL and proto contract.
tar -xzf "$poly/base.tar.gz"
git init -q --template= --object-format=sha1 -b main
git -c core.autocrlf=false add -A
export GIT_AUTHOR_NAME=Benchmark GIT_COMMITTER_NAME=Benchmark
export GIT_AUTHOR_EMAIL=benchmark@localhost GIT_COMMITTER_EMAIL=benchmark@localhost
export GIT_AUTHOR_DATE=2000-01-01T00:00:00Z GIT_COMMITTER_DATE=2000-01-01T00:00:00Z
git -c core.hooksPath=/dev/null -c commit.gpgsign=false commit -qm 'Start parcel returns benchmark'
git -c tag.gpgSign=false tag start
git rev-parse HEAD > .git/poly-fixture
echo "Fixture ready: $dest"
