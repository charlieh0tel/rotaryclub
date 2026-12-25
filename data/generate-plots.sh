#!/bin/bash

set -o errexit
set -o nounset

# Run from this directory. Plotting needs pandas and matplotlib.

# Smallest confidence (0.0-1.0) and largest uncertainty (degrees) to plot
MIN_CONFIDENCE=${MIN_CONFIDENCE:-0.1}
MAX_UNCERTAINTY=${MAX_UNCERTAINTY:-12}

PLOT_ARGS="--min-confidence $MIN_CONFIDENCE --max-uncertainty $MAX_UNCERTAINTY"

for f in ../data/*.wav; do
  name=$(basename "$f" .wav)
  echo "=== Processing $name ==="

  echo "  Running correlation method..."
  cargo run --release -- -i "$f" -m correlation -f csv 2>"${name}_corr.log" > "${name}_corr.csv"

  echo "  Running zero-crossing method..."
  cargo run --release -- -i "$f" -m zero-crossing -f csv 2>"${name}_zc.log" > "${name}_zc.csv"

  echo "  Generating plot..."
  python3 ../scripts/plot_bearings.py $PLOT_ARGS --no-show \
    --correlation "${name}_corr.csv" \
    --zero-crossing "${name}_zc.csv" \
    --output "${name}.png"

  rm -f "${name}_corr.csv" "${name}_zc.csv"
done
