# PSMC-rs 0.8.1 — faster equivalent mode on AVX-512 CPUs

Published assets and release status are listed on [GitHub Releases](https://github.com/DylanCosto/psmc-rs/releases).

Equivalent mode, the default for CPU fits, runs two records through the E-step
together on CPUs with AVX-512F. Output is byte-identical to 0.8.0 except for the
version line. Strict mode, the defaults and all formats are unchanged.

## What changed

- `--simd auto` picks the new kernel where the CPU has AVX-512F. `stats.json` then
  names it `avx512-pairs`. `--simd avx` keeps the kernel of 0.8.0.
- The derivation is in [linear-equivalent.md](linear-equivalent.md), "Two records in
  one AVX-512 vector".

## Measurements

One human whole genome, `-N25 -t15 -r5 -p 4+25*2+4+6`, Xeon Gold 5418Y. Other
jobs ran on the remaining CPUs in both cases, so the ratio is approximate.

| Run | 0.8.0 | 0.8.1 |
|---|---|---|
| Main fit, 12 record workers | 28.6 s | 26.2 s |
| 30 bootstrap replicates, 12 workers | 437.4 s | 222.3 s |

A shorter test on 12 CPUs (a main fit and 12 replicates of 3 iterations), run in turns
with both versions, took 30.0 s and 254 CPU seconds with 0.8.0, and 15.9 s and 127 CPU
seconds with this kernel.

## Validation

- Main fit, all 30 replicates and their 30 draws files of the whole-genome run:
  byte-identical to 0.8.0's, apart from the version line.
- A unit test compares both kernels bit for bit on records of different lengths.
- Workspace tests, strict C golden checks and known-truth checks pass.

Not measured: speed on other CPUs with AVX-512, and on ARM64, which has no such kernel
and runs as before. The scientific qualification of 0.8.0 applies through identical output.

## Upgrade notes

`bootstrap --resume` requires the same executable, so finish a running batch with the
version that started it.
