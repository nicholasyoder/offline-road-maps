# core-route review

Measured with scratch programs over omp-core in `~/.cache/orm-review/work-core-route/x` (`x` = working tree, `xo` = baseline). Other reviewers were running at the same time, so wall times are noisy; best-of-12 is given where two versions are compared.

## 1. Fixed now

1. **Doubled instruction leaving a roundabout** (`crates/core/src/route/guide.rs`, `Guide::raw`, `announced`). When the way off the ring bent more than 45°, "At the roundabout, take the 2nd exit onto SR 83" was followed by "Turn right onto SR 83" at the same spot. On 1,500 random Ohio routes: 110 of 972 roundabouts before, 0 after. The roundabout step now covers its exit at any angle. No unit test: `Guide::raw` needs a pack, and the fixture is in `omp-builder/src/routing/tests.rs` (not mine). Suggested there: a ring with a 90° exit gives one step.
2. **Alternatives ignored "avoid tolls" when a stop is on a toll road** (`alt.rs`, new `had_to_use`). The stop's own segment set `Leg::broken = TOLL`, and that opened every toll road to the alternatives. Of 127 Ohio legs starting on a toll road, 8 had a toll-free quickest route but toll alternatives, and 6 of those toll routes were ranked best (e.g. 90 km and 105 km of turnpike). After: 1, legitimate (the leg must use a toll segment to get away). Unit test added.
3. **No arrival for two stops at one node** (`trip.rs`, `Routing::leg`). Two stops on different streets, snapped to the same intersection, gave a leg with no pieces or points, so the directions skipped "Arrive at stop 2". Reproduced at 3 of 3 corners tried; now each leg has a zero-length line and its arrival. No unit test (needs a pack).
4. **Alternatives could stay "looking" for good** (`crates/app/src/routing/worker.rs`, `serve`, new `failed_legs`). Asked for a route it no longer keeps, the worker sent nothing. Scenario, by reading, not reproduced: Cancel is pressed on an optimize just after the worker stored and sent its result; the UI drops it and still shows the old route, whose legs then never get an answer. They now get an error telling the user to change a stop. The race window is milliseconds.
5. **`infos` copied every segment with its points** (`guide.rs`). P10 asked for `with_segment` here and it had not been done. Miami–Seattle directions, best of 12: 317 → 265 ms; but the trip time, whose code was the same in both, also moved 207 → 157–165 ms, so the gain is **not shown** beyond noise.

After the fixes: `route::` tests in core, `routing::` in app and builder, core's damage tests, and clippy with `-D warnings` on core and app pass; `route --set` passes 26 of 26 on Ohio.

## 2. Findings, ranked

### F1. Route numbers get the wrong compass direction — bug, high
`guide.rs` `route_heading`. The rule "odd = North/South, even = East/West" is applied to US routes and three-digit Interstates, where it often does not hold. Our direction against the sign's (`destination:ref`) on the same step, 1,500 random Ohio routes:

| Route | agree | differ | | Route | agree | differ |
|---|---|---|---|---|---|---|
| US 33 | 0 | 104 | | I-275 | 28 | 81 |
| US 68 | 0 | 62 | | I-270 | 133 | 93 |
| US 35 | 0 | 33 | | I-280 | 0 | 13 |
| I-277 | 0 | 14 | | US 42 | 0 | 8 |

I-70, I-71, I-75, I-90, I-74 never differed; I-77 differed 13 of 178, I-76 5 of 96, I-80 4 of 93. The driver reads "onto I-270 West … toward I-270 North".
**Change:** use the direction from the step's own sign when it names the route; otherwise keep the parity rule only for one- and two-digit Interstates and show the bare number for the rest. Not fixed because it changes wording throughout. Effort S, no rebuild. A complete answer would store directions from OSM route relations (L, format change).

### F2. Avoiding is all or nothing per leg — design, medium
`trip.rs` `leg_avoiding_until`. If a leg cannot avoid tolls entirely, it is routed again with tolls unrestricted. A stop at a turnpike service plaza needs one toll stretch to get out, and then the whole trip may use toll roads: Ohio examples had 49.6 km and 15.4 km of toll. The notice says tolls were used, not that they could mostly have been avoided. In `route --check`, 10 of 300 random node pairs had no toll-free route.
**Change:** on failure, search from the stop along avoided edges to the nearest nodes with a way on, and use those as extra seeds of the avoiding search. The hierarchy already takes many seeds. Effort M, no rebuild.

### F3. Optimize assembles whole legs just for their weight — performance, medium
`matrix.rs` `matrix_inner`, fallback loop. Every pair with no route under the avoid options goes through `leg_avoiding_until`, which unpacks the path and decodes its geometry. 25 Ohio stops, one on Put-in-Bay, avoiding ferries: 554 ms against 10 ms with no island. That is 48 pairs. At the 0.16–0.6 s per warm coast-to-coast leg measured here, 48 such pairs would be roughly 8–30 s, more from a stick (an estimate, not run).
**Change:** return only the weight (search without unpacking or `leg()`), or run the bucket matrix again per avoid subset. Effort S.

### F4. Long routes are segment decoding, done twice — performance, medium
Miami–Seattle (5,694 pieces): the search and unpacking take 2–6 ms; the trip and the directions take 160–630 and 270–770 ms depending on load. Both decode the same ~1,100 `RGEO` blocks of 645 segments, as the 16 MiB cache holds about 230 (73 KB decoded, 16 KB raw, 9.9 KB compressed). The first pass per block: decompress 28–35 µs, decode 62–81 µs.
- **(a)** Have `leg()` keep in `Piece` what the directions need (end node, class, roundabout, street, label). That removes the directions' first pass; junction lookups still read. About 20 bytes a piece. S–M.
- **(b)** Decode a block into one shared point array instead of a `Vec` per segment. A prototype walk that stored points this way, but not the segments' other fields, took 36–48 µs against 62–81. M.

P10 is therefore only partly done: `with_segment` is now in `infos`, but `leg()` still clones each segment, and the double decode remains.

### F5. P9 (cold reads in path order) is worth reopening — performance, medium
It was to be dropped if it took more than sorting and merging. Measured on the North America pack for Miami–Seattle: 1,250 block reads in path order, 1,113 distinct. Sorted and merged across gaps up to 64 KB: 191 reads and 18.4 MB instead of 11.0 MB; up to 256 KB: 86 reads and 32.4 MB. The time saved on a stick is **unverified**; the docs give 4.5 of 6.2 s to these reads. Effort M, no rebuild.

### F6. The panic guards do nothing in the shipped app — robustness, low
`worker.rs` `guarded`, `times.rs` `found`. Known and deliberate (`panic = "abort"`, see `Cargo.toml`). Worth keeping in mind that any routing panic closes the app and loses unsaved edits. I found no reachable one in these files.

### F7. A route is held several times — design, low
`worker.rs` `Kept` copies the trip, steps and roads that the UI also holds, and `Line` keeps 24 bytes a point beside the leg's 8. Small for one route (17,613 points coast to coast, about 0.6 MB); it adds up for many long legs with alternatives. `Arc<Routed>` would share it. S.

### Checked and fine
- **Query:** 0 of 300 pairs × 4 avoid combinations differ from Dijkstra on Ohio, no bad paths. This run did not check turn restrictions (it needs `--pbf`).
- **Termination, stalling, unpack depth, u32 weights:** correct by reading; sums saturate or are checked.
- **Heaps, hash maps, node cache:** not worth tuning, as the search is a few milliseconds even coast to coast.
- **Order:** exact up to 12 free stops; 25 stops took 4–9 ms. Existing tests hold the heuristic within 0.5% of exact for 10–13 stops.
- **Stale answers:** request IDs and the generation counter hold up, apart from fix 4.
- **15 m bearing without interpolation:** suspected, dismissed: it changes the turn type at 0.2% of 634,826 junctions.
- **P8** (warm-up): left by decision; nothing new.

## 3. Architecture

**Keep:** the hierarchy with multi-seed searches; the pure, pack-free `order.rs`; `stop` closures checked every 64 nodes; one worker with a replaceable job slot; line tolerances computed off the UI thread.

**Biggest structural problem:** the leg is built from geometry, then the directions go back to the pack for facts about the same segments. A leg that carried its per-piece facts would settle F4(a), and a weight-only query beside it would settle F3. Second: the search loop is written three times in `query.rs` (`search_until`, `upward`, `explore`); one relax-and-stall step would do.

## 4. Coverage

- **Read in full:** all of `crates/core/src/route/`, and `crates/app/src/routing/{worker,times,line,saved}.rs`, tests included. Also `core/src/blocked.rs`.
- **Read in part:** `app/src/routing/mod.rs` (request, answer and alternatives code), `builder/src/route/mod.rs`, `builder/src/routing/tests.rs`.
- **Not done:** cold timing from a USB stick, a check against turn restrictions, optimize on the North America pack, the GPU side of `line.rs` on screen.
