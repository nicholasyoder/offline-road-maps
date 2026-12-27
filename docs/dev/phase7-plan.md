# Phase 7: Trips are safe, answers are right

The steps are described in the [roadmap](../roadmap.md#phase-7-trips-are-safe-answers-are-right-app-only). This file holds their status, the results, and **what to test by hand**. No step needs a new pack.

## Status

| Step | State |
|---|---|
| 7.1 The trip as its own object | **Done** 2026-12-26, `0e56bf2` |
| 7.2 Never lose a trip | **Done** 2026-12-26, `55a5e6c` |
| 7.3 Undo | **Done** 2026-12-26, `12b7555` |
| 7.4 Compass directions that match the signs | **Done** 2026-12-26, `9c932cd` |
| 7.5 One way to load tiles | **Done** 2026-12-26, `8a08d48` |
| 7.6 Files, printing and idle use | **Done** 2026-12-26, `f50f691` (saving off the UI thread comes with 7.2) |
| 7.7 Search tests, then search | **Done** 2026-12-26, `4f55e96..dfb6bba` |
| 7.8 Tests and CI | **Done** 2026-12-26, `ab2bd15..4fb3653` |

## To test by hand

> **2026-12-27:** the owner tried most of the important items and found no problems. The list was not gone through one by one, so the boxes are left unticked.

### The trip survives closing and crashes (7.2)

- [ ] Plan a trip and close the app: at the next start the trip is there, with its file name and unsaved changes, and the map view where it was. The same after killing the app (at most the last few seconds are lost).
- [ ] Open a saved trip over one with unsaved changes: the app asks *Save*, *Don't save* or *Cancel*. It asks only when the trip has a start and a destination.
- [ ] Run two copies: each keeps its own trip.
- [ ] Damage `session.toml` (beside `config.toml`): a notice says so, and the file is kept as `session.toml.bad`.
- [ ] After a crash, `crash.txt` beside `config.toml` says what happened, with the version and GPU.

### Undo and the keyboard (7.3)

- [ ] Ctrl+Z, then Ctrl+Shift+Z or Ctrl+Y, after: stop edits, *Clear*, "Route from here", opening a trip, times and avoid options. In a text field, Ctrl+Z is the field's own.
- [ ] Ctrl+S asks for a name the first time, then saves without asking; the Trips page says it did.
- [ ] Click a stop, or reach it with Tab, then Alt+Up and Alt+Down move it.
- [ ] Right-click to add a stop, then *Optimize* at once: the address found late does not cancel it. Its *Undo* keeps times set since.
- [ ] Escape closes the error and notice windows. An error line on the Trips page goes after the next success.
- [ ] Rows and icon buttons reached with Tab show a focus ring; F1 lists the new keys.

### Changing the map keeps the trip (7.1)

- [ ] Plan a trip with a stay, a departure time, an avoid option and a picked alternative, then open another map (Ctrl+O). The trip is still there, routed again on the new map, and the app shows the Route page.
- [ ] Open a map that lacks some of the stops: the stops stay, and the Route page says "… has no road within …". Going back to the first map gives the route again.
- [ ] Nothing else should differ: drag, remove and reverse stops, *Optimize* and its *Undo*, save and reopen a trip, print the directions.

### Directions (7.4)

- [ ] Plan a trip along US 33 northwest of Columbus, and one on the I-270 ring. A direction shown with a road ("US 33 West") matches the "toward" text of the same step.
- [ ] US routes and three-digit Interstates show a direction only where the step's sign gives one; otherwise the bare number. State and provincial routes now show one when signed ("SR 315 South").
- [ ] The same wording is in the printed directions and the schedule.

### Search (7.7)

- [ ] Coordinates give one 📍 result with the town; fly to it, route to it, pin it. Try what the app's *Copy* button gives, `39.96, -83.0`, `40.7128 -83.0060`, `39.96000° N, 83.00000° W`, `39°57'36"N 83°0'0"W`, `N39 57.600 W083 00.000`. A point off the map says "Outside this map".
- [ ] A ZIP outweighs the town: `2525 E Main St, Columbus, 43209` finds the house in Bexley; `1 Main St 43215` gives Main Street, Columbus, "number not found", not a house in West Jefferson; `100 E Broad St, Columbus, OH 43216` (wrong ZIP) still finds the address.
- [ ] The name a result was found by is shown in the list, on the marker and in "what's here": `County Road 12` near Hamden, Ohio gives "Kelly Road (CR 12)", `US 23` near Columbus "South High Street (US 23)". Stops and pushpins keep the plain name.
- [ ] While typing there is always something: `Wilshire Blv`, `E 9t` (view on Cleveland), `350 5t` (view on Manhattan).
- [ ] `Apt 3, 100 E Broad St, Columbus`; `Pt Clinton`; `Cd Juarez`; `Quebec City`, which lists the province before the city.
- [ ] `100 E Broad St, Columbus` shows a count and the first five units, not the whole list.

### Map tiles that fail to read (7.5)

- [ ] With a flaky stick (pull it out and put it back while panning) or a damaged copy of a pack: a tile that cannot be read shows the coarser map, not a grey hole, and sharpens by itself once it reads. It is tried again 3, 10 and 30 s after each failure while in view, then given up.
- [ ] "Part of the map could not be read" now comes only when the same tile fails twice, about 3 s in. F3 with the outlines marks failed tiles red.
- [ ] The map should otherwise look and move as before, on the old laptops too.

### Two copies, printing, pushpin sets, theme (7.6)

- [ ] Open the app twice on the same folder. Add a pushpin in A, then one in the same set in B: both are kept. B shows A's pin once B saves; A shows B's after its next change to that set or a restart.
- [ ] Edit the same pin differently in both: it is there twice, once each way. Delete a pin in one: it stays deleted.
- [ ] Delete a set that the other copy has changed: the app says so and shows the changes first. Deleting again works.
- [ ] Close the window while printing or saving a PDF: it offers *Wait, then close*, *Cancel printing and close* and *Keep the app open*. After cancelling there is no print job and no `.part` file. Try a real printer, and Windows.
- [ ] Trips page, Pushpins: *Open…* a set from another folder and restart: it is still listed. Expanded, it has a new *Close set* button, which takes it off the list and leaves the file.
- [ ] Remove that set's file or stick and restart: "The set … is not there now", with a *Forget* button.
- [ ] *Save elsewhere…* onto another open set's file is refused with a message, which goes after the next action that works.
- [ ] With the theme "As the system", change the desktop's theme: the app follows within about 3 s when it has the keyboard, else as soon as you return to it.
- [ ] Start from a locked stick on a computer without settings of its own: the stick's map, view and settings are used.
- [ ] Print page with a route: change the stops, times or alternative, and the preview still updates.

### Labels and styles (7.8)

- [ ] Drag the map slowly so that town names, road names and shields cross each edge of the window: they slide off instead of vanishing halfway.
- [ ] Optional: a custom style that puts `water` in the `roads` pass gives a notice naming the pass and its layers.

## Results

### 7.1 The trip as its own object

> **Done 2026-12-26** (`0e56bf2`). `TripDoc` (`crates/app/src/routing/doc.rs`) holds the stops, stays, avoid options, schedule, picked routes and file name as plain data, owned by `App`; `RouteUi` keeps only what was worked out on the open map. `same()` compares what the user sees, `show()` routes a trip put there whole, `take_over()` does so after a map change. Tests cover a map change, a map without the destination, and one without routing (it used to wait for ever).
>
> - Open: the ignored test `real_pack_result_and_point_route` fails on Ohio, and did before: it expects a right-clicked point to have no street. A map change was not tried in a real window.

### 7.2 Never lose a trip

> **Done 2026-12-26** (`55a5e6c`). `session.toml` holds the trip, written about 2 s after a change and on exit, by a thread that also writes `config.toml`, so nothing is flushed to disk on the UI thread. A lock file per copy gives each its own (`session-2.toml`). A trip that crashes the app within 15 s of being shown, twice in a row, is set aside; kills do not count. `crash.txt` is always written, also in release builds, with the home folder as `~`. Tried in a virtual window on the merged tree: Alt+F4 ends cleanly, and the trip, avoid option and view are back after that and after `kill -9`.
>
> - Not tested: Windows, a real stick.

### 7.3 Undo

> **Done 2026-12-26** (`12b7555`). `undo.rs` looks at the `TripDoc` each frame, so every change is covered; 100 steps, what is typed in one field is one, not kept across restarts. *Clear*, Ctrl+Z and Alt+Up were tried in the merged app.
>
> - `22d8aa1` fixes three tile tests of 7.5 that failed at random, also in CI (they counted a harmless double read).
> - Icon buttons have names, but screen readers see them only with eframe's `accesskit` feature on. Decided 2026-12-27 (owner): it stays off. It would add 2.3 MB and 58 libraries on Linux, among them a D-Bus one.

### 7.4 Compass directions that match the signs

> **Done 2026-12-26** (`9c932cd`). On 1,500 random Ohio routes (27,188 steps; drawn anew, not the review's own), route numbers on a step whose sign gives a direction: 2,496 agreed, 478 contradicted and 784 had none; now 3,658, **0** and 100 (mostly signs naming both ways). 200 North America routes: 0 contradictions. Only the direction words changed.
>
> - The rule holds for every route number. A sign with both ways gives none, except a one- or two-digit Interstate whose odd/even direction is one of them. "N" and "Northbound" become "North"; French stays as signed.
> - Left: with no sign on the step, the odd/even rule can still be wrong; where a sign was there to compare, it would have differed 27 times in 1,630. A complete answer needs directions from the OSM route relations (a format change).

### 7.5 One way to load tiles

> **Done 2026-12-26** (`8a08d48`). `crates/app/src/maptiles.rs` holds the loader, cache, plan, fallback, retries and frame layout for the window, `--render`, print and preview. 13 renders and a printed page are byte-identical to before. With read errors injected into the Ohio pack, the old window went grey and stayed grey; the new one shows the coarser map and heals. Idle CPU as before, also with a retry pending. A print tries a failed tile again after 0.2 s and 1 s.
>
> - Open: a tile given up stays coarse until it leaves the cache, the style changes or the map is opened again. A print that used a coarser tile does not say so. The ignored GPU test `banded_equals_whole` fails on Ohio, and did before (1,126 of 4,915,200 bytes differ).
> - Not tested: Windows, the old laptops, a real stick.

### 7.6 Files, printing and idle use

> **Done 2026-12-26** (`f50f691`). Before a pin set is written, its file is read again and what another copy changed is merged in (added pins kept, deleted ones gone, a pin edited in both kept twice, as pins have no IDs). A file that cannot be read any more is not overwritten. Closing while printing asks; tried under Xvfb with a fake `lp`: waiting sent the whole job, cancelling closed the app in about 2 s with nothing queued. `gdbus` never ran with a fixed theme, and only while the window had the keyboard with "As the system". The print page compares a revision number instead of copying the route.
>
> - Not tested: GL, Windows, a real printer.
> - Open: `config.toml` is last writer wins, so a set opened in one copy can drop off the remembered list. Two saves within a few milliseconds can still overwrite each other. After *Save elsewhere…* from a locked stick, the next start lists both sets. Cancelling after the last page went to `lp` is too late.

### 7.7 Search tests, then search

> **Done 2026-12-26** (`4f55e96..dfb6bba`). `search --check` types by default (`--finished` for the old way), `--letters` types each query letter by letter, and the set has street-only North America queries, some with a view. All typed, before and after: Ohio queries 89/90 first, Ohio addresses 332/334, North America 1,000 addresses 967, 24/24 of the new North America queries; no change. The new behaviour: 25/26 first, 26 in the top 5. Time and bytes read are the same within 3%.
>
> - Coordinates: latitude first unless letters say otherwise. Whole numbers alone are not coordinates ("50 N 100 W" is a Utah address), but `40, -83` is.
> - For 8.4 (needs a rebuild): `Elm Court`, `Oak Lane`, `Autoroute 40`, `Route 1, Delaware`, and Spanish street words as street types.

### 7.8 Tests and CI

> **Done 2026-12-26** (`ab2bd15..4fb3653`). CI runs lint, tests (Linux and Windows) and the other checks (network crates, licences, doc links) as separate jobs, with `--locked`. `.gitattributes` keeps LF everywhere; the damaged-tile test runs on Windows too. The 15 stale links are fixed. `build --uturn-penalty` is gone (`graph` and `ch` keep it for measuring; its trace in the format can go with 9.1), and `ch --uturn-penalty` is range-checked. Tiles use the shared block cache, by bytes (6 MiB): random lookups 5.8–6.0 → 4.3–4.5 µs, the rest the same. "What's here" copies no polygons.
>
> - A label on screen stays until all of it has left; a new one still waits for its anchor. Letting new ones in from outside left slivers at a printed page's edges, so names missing there (the rest of *render 7*) stay missing.
> - Open: a label can still vanish early when its tile leaves the view before its text does.
