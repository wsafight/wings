#!/usr/bin/env bash
set -euo pipefail

readonly LLVM_MAJOR=23
readonly LLVM_VERSION="23.1"

if [[ "$(uname -s)" == "Darwin" ]]; then
  if ! brew list --versions llvm >/dev/null 2>&1; then
    brew install llvm
  fi
  prefix="$(brew --prefix llvm)"
else
  if [[ "$(id -u)" -eq 0 ]]; then
    sudo=""
  else
    sudo="sudo"
  fi
  archive="$(mktemp)"
  trap 'rm -f "$archive"' EXIT
  curl -fsSL https://apt.llvm.org/llvm.sh -o "$archive"
  $sudo bash "$archive" "$LLVM_MAJOR"
  $sudo apt-get update
  $sudo apt-get install -y "llvm-${LLVM_MAJOR}-dev"
  prefix="/usr/lib/llvm-${LLVM_MAJOR}"
fi

version="$("$prefix/bin/llvm-config" --version)"
if [[ "$version" != "${LLVM_VERSION}".* ]]; then
  echo "Wings requires LLVM ${LLVM_VERSION}.x; found ${version} at ${prefix}" >&2
  exit 1
fi

if [[ -n "${GITHUB_ENV:-}" ]]; then
  echo "LLVM_SYS_231_PREFIX=${prefix}" >> "$GITHUB_ENV"
else
  echo "Set LLVM_SYS_231_PREFIX=${prefix}"
fi
