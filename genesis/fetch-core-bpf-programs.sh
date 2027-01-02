#!/usr/bin/env bash
# Puts the Core BPF programs in CORE_BPF_PROGRAMS, and prints the
# `solana-genesis` flags that load them, one word per line.
#
# The genesis turns on the features that move the Stake, Config, Feature Gate,
# and Address Lookup Table programs to Core BPF. Without these accounts, the
# Stake program does not exist. `fetch-core-bpf.sh` of the Agave checkout
# names the versions and the addresses. core-bpf-programs.sha256 pins the
# bytes of each program, and a program that does not match it stops the script.
#
#   AGAVE_DIR=~/src/agave bash genesis/fetch-core-bpf-programs.sh
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

AGAVE_DIR="${AGAVE_DIR:-$HOME/src/agave}"
CORE_BPF_PROGRAMS="${CORE_BPF_PROGRAMS:-$HERE/programs/core-bpf}"
MANIFEST="$HERE/core-bpf-programs.sha256"

fail() { echo "error: $1" >&2; exit 1; }
[ -f "$AGAVE_DIR/fetch-core-bpf.sh" ] || fail "$AGAVE_DIR/fetch-core-bpf.sh is missing. Run patches/build-agave.sh, or set AGAVE_DIR"

pinned() {
  awk -v name="$1" '$2 == name {print $1}' "$MANIFEST"
}

# Fails unless the file holds the bytes that the manifest pins.
check_pin() {
  local name="$1" path="$2" want got
  want="$(pinned "$name")"
  [[ "$want" =~ ^[0-9a-f]{64}$ ]] || fail "$MANIFEST holds no hash for $name"
  got="$(sha256sum "$path" | awk '{print $1}')"
  [ "$got" = "$want" ] || fail "$path has sha256 $got, and $MANIFEST pins $want. If ~/.cache/solana-core-bpf/$name is a bad copy, delete it"
}

mkdir -p "$CORE_BPF_PROGRAMS"
# The Agave script writes into the current directory and keeps a copy in
# ~/.cache/solana-core-bpf. A new directory for each run keeps a bad download
# out of CORE_BPF_PROGRAMS.
fresh="$(mktemp -d "$CORE_BPF_PROGRAMS/.fetch.XXXXXX")"
trap 'rm -rf "$fresh"' EXIT
(cd "$fresh" && bash "$AGAVE_DIR/fetch-core-bpf.sh") >&2 || fail "fetch-core-bpf.sh failed"

read -ra args < "$fresh/core-bpf-genesis-args.sh"
listed=()
for i in "${!args[@]}"; do
  case "${args[$i]}" in
    *.so)
      name="${args[$i]}"
      check_pin "$name" "$fresh/$name"
      mv "$fresh/$name" "$CORE_BPF_PROGRAMS/$name"
      args[i]="$CORE_BPF_PROGRAMS/$name"
      listed+=("$name")
      ;;
  esac
done

while read -r _ name; do
  [[ " ${listed[*]} " == *" $name "* ]] || fail "$AGAVE_DIR/fetch-core-bpf.sh does not load $name, which $MANIFEST pins"
done < "$MANIFEST"
echo "the Core BPF programs match $MANIFEST" >&2

printf '%s\n' "${args[@]}"
