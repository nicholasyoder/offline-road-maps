# Phase 7: Trips are safe, answers are right

The steps are described in the [roadmap](../roadmap.md#phase-7-trips-are-safe-answers-are-right-app-only). This file holds their status, the results, and **what to test by hand**. No step needs a new pack.

## Status

| Step | State |
|---|---|
| 7.1 The trip as its own object | In progress |
| 7.2 Never lose a trip | To do |
| 7.3 Undo | To do |
| 7.4 Compass directions that match the signs | **Done** 2026-12-26, `9c932cd` |
| 7.5 One way to load tiles | In progress |
| 7.6 Files, printing and idle use | To do |
| 7.7 Search tests, then search | In progress |
| 7.8 Tests and CI | In progress |

## To test by hand

### Directions (7.4)

- [ ] Plan a trip along US 33 northwest of Columbus, and one on the I-270 ring. A direction shown with a road ("US 33 West") matches the "toward" text of the same step.
- [ ] US routes and three-digit Interstates show a direction only where the step's sign gives one; otherwise the bare number. State and provincial routes now show one when signed ("SR 315 South").
- [ ] The same wording is in the printed directions and the schedule.

## Results

### 7.4 Compass directions that match the signs

> **Done 2026-12-26** (`9c932cd`). On 1,500 random Ohio routes (27,188 steps; drawn anew, not the review's own), route numbers on a step whose sign gives a direction: 2,496 agreed, 478 contradicted and 784 had none; now 3,658, **0** and 100 (mostly signs naming both ways). 200 North America routes: 0 contradictions. Only the direction words changed.
>
> - The rule holds for every route number. A sign with both ways gives none, except a one- or two-digit Interstate whose odd/even direction is one of them. "N" and "Northbound" become "North"; French stays as signed.
> - Left: with no sign on the step, the odd/even rule can still be wrong; where a sign was there to compare, it would have differed 27 times in 1,630. A complete answer needs directions from the OSM route relations (a format change).
