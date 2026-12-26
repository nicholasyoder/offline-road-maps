# app-render review

Line numbers are of the working tree on 2026-12-26. "By reading" = not reproduced. Timings come from a shared machine and are noisy.

## 1. Fixed now

| # | Where | Severity | What was wrong and when | Fix, test |
|---|---|---|---|---|
| F1 | `render.rs:49` `samples` | high | `msaa = 2` is accepted by the config (and was offered in Settings), but wgpu guarantees only 1 and 4 samples unless an adapter feature is requested, which the app does not. Proven headless: `--render --msaa 2` on radv aborts with "Sample count 2 is not supported by format Rgba8Unorm". The window uses the same pipelines and the same default features, so choosing 2x should stop the app at every later start until config.toml is edited (window not run). | 2 now gives 4. Test `samples_are_ones_every_device_takes`. Another reviewer's edit already takes 2x out of Settings; `config.rs:219` still accepts it, harmless now. |
| F2 | `text.rs:455` `Uploads`, `render.rs` `Frame.atlas` | medium | New glyphs' pixels travelled in the frame's paint callback. When egui discards a pass (`request_discard`: first showing of a Grid or Window), only the last pass's shapes are drawn, so those pixels were lost while the atlas counted them as uploaded: letters or shields missing until the atlas next starts over. By reading, not reproduced in a window. | Uploads sit in a queue shared by atlas and frames, drained by whichever frame is drawn. Test extended: `atlas_packs_and_starts_over_when_full`. |
| F3 | `text.rs:506` `blank` | low | After the atlas starts over (full, or style change), old glyph pixels stayed in the gutters between new ones and showed as specks. Proven: same frame on a used and a fresh texture differed in 8,322 of 6.4 M bytes, worst by 95/255. | A zero upload is queued when an atlas starts or starts over. Same test. |
| F4 | `labels.rs:419`, `:652` | low | Labels left out because the atlas filled up stayed missing until something moved. | Another frame is requested, unless the atlas had just started over (so no endless redraw). No dedicated test. |
| F5 | `render.rs` `read_texture_rows`; `night.toml`, `high-contrast.toml` headers | docs | Garbled comment; reference to a `default.toml` that does not exist. | Reworded. |

Checks on the edited tree: `cargo test -p omp-app` 149 passed, 0 failed, 4 ignored; the ignored GPU tests `pages_reuse_the_pool` and `banded_equals_whole` pass on Delaware; `clippy -p omp-app --all-targets -D warnings` clean; rustfmt clean on my files.

## 2. Findings, ranked

1. **`camera.rs:108` `fit_bounds`, `packs.rs:64` - ux/bug, medium-high.** The North America pack first opens on the whole world.
   - Why: its bbox is W -180, S 5.57, E 180, N 85.04, because the Aleutians cross 180 degrees. The first fit therefore centres on longitude 0, in the Atlantic, with North America in the left half and Europe, Africa and Asia as empty land. "Fit" does the same (`app/mod.rs:944`), and the clamp that keeps the region on screen has no effect east-west.
   - Evidence: `omp-builder inspect`; a headless render at that camera (`work-app-render/first.png`) shows it. The window itself was not opened.
   - Change: a "home" rectangle for the first view and Fit. Either app-side (a special case when the bbox spans about 360 degrees) or a new meta field from the builder. S app-side; the meta field needs a rebuild. Owner's choice.
   - Related, low: the map does not wrap at 180 degrees, so the western Aleutians are at the far right edge.

2. **`app/mod.rs:736` (tile plan), `:580` - robustness, medium.** A tile that fails to read once stays blank. `TileData::Error` counts as loaded, so it is neither retried while cached nor drawn from its ancestor. Scenario: one transient I/O error on a USB stick leaves a hole until the tile is evicted or the app restarts. `snapshot.rs` does fall back to the ancestor, so print and window differ. By reading. Change: treat Error as Absent for drawing and retry after a few seconds, a limited number of times. S. Not my file.

3. **`render.rs:1008`, and egui-wgpu's default in `main.rs` - performance, medium (unverified).** Both ask for the high-performance GPU. On a dual-GPU laptop that wakes the discrete GPU for a map that an iGPU draws well. No such machine here to measure battery or start-up. Change: LowPower, perhaps with an environment or config override. S.

4. **`mesh.rs:47` - size, medium.** Indices are u32, though nearly all tiles have under 65,536 vertices. Measured on the NA pack, 22-25 tiles per zoom, average KiB per tile:

   | Place, zoom | vertices | indices | segments | labels (CPU) | tiles over 64k vertices | decode / mesh / labels ms |
   |---|---|---|---|---|---|---|
   | New York z7 | 320 | 437 | 76 | 120 | 3 of 21 | 2.5 / 17.4 / 2.2 |
   | New York z9 | 220 | 301 | 67 | 60 | 2 of 24 | 1.8 / 11.5 / 1.1 |
   | Columbus z10 | 118 | 152 | 24 | 10 | 0 of 25 | 0.9 / 5.0 / 0.2 |
   | Ontario z7 | 350 | 485 | 57 | 92 | 4 of 25 | 1.4 / 16.8 / 1.3 |
   | Rockies z11 | 32 | 45 | 13 | 5 | 0 of 25 | 1.6 / 2.0 / 0.3 |
   | New York z13 | 9 | 10 | 34 | 25 | 0 of 25 | 1.2 / 0.5 / 0.6 |

   Indices are about half the GPU mesh at z7-z10. u16 would save about a quarter of it: more tiles in the 96 MiB budget, or a smaller budget, and it is real RAM on iGPUs. Large tiles keep u32 or are split. The unused `style[1]` halves save nothing by themselves: 4-byte alignment takes the room back. M, no pack change.

5. **Same table - performance, low-medium.** Tessellation, not decoding, is the cost of a tile at z7-z10: up to 17 ms average on this fast machine, off the UI thread. For faster loading on old laptops, simplify the z7-z9 polygons further in the builder (needs a rebuild). M.

6. **`docs/dev/audit-findings.md:47,54` (R1, R8, B6) - docs/robustness, medium.** They read "Fixed", but the release profile is `panic = "abort"` again (`Cargo.toml:31`, for the E6430), so none of the catches (`loader.rs:165`, routing, search) work in the shipped app: one bad tile that panics ends it. The reason is sound and recorded in Cargo.toml and phase5-plan 5.14; the audit file is stale. Change: amend those rows, and treat "no panics on damaged data" as the real protection (fuzz `prepare_tile` with damaged tiles). S for docs, M for the fuzz test.

7. **`labels.rs:435` `on_screen` - ux, low.** A label whose anchor leaves the screen vanishes though half of it is still visible, so names pop at window edges and are missing at page edges in print. Change: test the label's box, with a margin. S, but it changes the look. By reading.

8. **`labels.rs:50,457` `SPACING` - ux, low.** Past the deepest tiles, line-label anchors jump at every half zoom: the old and new sets of positions never coincide. Change: a phase that keeps every other anchor. S, changes the look. By reading.

9. **`labels.rs:790` `point_layout` - ux, low.** A POI's name takes the first free side afresh each frame, so it can flip sides while panning. Change: try last frame's side first. S. By reading.

10. **`data/night.toml`, `high-contrast.toml` - design, low.** Each repeats the 460-line rule list of style.toml. With colours masked, night still differs from style.toml in 59 diff lines. A new rule or width must be made three times; the tests cover classes and priorities, not widths. Change: base style plus overrides. M.

11. **`style.rs:297` `CURRENT` - design, low.** The overlay colours are a process-wide lock, so a print in one style and a window in another depend on order. Pass the overlay with the style. M.

12. **`bench.rs` (1,920 lines) - design/size, low.** It ships in the app with `trace.rs`. It is useful on the owner's laptops, so a cargo feature that is on for test builds fits better than removal. Binary saving not measured. M.

13. **`snapshot.rs:736` - performance, low.** Every printed page or preview builds a new `Renderer`, pipelines included. Keep one per print job. S-M. Cost not measured separately; a whole 600 dpi Ohio PDF takes 1.3 s and 199 MB peak.

14. **`loader.rs:176` - low.** The comment says the UI never asks for a tile it is about to get. It can, if the tile finishes between the UI's `poll` and `request`. The result is one tile prepared twice, harmless. Correct the comment. S.

15. **`style.rs:588` - low.** A style that mixes layer depths is reported with `eprintln!`, which a Windows user never sees. Use the style's warnings. S.

16. **`cache.rs:82` `evict` - note.** Tiles in view and in the margin are never evicted, so a very large screen can exceed 96 MiB. That is right (the alternative is thrashing), but the budget is not a hard limit. Highest seen: 18.7 MiB for one 3840x2160 view.

Checked and found sound: slab pool hold and reuse, eviction order, surface errors, f32 precision to z18, tile seams, uniform alignment, GL without `first_instance`, print bands, the 8192 px cap. Label placement took 0.2-2.2 ms a frame, atlas 17-48 % full.

## 3. Architecture

Good, keep: idle frames reused through `FrameKey`; the slab pool; `plan()`/`select()` as pure tested functions; one `prepare_tile` for window, print and CLI; lines widened in the shader; layers capped at their deepest useful zoom.

Biggest structural problem: the window (`app/mod.rs`) and `snapshot.rs` each have their own tile-loading and fallback logic around the shared parts, which is how finding 2 arose. A small "map view" module holding camera, cache, plan and labels, used by both, would remove that and shrink `app/mod.rs`. Second: `snapshot.rs` mixes the CLI commands with `draw_view`, which the print page needs. `Renderer::new` and `Placer::place` are long but linear; splitting them is not urgent.

## 4. Coverage

- Read in full: render, labels, tiles, loader, cache, pool, text, mesh, snapshot, camera, layers, shapes, style, styles, scale, trace, allocs, memory, bench, map.wgsl, text.wgsl, style.toml; also app/mod.rs (another reviewer's).
- In part: night.toml and high-contrast.toml (by diff against style.toml), main.rs, packs.rs, settings.rs, pages.rs, routing/line.rs. Icons and fonts in `data/` only listed.
- Run: headless renders of Ohio (3840x2160) and NA (2560x1440) at many zooms, one 600 dpi PDF, the GPU tests; all on one AMD GPU with Vulkan.
- Not run: any window, the GL backend, an iGPU, Windows, real device loss, HiDPI in a window.
- Scratch, may be deleted: `~/.cache/orm-review/work-app-render/`.
