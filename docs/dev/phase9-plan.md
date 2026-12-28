# Phase 9: Format 1.0, smaller packs, the rebuild

The steps are described in the [roadmap](../roadmap.md#phase-9-format-10-smaller-packs-the-rebuild). This file holds their status and results.

## Status

| Step | State |
|---|---|
| 9.1 Format 1.0 | **Done** 2026-12-28 |
| 9.2 Fewer zoom levels | |
| 9.3 Road segments in columns | |
| 9.4 The smaller sections | |
| 9.5 Check the regions | |
| 9.6 Fetch again and rebuild North America | |

## How it is tested

Every step builds Delaware, Ohio and Quebec with their own addresses from the inputs of 2026-10-01 (`--deterministic`), and runs the query, address and route sets, 200 random routes against Dijkstra and the damage test. The damage test runs on Delaware with one process per section and `opt-level` 2 (overflow checks stay on), which takes half a minute instead of fifteen.

## 9.1 Format 1.0

> **Done 2026-12-28.** All sets give the results of 8.5; the damage test finds no panic.

- **Only the current format is read.** The code for 0.3 to 0.7 is gone: the old block header, raw `RCHE` blocks, search without `SKEY`, token lists with entries left out, "PA 28" as an old token. A map of another major version is refused with a message that says to build it again. Later minor versions of 1.x open. `SPST` lost its `total`, which had become the same as `n`.
- **Home.** `META` has a rectangle that holds all but the outermost 0.5% of the roads on each side (by the size of their z14 tiles), and the app opens on it. A side moves in only when that cuts off more than a twentieth, so state packs still open on the whole state.
- **Index hashes.** The index and dictionary of every blocked section and of `RCHE`, and `TIDX`'s header and directories, have an XXH3-64 that is checked when they are read. One function writes and one reads that head; there were six writers before.
- ***Verify map*** goes on after a section that cannot be read and lists every damaged part. Only when nothing can be read (the stick was pulled out) does it say so instead. `omp-builder verify` also gives the reason per section.
- The damage test had failed on `SKEY` since 8.4, because it is not compressed; it is on the list of such sections now.

| Pack | After 8.5 | After 9.1 |
|---|---|---|
| Delaware | 15,340,448 B | 15,332,256 B |
| Ohio | 202,851,232 B | 202,802,080 B |
| Quebec | 625,492,896 B | 625,226,656 B |
