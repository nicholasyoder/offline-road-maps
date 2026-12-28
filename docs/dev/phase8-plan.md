# Phase 8: The builder keeps the data it should

The steps are described in the [roadmap](../roadmap.md#phase-8-the-builder-keeps-the-data-it-should). This file holds their status and results. Step 8.0 has [its own plan](builder-memory-plan.md). North America is built again in step 9.6, not here.

## Status

| Step | State |
|---|---|
| 8.0 A builder for 16 GB machines | **Done** 2026-12-28, `791d888` |
| 8.1 Report what is dropped | **Done** 2026-12-28 |
| 8.2 Builds that cannot go wrong quietly | **Done** 2026-12-28 |
| 8.3 Addresses | **Done** 2026-12-28 |
| 8.4 Search index | **Done** 2026-12-28 |
| 8.5 Areas and roads | **Done** 2026-12-28 |

## How it is tested

Every step builds Delaware, Ohio and Quebec with their own addresses from the inputs of 2026-10-01, and compares the packs and their reports with those of the step before. "Before" below means the builder of `f79e950`.

## 8.1 Report what is dropped

> **Done 2026-12-28.** The three packs are byte-identical to before, and take as long to build.

`build` ends with a list of what each stage read of each source, kept, and dropped by reason, with up to five samples ([`tally.rs`](../../crates/builder/src/tally.rs)). It also counts what was kept but not whole. The list is saved as `<name>.report.toml` beside the pack, and the next build of that pack prints the old number wherever it was clearly different. Address files in which more than 1% of the house numbers are not understood are named. `package.sh` does not copy the report.

What it shows that the review did not have:

- **A unit written into the house number** (`758 6`, `1517 APT 301`) loses the record. All OpenAddresses files together have about 650,000 such records in 273 million: Florida 215,000, South Carolina 100,000, New Mexico 90,000, British Columbia and Washington 54,000 each. Taken up in 8.3.
- Grid numbers over all files: about 880,000 records, of which Wisconsin 868,000 and Illinois 31,000. In Michigan about 10,000 are written with a space (`N 1234`).
- TIGER ranges whose ends have a letter (`E801` to `E899`) are dropped: 4,537 of 1.4 million in Ohio.
- In Quebec 74,000 stretches of OSM interpolation lines run from a number to the same number. They hold nothing that is not an address already.

## 8.2 Builds that cannot go wrong quietly

> **Done 2026-12-28.** The three packs are byte-identical to before. Left open: `--deterministic` still makes the app show "Built 1970-01-01" (*pipeline 10*, not part of this step).

- **Missing input.** Without the ocean or the time zone polygons the build stops at once and names the `fetch` command. `--no-water` and `--no-tz` build without them on purpose.
- **Damaged input.** The hashes are worked out in the background as before, but the result is looked at after every stage instead of at the end. A wrong time zone file stops the build after the first stage.
- **Full disk** is an error that says so, in the tiles and dictionaries too, where it was a panic. Tried with temporary folders of 3 to 17 MiB and an output folder of 8 MiB: no panic, no files left behind, and the old pack still there.
- **Interrupted replacement.** The old pack is set aside while the new one takes its place, and is put back by the next build if that did not finish.
- **Saved stages** (`--reuse-stages`) are written through to the disk before they are marked complete, and the graph's key includes the routing profile and the graph's own code, so that a changed speed cannot reuse an old graph.
- **Address nodes** that neither the map nor search uses are no longer read: the nodes needed for the tiles fall from 26.0 to 22.0 million in Ohio, 1.80 to 1.41 in Delaware and 116.5 to 112.6 in Quebec.
- **[`tools/build-north-america.sh`](../../tools/build-north-america.sh)** holds the North America command, including `--clip-poly`. Tried from start to finish with Delaware's extract in place of the continent's; not yet with the real one. `fetch` no longer gets the 2021 Open Database of Addresses, which `build` does not read.

## 8.3 Addresses

> **Done 2026-12-28.** Pack format 0.8. Checked on Wisconsin too (the extract of 2026-12-27), since none of the three regions has grid numbers.

- **Grid house numbers.** The part that grows along the street is the number, and what is written before it goes into the suffix, ended by `|` ([format.md](../format.md#asuf-and-auni-suffixes-postcode-exceptions-and-units-contiguous)). So the sections keep their layout, and "1N050" keeps its zero. The search box takes them in either case, also as "N95 W16500". A number before the letter has at most two digits, and three or more follow: "1204E3" is a unit.
- **Units in the number** ("758 6", "1517 APT 301", "S1892A A") now give the number and the unit.
- **Town names.** A town is matched after leaving out its state, its county's abbreviation, "City of" and the like, and with "St", "Mt", "Ft" and "Twp" written out; last, against the area it lies in without the word for its kind ("Concord", Concord Township). Lists of towns, addresses in the wrong column and codes of up to three letters are not towns, and the street gets its area's name instead. The report has a row for the towns that match nothing: 804 of 226,148 stretches of street in Ohio.
- **One copy of an address.** Records are grouped by the street's own name, whichever name each found it by. A record under another name joins within 50 m, and one without a direction joins one that has it within 30 m; North and South stay apart.

| Pack | Addresses before | After |
|---|---|---|
| Delaware | 511,839 | 511,106 |
| Ohio | 4,941,837 | 4,898,453 |
| Quebec | 4,232,265 | 3,952,023 |

In Quebec the National Address Register and OpenAddresses often name a street in two ways, so the gain is largest there.

**Search.** The Ohio address set was drawn again: 331 of 334 are first at their point and 332 are found; no town ends in "Ham Oh" (22 of the old set's lines did). The queries and Quebec's addresses are as before. In Wisconsin 2,836 of 3,000 random addresses are first at their point and 2,947 are found; of the 579 on a grid, 520 and 552.

**Left open:** most of Wisconsin's misses are county roads written "CTH O", taken up in 8.4. TIGER ranges with a letter are still dropped, and so are Puerto Rico's `D-9` numbers (60,000).

## 8.4 Search index

> **Done 2026-12-28.** All 20 new queries for it are first in Delaware, Ohio and Quebec; the older ones are as before. Not measured: a North America pack, which has the longest lists (step 9.6).

- **Routes.** "SR 1", "State Route 1", "Delaware Route 1", "DE 1", "Route 1" and "Highway 1" all find DE 1, and the like in every state and province; Ohio was written into the code before. A route is posted under `route` too, and a state's own under `sr` and the state's code ([format.md](../format.md#search)). County roads named by a letter are one name however they are written ("CTH E", "County Road E"), and so are Texas's "FM 1960" and Spanish "Av." and "Avenida". Addresses find their street by the same rule: 73,000 more records in Wisconsin match one exactly.
- **Token lists know whether they are complete.** A list read in part, or one of the pack's older, shortened lists, only adds candidates. The lists of "street", "court" and the like are now stored in full and choose among many entries of one name, so "Elm Court" is found first with no map in view. On North America they are longer than a keystroke reads (400,000 entries); the deeper search levels read on.
- **More places:** theme parks, zoos and aquariums, stadiums and museums are their own classes, on the map too, with the attraction's icon. Airports are found by their code ("CMH").
- **First keys** (`SKEY`, 8 bytes per block). The Ohio queries read 207 MiB instead of 917, and the median query takes 5 ms instead of 27.

| Pack | Before | After |
|---|---|---|
| Delaware | 15,319,936 B | 15,328,160 B |
| Ohio | 202,703,744 B | 202,818,464 B |

**The pack of October 2026** still opens. On it "Autoroute 40" is now right, the address set gives 966 of 1,000 (967 before), and a few road names whose key has changed ("County Road A") are not found until it is rebuilt.

**Wisconsin**, with the address sets drawn again: 2,848 of 3,000 first at their point and 2,968 found; on a grid, 514 and 557 of 573. Where one source leaves the letter off a house number, the record with the letter now comes first.

## 8.5 Areas and roads

> **Done 2026-12-28.** The queries, address sets and route sets of the three regions give the same results as after 8.4, and 200 random routes in each agree with Dijkstra and drive no forbidden turn. No format change.

- **Areas cut by the edge of the file** keep the outer rings that close, by one rule for map areas and administrative areas (`geom::assemble`). Delaware gets back 9 protected areas, Ohio 4 areas and Quebec 14 bays, protected areas and the like. A hole whose outer ring is gone is dropped: it was drawn as an area of its own before, which 5 administrative areas at the edges of Ohio and Quebec consisted of. A missing hole is not drawn as one; the report counts both kinds of cut.
- **What a street is** is one list for every reader (`street::class_of`): a `highway` value not on it is not a street, where before every value not excluded was one. That takes 141 truck stops, rest areas and the like out of Ohio's streets, 202 out of Quebec's and 2 out of Delaware's. Rest areas are still found as places.
- **`only_*` restrictions.** The review's explanation was wrong for most cases. Of Ohio's 95 junction approaches with no way out, one had an `only_*` onto a way that cannot be driven, which is now ignored and counted. In 4, two `only_*` ("only left", "only straight on") banned each other's way; now both ways are allowed. In most of the rest each turn is banned by a restriction of its own, or the approach leads onto a link that a longer restriction closes; those are what the map says and stay.
- **Winter and ice roads** are not in the routing graph, since the app does not know the season: `winter_road`, `ice_road`, `seasonal=winter`, or a surface of ice or snow. They are still drawn. Quebec has 9, and North America's extract about 870. A ferry with `ice_road=yes` stays: it is a ferry in summer.
- **Closed at times.** Roads with conditional access, a conditional one-way or a season are counted, and taken as their other tags have them: 71 in Ohio, 182 in Quebec, 3 in Delaware.
- **Ignored speeds** are counted and named: 3 in Ohio, 2 in Quebec, 1 in Delaware. North America has about 1,200 `unposted` and about 300 under 5 or over 160 km/h, such as `2330 mph`. An advisory speed that cannot be read no longer hides the limit beside it.
- **`polylabel`** starts from at most half of its 4,096 cells (R12), and says so in the log. None of the three regions has such a sliver.

| Pack | Before | After |
|---|---|---|
| Delaware | 15,328,160 B | 15,340,448 B |
| Ohio | 202,818,464 B | 202,851,232 B |
| Quebec | 625,578,912 B | 625,492,896 B |

**Left open:** using conditional access in routes, which would need the date and time of the trip.
