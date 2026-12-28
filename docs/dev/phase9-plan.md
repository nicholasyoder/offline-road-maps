# Phase 9: Format 1.0, smaller packs, the rebuild

The steps are described in the [roadmap](../roadmap.md#phase-9-format-10-smaller-packs-the-rebuild). This file holds their status and results.

## Status

| Step | State |
|---|---|
| 9.1 Format 1.0 | **Done** 2026-12-28 |
| 9.2 Fewer zoom levels | In progress: built and kept for now; z12 is still to be timed on the old laptops |
| 9.3 Road segments in columns | **Done** 2026-12-28 |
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

## 9.2 Fewer zoom levels

> **2026-12-28.** Kept in the builder. The roadmap asks for z12's speed and memory on the old laptops first; that is on the list in [9.6](#96-fetch-again-and-rebuild-north-america), and one line per layer in the whitelist undoes it.

- **Waterways stop at z13**, and z14 draws them from there. Lines are at most 10 m off what z14 had.
- **Water and land cover stop at z12**, with the detail z13 had: a tolerance of 4 units and rings from 64 square units. A layer's last zoom now always drops only what the next one would (`thinning` in `tiles/mod.rs`).
- **No names on water and land cover.** Nothing drew them: the names on the map come from the `labels` layer.
- **Stream names.** With z14's tiles gone, a stream's line is cut at fewer tile edges and some names found no place. Capped layers now get four times as many places to try. Of 35 views, 5 have a name more and 4 one or two fewer ("Old Man's Creek" in Hocking Hills at z15 is still missing).

| Tiles (`TDAT`), MiB | Before | After |
|---|---:|---:|
| Delaware | 6.5 | 5.6 |
| Ohio | 95.6 | 80.4 |
| Quebec | 539.4 | 345.2 |

`TIDX` falls from 4.3 to 1.9 MiB in Quebec.

**On the map.** Seven places in Ohio and Quebec at z12, 13, 14, 15 and 16.5, drawn from the old and new packs: at most 0.8% of the pixels change. The tiles of the views at z12 have 15% more mesh (5.5 against 4.8 MiB over seven views); at z14 and above it is the same.

**Speed and memory**, on the development machine with the graphics drawn by the processor (llvmpipe, 6 threads), which is slower than any of the laptops' GPUs. A flight over the Laurentides and Montreal at z9 to z15.5, both packs side by side, twice: frame p95 was 11–12% higher with the new pack both times (141 and 169 ms before, 157 and 189 after). Two runs do not settle whether that is the change or chance, but z12's 15% more mesh would explain it, so the old laptops are to decide. Peak memory shows no clear difference (275 and 285 MiB before, 266 and 297 after), and 5.0 MiB are read instead of 5.5.

## 9.3 Road segments in columns

> **Done 2026-12-28.** `RGEO` is 39–43% smaller. Every segment of the three regions decodes to the same values as before, lengths compared bit for bit, and all sets give the results of 9.2. The size on North America is an estimate until 9.6.

The codec is in `crates/core/src/route/segments.rs`, encoder and decoder together so that both predict alike; the layout is in [format.md](../format.md). It has all steps of the review's item 17, and three more:

- Points are stored as the difference from a predicted step, in one byte each with an overflow column.
- Each block has a table of up to 64 speeds, and a time is stored as the difference from the length at one of them.
- The scale that predicts lengths changes from north to south within a block.

Decoding predicts in integers only, so every computer gets the same values. Blocks are cut so that they hold about as many segments as before.

| `RGEO`, bytes | Before | After | Change |
|---|---:|---:|---:|
| Delaware | 3,058,117 | 1,759,842 | −42.5% |
| Ohio | 42,799,105 | 24,613,420 | −42.5% |
| Quebec | 17,682,688 | 10,716,088 | −39.4% |
| North America, every 30th block | 43,679,577 | 25,400,539 | −41.9% |

By that sample North America's 1,254 MiB lose about 525 MiB (the review said 480).

| Pack | After 9.2 | After 9.3 |
|---|---:|---:|
| Delaware | 14,336,928 B | 13,038,496 B |
| Ohio | 186,745,760 B | 168,559,520 B |
| Quebec | 418,935,712 B | 411,968,416 B |

**Speed.** A block takes 84–86 µs to decompress and decode instead of 75–78. A cold route reads 39–44% less of `RGEO` (Cincinnati to Cleveland 0.86 MB instead of 1.54).

**Left out:** predicting a segment's street from the ones that share its node, and move-to-front node references. Each would save 0.25–0.4 points more.
