# Phase 8: The builder keeps the data it should

The steps are described in the [roadmap](../roadmap.md#phase-8-the-builder-keeps-the-data-it-should). This file holds their status and results. Step 8.0 has [its own plan](builder-memory-plan.md). North America is built again in step 9.6, not here.

## Status

| Step | State |
|---|---|
| 8.0 A builder for 16 GB machines | **Done** 2026-12-28, `791d888` |
| 8.1 Report what is dropped | **Done** 2026-12-28 |
| 8.2 Builds that cannot go wrong quietly | **Done** 2026-12-28 |
| 8.3 Addresses | |
| 8.4 Search index | |
| 8.5 Areas and roads | |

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
