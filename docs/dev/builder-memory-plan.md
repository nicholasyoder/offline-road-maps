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
| M1 Tools and a reference pack | |
| M2 The location file under a tight limit | |
| M3 Streets | |
| M4 Routing sections | |
| M5 Tiles | |
| M6 Address merge | |
| M7 Graph and hierarchy | |
| M8 Search, address tables, finished sections | |
| M9 The whole build under the limit | |

## How to work

- M2 comes first because the design of the tile stage depends on its answer. Then the two stages that are hardest to shrink (M3, M4): if they cannot reach 11 GiB, we want to know before doing the rest. Then the easier ones.
- One stage per commit, with tests, and byte-identical packs each time (see [How to test](#how-to-test)).
- Until M9 the other stages still need more than 13 GiB, so run North America under a larger limit and judge a step by **its own stage's peak**.
- The prototype is on the branch `builder-memory-prototype`. **It exists only on the owner's machine**, is for reference and must not be merged: no tests, some existing ones broken, never run through `fmt` or `clippy`. Read it with `git show builder-memory-prototype:<path>`; start with `tools/ramtest/README.md`, which also explains its logs. Write the real code fresh.

## Measurements

Development machine (Ryzen 7 5700X with 16 threads, 62 GB of RAM, SATA SSDs, data on exFAT). "Today" is the [2026-11-04 baseline](baselines/na-build/stages.txt) (`--bands 3`). "Prototype" is run `na3` (`--bands 26`, 30 GiB limit, built without LTO).

Today's stage peaks are the machine's used memory every 10 s less about 3 GiB for the rest of the system, so they are rough, and short peaks are missed. Only the overall peak, 43.5 GiB, is exact. The prototype's are its own memory every second, without file cache or mapped files.

| Stage | Today, GiB | Prototype, GiB | Today, s | Prototype, s | Step |
|---|---:|---:|---:|---:|---|
| Admin areas | 1.8 | 2.4 | 48 | 56 | |
| Tiles: read and place | 43.5 | 6.0 | } 738 | 226 | M2, M5 |
| Tiles: cut | about 28 | **12.8** | | 171 | M5 |
| Addresses: read and merge | about 34 | **13.8** | 807 | 602 | M6 |
| Streets | about 32 | **15.2** | 93 | 93 | M3 |
| Address tables | about 28 | **13.2** | 53 | 62 | M8 |
| Search | about 22 | 9.5 | 31 | 31 | M8 |
| Routing graph | about 33 | **13.6** | 253 | 242 | M7 |
| Contraction hierarchy | about 32 | **13.9** | 350 | 452 | M7 |
| Routing sections | about 25 | **16.4** | 130 | 203 | M4 |
| Dictionaries | about 25 | 7.1 | 26 | 37 | |
| Compress and write | about 9 | 7.6 | 128 | 167 | |
| **Whole build** | **43.5** | **16.4** | **2,694** | **2,389** | |

Bold prototype figures are over the 11 GiB aim. The whole-build times include the block index, time zones and other small parts.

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

- **The location file fell out of the cache.** Run `na1`, 14 GiB limit: by the time ways were placed, the file's start had been evicted, and random 4 KiB reads at about 30 MB/s made it crawl. It was stopped. Reading the file back in order first takes 1–13 s and should fix it, but that was only tried under 30 GiB. This is M2.
- **The address self-check** killed run `na2` at a 24 GiB limit. The prototype removes it; the real version should count while streaming, not drop the check.
- **Reading cold is slow.** The index of PBF blocks takes 110 s from a cold disk (33 s warm): small reads with read-ahead pull in most of the 19 GB. On a 16 GB machine the file is never cached, so every pass over it is a real read.
- `provenance.start_hashing` reads all inputs while the first stage reads the PBF, and competes for the disk.
- **States at once gave only about 1.5× speed.** Compressed source size predicts a state's memory badly.
- The hierarchy took 80–90 s longer than today. The cause is not known; no LTO and the spilling are the suspects.
- The set of needed nodes takes about 1.9 GiB for any region, even Delaware. Smaller pages would fix that.

## Steps

### M1. Tools and a reference pack

- Bring `run.sh` and `stages.py` over from the branch (`tools/ramtest/`) and tidy them: the North America file name is fixed in `run.sh`.
- Build North America with today's code, under a 56 GiB limit, and keep its checksums. Build the Ohio reference with the five states.
- Look for a hidden option that skips stages, so that a streets or routing test need not cut tiles first.

**Done when** the scripts are committed and both references exist, with their checksums in `docs/dev/baselines/`.

### M2. The location file under a tight limit

Run the prototype's tile stage alone (`OMP_STOP=bands`) on North America at 13 GiB, and at 12. The step needs 4.8 GiB of its own and wants 7.8 GiB of cache, so 13 is close.

If it is too slow, in this order:
1. Split the work by location: sort way references into ranges of nodes, and hold only one range's locations at a time. Then no cache is needed, at the cost of more spill.
2. Keep fewer ways in flight, or shrink the 2.1 GiB set and index.

Prefer positioned reads to a memory map if they are as fast. The workspace denies `unsafe`, a map would add a dependency, and damaged or truncated files must be errors, not crashes.

**Done when** a design is chosen and written here, with its time and memory at 13 GiB.

### M3. Streets

Prototype 15.2 GiB; 13.7 with the streets built, 10.9 for the table alone. Includes the spill file and the compact streets it reads. Ideas, none tried:
- Compute the running length along a street when it is needed, instead of storing an `f64` per point.
- Intern names; flat arrays for parts instead of vectors of vectors.
- Write built streets to disk as they are finished.
- Drop node references as soon as the adjacency is built.

**Done when** the stage peaks at 11 GiB or less on North America.

### M4. Routing sections

Prototype 16.4 GiB, the highest; 11.6 already at the start of `RGEO`. Ideas, none tried:
- Write raw `RGEO` blocks (2.1 GiB) and compressed ones to disk as they are made.
- Load only the graph fields each section needs, and drop them after.

**Done when** the stage peaks at 11 GiB or less on North America.

### M5. Tiles

Reading ways and nodes once, with M2's design. The largest band sets the peak, 12.8 GiB with 26 bands. Ideas:
- Split by zoom 6 tile, or into groups of similar size, instead of by column. The densest columns are several times the rest.
- Relation members' coordinates (1.3 GiB) to disk.
- Decide what `--bands` means afterwards: probably chosen by the builder, and the option dropped.

**Done when** the stage peaks at 11 GiB or less and reads the water file once.

### M6. Address merge

Prototype 13.8 GiB, during Texas. Ideas:
- Normalize source files one by one, so a state's raw records are never all in memory.
- Better estimates of a state's memory (record counts from the last build, or uncompressed size), with the big states alone.
- Streets on disk, or their references as `u32` ranks.

**Done when** the stage peaks at 11 GiB or less, in no more than today's 13 minutes.

### M7. Graph and hierarchy

Prototype 13.6 and 13.9 GiB. Ideas:
- Way references on disk instead of packed in memory (11.1 GiB at that point); a `WayIn` smaller than 64 bytes.
- Fill the hierarchy's arcs straight from the graph, without the separate `into` array. That peak is brief.
- One pool of arcs instead of a vector per node.
- Build edges in parallel (87 s on one thread today), and find out why the hierarchy got slower.

**Done when** both stages peak at 11 GiB or less, with the same counts as above.

### M8. Search, address tables, finished sections

- Address tables: 13.2 GiB in the prototype. An `Entry` smaller than 28 bytes, or tables built part by part.
- The self-check counts while streaming.
- Finished sections go to disk until the pack is written.

**Done when** every remaining stage peaks at 11 GiB or less.

### M9. The whole build under the limit

- A complete build at 13 GiB from a cold cache; then 12.
- Repeat on fewer threads (8, then 4): 16 GB machines rarely have 16, and per-thread buffers change with them.
- Speed on a disk that is always cold: one way pass and one node pass shared by tiles, addresses and graph; a cheaper block index; hashing that does not compete.
- Spill files are removed after a failed or interrupted build; a full disk is an error that says how much is needed. Works on Windows, where an open file cannot be deleted.
- Measure the temporary disk's real peak. Update BUILDING.md (hardware table, `--bands`), and the roadmap's builder row and risk.

**Done when** the build finishes under 13 GiB, cache included, in about an hour or less on the development machine, the pack equals the reference, and the docs say so.

## How to test

**Always run North America under a limit.** An unlimited run once took the desktop down. `run.sh name limit command…` starts the command in its own scope with that limit and no swap, clears the PBF from the cache first, and logs memory every second; `stages.py name` prints the time and peak per stage. Systemd's `13G` means GiB. By hand:

```sh
systemd-run --user --scope -p MemoryMax=13G -p MemorySwapMax=0 omp-builder build …
```

**Ohio, every commit** (about 100 s a build). The SHA-256 must match the reference:

```sh
omp-builder build $OMP_WORK/inputs/osm/ohio-261001.osm.pbf --out out/ohio --temp tmp --bands 3 --deterministic \
  --addresses US-OH --addresses US-IN --addresses US-DE --addresses US-WV --addresses CA-PE
```

Repeat `--addresses` for each state; it does not take a comma-separated list. The prototype gave `9af66342…` with these addresses and `6091e0cd…` without any, the same as the code at `e4d698b`.

**North America, once per step** (about 45 minutes): the stage's peak and time, and the pack against M1's reference:

```sh
omp-builder build $OMP_WORK/inputs/osm/north-america-261001.osm.pbf --out out/north-america \
  --temp $OMP_WORK/tmp/ramtest --addresses all --deterministic
```

Keep the inputs as they are until M9 is done (no `fetch --refresh`), or the references stop matching.
