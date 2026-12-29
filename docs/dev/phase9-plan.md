# Phase 9: Format 1.0, smaller packs, the rebuild

The steps are described in the [roadmap](../roadmap.md#phase-9-format-10-smaller-packs-the-rebuild). This file holds their status and results.

## Status

| Step | State |
|---|---|
| 9.1 Format 1.0 | **Done** 2026-12-28 |
| 9.2 Fewer zoom levels | **Done** 2026-12-28 |
| 9.3 Road segments in columns | **Done** 2026-12-28 |
| 9.4 The smaller sections | **Done** 2026-12-28 |
| 9.5 Check the regions | **Done** 2026-12-28 |
| 9.6 Fetch again and rebuild North America | **Done** 2026-12-29 |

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

> **Done 2026-12-28.** Kept: on the three laptops z12 is as fast as before and takes the same memory ([9.6](#96-fetch-again-and-rebuild-north-america)). One line per layer in the whitelist undoes it.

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

## 9.4 The smaller sections

> **Done 2026-12-28.** All three parts are in: `RCHE`, the search and address columns, and `TIDX`. Entries, streets, addresses, tile locations and road nodes are the same as in the old packs, and all sets give the results of 9.2. By the shares of Ohio and Quebec, North America loses about 390 MiB (the review said 245); that is an estimate until 9.6.

- **`RCHE`:** a down edge that is an up edge of the same node turned round only says which one, and a node where all are is one bit. The rest is in columns. A block decodes in 4.0 µs instead of 4.7.
- **`SENT`, `SSTR`, `ASTR`, `ALSE`:** one field of every record after another (`crates/core/src/columns.rs`); points, street IDs, numbers and postcodes are differences; an address says only when it is not on the side its number's parity was last on.
- **`TIDX`:** keys, layer masks and frame lengths in columns, in one zstd frame per block with a 16 KiB dictionary.
- The builder checks these sections with the app's decoders instead of its own copies.
- The top of the road hierarchy that the app reads ahead is 20 MiB before compression instead of 32, which is about the same nodes. In Ohio it is slightly larger, so node numbers shift there.
- **Kept:** 32 nodes per `RCHE` block. 64 would save about 5% more of the section, but a cold long route would read half as much again and take longer.

| Bytes | Delaware | Ohio | Quebec |
|---|---:|---:|---:|
| `RCHE` | 2,194,444 → 1,605,242 | 31,191,301 → 22,160,076 | 11,129,888 → 8,067,773 |
| `SENT` | 495,471 → 377,230 | 4,287,909 → 3,228,020 | 4,980,986 → 4,000,278 |
| `ASTR` | 634,327 → 552,683 | 7,492,257 → 6,383,757 | 5,527,873 → 4,964,417 |
| `ALSE` | 298,521 → 207,194 | 1,788,327 → 1,326,018 | 1,269,622 → 980,616 |
| `SSTR` | 243,951 → 191,837 | 2,317,386 → 1,790,109 | 1,309,760 → 991,683 |
| `TIDX` (with 9.2) | 25,002 → 15,928 | 361,189 → 194,894 | 4,553,619 → 991,154 |

**Speed.** Address queries take as long as before and read 117 MiB instead of 144 (Ohio's set). An `SSTR` block takes longer (188–194 µs instead of 146–158) but holds about 35% more streets.

## 9.5 Check the regions

> **Done 2026-12-28.** Built with the release profile from the inputs of 2026-10-01. No set has a worse result than in 9.1.

| Pack | After 8.5 | After 9.4 | Change |
|---|---:|---:|---:|
| Delaware | 15,340,448 B | 12,100,512 B | −21% |
| Ohio | 202,851,232 B | 156,267,424 B | −23% |
| Quebec | 625,492,896 B | 405,730,208 B | −35% |

| Set | Delaware | Ohio | Quebec |
|---|---|---|---|
| Queries, first | 6/6 | 111/111 | 81/82 (the other in the top 5) |
| Addresses, first at its point / the same address | – | 331 / 332 of 334 | 324 / 333 of 333 |
| Routes | – | 26/26 | 22/22 |
| 200 random routes that differ from Dijkstra | 0 | 0 | 0 |

- **Damage test:** 8 trials per section on Delaware, no panic.
- **On the map:** 35 views of Ohio and Quebec are the same to the pixel as after 9.2.
- **Building:** 22 s and 1.2 GiB for Delaware, 81 s and 2.2 GiB for Ohio, 98 s and 4.5 GiB for Quebec, all three at once. Two builds with different compiler settings gave the same bytes.
- **Against the review:** it expected `RGEO` −38% and got −42%, `RCHE` −17% and got −29%. Its 6,950 MiB for North America becomes about 6,700 by these shares.

## 9.6 Fetch again and rebuild North America

> **Done 2026-12-29**, programs of `79244e0`, released as 1.1.0. Fetched, built, verified and checked: **6,693 MiB in 2 files** instead of 9,414 in 3. The version is set to 1.1.0. The laptops have run it from the stick. **2026-12-29: built again** with the whole ocean and cafés, **6,752 MiB**, checked, and run on the laptops. Open: the slowest keystrokes on the E6430 are just over phase 2's target ([below](#the-last-build-on-the-laptops)).

- [x] Fetch the newest data into a separate folder (`$OMP_WORK/refresh`), so the inputs of 2026-10-01 stay until the new map is checked.
- [x] Build and `verify`.
- [x] The North America query, address and route sets; the size and speed of 8.4's search; the home view.
- [x] Sizes in the roadmap, the README, BUILDING.md and the format's description.
- [x] The old laptops (E6430, both Latitude 7490s): **z12's speed and memory** (9.2), then the usual flights and searches.
- [x] A real stick.
- [x] Build North America once more, with the whole ocean (`--all-ocean`) and what the laptops decide about z12.
- [x] Release 1.1.0: the tag `v1.1.0` and a GitHub release with the Windows and Linux programs in one zip, without a map.

**Decided 2026-12-28 (owner).** The ocean is kept whole, about 85 MiB, since the pack has shrunk so much: `build --all-ocean`, which `tools/build-north-america.sh` now gives. The rebuild waits until the laptops are done. The October inputs and pack stay on the data disk for now, for reference. **2026-12-29:** deleted after the release. The new inputs are now `$OMP_WORK/inputs` and the last build `$OMP_WORK/packs/north-america`. Kept from October: the extracts of Delaware, Indiana, Ohio, Ontario and Quebec (2026-10-01) for test builds, their outlines, and Statistics Canada's ODA files.

**The laptop test**, prepared 2026-12-28 on the 16 GB stick (`OMPTEST`, now exFAT): the release as `tools/package.sh` makes it, with CI's programs of `d319d88` and the pack above, and `laptop-test/` beside it. `run-test.bat` or `run-test.sh` flies North America cold, warm and with phase 4's features, then `z12.toml`, a flight over lakes and woods in Quebec, by turns on two packs that differ only in where water and land cover stop: z13 (509 MiB) and z12 (376 MiB). The results of November cannot answer that, as the app has changed since. On the development machine (llvmpipe, one run each) the two are level: frame p95 27.4 and 27.1 ms, peak RSS 201 and 206 MiB. What was on the stick before, but for the October pack, is in `$OMP_WORK/stick-backup-2026-12-28`.

**On the laptops**, 2026-12-28 (the owner, from the stick; logs in [baselines/9.6](baselines/9.6)). All 33 flights ended well, with no tile errors. The owner also used the app by hand on each and saw nothing wrong, without going through the list in the stick's README. The E6430 now runs Debian 13 instead of Windows 10, and one 7490 Fedora 45 (in November the Linux one had Debian), so only the Windows 7490 compares directly with November.

| z12 flight, frame p95 of runs 1–3 | To z13 | To z12 (9.2) | Peak RSS, both |
|---|---|---|---|
| E6430, Debian (GL) | 18.0 / 17.9 / 18.2 ms | 17.4 / 17.8 ms | 114–115 MiB |
| 7490, Fedora (Vulkan) | 6.3 / 6.5 / 6.4 ms | 6.5 / 6.9 / 6.5 ms | 92–93 MiB |
| 7490, Windows 11 (DX12) | 11.2 / 11.1 / 10.6 ms | 11.3 / 10.4 / 11.5 ms | 305–306 MiB |

The E6430's third z12 run is left out: its screen went blank and the app drew one frame a second.

| North America, cold / warm | 7490 Windows, November | 7490 Windows, now | 7490 Fedora | E6430 Debian |
|---|---|---|---|---|
| Frame p95 | 12.4 / 11.8 ms | 10.0 / 9.7 ms | 7.3 / 7.2 ms | 18.7 / 18.6 ms |
| Peak RSS | 556 / 546 MiB | 565 / 554 MiB | 298 / 297 MiB | 325 / 315 MiB |
| First route | 6.2 / 1.35 s | 5.2 / 1.10 s | 5.0 / 1.52 s | 4.9 / 0.78 s |
| Keystroke p50 | 133 / 100 ms | **166 / 142 ms** | 253 / 285 ms | 117 / 86 ms |
| Keystroke p95 | 581 / 381 ms | **753 / 568 ms** | 981 / 1,067 ms | 498 / 317 ms |

**Search had become slower, fixed the same day.** The bench's nine searches typed letter by letter, all 160 keystrokes, warm on the development machine:

| Version | Pack | p50 | p95 | Sum |
|---|---|---:|---:|---:|
| November (`cb9f322`) | October | 16.5 ms | 79.6 ms | 3.9 s |
| Phase 7 (`e4d698b`) | October | 15.0 ms | 85 ms | 3.9 s |
| 8.5 (`976bec3`) | October | 25.4 ms | 91.7 ms | 5.2 s |
| 9.6 (`9e6de1b`) | New | 29.1 ms | 112.8 ms | 6.0 s |
| Fixed | New | **11.5 ms** | **81.8 ms** | **3.7 s** |

- Since 8.3 and 8.4 every candidate's name was split into words up to five times, for lettered county roads, states' routes and numbered routes. Now it is split once, and only a name with a number is looked at as a route.
- A keystroke unpacks some 240 blocks of entries and made strings of every name in them; a quarter of the time was `malloc` and `free`. The names now stay as stored and only the entries asked for become strings. More blocks fit in the same 12 MiB, so a quarter less is read. Of a larger cache, 24 MiB would give another 10%; not taken.
- The pack is not affected: all 14.6 million entries and the words of their 16.8 million names are the same with the old and the new code. The query and address sets give the same answers on North America, in 28 instead of 46 ms (p50). On the laptops: [below](#the-last-build-on-the-laptops).

**Two wrong results seen in the flights**, the same in November:

- "45201" gave 05201 in Vermont. It is a Cincinnati code of post-office boxes only, not in the data, and all codes one digit away counted the same. Fixed in the search: a code that begins with other characters than the first three asked for comes after those that share them, so Cincinnati's come first.
- "Tim Hortons Kingston" gave a McDonald's, which was a Tim Hortons until 2022 (`old_name`). Fixed in the builder, so from the next build: the old names of restaurants, fuel and charging stations and hotels are left out; those of stadiums, museums and the like stay. The real ones are still not found: they are `amenity=cafe`, which is not on the map or in search (phase 2, decision 7). On 2026-12-27 North America has 69,956 named cafés, 4,136 of them Tim Hortons and 13,149 Starbucks, beside 194,547 fast-food places and 278,842 restaurants. **Decided 2026-12-29 (owner): cafés are added**, on the map from z14 with their own icon, in the *Food* layer and in search. They make Ohio 45 KB larger (156,312,480 B); its sets pass (113 of 113 queries, 331 / 332 of 334 addresses).

**The last build**, 2026-12-29, commit `79244e0`: 27 min 48 s, peak 10,019 MiB, 6,752.2 MiB in 2 files, 59 more than the day before; `verify` passes. The same data, with the ocean whole, cafés, and no old names of businesses.

- **Sets:** 45 of 48 queries first and 47 in the first 5 (three are new: "45201", "Tim Hortons Kingston", "Starbucks Seattle"); addresses 967 at their point and 987 the same address, "what's here" 996; routes 72 of 72; 40 random routes and their variants do not differ from Dijkstra.
- One address fewer than the day before, "2809 Hamilton Drive, Graford, TX": its street is at the edge of the 400,000 entries of a word's list that a keystroke reads. The search after a pause finds it, 0.3 s in all; there both packs give 971 / 991.
- **The ocean** is whole from the Bahamas to Trinidad. Seen, not fixed: hair-thin lines of land beside a few islands (Andros), where the ocean's data is cut into squares.

### The last build on the laptops

2026-12-29, from the stick, by the owner, who also used the app by hand and found nothing wrong. Logs in [baselines/9.6/final](baselines/9.6/final). The E6430 ran twice: with the Debian disk, and with the Windows 10 disk of November's test back in. All 9 flights ended well. One warm run each:

| Warm | Keystroke p50 / p95 | 2026-12-28, before the search fix | November | Frame p95 (November) | Peak RSS |
|---|---:|---:|---:|---:|---:|
| Latitude 7490, Windows 11 | 65.8 / 389 ms | 141.6 / 568 ms | 99.9 / 381 ms | 9.96 ms (11.8) | 548 MiB |
| E6430, Windows 10 | 49.9 / 289 ms | – | 63.5 / 233 ms | 16.53 ms (16.34) | 3,767 MiB (3,910 in November) |
| E6430, Debian 13 | 49.8 / 231 ms | 85.5 / 317 ms | – | 18.57 ms | 312 MiB |

- **The search fix holds:** the typical keystroke takes about half as long as the day before, and 21–34% less than in November.
- **Not better: the slowest keystrokes.** On the E6430 with Windows 10 p95 is 289 ms instead of 233, over phase 2's 250 ms. It comes from long addresses: "8723 River Road, Amar" has a p95 of 397 ms instead of 284. The other searches are level or faster than in November. Not looked into.
- The "cold" runs were not cold for the search (it opened in about 60 ms instead of 760–1,100), so they are not compared.

**The data.** 35 GB in under an hour: OpenStreetMap of 2026-12-27, the current OpenAddresses, NAR and ocean. The Census server gave an error page for one file, `tl_2026_30005_addrfeat.zip` (Blaine County, Montana), twice. The copy of 2026-10-24 stands in for it, with its manifest entry; the 3,222 TIGER files that are in both downloads are identical.

**The build.** 28 min 35 s, peak 9,997 MiB, 16.0 GiB of temporary files; `verify` passes. The manifest in the pack says builder 1.0.0, as it was built before the version changed.

| MiB | Before | After |
|---|---:|---:|
| Roads | 1,837 | 1,842 |
| Water | 1,779 | 1,109 |
| Land cover | 1,255 | 731 |
| Waterways | 1,158 | 553 |
| Hierarchy (`RCHE`) | 880 | 628 |
| Segments (`RGEO`) | 1,254 | 732 |
| Tile index (`TIDX`) | 67 | 16 |
| Entries (`SENT`) | 196 | 137 |
| Search lists (`SPST`) | 48 | 60 |
| **Pack** | **9,414** | **6,693** |

The data is three months newer and the ocean is clipped, so not all of the difference is phase 9's.

**The sets**, beside the October pack with the code of 8.5, the last that reads it:

| Set | October pack | New pack |
|---|---|---|
| Hand-written queries, first / top 5 | 40 / 43 of 44 | 42 / 44 of 45 |
| 1,000 addresses of the October pack, first at its point / the same address | 966 / 981 | 946 / 967 |
| 1,000 addresses of its own | 966 / 981 | 968 / 988 |
| "What's here" at its own addresses | 995 | 996 |
| Routes | – | 72 of 72 |
| 40 random routes and their variants that differ from Dijkstra | – | 0 |

- **The address set is redrawn.** On the old one the new pack finds 20 fewer, because towns and streets have other names now. Of the 16 that found nothing right, most were corrected ("Cincinnati Ham Oh" is Cincinnati, "2634 W ST" is on West 1st Street). Some are a matter of taste: Ancaster is Hamilton, and one address in Soddy-Daisy has its county for a town.
- **Reads.** The query set reads 96 MiB instead of 177 and the address set 2.6 GiB instead of 3.5.
- **Fixed: "Autoroute 40" gave Route 40 in California.** Since 8.4 every numbered route is posted under `route`, and with thousands of routes 40 the 300 looked at left out Quebec's. The ones with the word as written are now looked at too. This is in the search, not the pack. The rebuilt regions were too small to show it.
- **Worse: "1600 Pennsylvania Avenue"** with no town gives streets of just that name (Southport, New York first) before Washington's, whose names end in Northwest and Southeast. With ", Washington" the White House is first. Before, the first was 1600 Pennsylvania Avenue Southeast.
- **Home.** The app opens on the continent, from British Columbia to Guatemala, and uses 223 MiB there.

**Found on the way:**

- The ocean ends at the outline of the extract, in steps, and is drawn as land beyond it: in the Atlantic east of the Bahamas and in the Caribbean, on the view the app opens on. That is `--clip-poly`, which saves 87 MiB. Fixed for the next build (`--all-ocean`).
- OpenAddresses' file for Sandoval County, New Mexico (`us/nm/sandoval/county`) has 1.17 million addresses whose points are all in San Diego County, California. It was the same size in October. They match no street in New Mexico and take up room. Not fixed: `build` could leave out a file whose points are far outside its state.
- "1324 6th Street, Greeley, CO" is in the pack, at its point, but the search says the number is not found (not fixed). It did not find it in the October pack either.
