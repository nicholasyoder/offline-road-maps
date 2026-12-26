# pack-size: what would make the packs smaller

**Bottom line.** North America (NA) is 9,414 MiB in 3 chunks.
- **About 1.7 GiB can go with no format change**: rebuild with `--clip-poly`, cap waterways at z13, cap water and land cover at z12 with z13's detail, drop unused names. That gives about 7.5 GiB, in 2 chunks.
- **About 1.5 GiB more can go losslessly with a new format version**, mostly from tile coding and `RGEO`. That gives about 6.0 GiB.
- Both totals are extrapolated. Everything needs a full NA rebuild.

**How the figures were made**
- **Built** = a real Ohio or Quebec pack built with the change (`--deterministic`, no addresses; the baseline Ohio `TDAT` came out the same size as the shipped pack's).
- **Sampled** = real payloads decoded, re-encoded and compressed at zstd 19. The dictionary was trained on half of the blocks and sizes measured on the other half. NA tile sample: 398 MiB of `TDAT` (6%), whole 256-tile index blocks at even steps through every zoom, so ocean, lakes, forest and cities are all in it.
- **NA estimate** = sampled saving per (layer, zoom) × that layer and zoom's exact bytes in the NA index. For sections: sampled ratio × section size. For built levers: the Quebec and Ohio ratios × NA's exact layer/zoom bytes.
- **Round trip**: every re-encoding called lossless below was decoded again and compared. Reordering was compared as a set of features. The `SPST` figures and "SENT without street names" are sizes only.
- Tools, logs and screenshots: `~/.cache/orm-review/work-pack-size/{src,logs,wl,*.png}`. About 0.9 GB of the NA pack was read.

## 1. Fixed now
Nothing; I own no source files and changed none.

## 2. Findings, ranked by saving per effort

| # | Change | NA estimate | Evidence | Lossless? | Format change | Decode cost | Effort |
|---|---|---:|---|---|---|---|---|
| 1 | Rebuild NA with `--clip-poly` | **−87 MiB** | phase 4 measured it; the shipped pack lacks it | yes | no | none | S |
| 2 | Waterways `maxzoom = 13` | **−632 MiB** | built: Quebec waterways −57.2 MiB, Ohio −1.7 | no: lines move ≤ 10 m, some stream labels go | no | fewer reads | S |
| 3 | Water and land cover capped at **z12, holding z13's detail** | **−0.96 to −1.03 GiB** | built: Quebec −131 MiB on top of 2 and 4, Ohio −12.8 | nearly: same tolerance on the ground | no | about 1.3× the vertices of those layers at z12 | S–M |
| 4 | Drop `name` from `water` and `landcover` | **−40 to −60 MiB** | built and sampled | yes (never drawn) | no | none | S |
| 5 | `RGEO` by columns, with node references and residuals | **−478 MiB (−38%)** | sampled, 6,400 of 6,400 blocks round-trip | yes | yes | see 5 below | M |
| 6 | Tiles in a range coder with fixed models | **−1,100 MiB (−17.7%)** alone, about −780 after 2–4 | sampled, round-trips | yes | yes | 4–7× slower per vertex | L |
| 7 | `TIDX` blocks by columns, in zstd | **−37 MiB**, about −25 after 2 | whole index re-encoded, sizes only | yes | yes | not timed | S |
| 8 | `RCHE`: down edges refer to their up twin | **−147 MiB (−17%)**, −184 with 64-node blocks | sampled, 73,728 of 73,728 round-trip | yes | yes | 2.8 → 4.7 µs per block | M |
| 9 | Features and parts in nearest-neighbour order | **−160 MiB** alone, about −100 with 6 | sampled | same drawing | no | none | S–M |
| 10 | `SENT`, `SSTR`, `ALSE`, `ASTR` by columns | **−61 MiB** | sampled, round-trips | yes | yes | 73–139 µs per block to turn back (loaded machine) | M |
| 11 | `SENT` without street names (they are in `SSTR`) | −55 MiB | sampled | yes | yes | a street block read per candidate | M |
| 12 | Frame headers rebuilt by the reader | −61 MiB | counted: 3 B × every frame | yes | yes | about none | S |

### 1. The shipped NA pack was built without `--clip-poly` (size, high, rebuild only)
- `META` settings have no `clip_poly`, and the bounding box is the whole width of the world (180° W to 180° E).
- **Ocean:** phase 4 measured −84.1 MiB `TDAT` and −1.5 `TIDX` with the clip. The water layer is now 1,779 MiB against 1,695 then, so that saving was lost again.
- **Time zones:** `TZON` holds **294 zones, Asia/Kolkata and Europe/Moscow included**, 606,204 vertices and 2.15 MiB. `size-table.md` says 74 zones, 108,281 vertices and 0.39 MiB. The reader's RAM probably grows in step (2.2 → about 12 MiB, unverified).
- **Proposal:** always pass the poly. `build` could also warn when the box spans the world and no clip is given (S).

### 2. Waterways at z14 repeat z13 (size, high)
- `whitelist.toml` gives waterways a tolerance of 16 units at z14 and 8 at z13. That is the same distance on the ground, the argument already used to cap water areas in 1.5c.
- z14 waterways cost 610.8 MiB, and **4.76M of NA's 7.64M z14 tiles hold nothing else**; `TIDX` falls from 67.2 to 45.8 MiB (exact, rebuilt from the index).
- **Accuracy**, z14 lines against the z13 lines that would replace them (every 8th tile):

| | Length checked | Over 2 m off | Over 5 m | Over 10 m |
|---|---:|---:|---:|---:|
| Quebec | 118,342 km | 4.6% | 0.38% | 0 |
| Ohio | 4,842 km | 7.5% | 1.4% | 0 |

- **The app already copes:** river lines are a pass of their own (`Pass::WaterLines`) and `pass_caps` picks the cap up from `SCHM`. Six places at z14, z15 and z17 changed by at most 0.47% of the pixels.
- **Cost:** some stream labels vanish ("Old Man's Creek" in Hocking Hills and "Ruisseau Mercier" in Saint-Hyacinthe, both at z15). `labels.rs` would need its spacing looked at for capped line layers.
- **Work:** one line in the whitelist, and the test at `style.rs:1139` which expects no cap.

### 3. Water and land cover: one zoom instead of two (size, high; reopens a declined option)
- 1.5c declined "land cover to z12" because small patches dropped. That came from z12's coarser tolerance (6) and its 256-unit² minimum area, not from the cap.
- I built z12 with tolerance 4, minimum area 64 and minimum length 4, which are z13's values on the ground, and `maxzoom = 12`.

| Built, MiB | z12 before | z13 before | new z12 | Saved |
|---|---:|---:|---:|---:|
| Quebec water | 80.8 | 121.0 | 100.0 | 101.8 |
| Quebec land cover | 22.9 | 33.8 | 27.2 | 29.5 |
| Ohio water | 0.97 | 1.59 | 1.29 | 1.3 |
| Ohio land cover | 9.40 | 12.57 | 10.46 | 11.5 |

- **All of 2 + 3 + 4, built:** Quebec 579.6 → **384.5 MiB (−34%)**, Ohio 181.6 → 166.3 (−8%), both without addresses.
- **Quality:** six places at z12, z13, z14 and z16 changed by at most 0.68% of the pixels against the pack with 2 + 4.
- **Cost:** Quebec z12 holds 34% more water and 28% more land cover vertices. A view at z13 or above reads a z12 tile, which covers 16 z14 tiles; Quebec's largest z12 tile is 55 KiB. Load times in `--render` did not change measurably on this desktop (1–6 ms). **Not measured on the old laptops or for RSS; do that first.**
- **Work:** two whitelist lines and the minimum length/area in `thinning()` (`builder/src/tiles/mod.rs`), which is code today.
- The same idea at z11→z10 and z9→z8 might save some 600 MiB more. That is extrapolated only, needs a "zooms stored" list in `SCHM`, and costs about 1.7× the vertices at z10.

### 4. `name` on water and land cover polygons is never used (size, low)
`labels.rs` `name()` accepts only points and lines, and polygon labels come from the `labels` layer. Built: Quebec −4.1 MiB, Ohio −0.7. Keep the name on `waterways`, which is drawn along the line.

### 5. `RGEO` (1,254 MiB) has a lot left in it (size, high)
Sampled on 60 MiB of NA; Ohio gives −37.5%. Cumulative:

| Step | `RGEO` |
|---|---:|
| Fields in columns | −7.7% |
| + length stored as the difference from the points' length | −15.6% |
| + backward time as a difference from forward | −16.4% |
| + speed (it repeats) and a small rest, instead of time | −21.2% |
| + street ID as a delta | −22.7% |
| + **a node seen before in the block is a back reference, and its position is not repeated** | **−38.1%** |

- Bigger blocks add under 2 points, so keep 16 KiB.
- Parsing took 143 µs per block against 86 today, on a loaded machine and with an unoptimised decoder, plus about 34 µs of zstd either way.
- A cold route reads about 38% fewer `RGEO` bytes. The number of reads stays the same, so P9 is helped only partly.
- **Careful:** the length prediction uses `cos` and `sinh`, which can differ between Linux and Windows. Store a per-block scale factor as an integer.

### 6. A range coder for tile geometry (size, high; the largest lossless gain, and the most work)
- zstd mixes all fields in one Huffman table. A binary range coder with contexts (last move's size and direction, tile border, position in the part) and **fixed** probabilities per layer and zoom does much better. Names stay in zstd.
- **NA sample, static models:** roads −18%, water −17%, waterways −23%, land cover −11%, all tiles −17.7%. Adaptive models are no better (−17.0%), so tiles need no per-tile model copy. The model tables take 0.2 MiB.
- After 2–4, the Quebec tiles still shrink by 14.9%.
- **Decode, one thread, desktop:**

| | Today | Range coder | Slowest tile |
|---|---:|---:|---:|
| Roads z14 | 5.7 µs/tile | 31 µs | 0.5 ms |
| Roads z12 | 19 µs | 93 µs | 1.1 ms |
| Land cover z13 | 11 µs | 81 µs | 0.8 ms |

- That is on loader threads and small next to a USB read, but an old laptop may be several times slower (not measured). Do this only if size still matters after 2–5.

### 7–12. Smaller ones
- **`TIDX`:** 66.0 MiB of blocks become 30.0 by columns, 35.3 as they are, with a 64 KiB dictionary.
- **`RCHE`:** 94% of base edges have their reverse in the same node, so the down edge's segment and mostly its weight repeat. Weights are what is left (35%).
- **`SPST`** is stored raw: 48.2 MiB, 36.8 in 4 KiB zstd pieces, about 33 at best. Low value: early stops in long lists get harder.
- **Frame headers (12)** are included in 6; do one or the other.

### Together (extrapolated; overlaps allowed for)

| | MiB |
|---|---:|
| Today | 9,414 |
| 1 + 2 + 3 + 4, no format change | about **7,650** (2 chunks) |
| + 5, 7, 8, 10 | about 6,950 |
| + 6 and 9 | about **6,050** |

### Measured and not worth it

| Idea | Result |
|---|---|
| zstd 22 instead of 19 | 0.0% (Ohio) |
| 128 or 256 KiB dictionaries; one per zoom | 0.0%, −0.1%, 0.0% of NA tiles |
| Tiles by columns, still in zstd | −2.2% |
| 2×2 or 4×4 tile groups | −4.1%, −6.1% of tiles, for more bytes per view |
| One copy of identical payloads | 0.68% of bytes in the NA sample, 0.01% in Ohio |
| `SGEO` by columns; larger `RCHE` dictionary | −0.9%; −0.1% |
| Alignment padding | under 0.1 MiB |

### Loses precision, so the owner's call (decision 13)
- **Water, waterways and land cover on a 2–4× coarser grid:** −439 MiB (−7.1% of tiles) for at most 2 z14 units (about 1 m) of rounding under a 16-unit tolerance; −920 MiB one step coarser. Rounding with no format change gives −232. Smaller after 2 and 3.
- **Roads on a 2× coarser grid:** about −10% of road bytes (Ohio). It would show at z17–18; not advised.

### Shared geometry (not advised now)
In Ohio 80% of `SGEO`'s points and 55% of its edges are also in `RGEO`, and 97% of both are vertices of the z14 road tiles (same grid). Building streets from segments could save up to roughly 130 of `SGEO`'s 241 MiB (a guess from the edge share). It ties address offsets to routing data: effort L.

## 3. Architecture opinion
- **Keep:** the container, sparse Hilbert index, per-layer frames, left-out tiles and `maxzoom`. The cap is the best size tool in the format and is underused.
- **Biggest structural problem:** the pyramid stores the same geometry at the same ground tolerance twice, z14/z13 for waterways and nearly so z13/z12 for areas. That costs about 1.6 GiB, more than all lossless recoding of tiles.
- **Second:** row-wise varint records followed by zstd. Columns inside a block cost little code and pay in `RGEO`, `SENT`, `SSTR`, `ALSE` and `TIDX`.
- **Process:** the build command for the shipped pack should live in one script, so that `--clip-poly` cannot be forgotten.

### Exact sizes, NA / Ohio (MiB)

| Section | NA | Ohio | | Section | NA | Ohio |
|---|---:|---:|---|---|---:|---:|
| `TDAT` | 6,229.9 | 95.6 | | `ALSE` | 102.3 | 1.7 |
| `RGEO` | 1,253.9 | 40.8 | | `SSTR` | 84.6 | 2.2 |
| `RCHE` | 880.4 | 29.7 | | `TIDX` | 67.2 | 0.34 |
| `SGEO` | 240.6 | 5.3 | | `ARNG` | 52.0 | 1.9 |
| `ASTR` | 198.2 | 7.2 | | `SPST` | 48.2 | 1.3 |
| `SENT` | 181.3 | 4.1 | | all others | 75.2 | 3.1 |

| NA tiles, MiB | z0–9 | z10 | z11 | z12 | z13 | z14 | All |
|---|---:|---:|---:|---:|---:|---:|---:|
| Roads | 16 | 26 | 36 | 274 | 491 | 995 | 1,837 |
| Water | 122 | 162 | 314 | 475 | 706 | – | 1,779 |
| Land cover | 89 | 135 | 231 | 324 | 474 | – | 1,255 |
| Waterways | 12 | 13 | 21 | 29 | 473 | 611 | 1,158 |
| Boundaries | 4 | 3 | 11 | 17 | 25 | 44 | 105 |
| Other | 2 | 3 | 5 | 12 | 22 | 51 | 96 |

12.95M tiles, 22.3M frames; 63% of frames are under 128 bytes. The full table per zoom comes from `omp-builder inspect --stats` (reads only the 67 MiB index).

## 4. Coverage
- **Docs:** `format.md` and `size-table.md` nearly in full; the size parts of the phase 0, 1, 3 and 5 plans. Phase 2, 4 and 6 plans only by search.
- **Code:** `core/src/tile.rs`, `tiles.rs` and `blocked.rs` mostly; `builder/src/tiles/*`, `routing/mod.rs`, `route/mod.rs`, `pack.rs` and `tz.rs` in part. App code only where layers, caps and labels are read.
- **Not done:** `AUNI`, `ASUF`, `RGRD`, `SAPL` and `SFST` were not recoded (51 MiB together). Second-order prediction was tried only as contexts in the range coder. A simplifier that keeps fewer points at the same tolerance, a narrower tile buffer, and a range coder on `RGEO`'s points were not tried.
- **Timings:** other reviewers were using the machine, so section decode times are rough. The tile decode table is best of 3 on one thread and came out the same on two runs.
