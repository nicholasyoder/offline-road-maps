# builder-data review

Scope: `crates/builder/src`: `pbf/*`, `tiles/*`, `geom.rs`, `poly.rs`, `tz.rs`, `admin/*`, `street/*`, `search/*`, `addr/*`.
Experiments ran in `~/.cache/orm-review/work-builder-data/` (an instrumented copy of the crates, full Delaware and Ohio builds, `probe/` pack readers). Nothing was written to the data drive.
Timings were taken with other reviewers' jobs running, so treat them as noisy; counts are exact.

## 1. Fixed now

**`addr/sources.rs` `nar`, `oda`: a short CSV row panicked the build.** The reader is `flexible(true)`, so rows with too few fields come through as `Ok`, and `rec[i]` then indexes out of bounds. Scenario: one row cut short in a StatCan NAR or ODA file ends the build in a worker panic that names no file. Fix: a `field(rec, i)` helper that returns "" for a missing field, so the row falls out at the existing GUID, province or lat/lon checks. Test: `a_short_row_is_skipped_not_a_panic`. No change for well-formed rows (by reading; I did not build a Canadian province). `cargo test -p omp-builder addr::` passes. Skipped rows are still not counted (see F6).

## 2. Findings, ranked

### F1. Grid-style house numbers are dropped, silently: about 877,000 Wisconsin records (bug / data loss, HIGH)
- **Where:** `addr/pipeline.rs` `normalize` (the `hn.filter(..) else continue`), with `omp_core::normalize::house_number`, which returns `None` for `N7168`, `W2328`, `28W680`.
- **Evidence:** I scanned every OpenAddresses file in the inputs for two states with an approximation of `house_number`'s rules (`num.py`):

| State | Numbers that parse | Grid numbers dropped | Other unparsed | Empty |
|---|---|---|---|---|
| Wisconsin | 4,714,045 | **876,866** (15.7% of numbered records) | 1,947 | 1,363,570 |
| Illinois | 4,681,441 | **30,630** (`28W680`, `31W866`, `15N610`) | 37,026 | 834,014 |

  These are source records before dedup, so state and county copies both count. Other states were not scanned.
- **Effect:** those houses cannot be found by address. The build prints nothing about it. `house_number`'s doc says "callers count those as normalization exceptions"; no caller does any more. I found no mention in the docs.
- **Change:** parse `[NSEW]\d+`, `[NSEW]\d+[NSEW]\d+` and `\d+[NSEW]\d+`. `\d+[NSEW]\d+` fits today's format as number 28, suffix "W680". A leading letter needs a decision: either a suffix convention that the display and query code know about, or a flag. The query parser (`core/src/query.rs:280`) must accept the same forms.
- **Effort:** M. Needs a pack rebuild; perhaps a format minor for the leading letter. The core half belongs to the search reviewer.

### F2. Hamilton County's streets carry the town "Cincinnati Ham Oh" (bug / data quality, MEDIUM-HIGH)
- **Where:** `admin/towns.rs` `display`, `KIND_WORDS`.
- **Evidence:** Ohio pack: **13,169 of 250,418 streets (5.3%)** in 63 "towns" ending in " Oh": Cincinnati Ham Oh 4,405, Colerain Township Ham Oh 745, Green Township Ham Oh 721, and so on. The source is `openaddresses/us/oh/hamilton/county`, whose `city` reads "CINCINNATI HAM OH". `omp-builder search` shows "West Galbraith Road, Cincinnati Ham Oh, Ohio".
- **Why:** `display` drops only one trailing kind word, so the key never matches the place "Cincinnati" and falls through to `title_case(raw)`. The bad key is also a different town from "Cincinnati", so streets are split where the two sources meet.
- **Change:** before matching, also try the name without a trailing state abbreviation, and then without one more short word (a county abbreviation), accepting it only if the result matches an admin area or a place nearby. That guard makes it safe. Then list towns in the pack that match no area or place, to find other counties like this.
- **Effort:** S. Rebuild, no format change.

### F3. The same address from two sources is stored twice when they found the street by different keys (bug / size, MEDIUM)
- **Where:** `addr/pipeline.rs` `dedup` (`group` uses `a.comp`) and `attach_records` (`streets.locate(&h, k)`).
- **Why:** a street component is per *(way, key)*, and the strict and loose keys give different components of the same way. A record found strictly ("Trevett Boulevard") and one found loosely ("Trevett Drive") on the same way never share a group, however close they are. A record with a direction and one without ("Ardwick Avenue NW" / "Ardwick Avenue", 1 m apart) are also kept apart, by `keys.dirs`.
- **Evidence** (neighbours in the pack with the same street, number and suffix, within 250 m):

| Pack | Attached | Duplicate pairs | Within 50 m |
|---|---|---|---|
| Delaware | 463,506 | 834 | 775 |
| Ohio | 4,708,468 | **49,193 (1.0%)** | 47,949 |

  On one way in Ohio, by cause: about 18,000 pairs with the same direction set, about 30,400 where only the direction differs.
- **Prototype:** grouping by the component of the way's first name removes 18,042 addresses in Ohio and every same-direction pair on one way; 31,099 pairs stay, mostly the direction ones. The pack shrinks by only 20 KiB.
- **Effect:** small. In the searches I tried, each duplicated address was listed once. It costs about 1% extra `ASTR` entries, and units and postcodes are split between the twins.
- **Change:** the prototype's one-line group key, plus: let a record with no direction words join a cluster that has some when it is within about 30 m. Keep N and S apart.
- **Effort:** S. Rebuild, no format change.

### F4. The `addresses` whitelist layer is read, resolved and held in memory, then never used (performance, MEDIUM)
- **Where:** `pbf/features.rs` `classify`, `ways_block`, `nodes_block`; the layer is the last one in `core/data/whitelist.toml`.
- **Why:** both its classes are `tile = false`, search collects only `places`, `pois` and `labels`, and the merge reads addresses itself in `addr/osm.rs`. So every OSM address node and addressed building becomes a `Feature` with its strings, and all those buildings' nodes are marked and located, in every band.
- **Evidence:** the same build with a whitelist lacking that layer. In Delaware `inspect` shows every section identical except `SCHM`, which lists the layers.

| Ohio, one run each | As is | Without the layer |
|---|---|---|
| Nodes needed | 25.97 M | 21.95 M (−15%) |
| Read stage | 8.4 s | 5.7 s |
| CPU work in the two way passes | 52 s | 32 s |
| Cut stage | 6.9 s | 3.0 s |
| Peak RSS after the read | 2,126 MiB | 1,888 MiB |

  Delaware's needed nodes fall 21%. North America not measured; it pays this once per band. The build's overall peak is elsewhere (the merge), so that does not move.
- **Change:** in `classify`, skip classes that are neither put in tiles nor in a layer search collects. That leaves the whitelist, its version and the pack unchanged. `admin_9` and `admin_10` boundary ways can be skipped the same way.
- **Effort:** S. No rebuild.

### F5. A multipolygon with one member way missing from the extract is dropped whole, uncounted (data loss, MEDIUM for state packs, LOW for North America)
- **Where:** `pbf/features.rs` `read`, the `lookup` closure: `collect::<Option<Vec<_>>>()` gives `None` if any member is missing. A relation whose members are all present but do not close keeps the rings that did close, and `admin/read.rs` keeps them in both cases, so the three paths disagree.
- **Evidence:** Delaware: 9 protected areas dropped although some of their outer rings close, 35.9 km². Ohio: 3 protected areas (24.4 km²), one park and one parking lot. Relations with nothing closed: 2 and 0 more for protected areas.
- **Change:** assemble the members that are present and keep closed outers, as `admin/read.rs` does; count and print relations dropped or kept in part. A missing inner ring would then draw without its hole; skip those if that matters.
- **Effort:** S. Rebuild, no format change.

### F6. Records are dropped at many points and none are counted (robustness / design, MEDIUM)
- F1 went unnoticed because of this. Uncounted drops: `normalize` (no number, unparsed, zero, no street), `sources.rs` (JSON lines that do not parse, no point, bad CSV rows, NAR rows with no location), `tiger.rs` (range ends that are not plain numbers), `osm.rs` `interpolate`, `features.rs` (F5; ways whose nodes are missing are joined across the gap; label areas too small), `tz.rs` and `geom` degenerate rings.
- Ohio's OpenAddresses drops, for scale: 228,433 empty numbers, 31,241 unparsed (the samples are all `-9`), 27,008 zero, 11,411 with no street. Those are legitimate, but only visible with a probe.
- **Change:** add read, no number, unparsed, no street and no point counts per source to `SubRow`, with a few sample unparsed values, and warn when unparsed passes about 1%.
- **Effort:** S. No rebuild.

### F7. Truck stops and service plazas are indexed as streets (bug, LOW)
- **Where:** `addr/osm.rs` `NOT_STREETS` lacks `services` and `rest_area`, so named `highway=services` and `highway=rest_area` outlines become `StreetWay`s.
- **Evidence:** Ohio has 158 streets of class "other"; the first 40 are nearly all of this kind ("Pilot Travel Center", "Love's Travel Stop", "Great Lakes Service Plaza"). The `pois` layer already holds them as `rest_area`, so search has both.
- **Change:** add the two values (and consider an allow-list instead of a deny-list, since any new `highway` value is taken as a street today). Not fixed here because it changes pack contents.
- **Effort:** S. Rebuild.

### F8. R12 (accepted) is still open: `geom::polylabel`'s first grid has no cap (robustness, LOW)
- `geom.rs` `polylabel`, the `while y < h` / `while x < w` loops. The owner said yes on 2026-10-30, "with the next rebuild"; the code has neither the cap nor the log line. A sliver 1 unit high and 1,000 km long still makes about 10^8 cells. Either do it with this rebuild or record that it was dropped. R9's speed bounds had the same schedule; that code is not mine, so check it.
- **Effort:** S. Rebuild.

### F9. A full disk during the cut is a panic, not an error (robustness, LOW)
- `tiles/mod.rs` `emit`: `write_all(..).expect("write tile store")`; `tiles/dict.rs` `read`: `expect("read tile store")`. The store is a multi-GB temp file for North America, so a full disk is the likeliest failure of this stage, and it ends in a backtrace without the path. By reading. Change: return `Result` through `walk` (`try_for_each`).
- **Effort:** S-M. No rebuild.

### F10. Smaller items (LOW, by reading)
- **Serial sort:** `addr/osm.rs` `read_with` sorts all address points on one thread. `par_sort_unstable_by` gives the same order, since the comparison covers every field. perf-findings puts the end of this read at about 25 s for North America; how much is the sort is unverified.
- **Repeated work:** `addr/attach.rs` tokenizes every admin area's name again for each of the 66 subdivisions. Compute it once in `merge`.
- **Silent `u32` casts:** `street/encode.rs` `blocked` writes counts and offsets `as u32`. A section past 4 GiB would be written wrong with no error. The largest section written this way that the docs list is `SENT`, 196 MiB. Use `try_into` with an error.
- **Interpolation ranges cut short:** `addr/store.rs` `place` projects both ends of a range onto the street at its middle. When the street was split between them, the far end is clamped but keeps its number, so interpolated positions shift. `Sizes::ranges_dropped` says such ranges are dropped; they are not (Ohio prints 0 dropped).
- **Addressed multipolygon buildings** (`addr:*` on a relation) are never read, by either reader. Not counted.
- **Shared borders:** each polygon is simplified on its own from its own start point, so neighbours that share a way can get slivers between them, most at z12-13 (tolerance 6-8 units, about a pixel). Unverified visually. A fix means simplifying shared arcs once: L.
- **Misplaced doc comments:** `addr/streets.rs` has the grid cell's comment on top of `HashMap`; `addr/merge.rs` and `pbf/features.rs` have over-long merged lines.

### Checked and found sound
- **Determinism:** two `--deterministic` builds each of Delaware and Ohio, by separately compiled binaries, are byte-identical. The hash-map iterations I followed are sorted or tie-broken.
- **Whole-tile holes:** I expected tiles fully inside a hole to store a square plus an equal hole. Neither pack has one.
- **Winding, clipping and left-out tiles:** orientation, point-in-polygon on the admin grid, Morton and Hilbert cells, and `rects_cover` all hold up. Ohio has 29 polygons (across all zooms) whose hole area exceeds their outer area; not traced, too few to matter.
- **PBF reading:** the sorted index, mixed blocks and node ranks are right, and a file that changes under the reader is caught.
- **Address sections** are read back after encoding, which is worth keeping.

## 3. Architecture

**Keep:** the stage split (read, merge, table, encode); `pass` as the single PBF reader; the two-pass node store with ranks; streets as the shared table for search, addresses and routing; constants taken from `omp-core`; encode-then-decode checks; band cutting with exact ownership.

**Biggest structural problem:** loss is not observable. Each stage quietly skips what it cannot use, and the log reports what was kept. Three of the top findings (F1, F2, F5) were visible in the data all along. A per-stage "in, kept, dropped by reason, samples" record in the build report, compared with the previous build, would do more for map quality than any single fix.

**Second:** the PBF is read by independent readers (features, admin, addresses, graph) that each decide what a "street", a missing member or a broken ring means, and they have drifted (F4, F5, F7). Shared helpers for "assemble a relation" and "is this highway a street" would be enough; merging the readers is not needed.

**For the next rebuild, together:** F1, F2, F3, F5, F7, F8.

## 4. Coverage

- **Read in full:** `geom.rs`, `poly.rs`, `tz.rs`, `pbf/{mod,nodes,features,tests}.rs`, `tiles/{mod,water,encode,dict}.rs`, `admin/{mod,index,read,towns,encode}.rs`, `street/{mod,encode,grid}.rs`, `search/{mod,encode}.rs`, `addr/{mod,attach,merge,osm,pipeline,postcodes,sources,store,streets,tiger}.rs`; `docs/dev/audit-findings.md`.
- **Partly:** `build/mod.rs` (the band, address, search and pack stages), `core/src/{normalize,addr,tiles}.rs`, `whitelist.toml`, `perf-findings.md`; `format.md` and `size-table.md` only searched.
- **Not read:** `street/tests.rs`, `search/tests.rs`.
- **Not run:** any Canadian or North America build, and nothing was checked visually in the app.
