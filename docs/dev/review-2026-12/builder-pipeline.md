# builder-pipeline review (2026-12-26)

Paths are relative to the repo; `B` = `crates/builder/src`. "By reading" = not reproduced by running it.

Checks on the current tree: `cargo test -p omp-builder` 90 passed, 0 failed; `cargo clippy -p omp-builder --all-targets -- -D warnings` clean; `rustfmt --check` clean on the six Rust files edited. `tools/package.sh` passes `bash -n` but was not run end to end.

## 1. Fixed now

**F1. Main roads marked "small", so stops snapped off them.** `B/graph/mod.rs:734` (new `Graph.small_segments`), `B/routing/mod.rs` (the RGEO `small` bit), `B/build/cache.rs:25` (`GRAPH` 3 -> 4).
- Wrong: a restriction moves the traffic arriving at a junction onto copies of its node. If every approach has a restriction, nothing reaches the plain node, so Tarjan put it in a component of its own and its roads were flagged as a small island. Snapping avoids those with a 500 m slack.
- Scenario: Ohio, 2,912,391 segments, 24,012 flagged; 7,722 of them (508 km, mostly primary/secondary/tertiary) had a copy in the main network. Delaware: 445 of 2,247 (38.9 km). I snapped the midpoint of each of the 1,884 affected Ohio segments longer than 80 m:

| | median offset | > 10 m | > 100 m | max | legs without a route |
|---|---|---|---|---|---|
| shipped Ohio pack | 45 m | 1,812 | 168 | 397 m | 0 |
| rebuilt with the fix | 0 m | 2 | 0 | 84 m | 0 |

- Fix: a segment is small only if no edge on it leaves a state (plain or copy) of a large component; a plain node with a large copy is large.
- Test: `a_junction_with_only_restricted_approaches_is_not_small` in `B/graph/tests.rs`.
- **Needs a pack rebuild to reach users; no format change.** `docs/format.md:342` and `:358` define `small` by component and by node `a`; their owner should reword them.
- Verification limits: `route --check 200 --pbf` (0 differences from Dijkstra, 0 bad paths, 0 forbidden paths) ran on the interim Ohio pack, which has the same graph and hierarchy but the earlier segment rule. On the final pack, `inspect --readers` passed segments and hierarchy (all 3,571,313 shortcuts unpacked), then hit my 200 s limit before its routes stage finished.

**F2. `package.sh` checked RAM, not the stick.** `tools/package.sh:82-84`. After `sync` the copied pages were still cached, so `sha256sum -c` could pass on a stick that stored them wrongly. Each file is now dropped from the page cache first. Tested on a file under /home (64 MiB cached -> 0), not on a stick.

**F3. SHA mismatch advice did nothing.** `B/build/meta.rs:138`. It said to run `fetch` again, but `fetch` keeps a file whose size matches. Now says to delete it first. Message only, no test.

**F4. Unhelpful 404 for an expired snapshot.** `B/fetch/sources.rs` (`osm`). The error now names the likely cause and `--osm-snapshot`. Message only, no test. The underlying problem is finding 2.

**F5. Docs.** `docs/BUILDING.md`: North America pack 9.4 -> 9.2 GiB (the files total 9.19). `docs/DEVELOPING.md:25`: broken `style.toml` link.

## 2. Findings, ranked

**1. Address data that forbids resale is in the pack, and the README now offers sticks for a fee.** Licensing, high. `README.md:21`, `docs/roadmap.md:181`, `B/build/mod.rs:144`.
- Reopens the 2026-10-24 decision, which accepted unlicensed sources for private distribution and planned a filter "if packs are ever shared more widely". That condition looks met.
- Evidence, from the shipped pack's META: Linn County IA ("No person shall sell, give, reproduce..."), Fillmore County MN ("may not be distributed without prior signed authorization"), Bucks County PA ("Not for commercial use or resale"), Spokane WA (CC BY-NC-SA 4.0). 1,838 of 2,192 OpenAddresses files (64% of bytes) name no license; 214 of those ask for attribution. 27 attribution-required sources have no attribution name (some carry it in the license text).
- `--exclude-license` is off by default and matches only license-name substrings, so it cannot catch most of these. `share_alike` is not carried into META.
- Proposal: exclude those four by default now; add a "distributable" build option with a reviewed deny list and a report of what it dropped. Owner's decision; not legal advice. S for the four, M for the option. Pack rebuild, no format change.

**2. The documented fetch is about to stop working.** Robustness, high. `B/fetch/mod.rs:20`, `docs/BUILDING.md:84-114`.
- The default snapshot is 261001. On 2026-12-26 Geofabrik served 261001, 261101, 261201 and 261225, but gave 404 for 260601 to 260901. So 261001 will probably go around the new year (inferred from the pattern), and every documented command with it.
- Proposal: default to the newest first-of-month that exists and record the date; use a placeholder date in the docs; run `fetch --dry-run` on a schedule in CI. S. No rebuild.

**3. Missing water or time-zone input still gives a "successful" pack.** Robustness, medium. `B/build/mod.rs:99-105`, `:308`. A missing file prints one line early in a long build; the result has no oceans or no time zones. By reading. Proposal: fail unless `--no-water` / `--no-tz` is given. S. No rebuild.

**4. A corrupt OSM input is reported only after all the stages.** Robustness, low-medium. `B/build/mod.rs:445`. Hashing runs in the background and is joined at the end, up to 45 minutes in for North America. Proposal: poll the result between stages. S.

**5. `package.sh` probably refuses a mounted stick.** UX, low-medium. `tools/package.sh:53`. `ls -A` counts `System Volume Information` or `lost+found` as "not empty", though the docs say to pass the mount point. By reading. Proposal: ignore those names. S.

**6. Seasonal and conditional access is ignored.** Bug/design, low-medium. `crates/core/src/profile.rs:56`. Nothing handles `access:conditional`, `motor_vehicle:conditional`, `oneway:conditional`, `ice_road` or `winter_road`, so a summer trip could use a winter road or a closed pass. Unknown access values (`permit`, `residents`, `military`) count as open. By reading; how often it matters is unmeasured. Proposal: count them in a build first, then drop `ice_road`/`winter_road` or add a warning. S to count, M to act. Rebuild.

**7. `only_*` restrictions can ban every exit.** Bug, low. `B/graph/restrict.rs:111`. If the `to` way cannot be driven from the via node, all other exits are banned and none is left. Ohio has 96 copies with no exit, Delaware 10. That this is the cause is by reading, not confirmed case by case. Proposal: ignore an `only_*` whose target has no outgoing edge, and count it. S. Rebuild.

**8. Replacing a pack is not atomic.** Robustness, low. `B/build/mod.rs:944`. Chunks are renamed one by one, so a crash midway leaves a mix and the old pack is gone. The pack ID check catches it on open. Failed builds also leave `.building` and `tmp/<name>-build.v2` until the next build. By reading. Proposal: move the old chunks aside first, delete them last. S.

**9. Stage cache depends on remembering to bump a number.** Robustness, low. `B/build/cache.rs:25`. The key does not cover code; this is documented. Profile changes in `omp-core` alter the graph too: the uncommitted speed-limit change there needs `GRAPH` 4, already bumped here. Also, the tile store is only flushed (`B/tiles/mod.rs:101`), not fsynced like its `.bin`. Proposal: hash the profile constants into the graph key; fsync the store. S.

**10. `--deterministic` shows "Built 1970-01-01" in the app.** UX, low. `crates/app/src/app/dialogs.rs:168`, `panel.rs:179`. BUILDING.md recommends the flag for North America. Proposal: use the snapshot date. S. Rebuild.

**11. `fetch` downloads data the build does not use.** Performance, low. `B/fetch/mod.rs:44`. The default includes `oda` (201 MB for Canada), which `build` does not read by default. Documented, but better dropped from the default. S.

**12. CI gaps.** Low. `.github/workflows/ci.yml:18-68`. No tests on Windows (build only); no `permissions:` block; clippy, test and build lack `--locked`; `tools/check-links.py` is not run (15 stale links remain in `docs/dev/phase3-plan.md` and `refactor-plan.md`); the package and release scripts are untested. S.

**13. CLI leftovers.** Low. `ch --uturn-penalty` lacks the range check that `graph` and `build` have, so a value over 3600 hits an assert and panics (by reading). `build --uturn-penalty` help says "measured before it is taken", though it was declined on 2026-10-28; consider deleting the option and its copies. `B/routing/mod.rs:33` has a doc comment about zstd levels sitting on `RCHE_DICT_KIB`. `route` packs many developer modes into one command. S each.

**14. Docs that disagree.** Docs, low.
- `CLAUDE.md` says the data drive is at `/media/nicholas/Data`; it mounts at `/run/media/nicholas/Data`. Not edited, as asked.
- `docs/DEVELOPING.md:19` calls the fourth page *Layers*; line 25 and the code say Map.
- `docs/dev/audit-findings.md:54` (R8) still says `panic = "unwind"` is fixed; it was later reverted to `abort` (Cargo.toml, phase 5 step 5.14).
- `README.md:11` "under 10 GB" is only just true: the pack alone is 9.87 GB.

**Audit items decided for the rebuild.**
- **R9 (speed bounds)** was never implemented in 1.0: Ohio way 684899520 runs at 0.6 km/h. Another reviewer has now added 5-160 km/h bounds to `parse_maxspeed`'s caller in `profile.rs`. The plain `+` on `time_ds` remains but is no longer reachable from a `maxspeed` typo.
- **R12 (`polylabel` cap)**, `B/geom.rs:418`: still not implemented. The first grid is built before `max_cells` applies (by reading, `B/geom.rs:475-484`), so a long, thin sliver can queue a huge number of cells and exhaust memory. Low likelihood. S, needs a rebuild to matter.

**Dependencies.** Every direct dependency I checked is used. `cargo tree -d` shows only small transitive duplicates. The `OMP_*` list in BUILDING.md matches the code.

## 3. Architecture opinion

Keep:
- the restriction automaton, with brute-force reference tests;
- the toll- and ferry-aware contraction hierarchy, checked against Dijkstra (read in full, no correctness bug found);
- the staging folder, and provenance with SHA-256 checks;
- the single shared passes over the PBF, and the layout made for cold reads.

Biggest structural problem: "plain node" versus "copy" is an unwritten rule shared by graph, routing and core. Per-node marks silently mean "the plain node only", which caused F1. Give the graph one type for a state, and define reachability per segment, as snapping uses it.

Second: input policy sits outside the build. Snapshot dates are pinned, some inputs are optional without much notice, and license rules live in the roadmap. A checked build manifest (what is required, what may ship) would cover findings 1 to 3.

## 4. Coverage

- **In full:** `B/main.rs`; `graph/{mod,read,restrict,scc,tests}`; `ch/*`; `routing/mod.rs`; `build/*`; `fetch/*`; `route/*`; every Cargo.toml; `ci.yml`; `tools/*`; README, BUILDING, DEVELOPING, CLAUDE.md.
- **Partly:** `routing/tests.rs` (a middle part may have been skipped); outside my area, core `profile.rs`, `route/trip.rs` (snapping), `pack.rs`, `B/addr/pipeline.rs`, `B/geom.rs`.
- **Not done:** no North America build; no run on a real stick; nothing run on Windows.
