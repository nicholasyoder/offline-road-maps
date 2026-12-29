# Offline Road Maps: Roadmap

*Condensed 2026-12-26: phases 0–6 are done and summarised, and phases 7–11 hold the items of the [December 2026 review](dev/review-2026-12.md). The longer text of the finished phases is in their plans and in the git history.*

## 1. Vision

This is a portable desktop **car trip planner** in the spirit of Microsoft Streets & Trips, built on current OpenStreetMap data. It is for people who have no internet access.

- **Audience and distribution.** This is a personal, non-commercial open source project. The repo holds the program and documents how to build the maps ([BUILDING.md](BUILDING.md)); no maps are offered for download or sale (decided 2026-12-26). The result is a folder that runs from a flash drive or an external disk.
- **One self-contained app.** There is no server, no install and no network access at runtime. Copy the folder to a drive and run it.
- **Coverage.** North America is the primary target. Any region can be built, from one state up to a continent. A whole-planet pack under 100 GB is a stretch goal.
- **Small and light.** The app binary should be about 30 MB or less. It should use less than about 300 MB of RAM and close to 0% CPU when idle, and stay usable on old laptops with integrated graphics.
- **Platforms.** Linux and Windows first, then macOS. Mobile is out of scope for now.
- **Features.** Car only:
  - a map display of roads, places, water, land cover, rail and POIs that matter for car trips;
  - search with **full house-number address support**;
  - multi-stop route planning with driving directions.

**Not included:**
- building outlines;
- hiking and footpaths, and cycling;
- walking and bike routing;
- live GPS and turn-by-turn navigation, at least for the proof of concept.

```
              ┌──────────────────────── shared Rust core (format + algorithms) ────────────────────────┐
OSM .pbf  ─┐
OpenAddr.  ├─► BUILDER (CLI, maintainer's machine) ──► region pack ──► physical media ──► APP (desktop)
TIGER      │   fetch → filter → merge addresses          *.omp files                       render · search · route
StatCan    ┘   → encode tiles → routing graph            (mmap-able, FAT32-safe chunks)
               → search index
```

## 2. Does this already exist?

Not quite. **CoMaps**, the community fork of Organic Maps, is the closest, but it is mobile-first and has no trip planner. Its maps, which include buildings and paths, are the size to beat: about 22 GB for the USA and Canada, against 7.0 GB here for all of North America. The rest are unmaintained, server-based, Windows-only or without a real desktop app. So this is built from scratch in Rust, with ideas from CoMaps and Protomaps.

## 3. Data sources

| Source | Used for | License |
|---|---|---|
| OSM extracts from Geofabrik (`.osm.pbf`) | Roads, places, POIs, land and water, addresses | ODbL (attribution, share-alike) |
| osmdata.openstreetmap.de | Ocean polygons | ODbL |
| **OpenAddresses** | House numbers in the US and Canada (without its sources that name no license, 151M addresses would be 87M) | Per source; many name none |
| **US Census TIGER `ADDRFEAT`** | House-number ranges, shown as "approximate" | Public domain |
| **Statistics Canada National Address Register** | Canadian address points | Statistics Canada Open Licence (attribution) |
| timezone-boundary-builder | Time zones | ODbL |

The builder merges the address sources by street, number and distance; OSM wins. Each pack lists every source used, with its license. Sources that name no license are used when publicly available (decided 2026-10-24).

## 4. Size budget

The first target was 6–10 GB. The North America pack is **6,752 MiB (7.1 GB) in 2 files** (2026-12-29; it was 9,414 MiB in 3 before phase 9):

| Part | MiB |
|---|---:|
| Map tiles and their index: roads 1,842, land cover 731, waterways 553, water, places and other 1,385 | 4,511 |
| Routing: segments 732, hierarchy 628, other 15 | 1,376 |
| Search, streets and admin areas | about 530 |
| Addresses (150 million) | about 332 |

No map detail is given up for size (owner, 2026-11-04). The history of the figures is in [size-table.md](dev/size-table.md), the breakdown and options in the [pack-size review](dev/review-2026-12/pack-size.md). A planet would be about 42–50 GiB.

Addresses are stored grouped by street, as sorted, delta-encoded runs of house number and offset along the street: about 2 bytes each ([format.md](format.md#addresses)).

## 5. Key technical decisions

| Area | Decision |
|---|---|
| Language | **Rust**: `core` holds the format and the shared algorithms, used by both `builder` and `app`, so the two cannot disagree. |
| Rendering | Own 2D vector renderer on `wgpu`, `lyon` for shapes, signed distance field glyphs. Latin script only. |
| UI | egui/eframe. |
| Container | One pack is a header plus sections, split into files under 4 GB for FAT32, read with positioned reads ([format.md](format.md)). Tiles lie along a Hilbert curve, so nearby ones are read together. |
| Compatibility | App and packs change together: a new app need not read old packs, nor an old app new ones (owner, 2026-12-26). |
| Routing | **Contraction hierarchy, cars only**, with one-ways, turn restrictions, `maxspeed`, and avoiding tolls and ferries. "Avoid this area" would need customizable routing. |
| Search | An `fst` index over normalized tokens, an admin hierarchy, and a spatial grid for "what's here". One normalizer for builder and app. |
| Builder | Streams OSM data and keeps only the node locations it needs. North America takes about 30 minutes (52 on 4 cores) and 10 GiB of RAM, and builds under a 12 GiB limit that includes the file cache, so a 16 GB machine is enough. |
| Portable app | Config, pins and trips live next to the executable. The app makes no network calls at all. |
| Panics | Release builds abort: unwinding crashes the Latitude E6430 at start-up ([phase 5 step 5.14](dev/phase5-plan.md)). So damaged data must be an error, never a panic. |

## 6. Phased roadmap

### Phases 0–6: done

| Phase | Result | Done | Plan |
|---|---|---|---|
| 0. Measure and prototype | Sizes measured, the format specified | 2026-10-24 | [phase0](dev/phase0-plan.md) |
| 1. Map viewer | North America browsable from a USB stick | 2026-10-25 | [phase1](dev/phase1-plan.md) |
| 2. Search and addresses | Suggestions, house numbers, "what's here" | 2026-10-26 | [phase2](dev/phase2-plan.md) |
| Code review fixes | Shared code, faster builds | 2026-10-27 | [refactor](dev/refactor-plan.md) |
| 3. Car routing | Exact routes, directions, avoid options | 2026-10-28 | [phase3](dev/phase3-plan.md) |
| 4. Trip planner | Stop order, times and overnights, alternatives, saved trips, pushpins, printing | 2026-10-29 | [phase4](dev/phase4-plan.md) |
| 5. Settings, styles, polish, performance | Settings, three styles, an audit | 2026-11-04 | [phase5](dev/phase5-plan.md) |
| 6. Distribution | Release folder, docs, version 1.0.0 | 2026-11-05 | [phase6](dev/phase6-plan.md) |
| Full review | About 50 bugs fixed; the items below | 2026-12-26 | [review](dev/review-2026-12.md) |

Accepted misses: the first route and first search from a cold USB 2 stick (6–11 s and 1.1–1.3 s), coast to coast on the old laptops, memory on Windows, and the E6430's graphics driver leak. Phase 10 takes up the first two.

### How to work through phases 7–11

Take the steps in order; each is about one session, except 8.0. The order matters: 7 needs no new pack; everything that changes a pack's contents or format comes in 8 and 9, so that **North America is rebuilt once**, in 9.6; the speed work in 10 follows because it touches the same code as the new format.

- This section is the plan for these phases. When a step is finished, tick it and add the date, commit, and key numbers or what is left. A step that grows can get its own plan in `docs/dev/`.
- *Review 20* is the item's number in the [review](dev/review-2026-12.md). Names like *ui D1* point into its [area reports](dev/review-2026-12/), which have the code locations and evidence. Line numbers there are from 2026-12-26.
- Size: S = small, M = medium, L = large.

**The rebuild** of 2026-12-28 (9.6) also fixes four faults of the October pack: impossible speeds, main roads skipped when placing a stop, some toll booths, and 87 MiB of ocean and time zones from elsewhere.

### Phase 7: Trips are safe, answers are right (app only)

Results and the list of what to test by hand: [phase7-plan.md](dev/phase7-plan.md).

- [x] **7.1 The trip as its own object** (M; review section 6, *ui 3*). Move stops, stays, avoid options, schedule, chosen routes and file name out of `RouteUi` into a plain `TripDoc` owned by `App`. No change in behaviour. *Done when* changing the map no longer drops the trip and the tests pass. **Done 2026-12-26** (`0e56bf2`).
- [x] **7.2 Never lose a trip** (S–M; review 20, 26). Save the open trip to a session file as settings are saved, and restore it at start. Ask before opening a trip over unsaved changes. Always write a crash log. *Done when* killing the app loses at most the last few seconds. **Done 2026-12-26** (`55a5e6c`).
- [x] **7.3 Undo** (M; review 30, *ui D11, D12, D14*). Ctrl+Z over a list of earlier `TripDoc`s, Ctrl+S, reordering stops by keyboard. An address found late no longer cancels an *Optimize*. Old error lines clear. **Done 2026-12-26** (`12b7555`).
- [x] **7.4 Compass directions that match the signs** (S; review 21). Use the direction on the step's own sign; else only for one- and two-digit Interstates; else the bare number. *Done when* the review's Ohio comparison shows none that contradict a sign. **Done 2026-12-26** (`9c932cd`): 478 contradictions on 1,500 Ohio routes became 0.
- [x] **7.5 One way to load tiles** (M; review 23, section 6). One module for the window and `snapshot.rs`. A tile that fails to read is drawn from its parent and tried again. **Done 2026-12-26** (`8a08d48`).
- [x] **7.6 Files, printing and idle use** (M; review 24, 25, 34, 38, *ui D8, D10*). Two running copies do not overwrite each other; closing waits for or cancels a print; settings are saved off the UI thread; the system theme is not polled with a fixed theme; pushpin sets kept elsewhere are remembered. **Done 2026-12-26** (`f50f691`), but for saving off the UI thread, which is done with 7.2.
- [x] **7.7 Search tests, then search** (M; review 27, 28, *search S1, S9, S11, S12*). First add typed, street-only North America queries and make `--check` type by default. Then: pasted coordinates, a ZIP outweighs the town, a hit found by another name shows that name. **Done 2026-12-26** (`4f55e96..dfb6bba`); the misses that need a new index are in the query set under `rebuild`, for 8.4.
- [x] **7.8 Tests and CI** (S; *pipeline 12, 13*, *render 7, 14, 15*). Tests on Windows, `--locked`, `tools/check-links.py` and the stale links it finds, leftover CLI options, and the small label, message and clean-up items (*format 9, 10*). **Done 2026-12-26** (`ab2bd15..4fb3653`); names missing at a print's edges are left as they are.

### Phase 8: The builder keeps the data it should

Test on Ohio, Delaware and Quebec; no North America build yet, except to measure 8.0. Results: [phase8-plan.md](dev/phase8-plan.md).

- [x] **8.0 A builder for 16 GB machines** (L, several sessions; [plan](dev/builder-memory-plan.md)). Most people cannot give the North America build 44 GiB of RAM. Keep data on disk between stages, as a prototype did at 16.4 GiB in 40 minutes. First in the phase, because the other steps change the same code. Temporary disk grows from 7.6 GiB to about 20 GB. *Done when* all of North America builds under a 13 GiB limit that includes the file cache, in about an hour or less, and the pack is byte-identical. **Done 2026-12-28**: under 12 GiB in 32 minutes, or 52 on 4 cores, with 17.2 GiB of temporary disk.
- [x] **8.1 Report what is dropped** (S–M; *data F6*). Per stage and source: read, kept, dropped by reason, with samples, in the build's output and compared with the last build. First, because it shows what the rest of the phase gains and may find more. **Done 2026-12-28**: it also found about 650,000 addresses lost because their number holds the unit (added to 8.3).
- [x] **8.2 Builds that cannot go wrong quietly** (S; review 35, *pipeline 3, 4, 8, 9, 11*, *data F9*). Missing water or time zones is an error; hashes are checked early; a full disk is an error; the unused address layer is not read. One script holds the North America build command. **Done 2026-12-28.**
- [x] **8.3 Addresses** (M; review 4, 5, 8). Grid house numbers (`N7168`, `28W680`) in the builder, format and query; no more "Cincinnati Ham Oh"; one copy of an address found by two sources. Draw the Ohio address test set again, since it contains the bad names. Units written into the number. **Done 2026-12-28.**
- [x] **8.4 Search index** (M–L; review 6, 7, 10, 11, section 6). "SR 1" and "Route 1" for every state and province; "Elm Court" finds the exact name anywhere, with token lists that know whether they are complete; theme parks, zoos, museums, stadiums and airport codes; each block's first key stored. **Done 2026-12-28**; on North America in [9.6](dev/phase9-plan.md#96-fetch-again-and-rebuild-north-america).
- [x] **8.5 Areas and roads** (M; review 9, 12, section 6). Parks and lakes with a piece outside the extract are kept; the `polylabel` cap (R12); truck stops are not streets; `only_*` restrictions that ban every exit; winter roads; a count of ignored speeds. One shared rule for streets and for assembling relations. **Done 2026-12-28**; roads closed at times are counted, not avoided.

### Phase 9: Format 1.0, smaller packs, the rebuild

Results: [phase9-plan.md](dev/phase9-plan.md).

- [x] **9.1 Format 1.0** (S; review 3, 22). Read only the current format and delete the code for older ones. Add a "home" rectangle to `META`, so North America no longer opens on the whole world. A hash over each section's block index (*format 5*). *Verify map* goes on after a read error and lists every damaged part (*format 7*). All further format changes in 8 and 9 go into 1.0. **Done 2026-12-28**.
- [x] **9.2 Fewer zoom levels** (M; review 14–16). Waterways to z13; water and land cover to z12 with z13's detail; no unused names. About −1,700 MiB. **Done 2026-12-28**: z12 is as fast on the old laptops as before.
- [x] **9.3 Road segments in columns** (M; review 17). `RGEO`, about −480 MiB, lossless. **Done 2026-12-28**; −522 MiB on North America.
- [x] **9.4 The smaller sections** (M; review 18). `RCHE` twin edges, search and address columns, `TIDX`. About −245 MiB, lossless. **Done 2026-12-28**; the hierarchy alone lost 252 MiB on North America.
- [x] **9.5 Check the regions** (S). Ohio, Quebec and Delaware built with everything in 8 and 9: all check sets, damage test, sizes against the review's. **Done 2026-12-28** ([results](dev/phase9-plan.md#95-check-the-regions)).
- [ ] **9.6 Fetch again and rebuild North America.** *Built, verified and checked 2026-12-28 ([results](dev/phase9-plan.md#96-fetch-again-and-rebuild-north-america)); run on the old laptops from a stick; built again 2026-12-29 with the whole ocean and cafés, and checked; the release is open.* `fetch --refresh` (about 35 GB, newest data; the old inputs can go afterwards), build, `verify`, the full check sets, the old laptops, a real stick. Update the sizes in section 4, the README and BUILDING.md, and release 1.1.0.

The tile range coder (review 19: about −780 MiB, decoding 4–7× slower, L) is left out unless size still matters after this.

### Phase 10: Speed and memory

Measure from a cold stick and on the old laptops before and after.

- [ ] **10.1 Cold long routes** (M; review 31). Read a route's geometry in file order, near blocks together: 1,250 reads become 191 for Miami–Seattle. Aim: the first route under 3 s from the stick.
- [ ] **10.2 Directions without a second decode** (S–M; review 32). The leg keeps what the directions need.
- [ ] **10.3 Optimize and avoid** (M; review 29, 33). Optimize needs only a route's length for unreachable stops. "Avoid tolls" uses only the toll stretch it must.
- [ ] **10.4 Graphics memory** (M; review 36, 37). 16-bit indices, after 9.2 changed the tiles. Ask for the low-power GPU; check it on a laptop with two.

### Phase 11: New features

- [ ] **11.1 Intersections** (M; review 27). "High St & Broad St, Columbus".
- [ ] **11.2** Whatever is taken from the list below.

### Later or optional
- GPX, KML and CSV import and export of trips and pushpins ([phase 4 step 4.8](dev/phase4-plan.md#48-gpx-kml-and-csv-best-effort)).
- Fuel, rest and overnight suggestions along a trip, from the POIs in the pack ([phase 4 step 4.6](dev/phase4-plan.md#46-fuel-rest-and-overnight-suggestions-if-cheap)).
- A larger POI set (shops, schools, offices), on the map and in search.
- GPS position display.
- macOS and its printing. Mobile.
- A whole-planet build, under 100 GB.

## 7. Risks
- **Silent data loss in the builder.** The review found four cases that had gone unnoticed; 8.1 makes them visible.
- **Address licensing.** Some OpenAddresses sources restrict resale, commercial use or redistribution, and many name no license. That is fine while everyone builds their own maps. Handing out built packs, even free, would need a list of sources to leave out first (review 1); `--exclude-license` only matches license names.
- **Old hardware.** The E6430 and Windows machines are only tested by hand, so changes to graphics or tile sizes need a check there.
- **Builder resources.** North America needs about 35 GB of input, 10 GiB of RAM and 17 GiB of temporary disk. It was built under a 12 GiB limit, but not yet on a real 16 GB machine.

## 8. Licensing
- The app code is dual-licensed `MIT OR Apache-2.0`. CoMaps is Apache-2.0, so its ideas and code can be borrowed.
- The app bundles Noto Sans, under the SIL Open Font License 1.1 (`crates/app/data/fonts/OFL.txt`).
- The POI icons are from Maki, under CC0 1.0 (`crates/app/data/icons/LICENSE.txt`).
- Each pack embeds an attribution file listing ODbL and every address source used.
