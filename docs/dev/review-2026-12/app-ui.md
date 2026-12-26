# app-ui review

Paths are under `crates/app/src/` unless given. "Measured" = run here; "read" = found by reading and checked against the callers.
All of `cargo test -p omp-app` (149 passed, 4 ignored) and `cargo clippy -p omp-app --all-targets -D warnings` pass with the tree as it stood, other reviewers' edits included. Windows (GDI, paths) was only read, never compiled or run.

## 1. Fixed now

1. **app/settings.rs:179: the 2x anti-aliasing choice stopped the app from ever starting again.** Measured with the baseline: `--render --msaa 2` aborts, and with `msaa = 2` in `config.toml` the window aborts at start each time, until the file is edited by hand. wgpu takes 2 only on a device made with an extra feature. The rendering reviewer made `render::samples(2)` give 4 (render.rs); I removed the 2x choice, which would have done nothing, and its note. This is a visible change: one radio button fewer. Test: theirs, in render.rs.
2. **main.rs:357, app/mod.rs:455: window put in the wrong place when UI size is not 100%.** Size and position are saved in points at the UI size but used before it is set. Measured under Xvfb at 150%: a window at 100,60 came back at 940,460, partly off a 1920x1080 screen. Now scaled, and the first frame's sizes are ignored. Rerun three times: 101,60 at 1001x701 each time, saved values stable. No unit test. Not tried on Windows or Wayland.
3. **dialog.rs:107: Enter could delete without asking.** With the keyboard on a Delete button, the Enter that opened the question also answered it. Enter now counts from the second pass. Test `enter_that_asked_does_not_answer`.
4. **trips.rs:126, config.rs:346: trip files' numbers were not limited** (audit R6 says they are; only `config.toml` was). `max_drive_h = 0` or a huge `minutes` went to the scheduler on the UI thread, and into the config. Same limits now, and 0 to 1440 minutes per stop. Test in `trip_files_round_trip`.
5. **config.rs:424: a `config.toml` that is not valid UTF-8 was overwritten with defaults**, not kept as `.bad` (a hole in audit R5). Tested.
6. **config.rs:498: the pack's path was saved with `\` on Windows**, which Linux cannot follow on a shared stick. Now `/`. The existing tests pass on Linux; the Windows effect is by reading. A path already saved with `\` still fails on Linux until the map is opened again.
7. **files.rs:133: a rename changing only case could overwrite another file** ("trip" to "Trip" with both there, on ext4). Refused now. Tested.
8. **files.rs:109: no folder flush after the rename** in atomic writes on Linux, so a pulled stick could lose the new name. Added. No test (needs a power cut). It adds one more flush per save: see D4.
9. **pins.rs:578: deleting a pushpin set lost or misdirected a note still being typed** in another set (pending set kept by index). Saved first now. Tested.
10. **printui.rs:1133: "Save as PDF" destroyed the old file when cancelled or failed.** Written as `<name>.pdf.part`, then renamed. Test `a_pdf_replaces_the_old_file_only_when_whole`.
11. **app/mod.rs:1054: directions printed without times** if an alternative was picked on the map with the Print page open: only the Route page refreshed the schedule. By reading; no test.
12. **printui.rs:1104: the directions preview stayed old** when only a stop's name or a notice changed. No test.
13. **pdf.rs:148: PDF titles lost accents** ("Montréal" became "Montral"). UTF-16 now. Test `titles_keep_their_accents`.
14. **routing/mod.rs:1001: changing "Round trip" while Optimize ran** made the stops disagree with the route shown. The request's own setting is used. Test in `optimize_stop_order`.
15. **verify.rs:33: damaged search sections** SENT, STWN, SFST, SPST were called "a part of the map". Tested.
16. **app/mod.rs:506: a config that cannot be saved added the same notice at each change.** Shown once. No test.

## 2. Findings, ranked

None needs a pack rebuild or a format change.

**D1. Unsaved trips are lost easily** (robustness, high; read). app/open.rs:39, routing/mod.rs:381, :551, routing/saved.rs:96, app/mod.rs:1120.
Lost with no question or copy: closing the window, opening another trip, opening another map (`self.map = None` drops the route), *Clear*, any panic, a flat battery. `on_exit` saves pins and config only. The owner decided nothing was needed for unsaved edits (phase 5 decision 12). I suggest reopening it: with panic=abort every crash loses the trip, and the 2x fault shows wgpu errors do reach users; the target is old laptops with weak batteries.
Change: write the trip shown to a `session.toml` on the config's save cadence using the existing `to_file`, and restore it with `open_file`; carry it across a map change. Ask only before opening a trip over unsaved changes. Effort S/M.

**D2. Two running copies overwrite each other** (robustness, medium; read). app/mod.rs:1120, pins.rs:376.
Each holds the config and every pin set in memory and writes whole files. Add a pin in A, then edit the same set in B: A's pin is gone. Change: before writing a pin set, compare its modified time with the one read, and reload or keep both; or a lock file with a message. S/M.

**D3. Closing the window during printing** (bug, medium; read, not tried on a printer). app/mod.rs:1120, printui.rs:965.
Nothing cancels or waits for the print thread. When the process ends, `lp`'s input just closes, so a truncated job may be queued; the clean-up on drop does not run. A PDF being saved leaves a `.part` file. Change: cancel, then wait briefly for the worker (mind the GL "BadAccess" note at printui.rs:1280), or ask. S/M.

**D4. Config is saved with a flush on the UI thread** (performance, medium; read, stall not measured). app/mod.rs:518.
At most about every 5 s once the map is still after a move. On a slow stick a flush can take long enough to see, and it wears the stick. Change: save the view only every minute and on exit, or save from a thread. S.

**D5. No crash log for ordinary users** (robustness, medium; read). trace.rs:26.
The panic hook is installed only with `OMP_TRACE`. A Windows user sees the window vanish. Change: always install a hook that writes message, place, version and GPU to `crash.txt` by the config. S.

**D6. The system theme is polled by starting a program every 3 s, for ever** (performance, medium; measured). systheme.rs:69.
Ten `gdbus` calls took 0.066 s CPU here, so about 0.2% of a fast core; more on an old laptop. It runs even with the theme set to Light or Dark, and the idle benchmark does not count child processes. Change: poll only with "As the system" and the window focused, or keep one `gdbus monitor`. S.

**D7. No undo** (ux, medium; read). routing/mod.rs:551, :722.
*Clear* is one click, "Route from here" replaces the start, and stop edits cannot be undone. Only Optimize has Undo, and it also puts back the stays from before, losing times edited since. Change: a stack of stop lists with Ctrl+Z; goes with section 3. M.

**D8. Read-only stick: its settings are ignored** (ux, low; read). config.rs:390.
With the stick locked, the OS config folder is used and the stick's own `config.toml` is not read, so the saved view and map are not used. Change: start from the stick's file when the OS one is missing. S.

**D9. The Print page copies the whole route each frame** (performance, low; read, not measured). printui.rs:863, routing/mod.rs:1307.
The preview signature calls `print_lines()` and `directions_doc()`, which clone all line bands and steps, just to hash a little. Only while the page is open and repainting. Change: a revision counter on the route. S.

**D10. Pushpin sets kept elsewhere** (bug, low; first part already an open item in the phase 4 plan). pins.rs:445, :455.
Sets opened from another folder are not remembered at the next start. New: *Save as* onto another loaded set's file leaves two sets writing one file. Change: remember the paths in the config; refuse that target. S.

**D11. Keyboard and accessibility** (ux, low; read).
Stops are reordered only by dragging; no Ctrl+S or Ctrl+Z; the error and notice windows do not close with Escape; drawn icon buttons have no names for screen readers. Change: up/down keys on a stop's row, those shortcuts, `widget_info` labels. M.

**D12. An address found for a map stop restarts the route** (bug, low; read). routing/mod.rs:569.
`name_stops_at` asks for the route again, dropping an Optimize in progress or its Undo without a word. Change: hold the name until the answer is in. S.

**D13. Windows, all unverified** (bug, low). main.rs:201: `canonicalize` gives `\\?\E:\...`, which would show in messages and the file browser. printer/gdi.rs:246: the printer properties window has no parent and blocks the UI thread. The file browser has no list of drives. Check on a real Windows machine. S each.

**D14. Error lines in Trips and Pushpins never clear** (ux, low; read). trips.rs, pins.rs. Clear them on the next success. S.

Checked and found sound: stale route and alternatives answers (matched by id), date overflow in the schedule, panel indexing, PDF object offsets, CUPS copies and options.

## 3. Architecture

**Keep:** workers reached by messages with ids; pages that draw first and return what to do; one module for all file writing; the keys table; the headless tests that click like a user. They make the UI code easy to check.

**Biggest problem: the user's document belongs to the map view.** The trip lives inside `RouteUi` (routing/mod.rs:381, about 45 fields), which also holds the worker client, GPU line data and window flags, and itself sits in the state thrown away when a map is changed. That is why D1, D7 and D12 are awkward. `App` (app/mod.rs:191, about 35 fields) is large, with benchmark hooks through it, but that is untidy rather than harmful.
Suggestion: a plain `TripDoc` (stops, stays, avoid, schedule, chosen routes, file name) owned by `App`; `RouteUi` shows it. Undo is then a list of old copies, and session saving is writing it out. M. I would not split `App` further for its own sake.

## 4. Coverage

- **Read in full:** main.rs; app/{mod,panel,dialogs,open,controls,settings,bench,panel_tests,settings_tests}.rs; routing/{mod,panel,panel_tests,tests}.rs; pins, trips, files, config, dialog, here, keys, packs, side, theme, systheme, verify, logger, print, printui, pages, pdf, printer .rs; printer/{none,cups,gdi}.rs. Also routing/saved.rs and audit-findings.md.
- **In part:** routing/times.rs, routing/line.rs, core schedule.rs, trace.rs, phase 4 and 5 plans. perf-findings.md was only searched.
- **Not done:** no run on Windows, Wayland or a real printer; no screen reader; D4 and D9 not timed. Under Xvfb the app panicked in winit when `xdotool windowclose` destroyed its window; I put that down to the test's way of closing, not the app, so a normal close was not tested.
