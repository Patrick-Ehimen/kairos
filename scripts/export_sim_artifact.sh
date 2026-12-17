#!/usr/bin/env bash
# Writes KairosSimulator's init code to modules/sim/artifacts/, where the
# kairos-sim crate embeds it. Run after changing the simulator or anything it
# deploys (the executor, its libraries). CI fails if the committed copy is
# stale.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
out="$root/modules/sim/artifacts/KairosSimulator.bin"

cd "$root/contracts"
forge build --quiet
forge inspect KairosSimulator bytecode > "$out"
echo "wrote $out ($(( ($(wc -c < "$out") - 3) / 2 )) bytes)"
