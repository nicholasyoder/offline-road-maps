# core-format: pack format, small readers, schedule, profile

## 1. Fixed now (working tree, not committed)

| Where | Was wrong | Fix and test |
|---|---|---|
| `crates/core/src/schedule.rs` `forward` | **Drove through the night.** If driving restarts (a stop, a break, a departure) in the last hour before the window ends, near a border into a zone an hour ahead, `next_end` returned *tomorrow's* end. Example: stop at 17:15 CDT, 15 min from Eastern Time, 7 h to go: no night at all. | The driving day now has a date, and its end is that date's end in each zone (`end_on`, `holding`; `window` and `next_end` removed). Test `a_break_in_the_last_hour_before_a_border_does_not_skip_the_night` (failed before). |
| same | **A false "night" in the morning.** Leaving at 8:00 CDT and stopping or taking a break just inside Mountain Time before 8:00 MDT gave a "night" of a few minutes, "Day 2", and a fresh daily driving limit. | Same change. Test `a_stop_just_over_a_border_is_not_a_night` (failed before). |
| same | A stay that ran into the next day's window kept yesterday's driving total, so "at most 8 h a day" stopped the driver early (arrived 3 Sep 11:00 instead of 2 Sep 15:00). | Total reset when the day changes. Test `a_long_stay_goes_on_in_the_next_days_window` (failed before). |
| same, arrive-by | The departure was floored to the minute *after* the bisection, so the one returned had never been tried. Arrival is not monotonic (finding 6), so it could in theory arrive late (not seen). | Bisects on whole minutes. Property test `no_day_runs_past_its_window`: 60 random three-zone trips, no day over 12 h, arrive-by always in time. |
| `crates/core/src/profile.rs` `way` | R9, approved by the owner 2026-10-30, was never implemented and **is in the shipped North America pack**: see finding 1. | `maxspeed` outside 5–160 km/h is ignored (class speed used). Test in `speeds`. **Needs a rebuild to take effect.** |
| `profile.rs` `node` | A toll booth node with an access tag (`motor_vehicle=yes`) lost its toll flag, so "avoid tolls" ignored it. Ohio has 12 of 135 booths like this, Indiana 1 of 109, Delaware 2 of 23. Where the way itself has `toll=yes` there is no effect; how many do not was not counted. | Any booth cars may pass is a toll. Test in `nodes`. **Needs a rebuild.** |
| `crates/core/src/pack.rs` `is_first_chunk` | macOS writes `._name.omp.000` beside files on FAT/exFAT sticks. It sorted first and was offered as a (broken) map; the builder said "holds several packs". | Skipped. Test `finds_first_chunks_but_not_macos_companions`. |
| `crates/core/src/damage_tests.rs` | Since format 0.7 the "sealed" half of the damage test silently skipped `RCHE` (always) and every section with a dictionary (`RGEO` on Delaware): it tried to read them with the 0.6 layout and no dictionary, and took failure as "raw". | Reads both, and asserts only the five uncompressed sections are skipped. |
| `docs/format.md` | Said minor version 6; said `mmap` (the reader uses positioned reads); old pack sizes; zigzag shift. | Corrected. No format change. |

The profile fixes change graph output. `build/cache.rs` `GRAPH` is already 4 in the tree (another reviewer), which covers them if they ship together.

## 2. Findings, ranked

1. **Bad speed limits in the shipped pack** (bug, **high**; code fixed above, pack rebuild needed). Measured over all 163.6M segment directions in `RGEO`, counting those of 200 m or more, without ferries: 55 directions (20 km) faster than 129 km/h, up to **3,728 km/h** (Brandy Terrace near San Antonio, 29.4978,-98.7802; Backstrom Crossing, 31.0822,-97.5397), and 6,140 directions (1,747 km) under 4 km/h (County Road 2210, 31.4568,-95.6938, at 1.3 km/h). Routes near the first kind are drawn onto them with wrong times. Ohio: 0 fast, 35 slow. Shorter segments were not counted. Still to do from R9: the count in the build's stats (`graph/read.rs`). Effort S plus rebuild.
2. **A damaged `SENT` index hangs search for good** (`crates/core/src/search.rs:339` `entries_from`; robustness, **high**; file not mine, not fixed). If a flipped bit in the block index leaves a gap after a block's entries, `id` is set back to `first + len`, at or before where it was, and the loop never ends. "What's here" (and `town_near`) then spins one thread at 100% CPU until the app is closed; no error is shown. Found by the damage test (Delaware, `SENT` byte 40, 120 s timeout) and reproduced with a small program: "what's here" had not returned after 40 s. Fix, tried in a scratch copy, where the same damage gives an error at once:
   ```rust
   let next = first.saturating_add(entries.len() as u32);
   if next <= id { return Err(invalid("SENT block holds fewer entries")); }
   id = next;
   ```
   Effort S, no rebuild. `damaged_sections_are_errors_not_panics` fails on `SENT` until this is in.
3. **`crates/core/src/street.rs:353` `Streets::for_each` fails on a good pack** (bug, medium; file not mine, not fixed). It falls back to lookups only when `SSTR` and `SGEO` have different block *counts*. Dover has 2 and 2, cut at different streets, so it returns "SSTR and SGEO blocks differ". Proven: the damage test cannot start on Dover. Callers: `omp-builder`'s reader check (`build/readers.rs:90`) and the damage test, not the app. Fix: compare every block's `first` before choosing the fast path. Effort S, no rebuild.
4. **Version policy does not fit a released 1.0 app** (design, medium). `format.md` says the major version stays 0 "until 1.0", and the 0.x rule refuses any newer minor. App 1.0.0 shipped with format 0.7, so any later addition (even one new section) makes every existing 1.0.0 app refuse the new map. Proposed: declare this layout format 1.0 at the next rebuild, keep reading 0.3–0.7, and accept higher 1.x minors as `pack.rs:418` already does once `MAJOR > 0`. Needs an owner decision, and a rebuild for the version number. Effort S.
5. **Block indexes are not checksummed on open** (robustness, low). `TIDX` directories and blocked-section headers are bounds-checked only. Since 0.7 blocks have no checksum either, so a flipped bit can decode to a wrong address or road without an error until "Verify map" is run. It is documented for tiles, not for the other sections. Proposed: state it in `format.md`; consider a hash over each index at the next format change (a few bytes per section). Effort S; format change for the hash.
6. **Leaving later can arrive earlier** (bug, low). The module comment claimed otherwise; now corrected. In random three-zone trips 310 of about 14,000 half-hour steps arrived earlier, typically by 30–45 min (339 before the fixes, up to about 2 h), because a night on the other side of a border starts an hour sooner or later. So arrive-by is in time but not always the latest departure. Leave as is.
7. **Verify stops at the first read error** (robustness, low). `pack.rs` `verify_until` returns the I/O error, so on a failing stick the user gets no list of damaged parts. Proposed: record the section as bad and go on. Effort S, by reading.
8. **Break just before a night** (ux, low). A break due at 17:50–18:00 is taken, then the night starts at up to 18:15. Skipping a break that touches the night would read better. Design choice, effort S.
9. **Two block caches** (duplication, low). `tiles.rs` `BlockCache` repeats `blocked.rs` `Cache` with a different eviction rule. Use `Cache` for both. Also `route/mod.rs` `BlockIndex::open` repeats most of `Blocked::open` for `RCHE`'s own layout. Effort S.
10. **`admin.rs:200` `contains` clones the polygon** for each test (performance, low, not measured). Use the cached `Arc`. Runs only for "what's here" and similar lookups. Effort S.
11. **`from_ref` does not know `MEX`** (`routes.rs:181`; bug, low, unverified on data). `MEX 15` on a way in no route relation becomes network `MEX`, drawn with the generic shield instead of Mexico's. Effort S, rebuild.
12. **Builder-only code in core** (design, low). `profile.rs` (all of it) and `whitelist.rs` are used by the app only in tests. Harmless in size (LTO), but they belong in the builder.

Checked and found sound: chunk and section bounds use checked sums; every blocked index, `TIDX`, `TDIC` and tile payload is bounds-checked before use; no `unsafe` and no `mmap` in core, so a removed stick is a read error; cache loads run outside the lock; DST at night and in windows. Panics matter more than `audit-findings.md` R8 suggests: release is back to `panic = "abort"` (phase 5.10), so a panic in core ends the app.

**Damage test:** all 28 sections of the Delaware pack, 6 trials each per kind of damage (unoptimized, 16 min), with the repaired test. One failure, the hang of finding 2; no panics. An earlier run of `RCHE`, `RGEO` and `RHDR` with 8 trials each also passed. It ran on a build from before the `pack.rs`, `profile.rs` and arrive-by edits, none of which touch a decoder. It ignores errors from `TZON`, so its "0 with errors" there only shows it does not crash.

## 3. Architecture opinion

Keep: the container (virtual address space, records that never cross a chunk), positioned reads, one blocked layout with one reader and one cache, and the builder importing core's constants. It is small, and damage handling is consistently done at decode time.

Biggest structural problem: versioning. The layout is chosen by `minor >= 7` checks in two places, and the policy text assumes app and maps ship together, which stopped being true at 1.0.0 (finding 4). Second: `RCHE` has its own index layout, which is why the damage test lost it unnoticed.

## 4. Coverage

Read in full: pack, tile, tiles, zframe, blocked, varint, grid, geo, meta, schema, whitelist, admin, here, routes, tz, profile, schedule, schedule_tests, damage_tests, lib, `docs/format.md`, `docs/dev/audit-findings.md`.
Partly: `route/mod.rs` (index, open, node decoding), `street.rs` (`for_each`), `app/src/{packs,verify}.rs`, `builder/src/build/{mod,cache}.rs`; the plans and `perf-findings.md` only searched or not opened.
Not done: Windows paths of `read_at`/`write_at` not run; `format.md`'s address, search and routing sections read but not compared line by line with readers I do not own; no pack rebuilt with the profile fixes.
