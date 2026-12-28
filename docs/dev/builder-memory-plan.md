# Builder memory: North America on a 16 GB machine

*Written 2026-12-27, from measurements and a throwaway prototype. Comes before phase 8, which works in the same code ([roadmap](../roadmap.md#phase-8-the-builder-keeps-the-data-it-should), step 8.0).*

Building all of North America peaks at 43.5 GiB, which few machines have. The prototype did it in **16.4 GiB and 40 minutes** (today 45) by keeping data on disk between stages. The owner chose to go further, to a build that fits a machine with 16 GB (2026-12-27). A somewhat longer build is fine; a faster one is welcome.

**No pack changes.** Every step gives byte-identical packs.

## Target

A full North America build (`--addresses all`) finishes under a hard limit of **13 GiB that includes the file cache**, without swap. A 16 GB machine has a little over 15 GiB to use, and the system and a browser need the rest. If 12 GiB works at a similar speed, better.

- The limit has to include the cache. The prototype's own memory would have looked fine in a run that crawled because its files no longer fitted in the cache.
- So the program's own memory should stay at or below about **11 GiB**, leaving 1–2 GiB for the cache.
- Build time: aim for today's 45 minutes on the development machine, and accept up to about an hour.
- Temporary disk goes from 7.6 GiB to about 20 GB (an estimate). That is accepted, and goes in [BUILDING.md](../BUILDING.md).

## Status

| Step | State |
|---|---|
| M1 Tools and a reference pack | **Done** 2026-12-27 |
| M2 The location file under a tight limit | **Done** 2026-12-27: no location file, join by ranges of nodes |
| M3 Streets | **Done** 2026-12-27: 8.0 GiB, was 32.6 |
| M4 Routing sections | **Done** 2026-12-27: 8.7 GiB, was 24.2 |
| M5 Tiles | **Done** 2026-12-27: 6.9 GiB, was 41.1 |
| M6 Address merge | **Done** 2026-12-27: 9.8 GiB, was 38.3 |
| M7 Graph and hierarchy | **Done** 2026-12-28: 9.0 and 9.4 GiB, were 36.6 and 28.2 |
| M8 Search, address tables, finished sections | **Done** 2026-12-28: 7.4 GiB, was 33.1; the whole build peaks at 9.7 |
| M9 The whole build under the limit | **Done** 2026-12-28: 12 GiB with the cache; 32 minutes, or 52 on 4 cores |

## How to work

- M2 comes first because the design of the tile stage depends on its answer. Then the two stages that are hardest to shrink (M3, M4): if they cannot reach 11 GiB, we want to know before doing the rest. Then the easier ones.
- One stage per commit, with tests, and byte-identical packs each time (see [How to test](#how-to-test)).
- Until M9 the other stages still need more than 13 GiB, so run North America under a larger limit and judge a step by **its own stage's peak**.
- The prototype is on the branch `builder-memory-prototype`. **It exists only on the owner's machine**, is for reference and must not be merged: no tests, some existing ones broken, never run through `fmt` or `clippy`. Read it with `git show builder-memory-prototype:<path>`; start with `tools/ramtest/README.md`, which also explains its logs. Write the real code fresh.

## Measurements

Development machine (Ryzen 7 5700X with 16 threads, 62 GB of RAM, SATA SSDs, data on exFAT). "Today" is M1's [reference build](baselines/builder-memory/north-america-stages.txt) (`--bands 3`, 56 GiB limit, cold start). "Prototype" is run `na3` (`--bands 26`, 30 GiB limit, built without LTO).

Peaks are the program's own memory, sampled every second, without file cache or mapped files. The overall peak of 43.5 GiB quoted above is the resident memory of the [2026-11-04 build](baselines/na-build/stages.txt); the same figure for the reference build is 41.4 GiB.

| Stage | Today, GiB | Prototype, GiB | Today, s | Prototype, s | Step |
|---|---:|---:|---:|---:|---|
| Admin areas | 1.7 | 2.4 | 62 | 56 | |
| Tiles: read and place | 41.1 | 6.0 | } 653 | 226 | M2, M5 |
| Tiles: cut | 25.8 | **12.8** | | 171 | M5 |
| Addresses: read and merge | 38.3 | **13.8** | 893 | 602 | M6 |
| Streets | 32.6 | **15.2** | 107 | 93 | M3 |
| Address tables | 33.1 | **13.2** | 63 | 62 | M8 |
| Search | 12.8 | 9.5 | 35 | 31 | M8 |
| Routing graph | 36.6 | **13.6** | 229 | 242 | M7 |
| Contraction hierarchy | 28.2 | **13.9** | 376 | 452 | M7 |
| Routing sections | 24.2 | **16.4** | 137 | 203 | M4 |
| Dictionaries | 8.3 | 7.1 | 27 | 37 | |
| Compress and write | 8.9 | 7.6 | 156 | 167 | |
| **Whole build** | **41.1** | **16.4** | **2,853** | **2,389** | |

Bold prototype figures are over the 11 GiB aim. The whole-build times include the block index (114 s cold in the reference build), time zones and other small parts. Today's leaves out 118 s spent saving stages for reuse.

Other runs:

| Run | Today | Prototype |
|---|---|---|
| Ohio with addresses of OH, IN, DE, WV, PA | 4,345 MiB, 99 s | 2,897 MiB, 80 s |
| `graph` alone on North America | 30.0 GiB, 258 s | |
| `ch` alone on North America | 22.8 GiB, 359 s | |

### What was checked, and what was not

- Ohio, without addresses and with those five states: byte-identical to today's builder.
- North America: `verify` passes. Tiles, tile index, streets, search and address sections have the baseline's sizes. The graph and hierarchy have the same counts as today's unmodified commands (68,439,922 nodes, 164,509,197 edges, 110,552,513 shortcuts). Routing sections differ slightly from the baseline (`RCHE` 879.2 MiB, was 880.4), because the routing code has changed since November.
- **Not checked:** the North America pack byte for byte, since no pack from today's code existed to compare with (M1 makes one); unit tests; Windows; and any complete run under 30 GiB.

## Where the memory goes today

- `Pbf::pass` collects every block's output before any of it is used, and emptied vectors keep their space: 17.2 GiB just to mark which nodes are needed.
- Node locations take 14 GiB: 8 bytes for each of 1,624,312,075 nodes, plus 1.75 GiB for the set.
- A band's features are many small vectors, all in memory at once. Each band reads the whole PBF again, and the water file (7 s).
- An address record is five `String`s, about 264 bytes, for 44 million OSM records plus up to 33 million per state (Texas; Florida 32, California 22).
- 16.2 million streets with their points stay in memory through the merge; so do 136 million finished addresses and their votes.
- After writing the address sections, `store::sections` decodes all 136 million again, only to compare the count.
- The graph holds way references, coordinates, ways, edges and the finished graph together. The hierarchy keeps the whole graph, and the lists of nodes it is done with. The routing sections hold the graph, the hierarchy and their own output.
- Finished sections stay in memory until the pack is written.

## What worked

- **Spill files.** Compressed chunks (zstd level 1) written in order and read back in parallel or in batches, and a "stash" that parks a finished value on disk until it is needed. Most of the savings are this. The disk kept up: the build got faster.
- **Read ways and nodes once for all bands.** Compact way records go to a spill file (3.2 GiB) while the needed nodes are marked; ways are placed once; features go to one file per band (9.6 GiB). Bands are then loaded and cut one at a time.
- **Compressed node locations.** Blocks of 64 nodes, delta coded and bit-packed, take 5.06 bytes per node: 7.8 GiB on disk, plus 2.1 GiB in memory for the set and index. Memory-mapped, with a small cache of decoded blocks per thread.
- **Compact records.** An address in one allocation; streets in flat arrays with shared names (3.7 GiB for all 16.2 million).
- **States merged independently**, several at once within a memory budget, and their results joined in a fixed order, which keeps the output identical. Finished addresses (1.3 GB) and votes (2.6 GB, then counted per piece and city) go to disk.
- **Freeing early.** The graph's geometry is parked while the hierarchy is built; `contract` takes the graph by value and drops it once its own arcs exist; contracted nodes' lists go to disk (2.0 GiB).

## What went wrong

- **The location file fell out of the cache.** Run `na1`, 14 GiB limit: by the time ways were placed, the file's start had been evicted, and random 4 KiB reads at about 30 MB/s made it crawl. It was stopped. Reading the file back in order first takes 1–13 s and should fix it, but that was only tried under 30 GiB. (M2: it does fix it, but M2 chose a design without the file.)
- **The address self-check** killed run `na2` at a 24 GiB limit. The prototype removes it; the real version should count while streaming, not drop the check.
- **Reading cold is slow.** The index of PBF blocks takes 110 s from a cold disk (33 s warm): small reads with read-ahead pull in most of the 19 GB. On a 16 GB machine the file is never cached, so every pass over it is a real read.
- `provenance.start_hashing` reads all inputs while the first stage reads the PBF, and competes for the disk.
- **States at once gave only about 1.5× speed.** Compressed source size predicts a state's memory badly.
- The hierarchy took 80–90 s longer than today. The cause is not known; no LTO and the spilling are the suspects.
- The set of needed nodes takes about 1.9 GiB for any region, even Delaware. Smaller pages would fix that.

## Steps

### M1. Tools and a reference pack

> **Done 2026-12-27**, in the commit that adds `tools/ramtest/`.
> - **Scripts:** `run.sh` drops whichever `.pbf` files the command names from the cache, and stamps each log line with the time, so `stages.py` needs no guessing. The old logs on the prototype branch do not fit the new `stages.py`.
> - **References**, from `d833e7e` (its builder is `e4d698b`'s): checksums, logs and stage tables in [baselines/builder-memory](baselines/builder-memory/north-america.sha256); the packs are in `$OMP_WORK/reference/`. Ohio is `9af66342…`, as the prototype gave: 97 s, 3.9 GiB. North America passes `verify`: 9,412.5 MiB, 41.1 GiB of its own memory, 2,971 s including 118 s of saving stages.
> - **Skipping stages:** `build --reuse-stages` already does it (see [How to test](#how-to-test)). Ohio is byte-identical when saving and when reusing, and with 1 band instead of 3.
> - North America's saved stages (29 GB) are in `$OMP_WORK/tmp/ramtest/na/cache/`, for M3 and M4; pass `--temp $OMP_WORK/tmp/ramtest/na --reuse-stages`. Not tried yet: a North America build that reuses them, nor a second full one to confirm that its checksums repeat.

- Bring `run.sh` and `stages.py` over from the branch (`tools/ramtest/`) and tidy them: the North America file name is fixed in `run.sh`.
- Build North America with today's code, under a 56 GiB limit, and keep its checksums. Build the Ohio reference with the five states.
- Look for a hidden option that skips stages, so that a streets or routing test need not cut tiles first.

**Done when** the scripts are committed and both references exist, with their checksums in `docs/dev/baselines/`.

### M2. The location file under a tight limit

> **Done 2026-12-27.** Measured with the prototype; no builder code changed yet (M5 writes it).
>
> **Design: split by location.** There is no location file, no memory map and no new dependency.
> 1. The way pass marks the needed nodes and writes two spill files with matching chunks: the way records (0.5 GiB) and their node references (2.5 GiB).
> 2. The node pass runs in file order and fills a plain table, 8 bytes a node, for one range of 410 million needed nodes at a time (3.1 GiB; 4 ranges for North America). When a range is full, all reference chunks are read in parallel, and the coordinates of the references in that range go to a third file: for each range, one piece per way chunk (6.8 GiB in all). A node missing from the PBF is a 0.
> 3. The set and the table are freed. Ways are then placed by reading, for each chunk, its records, its references and its 4 coordinate pieces. A reference's ID says which piece holds its coordinates.
>
> Everything is read and written in long runs, so little depends on the cache.
>
> **Results**, North America. "Nodes" includes the joins, or reading the file back. Own memory is the highest during both parts.
>
> | Design | Limit, GiB | Nodes, s | Ways, s | Both, s | Own, GiB |
> |---|---:|---:|---:|---:|---:|
> | Location file, mapped (`na3`) | 30 | 67 | 60 | 126 | 4.5 |
> | Location file, mapped | 13 | 118 | 129 | 247 | 4.7 |
> | **Split, whole run from the start** | **13** | **110** | **71** | **181** | **6.3** |
> | Split, resumed | 13 | 111 | 85 | 195 | 5.3 |
> | Split, resumed | 12 | 134 | 101 | 235 | 5.3 |
> | Split, resumed | 8 | 147 | 114 | 261 | 5.2 |
> | Location file, mapped, resumed | 12 | 119* | 121 | 240 | 3.8 |
> | Location file, mapped, resumed | 8 | 120* | 262 | 381 | 3.8 |
> | Location file, positioned reads, resumed | 13 | 119* | 149 | 267 | 3.8 |
>
> "Resumed" runs started from saved spill files, dropped from the cache, and lack about 1 GiB that a whole run holds (admin areas, relations). \* These skipped the node pass; its 100 s from the mapped 13 GiB run is added.
>
> - The features are the same in every run: an order-independent checksum over all of them, for nodes and for ways. Relations were not part of the checksum.
> - Reading the file back first does fix the crawl of run `na1`. At 12 GiB the two designs are about equally fast, and one run each with 15–40 s of disk noise does not prove the split faster there. It was chosen because it does not collapse with less cache (8 GiB), and needs neither a map nor a dependency.
> - Up to the band files, the whole split run took 365 s at 13 GiB. `na3` needed about 330 s at 30 GiB.
> - Temporary disk while ways are placed: 3.0 GiB of ways, 6.8 of coordinates, and up to 9.4 of band files, about 19 GiB.
> - **Left open, for M5:** cutting the tiles at 13 GiB was not run (12.8 GiB of its own in the prototype). A smaller table means less memory and more joins: a join took 3–18 s. Fewer threads and Windows were not tried.
> - The experiment and its logs are on the branch `builder-memory-m2-experiment`, on the owner's machine only, like the prototype: `OMP_LOCS=split`, `map` or `pread`; logs in `tools/ramtest/logs/m2/`.

Run the prototype's tile stage alone (`OMP_STOP=bands`) on North America at 13 GiB, and at 12. The step needs 4.8 GiB of its own and wants 7.8 GiB of cache, so 13 is close.

If it is too slow, in this order:
1. Split the work by location: sort way references into ranges of nodes, and hold only one range's locations at a time. Then no cache is needed, at the cost of more spill.
2. Keep fewer ways in flight, or shrink the 2.1 GiB set and index.

Prefer positioned reads to a memory map if they are as fast. The workspace denies `unsafe`, a map would add a dependency, and damaged or truncated files must be errors, not crashes.

**Done when** a design is chosen and written here, with its time and memory at 13 GiB.

### M3. Streets

> **Done 2026-12-27**, in the commit that adds `crates/builder/src/spill.rs`.
>
> | North America | Before | Now |
> |---|---:|---:|
> | Streets, peak of own memory | 32.6 GiB | **8.0 GiB** |
> | Streets, time | 107 s | 49 s, and 8 s to park the addresses |
> | Left when the stage ends | 21.9 GiB | 5.6 GiB |
>
> North America (tiles, graph and hierarchy reused, addresses merged again) and Ohio, with and without addresses, are byte-identical to the references.
>
> - **Spill files** (`spill.rs`): a list in compressed, checksummed chunks, read back whole or chunk by chunk, deleted when dropped. The merge's lists wait in them while the table is built (4.0 GiB on disk, in `--temp`); the votes are read chunk by chunk and counted per piece and city.
> - **Flat arrays** for the street ways (`osm::Ways`), the pieces, the table and its geometry, with names as indexes. Only the offset where each part starts is stored. Node references are dropped once the touching pieces are known, coordinates once the streets are built.
> - Building the pieces' ends as a sorted list instead of a map, and the streets in batches, took care of the brief peaks. Built streets did not have to go to disk.
> - **Small strings that outlive a stage are expensive.** The first version peaked at 12.8 GiB: the merge's surviving strings kept 4.6 GiB of half-empty pages from being freed. A build that reuses the merge does not show this (5.6 GiB at the start of the stage instead of 10.2), so judge a stage by a run that really does the stage before it. M6 should not leave such strings.
> - **Left open:** the lists are spilled after the merge, not during it (M6), and all read back to place the addresses (26.4 GiB in that stage; M6, M8). The stage has not been run under a 13 GiB limit, since the merge before it does not fit one. The `addresses` cache version went to 3, so the saved merge in `$OMP_WORK/tmp/ramtest/na/cache/` is a new one.

Prototype 15.2 GiB; 13.7 with the streets built, 10.9 for the table alone. Includes the spill file and the compact streets it reads. Ideas, none tried:
- Compute the running length along a street when it is needed, instead of storing an `f64` per point.
- Intern names; flat arrays for parts instead of vectors of vectors.
- Write built streets to disk as they are finished.
- Drop node references as soon as the adjacency is built.

**Done when** the stage peaks at 11 GiB or less on North America.

### M4. Routing sections

> **Done 2026-12-27**, in the commit that adds `routing::park`.
>
> | North America, full build | Before | Now |
> |---|---:|---:|
> | Routing sections, peak of own memory | 24.2 GiB | **8.7 GiB** |
> | Routing segments (new, between graph and hierarchy) | | 10.2 GiB |
> | Hierarchy, peak | 28.2 GiB | 22.4 GiB |
> | Compress and write, peak | 8.9 GiB | 3.8 GiB |
> | Routing sections, time | 137 s | 142 s, and 19 s for the segments |
> | Whole build | 2,853 s | 2,675 s |
>
> The full North America build without reused stages, one with them, and Ohio with and without addresses are byte-identical to the references.
>
> - **`routing::park`** runs before the hierarchy is built. It writes everything of the graph but its edges to disk, the segments already in their new order and complete but for the new node numbers. So `RGEO` needs neither graph nor hierarchy in memory: about 2.4 GiB while it is made. `RNAM` and `RGRD` are finished there.
> - **`BlockWriter`** sends a section's blocks to disk as they are made, and again once compressed; the dictionary is trained on the same samples as before. The pack is written from there.
> - **Finished sections, tile entries and the ways' streets** go to disk before the graph is read (from M8). They and the freed admin areas had held about 5 GiB; 0.7 GiB is left at that point.
> - The peak is now the start of the stage, with the graph's edges (2.7 GiB) and the hierarchy (4.8) in memory.
> - **Left open:** the segments step holds the whole graph and is the closest to the limit, so M7 should not make the graph bigger. After the hierarchy, only the segment of each edge is needed (4 bytes of 16), so M7 can free the edges earlier. The stage has not been run under a 13 GiB limit, since the stages before it do not fit one. The temporary disk's peak was not measured (M9).

Prototype 16.4 GiB, the highest; 11.6 already at the start of `RGEO`. Ideas, none tried:
- Write raw `RGEO` blocks (2.1 GiB) and compressed ones to disk as they are made.
- Load only the graph fields each section needs, and drop them after.

**Done when** the stage peaks at 11 GiB or less on North America.

### M5. Tiles

> **Done 2026-12-27**, in the commit that adds `pbf/locate.rs` and `tiles/cells.rs`.
>
> | North America | Before | Now | Now, 13 GiB limit |
> |---|---:|---:|---:|
> | Read and place, peak of own memory | 41.1 GiB | 6.2 GiB | 6.2 GiB |
> | Cut, peak | 25.8 GiB | 6.8 GiB | **6.9 GiB** |
> | Read, water and cut, time | 653 s | 272 s | 345 s |
> | Whole build | 2,853 s, 41.1 GiB | 2,253 s, 35.9 GiB | killed in the address read |
>
> The full North America build without reused stages, and Ohio with and without addresses, are byte-identical to the references. The "before" build is M1's; M3 and M4 made part of the whole build's gain. The 13 GiB run started cold and includes the cache. It went over the limit where M6 starts.
>
> - **`pbf::locate`** is M2's design. Ranges end at a page of the node set, so North America has 5, not 4. A file that is not sorted gets a pass per range (unit test only).
> - **Cells instead of bands** (`tiles::cells`): every zoom 6 tile, and every zoom 4 tile and the whole world for z4–z5 and z0–z3, with only the features shown there. Features are clipped to the cell on their way to disk, by the same cuts the pyramid makes, so a big forest does not come whole with each tile. North America has 1,888 cells, 10.0 GiB on disk; the largest takes 1.0 GiB in memory.
> - **`--bands` is gone.** Cells are cut in groups of at most 3 GiB of features (11 groups); that constant, `CUT_BYTES`, sets the peak of the cut.
> - The water file is read once. Relation members' coordinates stay in memory, compact (1.3 GiB), since the read's peak is the table of locations.
> - Tile entries now go to disk right after the stage. Search's features stay in memory (part of the 1.6 GiB left when the stage ends).
> - **Temporary disk:** 17.2 GiB at the highest during this stage (sampled every 5 s), near the end of the cut, with the cells and the tile store both there.
> - **Left open:** the set of needed nodes still takes about 1.9 GiB for any region. The `tiles` cache version went to 4, so the saved tiles in `$OMP_WORK/tmp/ramtest/na/cache/` no longer match.

Reading ways and nodes once, with [M2's design](#m2-the-location-file-under-a-tight-limit). The largest band sets the peak, 12.8 GiB with 26 bands. Ideas:
- Split by zoom 6 tile, or into groups of similar size, instead of by column. The densest columns are several times the rest.
- Relation members' coordinates (1.3 GiB) to disk.
- ~~Decide what `--bands` means afterwards~~: dropped.

**Done when** the stage peaks at 11 GiB or less and reads the water file once.

### M6. Address merge

> **Done 2026-12-27**, in the commit that adds `addr/names.rs`.
>
> | North America | Before | Now | Now, 13 GiB limit |
> |---|---:|---:|---:|
> | Read, peak of own memory | 38.3 GiB | 7.0 GiB | 6.7 GiB |
> | Merge, peak (during Texas) | 34.9 GiB | **9.8 GiB** | **9.5 GiB** |
> | Read and merge, time | 893 s | 449 s | 462 s |
> | Whole build | 2,853 s, 41.1 GiB | 1,850 s, 29.5 GiB | killed in the address tables (M8) |
>
> The full North America build without reused stages, and Ohio with and without addresses, and saving and reusing its stages, are byte-identical to the references. "Before" is M1's build; M3 to M5 made part of the whole build's gain.
>
> - **Reading:** the streets, addressed buildings and interpolation lines are joined with their nodes by `pbf::locate`, like the tiles. OSM address points go to disk split by state (0.55 GiB).
> - **Records are normalized as they are read** (`Records`): each source file, or 4 MiB of one, gets its own lists of strings, and the parts are appended in order, which gives the same numbering as before. Big files are now parsed on several threads.
> - **A state's results go to disk before the next state** (`Merged` holds spill files, 4.0 GiB in all). They are no longer parked after the merge. With `--reuse-stages` these files are the cache's, beside the `.bin`. The `addresses` cache version went to 4.
> - **Strings that outlive a state are in one piece of text** (`addr::names`), so they no longer keep freed pages; M3 had found this.
> - The first version peaked at 12.4 GiB. Handing back freed memory after a state's files are read, and joining touching streets one name at a time instead of with a map of all nodes, took off 2.6.
> - The zip crate searched all 1.6 GB of the NAR file three times per province, about 5 s each. It is now told where the archive starts.
> - States are still merged one at a time; it was fast enough without the memory budget the prototype needed.
> - The 13 GiB run started cold, includes the cache, and also shows M3's stage fits: streets peaked at 6.8 GiB and took as long as without the limit.
> - **Left open:** all street ways stay in memory through the merge (3.7 GiB with their node references). Placing the addresses peaks at 21.1 GiB (26.9 before), for M8.

Prototype 13.8 GiB, during Texas. Ideas:
- Normalize source files one by one, so a state's raw records are never all in memory.
- Better estimates of a state's memory (record counts from the last build, or uncompressed size), with the big states alone.
- Streets on disk, or their references as `u32` ranks.

**Done when** the stage peaks at 11 GiB or less, in no more than today's 13 minutes.

### M7. Graph and hierarchy

> **Done 2026-12-28**, in the commit that adds `ch/arcs.rs`.
>
> | North America, full build | Before | Now |
> |---|---:|---:|
> | Routing graph, peak of own memory | 36.6 GiB | **9.0 GiB** |
> | Routing segments, peak | 10.2 GiB (M4) | 9.4 GiB |
> | Hierarchy, peak | 28.2 GiB | **9.4 GiB** |
> | Routing sections, peak | 8.7 GiB (M4) | 7.0 GiB |
> | Graph, time | 229 s | 137 s |
> | Hierarchy, time | 376 s | 324 s |
> | Whole build | 2,853 s, 41.1 GiB | 1,859 s, 20.9 GiB |
>
> The full North America build without reused stages, and Ohio with and without addresses, are byte-identical to the references; the counts are those above. "Before" is M1's build unless marked; M3 to M6 made part of the whole build's gain.
>
> - **Graph:** the ways are joined with their nodes by `pbf::locate`, like the tiles and addresses, and read back twice, a chunk at a time: to find the graph's nodes, and to cut the ways into edges, both in parallel. The edges are sorted from disk. The segments wait on disk while the restrictions hold two copies of the edges.
> - **Hierarchy:** the graph's edges are freed once the arcs exist (`ch::Arcs`). 16,384 nodes at a time share one vector of arcs, packed again when a quarter is unused. A contracted node's list goes to disk.
> - The first version peaked at 11.4 GiB, in the early rounds, which contract millions of nodes each: their lists were copied before any were written, and the allocator kept what the rounds freed. Now each chunk is written as it is gathered, and memory is handed back after every round with over a million nodes left.
> - The prototype's slower hierarchy did not come back; its cause was not looked for.
> - The graph alone (`omp-builder graph`, before the segments went to disk) ran under a 13 GiB limit including the cache, in 176 s. The hierarchy has not been run under one.
> - `graph`, `ch` and `route --check` now write temporary files to `tmp` in the work folder.
> - The saved graph and hierarchy keep their format, so their cache versions are unchanged.
> - **Left open:** the address tables now set the whole build's peak (20.9 GiB), for M8. The temporary disk's peak was not measured again (M9).

Prototype 13.6 and 13.9 GiB. Ideas:
- Way references on disk instead of packed in memory (11.1 GiB at that point); a `WayIn` smaller than 64 bytes.
- Fill the hierarchy's arcs straight from the graph, without the separate `into` array. That peak is brief.
- One pool of arcs instead of a vector per node.
- Build edges in parallel (87 s on one thread today), and find out why the hierarchy got slower.

**Done when** both stages peak at 11 GiB or less, with the same counts as above.

### M8. Search, address tables, finished sections

> **Done 2026-12-28**, in the commit that adds `Entries` to `addr/store.rs`.
>
> | North America, full build | Before | Now |
> |---|---:|---:|
> | Address tables, peak of own memory | 33.1 GiB | **7.4 GiB** |
> | Address tables, time | 63 s | 39 s |
> | Search, peak | 12.8 GiB | 8.1 GiB |
> | Whole build | 2,853 s, 41.1 GiB | 1,706 s, 9.7 GiB |
>
> The full North America build without reused stages, and Ohio with and without addresses, are byte-identical to the references. "Before" is M1's build; M3 to M7 made part of the gains, all of search's among them.
>
> - **Placed addresses go to disk in parts of 131,072 streets**, and the table is freed before they are read back. The parts are sorted and encoded one at a time; a block that is not full at the end of a part goes on in the next, so the parts do not show in the pack.
> - **The self-check** still decodes every address and point, but a block per thread at a time. It made the old peak.
> - Cutting, encoding and checking the blocks now use all threads.
> - No stage is over 11 GiB any more. The highest are the address merge (9.7), the routing segments (9.4) and the hierarchy (9.3).
> - **Left open, for M9:** this run had a 56 GiB limit, so the whole build is still untried at 13 GiB. The temporary disk's peak was not measured again.


- Address tables: 13.2 GiB in the prototype. An `Entry` smaller than 28 bytes, or tables built part by part.
- The self-check counts while streaming.
- Placing the addresses reads the merged ones back a batch at a time since M6; the entries it makes, the units and the unattached addresses are still whole in memory (21.1 GiB at the peak).
- ~~Finished sections go to disk until the pack is written.~~ Done in M4.

**Done when** every remaining stage peaks at 11 GiB or less.

### M9. The whole build under the limit

> **Done 2026-12-28**, in the commit that adds `TempFile` to `spill.rs`.
>
> | North America, all inputs cold, **12 GiB limit with the cache** | 16 threads | 4 cores, 4 threads |
> |---|---:|---:|
> | Whole build | **1,904 s** (32 min) | **3,142 s** (52 min) |
> | Highest own memory (address merge) | 9.6 GiB | 9.4 GiB |
> | Hierarchy, the slowest stage on 4 cores | 337 s | 844 s |
> | Temporary disk, peak (cutting the tiles) | 17.1 GiB | 17.2 GiB |
>
> Both packs are byte-identical to the reference. Stages: [16 threads](baselines/builder-memory/north-america-12g-stages.txt), [4 threads](baselines/builder-memory/north-america-12g-4-threads-stages.txt).
>
> - **Two full builds.** 12 GiB passed, so 13 was not run on its own; 4 threads passed, so 8 was not either. The first ran M8's code, with small jobs beside it at low priority; the second the final code. The final code has not built North America on 16 threads.
> - "4 cores" is `taskset -c 0-3` on the development machine: four real cores with its cache, its memory speed and its SSDs. A real 16 GB machine was not tried, nor a hard disk.
> - **Opening the PBF reads it once from start to end**, for the block index and the SHA-256 together: 37 s cold. The index alone took 41 s that day (110 s in M1), and the hash then competed with the first passes. A damaged extract is now reported in the first minute, not at the end.
> - **Passes are not shared.** The address and graph stages' own way and node passes take about 200 s of the 1,904, part of it their own work, so sharing might save 2 minutes. That is not worth three stages running, and holding memory and disk, at once.
> - **Temporary files go away even when the build is killed**: on Unix they lose their name as soon as they are made, on Windows they are opened as delete-on-close. (So they no longer show in the folder; the build's last line gives their peak.) Tried on Delaware with SIGKILL and with full disks. A killed build still leaves `.building` in the output folder, which the next build there clears; a failed one now removes it. After a power cut, exFAT may count the space as used until the disk is checked.
> - **A full disk** is an error that says how much to keep free: 1.5 bytes per byte of the extract for temporary files, 0.8 for the map. Measured for temporary files: 0.95 for North America, 1.2 for Delaware and Ohio, 1.4 for Quebec.
> - On Windows only the unit tests run (CI); no pack was built there for this step. CI had failed there now and then since M4: a test read a spill file before its last write, and on Windows a read moves the place the next write goes to. Spill files are now written by offset, so the order no longer matters.


- A complete build at 13 GiB from a cold cache; then 12.
- Repeat on fewer threads (8, then 4): 16 GB machines rarely have 16, and per-thread buffers change with them.
- Speed on a disk that is always cold: one way pass and one node pass shared by tiles, addresses and graph; a cheaper block index; hashing that does not compete.
- Spill files are removed after a failed or interrupted build; a full disk is an error that says how much is needed. Works on Windows, where an open file cannot be deleted.
- Measure the temporary disk's real peak. Update BUILDING.md (hardware table), and the roadmap's builder row and risk.

**Done when** the build finishes under 13 GiB, cache included, in about an hour or less on the development machine, the pack equals the reference, and the docs say so.

## How to test

**Always run North America under a limit.** An unlimited run once took the desktop down. `run.sh name limit command…` (in [tools/ramtest](../../tools/ramtest/run.sh)) starts the command in its own scope with that limit and no swap, drops the inputs from the cache first, and logs the output and, every second, the memory to `name.log` and `name.mem` in the current folder. `stages.py name` prints the time and peak per stage from those. Systemd's `13G` means GiB.

The commands below run from an empty folder outside the repository, with `R` the repository and `B` the builder (`$R/target/release/omp-builder`; copy it elsewhere for a long run, so that a `cargo build` does not replace it).

**Ohio, every commit** (about 100 s a build). `sha256sum -c` must say OK:

```sh
$R/tools/ramtest/run.sh ohio 13G $B build $OMP_WORK/inputs/osm/ohio-261001.osm.pbf --out out/ohio --temp tmp \
  --deterministic \
  --addresses US-OH --addresses US-IN --addresses US-DE --addresses US-WV --addresses CA-PE
(cd out/ohio && sha256sum -c $R/docs/dev/baselines/builder-memory/ohio.sha256)
```

Repeat `--addresses` for each state; it does not take a comma-separated list. Without any addresses, the code at `e4d698b` gives `6091e0cd…`.

**North America, once per step** (about 40 minutes): the stage's peak and time, and the pack against the reference:

```sh
$R/tools/ramtest/run.sh na 56G $B build $OMP_WORK/inputs/osm/north-america-261001.osm.pbf --out out/north-america \
  --temp $OMP_WORK/tmp/ramtest/na --addresses all --deterministic
(cd out/north-america && sha256sum -c $R/docs/dev/baselines/builder-memory/north-america.sha256)
```

The output folder must be named `ohio` or `north-america`, since the chunks are named after it.

**Skipping stages.** `--reuse-stages` saves the admin areas, tiles, merged addresses, graph and hierarchy in `<temp>/cache/`, and later builds with the same input and options load them instead (Ohio: 33 s instead of 97, same pack). So a streets test (M3) need not cut tiles or merge addresses, and a routing sections test (M4) skips everything slow before it. Mind that:

- the key does not cover the code: when a stage's saved type or output changes, bump its version in `build/cache.rs`;
- a saved stage is read whole into memory and then decoded, so the `(… reused)` row has a peak of its own, which says nothing about the real build;
- saving a stage with a new key deletes that stage's old file, so give each region its own `--temp`;
- the check before a commit is a full build, without the option.

The references only match the inputs they were made from: after a `fetch --refresh`, make new ones.
