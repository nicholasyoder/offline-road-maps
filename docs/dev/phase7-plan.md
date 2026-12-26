# Phase 7: Trips are safe, answers are right

The steps are described in the [roadmap](../roadmap.md#phase-7-trips-are-safe-answers-are-right-app-only). This file holds their status, the results, and **what to test by hand**. No step needs a new pack.

## Status

| Step | State |
|---|---|
| 7.1 The trip as its own object | **Done** 2026-12-26, `0e56bf2` |
| 7.2 Never lose a trip | In progress |
| 7.3 Undo | In progress |
| 7.4 Compass directions that match the signs | **Done** 2026-12-26, `9c932cd` |
| 7.5 One way to load tiles | In progress |
| 7.6 Files, printing and idle use | In progress |
| 7.7 Search tests, then search | In progress |
| 7.8 Tests and CI | **Done** 2026-12-26, `ab2bd15..4fb3653` |

## To test by hand

### Changing the map keeps the trip (7.1)

- [ ] Plan a trip with a stay, a departure time, an avoid option and a picked alternative, then open another map (Ctrl+O). The trip is still there, routed again on the new map, and the app shows the Route page.
- [ ] Open a map that lacks some of the stops: the stops stay, and the Route page says "… has no road within …". Going back to the first map gives the route again.
- [ ] Nothing else should differ: drag, remove and reverse stops, *Optimize* and its *Undo*, save and reopen a trip, print the directions.

### Directions (7.4)

- [ ] Plan a trip along US 33 northwest of Columbus, and one on the I-270 ring. A direction shown with a road ("US 33 West") matches the "toward" text of the same step.
- [ ] US routes and three-digit Interstates show a direction only where the step's sign gives one; otherwise the bare number. State and provincial routes now show one when signed ("SR 315 South").
- [ ] The same wording is in the printed directions and the schedule.

### Labels and styles (7.8)

- [ ] Drag the map slowly so that town names, road names and shields cross each edge of the window: they slide off instead of vanishing halfway.
- [ ] Optional: a custom style that puts `water` in the `roads` pass gives a notice naming the pass and its layers.

## Results

### 7.1 The trip as its own object

> **Done 2026-12-26** (`0e56bf2`). `TripDoc` (`crates/app/src/routing/doc.rs`) holds the stops, stays, avoid options, schedule, picked routes and file name as plain data, owned by `App`; `RouteUi` keeps only what was worked out on the open map. `same()` compares what the user sees, `show()` routes a trip put there whole, `take_over()` does so after a map change. Tests cover a map change, a map without the destination, and one without routing (it used to wait for ever).
>
> - Open: the ignored test `real_pack_result_and_point_route` fails on Ohio, and did before: it expects a right-clicked point to have no street. A map change was not tried in a real window.

### 7.4 Compass directions that match the signs

> **Done 2026-12-26** (`9c932cd`). On 1,500 random Ohio routes (27,188 steps; drawn anew, not the review's own), route numbers on a step whose sign gives a direction: 2,496 agreed, 478 contradicted and 784 had none; now 3,658, **0** and 100 (mostly signs naming both ways). 200 North America routes: 0 contradictions. Only the direction words changed.
>
> - The rule holds for every route number. A sign with both ways gives none, except a one- or two-digit Interstate whose odd/even direction is one of them. "N" and "Northbound" become "North"; French stays as signed.
> - Left: with no sign on the step, the odd/even rule can still be wrong; where a sign was there to compare, it would have differed 27 times in 1,630. A complete answer needs directions from the OSM route relations (a format change).

### 7.8 Tests and CI

> **Done 2026-12-26** (`ab2bd15..4fb3653`). CI runs lint, tests (Linux and Windows) and the other checks (network crates, licences, doc links) as separate jobs, with `--locked`. `.gitattributes` keeps LF everywhere; the damaged-tile test runs on Windows too. The 15 stale links are fixed. `build --uturn-penalty` is gone (`graph` and `ch` keep it for measuring; its trace in the format can go with 9.1), and `ch --uturn-penalty` is range-checked. Tiles use the shared block cache, by bytes (6 MiB): random lookups 5.8–6.0 → 4.3–4.5 µs, the rest the same. "What's here" copies no polygons.
>
> - A label on screen stays until all of it has left; a new one still waits for its anchor. Letting new ones in from outside left slivers at a printed page's edges, so names missing there (the rest of *render 7*) stay missing.
> - Open: a label can still vanish early when its tile leaves the view before its text does.
