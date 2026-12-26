# Reviewer: search

Packs used: Ohio, Delaware (copied), North America (read in place, single queries). "Typed" means `prefix: true`, which the app always sends, Enter included. "Base" is the prebuilt HEAD binary. Timings are noisy (shared machine); byte counts are exact.

## 1. Fixed now

All in the working tree, uncommitted. `cargo test -p omp-core` (103 passed), the app's search tests (15 passed), clippy on both crates and rustfmt are clean. Not run: the whole workspace test suite.

**F1. North America: a typed query ending in a street type or direction found nothing (HIGH).**
`core/src/find/candidates.rs:216` (`token_ids`), `:280` (`intersect_tokens`), `score.rs` (`candidates`).
"street", "avenue", "highway", "north" and other generic words in over 100,000 entries are left out of the postings (`STOP_MIN`). The last typed word was marked not generic because it may be a prefix, so its nearly empty list was intersected with the others and removed the right streets. Ohio and Quebec have no left-out words, and the North America address set always has a town after the street, so no check could show it.

| Typed, North America | Base, first hit | Now |
|---|---|---|
| Wilshire Blvd; Sepulveda Boulevard; Lombard St; Peachtree Road; Cabrillo Highway; Trans-Canada Highway | no results | the street |
| 11000 Wilshire Blvd; 1600 Pennsylvania Avenue | no results | the address |
| 350 5th Ave (view on Manhattan) | "Aveida 5 De Mayo", Mexico | 350 5th Avenue, New York |
| W 42nd St (same view) | a rest area in Florida | West 42nd Street, New York |
| Main St (same view) | Main Street, "Newark, New York" | Main Street, New York |

Fix: when the word being typed may be a generic word whose list was left out or read only in part, the candidates also include those matching the other words. Test: `a_street_type_left_out_of_postings_is_found_while_typed`.

**F2. The prefix was attached to the wrong word (HIGH while typing).** `find/readings.rs` `qtoks`.
Directions are moved to the end of the token list, and the prefix went to the last token. "N Hig" became "hig" (exact) and north* as "hig". With the view on Columbus, "N Hig" gave "North West Street, Hillsboro", "W Mark" gave "Mark Place", and "100 E Bro" gave "100 East Lincoln Avenue". They now give North High Street, West Markison Avenue then West Market Street, and 100 East Broad Street. Test: `the_word_being_typed_is_the_prefix`.

**F3. "McDonald's" was typed as the prefix "s".** `normalize.rs` `typed_token`. The apostrophe split the raw word but not the search token, so every word starting with "s" was read and could match. Test added.

**F4. Addresses with a country after the ZIP found nothing.** `query.rs:135`. "100 E Broad St, Columbus, OH 43215, USA" is the form map sites give when copied; base: no results on Ohio and North America. "USA", "United States", "Canada" and "Mexico" are dropped after a postal code only, so "Paris, Canada" is unchanged. Also ZIP+4 alone ("43215-1234"). Tests added.

**F5. "US23", "SR161" found nothing, and "I75" only address-only names.** `query.rs:112`, `find/mod.rs`. The query is also searched with the space added, beside the original, so names written "CR12" are still found. Only for a fixed list of designators. Tests added.

**F6. Units.** `query.rs:62`. "5 Main St, Bureau, IL" was read as unit "IL"; "bureau", "local" and "lot" now need a number after them. "Floor 3" and "Bldg 2" are now units (base: no results). "Fl 3" still finds nothing: it is also Florida. Tests added.

**F7. Retry after a failed search said "Nothing found".** `app/src/search/worker.rs:522`. The message says "Try again", but Enter on the same text went on with the failed session, whose levels were marked done. The session is now dropped on an error. Existing test extended.

**F8. Closing or switching a pack left a search level running.** `worker.rs:226`. `Drop` set `quit` but did not stop the level, which can read for seconds from a stick. Test: `dropping_the_worker_stops_a_level`.

Check sets, base and now:

| | Base | Now |
|---|---|---|
| Ohio `queries.tsv`, typed, first / top 5 | 89 / 90 of 90 | 89 / 90 |
| Ohio addresses, typed, first at its point | 332/334 | 332/334 |
| North America, 125 of the 1,000 addresses, typed | 122/125 | 122/125 |

No slowdown seen above the noise. The full 1,000-address North America set was not run; run it before release.

## 2. Findings, ranked

**S1. Typed street-only queries are not in the North America checks.** `core/tests/search/`, `builder/src/find.rs`. Design/test, **high**, S, no rebuild.
F1 shipped in 1.0.0 because `--check` defaults to not typed, and `--levels` queries always end in a town or state. Add North America lines without a town ("Wilshire Blvd", "11000 Wilshire Blvd", "W 42nd St" with a view), run typed by default, and add a set that types each query letter by letter.

**S2. Route numbers work properly only for Ohio's own refs.** `normalize.rs` `DESIGNATORS`. Bug, **high**, M, needs a rebuild (index and query share the table).
`oh` and `ohio` are hard-coded as "sr"; no other state is.
- Delaware: "SR 1", "State Route 1", "Delaware Route 1": **no results**. "Route 1" gives Powder Mill Road first. Only "DE 1" works.
- North America: "Autoroute 40" gives 100 Avenue, Grande Prairie, and Needles Freeway, California. With ", Québec" it is right.
- Ohio: "Route 161" gives "Old State Route 161" first, then "Pvt Dr 16105 St Rt 243".
Change: at build time, give a state or provincial ref the common token "sr" as well as its own; on the query side let "route", "highway", "hwy" and "autoroute" plus a number match any designator.

**S3. North America: a name plus a common type misses the exact name.** `find/candidates.rs` `regions`, builder `STOP_MIN`. Bug, **high**, M, rebuild; probably no format change.
Without a view centre, "Elm Court" gives North Elm Street, Torrington; "Oak Lane" gives Oak Avenue; "Washington Square" and "Park Place" give states and counties. The type is not in the postings, so only the 300 most important "elm" entries are read per region. In the app the regions around the view help, so this affects places away from the view.
Stored / total postings: street 21,142 / 1,710,663; road 5,545 / 2,216,510; court 3,503 / 676,090; lane 2,994 / 981,339; place 588 / 267,925. Storing them in full would add roughly 10–15 MiB at 1–1.3 bytes each (estimate, not measured), about 0.15% of the pack. `MAX_POSTINGS` (400,000) would then cut the longest lists, so these must be used only to pick extra candidates, never to rule any out. "square" (12,763) is posted already but skipped because it is generic: using posted generic lists the same way needs no rebuild.

**S4. P16 reopened: about half of a first search's `SENT` reads only look for block keys.** `core/src/search.rs` `first_key`, `block_partition`. Performance, **medium**, S–M, rebuild plus one small optional section.
`intervals` binary-searches `SENT` by each block's first `order_key`, which is only known by reading and decompressing the block. KiB read from `SENT` at level 0, North America, fresh reader:

| Query | Now | Keys known | Saved |
|---|---|---|---|
| 100 E Broad St, Columbus, OH | 14,877 | 8,458 | 43% |
| Springfield, IL | 11,072 | 3,014 | 73% |
| Wilshire Blvd | 11,779 | 5,529 | 53% |

Level 3 gains little for the address (32.5 to 32.3 MiB). Eight bytes per block, about 0.2 MiB in all by my estimate, would remove it. Cold time from a stick was not measured. The owner deferred P16 before this cause was known; it is a plain change worth taking with the next rebuild.

**S5. Junk town names shown and indexed.** Builder `addr` / `admin/towns.rs` (not mine). Bug (data), **high**, S–M, rebuild.
Ohio shows "Cincinnati Ham Oh", "Mason War Oh", "Fairfield But Oh" (county and state codes left in the source's city) in the results for most of Greater Cincinnati. In North America 5,994 of 56,606 town names contain a digit or ";" or end in "oh"; many are street addresses ("10 Fifth St Cairnbrook"), though some are real ("10 de Abril"). Change: strip a trailing county and state code, and reject a postal town with a house number or ";" in favour of the fallback. `addresses-ohio.tsv` has these names as expected queries, which hid it; redraw it.

**S6. Coordinates are not understood.** UX, **medium**, S–M, no rebuild.
The map's right-click menu copies "lat, lon", but pasting "39.96, -83.0" in the box gives West Main Street, Shelby, and "40.7128,-83.0060" gives nothing. A pair in range should give one point hit. Needs a new `HitKind`, so left to the owner.

**S7. Intersections are not understood.** UX, **medium**, M, no rebuild.
"High St & Broad St" and "High St and Broad St, Columbus" give nothing. The street grid and geometry are already in the pack: match both names, then find where they meet.

**S8. Major destinations are missing.** `whitelist.toml` `pois` (not mine). Design, **medium**, S, rebuild.
Only `tourism=attraction` is kept. Ohio finds no Ohio Stadium, Columbus Zoo or Rock & Roll Hall of Fame; Kings Island gives only roads and hotels, and "Cedar Point" gives a POI in Waynesville, not the park in Sandusky. Consider theme_park, zoo, museum and stadium. Airport codes: "CMH" finds nothing and "CLE airport" nothing (LAX works through its name tags); index `iata` as an alternative name. The size cost was not measured.

**S9. A hit found by its ref or other name does not say so.** `find/hits.rs`, `app/src/search/draw.rs`. UX, **medium**, S, no rebuild.
"US 23" lists "I 475, Holland"; "County Road 12" lists "Kelly Road, Hamden"; "4th St" lists "Stanton Christiana Road". These look wrong but are right. Return the matched name and show "Kelly Road (CR 12)".

**S10. The ZIP does not outweigh the town.** `find/score.rs` `candidates`. Bug, **medium**, S–M, no rebuild.
"2525 E Main St, Columbus, 43209" says "number not found", although 2525 East Main Street, Bexley 43209 is in the pack; the USPS accepts Columbus there. Conversely "1 Main St 43215" gives West Jefferson 43162 first. When a ZIP is given, accept a candidate inside its radius whatever its town, and rank an address with a different ZIP below one with the right ZIP.

**S11. The locality cache key leaves out the prefix and the rare-word pass.** `candidates.rs` `LocalityKey`. Bug, **low**, S.
The key is (words, state, fuzzy). The state probe can reuse a list made with the last word as a prefix, and the rare pass reuses the exact pass's towns, so a misspelt town is not corrected there. By reading; no wrong result found.

**S12. Smaller ones (low).**
- "Apt 3, 100 E Broad St, Columbus": nothing; a leading unit is not read.
- "E 9t" shows no results for one keystroke between "E 9" and "E 9th".
- "Pt Clinton" does not find Port Clinton ("pt" is only Point).
- "Cd Juarez" does not find Ciudad Juárez; Spanish "cd" is not in the table, and Spanish street words are not generic.
- "100 E Broad St" lists over 60 units on its row; cap the list.

## 3. Architecture

**Keep:** one normalizer shared by builder and app; entry IDs ordered by importance, then Morton, so both "most important" and "near here" are cheap; progressive levels with a generation-number stop; the worker behind an `Engine` trait, which made F7 and F8 easy to test; one file per search stage. Memory is modest: readers hold 45 MiB on North America and a session at most about 5.5 MiB in my runs. No Unicode slicing panic was found by reading, or with emoji, CJK, accents and lone punctuation. Stale answers are dropped correctly.

**Biggest structural problem:** candidates are chosen before the whole name is considered. The intersection drops generic words, then takes the first 300 by importance, and only then scores. Any word that is left out, truncated or incomplete silently loses the right answer (F1, S3), and nothing in the types says a list is partial. F1 adds that flag for the typed word only. The clean form is for every token list to carry "complete or not", with partial lists only ever adding candidates.

**Second:** normalization rules are fixed at build time, so S2 cannot be fixed for existing packs. A normalizer version in the pack would let the app detect a mismatch.

## 4. Coverage

- **Read in full:** `core/src/{search,query,normalize,fuzzy,addr,street,search_tests}.rs`, `core/src/find/*`, `app/src/search/*`, `builder/src/find.rs`, `core/src/blocked.rs`.
- **In part:** `builder/src/search/mod.rs` (to `print_stats`), `builder/src/admin/towns.rs`, `whitelist.toml`.
- **Not read:** `builder/src/search/encode.rs`, `core/src/{here,grid,admin}.rs`.
- **Not tested:** the app's window, a cold USB stick, an old laptop, Ontario and Quebec packs, the full North America address set.
- Scratch: `work-search/` (scripts, the `probe` crate used for S3–S5, rebuilt `omp-builder`).
