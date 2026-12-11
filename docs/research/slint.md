# Research: Slint for log views, ANSI colors, tables and an embedded terminal (#43)

Issue: #43. Informs: #45 (GUI scaffold), #49 (container detail and logs), #63 (embedded terminal). Related: #5 / ADR-004 (GUI toolkit), #10 / ADR-009 (budget: GUI ≤ 60 MB while open), #11 (license).

Date: 2026-12-11. Slint version: **1.19.1** (latest on crates.io on that day, `rust-version = 1.95`). Status: done. The open points are listed at the end.

Every finding is tagged:

- **[M]** measured in this spike, on this machine.
- **[S]** read in a source: the Slint 1.19.1 crate sources and docs in `~/.cargo/registry`, or the license texts shipped in the crate.
- **[I]** inferred. Not measured, not stated by a source.

## TL;DR

1. **Renderer: use the software renderer.** [M] The test shell (sidebar, header, 30-row table) idled at **7.2–7.4 MB private working set**, with 0.0 % CPU and its first frame **~180 ms** after process start. FemtoVG (OpenGL) needed 86–90 MB and ~2 s to its first frame. Skia (D3D) needed 90–92 MB and ~1.1 s, and it kept redrawing at idle (2.7–8.7 % of a core). Neither GPU renderer fits the 60 MB budget.
2. **The software renderer's memory scales with window pixels.** [M] It used 7.2 MB at 1180×700, 11.2 MB at 150 % (1770×1050) and 16.7 MB at 200 % (2360×1400). That is about 4 MB plus 4 bytes per physical pixel. [I] A maximized window on a 4K screen would use ~37 MB before any data.
3. **DPI and dark mode work out of the box.** [M] `SLINT_SCALE_FACTOR` scaling was crisp. `Palette.color-scheme` reported `dark` to match `AppsUseLightTheme = 0`, and the title bar was dark. [S] The winit backend updates the scheme live on `WindowEvent::ThemeChanged`. A live theme switch was not tested, to avoid changing the user's settings.
4. **Log view: write a custom `Model` over a `VecDeque` ring buffer. A `VecModel` ring buffer does not work.** [M]
   - The custom model stored 50k ANSI lines in **~16 MB (~3.1 MB per 10k lines)**. A push of 30k lines took 0.3 ms.
   - A `VecModel` of prebuilt rows needed **~13–15 MB per 10k lines** (71 MB at 50k). Evicting 20k lines with `remove(0)` froze the UI for **10.2 s**.
   - Search highlighting over 50k lines took 0.2–2.5 ms with the custom model and 179 ms with the `VecModel`.
5. **Log rows: draw each row as a `StyledText` (ANSI foreground colors) plus `Rectangle`s at monospace column positions (ANSI backgrounds and search hits).** [M]
   - While streaming 1000 lines/s in follow mode, with 20 batches per second, the UI used **27 % of a core** (14 ms CPU per frame) at 1180×700. Plain `Text` used 25 %, and one `Text` per ANSI segment used 38 %.
   - Scrolling ran at 85–117 fps, at 8–11 ms CPU per frame.
   - [S] `StyledText` exists in 1.19, but it has no background color, so the background rectangles are needed.
6. **Tables: write a custom `ListView`-based `DataTable` component.** [M] `StandardTableView` and the custom table cost about the same. Both sort 2000 rows in 3–9 ms and stay under 9.5 MB. The custom table also gets multi-select, status badges and other components in its cells, and typed rows. `StandardTableView` has text-only cells and a single `current-row`.
7. **Embedded terminal (#63): go, with conditions. Estimate: 12–18 developer days.** [M] A `vt100` grid drawn as monospace runs reached **60 fps at 116×32 cells** (8.3 ms CPU per frame). Near full screen (247×59) it reached 50 fps, and the UI thread was then saturated. Keyboard input through `FocusScope` and resizing both worked. [S] `FocusScope` gets no IME input, and Slint has no public clipboard API. Both need workarounds (see [Terminal](#4-terminal-feasibility-63)).
8. **Accessibility works through UI Automation.** [M] A UIA tree dump showed roles, names, `Invoke`, `Toggle`, `Value`, `Selection` and `SelectionItem` patterns. Only the rows on screen are exposed, because `ListView` is virtualized. There is no `ScrollItem` pattern.
9. **License: royalty-free license 2.0, with `AboutSlint` in the About screen.** [S] Slint 1.19.1 is `GPL-3.0-only OR LicenseRef-Slint-Royalty-free-2.0 OR LicenseRef-Slint-Software-3.0`.

## Method

- **Prototype.** A throwaway cargo project at `.cache/research-slint/` (git-ignored, not committed). It has one binary with five scenarios: `shell`, `logs <plain|styled|segments> <ring|vec>`, `table-std <n>`, `table-custom <n>` and `term [shell]`. Its UI is split into reusable components (`ui/theme.slint`, `ui/components/*.slint`, `ui/apps/*.slint`), following ADR-004.
- **Builds.** `cargo build --release -j 3`, with `lto = "thin"`, `codegen-units = 4`, `strip = true` and `panic = "abort"`. Four binaries were built: software+FemtoVG, software only, FemtoVG only and Skia only. The renderer was picked with `SLINT_BACKEND=winit-software|winit-femtovg|winit-skia`.
- **Scripted runs.** With `--auto`, each scenario drives itself with `slint::Timer`s and then quits. The steps were: prefill, stream, synthetic scroll (a timer moves the list every 8 ms), sort, select, search and idle.
- **In-app samples.** At each step the app logged these values:
  - private working set, working set, peak working set and private bytes, from `GetProcessMemoryInfo` with `PROCESS_MEMORY_COUNTERS_EX2`;
  - process CPU time, from `GetProcessTimes`;
  - frames, counted as `RedrawRequested` events through `slint::winit_030::WinitWindowAccessor::on_winit_window_event`.

  These give fps, CPU % of one core and CPU ms per frame.
- **First frame.** Measured from the process creation time to the first `RedrawRequested` plus one event loop turn. The software renderer does not support `set_rendering_notifier`, so render times inside the renderer exist only for FemtoVG.
- **Cross-check.** For the software shell, `Get-Counter '\Process(*)\Working Set - Private'` reported 7.3 MB, the same as the in-app value. `Get-Process` reported `PrivateMemorySize64` = 8.1 MB and `WorkingSet64` = 26 MB.
- **Accessibility.** UIA trees were dumped with a Windows PowerShell 5.1 script (`System.Windows.Automation`, raw view walker).
- **Screenshots.** Taken with `PrintWindow`, to check rendering.
- **Machine.** Windows 11 Pro 10.0.26300, 12 cores, NVIDIA RTX 2080 Ti, 100 % display scale, dark app theme, Rust 1.100.1 MSVC.
- **Noise.** The machine was shared with other agents, and some runs overlapped a 3-job cargo build. Memory numbers are stable within ±0.3 MB between runs. CPU numbers vary by about ±20 %.
- **Synthetic logs.** About 136 visible bytes per line, ~3 SGR spans per line, and a red-background `500` status on some lines. Example:

  ```text
  \e[90m2026-12-11T10:00:02.513Z\e[0m \e[36mDEBUG\e[0m [worker-5] request handled path=/api/v1/items/3157 status=\e[32m200\e[0m dur=157ms bytes=27778 req_id=…
  ```

## 1. Renderers

### Numbers

All values are for the `shell` scenario at 1180×700 physical pixels, scale 1.0.

| | software | FemtoVG (OpenGL) | Skia (D3D) |
|---|---|---|---|
| First frame, ms after process start [M] | 143–326 (typ. ~180) | 1936–2170 | 1043–1135 |
| Private working set, idle [M] | **7.2–7.4 MB** | 86–90 MB | 90–92 MB |
| Private bytes (commit), idle [M] | 8.0–8.2 MB | 125–129 MB | 216–222 MB |
| Working set incl. shared, idle [M] | 26–37 MB | 126–131 MB | 148–151 MB |
| CPU at idle, 10 s [M] | 0.0 %, 0 frames | 0.0 %, 0 frames | 2.7 %, ~1.7 redraws/s; 8.7 % after interaction |
| 40 page switches in 4 s: CPU ms per frame [M] | 1.1–1.4 | 4.2 | 5.2 |
| Log streaming, `StyledText`, 1000 lines/s: CPU [M] | 27 % (14 ms/frame) | 16 % (8 ms/frame) | 14 % (7 ms/frame) |
| Log view, 50k lines: private working set [M] | 22 MB | 103 MB | 105 MB |
| Binary size, one renderer [M] | 12.4 MiB | 12.0 MiB | 20.2 MiB |

- **Binary size.** It includes `vt100`, `portable-pty` and the prototype UI. A build with software and FemtoVG together was 13.2 MiB.
- **Skia build cost.** [M] On Windows the Skia renderer also pulls in `wgpu` 29/30 and a prebuilt Skia download. Its first build took ~15 min with `-j 3`, and once rustc crashed with `STATUS_STACK_BUFFER_OVERRUN` in `wgpu-core` while another build ran in parallel.
- **GPU memory.** [I] GPU-driver memory depends on the vendor. These numbers are for NVIDIA. The software renderer does not depend on the driver.

### DPI scaling (software renderer)

| Scale | Physical size | Private working set [M] |
|---|---|---|
| 1.0 | 1180×700 | 7.2 MB |
| 1.5 | 1770×1050 | 11.2 MB |
| 2.0 | 2360×1400 | 16.7 MB |

- [M] Text and vector shapes stayed crisp at 1.5. Layout is in logical pixels, so nothing needed to change.
- [I] Memory is about 4 MB plus 4 bytes per physical pixel, for one framebuffer. A maximized window on a 3840×2160 screen would use ~37 MB before any data. That is still within budget, but #42 should measure it.

### Dark mode

- [M] `Palette.color-scheme == ColorScheme.dark` was true on this machine (`HKCU\…\Personalize\AppsUseLightTheme = 0`), and winit drew a dark title bar.
- [S] `i-slint-backend-winit` maps `WindowEvent::ThemeChanged` to `set_color_scheme` and also updates the accent color, so the `Theme` global below re-evaluates live.

### Recommendation for `crates/wisp-gui/Cargo.toml`

```toml
[dependencies]
slint = { version = "~1.19", default-features = false, features = [
    "std",
    "compat-1-2",
    "backend-winit",
    "renderer-software",
    "accessibility",
] }

[build-dependencies]
slint-build = "~1.19"
```

- Turn off the default features. They enable FemtoVG and `system-tray` as well.
- Add `system-tray` only if the tray lives in the GUI process.
- Add `unstable-winit-030` only for diagnostics, such as the frame counter used in this spike. It is semver-exempt.
- Add `renderer-femtovg` only if a user-selectable "GPU rendering" setting is ever wanted. Then select it at runtime with `slint::BackendSelector::new().renderer_name("femtovg".into())`.
- `build.rs`:

  ```rust
  fn main() {
      let config = slint_build::CompilerConfiguration::new().with_style("fluent".into());
      slint_build::compile_with_config("ui/main.slint", config).unwrap();
  }
  ```

- [M] One `ui/main.slint` that re-exports several `Window` components works. `slint::include_modules!()` generates every exported window:

  ```slint
  export { ShellApp } from "apps/shell-app.slint";
  export { LogApp } from "apps/log-app.slint";
  ```

## 2. Log view (#49)

### Numbers

All runs used the software renderer at 1116×700. Streaming ran at 1000 lines/s in 20 batches per second, in follow mode.

| Variant | Private WS 0 / 10k / 20k / 50k lines [M] | Push of 10k lines [M] | Evict 20k at the 50k cap [M] | Streaming CPU (1 core) [M] | Scroll [M] | Search apply over 50k [M] |
|---|---|---|---|---|---|---|
| Custom ring `Model`, `StyledText` rows | 6.3 / 10.2 / 13.3 / 22.0 MB | 0.2–0.3 ms | 4–6 ms | 27–28 % (14 ms/frame) | 90–104 fps, 9–10 ms/frame | 0.4–0.6 ms |
| Custom ring `Model`, plain `Text` (no colors) | 6.3 / – / – / 22.0 MB* | 0.3 ms | 7 ms | 25–26 % (12.5 ms/frame) | 104–111 fps | 0.2 ms |
| Custom ring `Model`, one `Text` per segment | 6.3 / 11.3 / 14.4 / 22.0 MB | 0.2 ms | 4 ms | 38–39 % (19 ms/frame) | 85–101 fps, 10–11 ms/frame | 1.7–2.5 ms |
| `VecModel<LogLine>` of prebuilt segment rows, `remove(0)` ring | 6.3 / 21.4 / 34.0 / 71.3 MB | 22–26 ms | **10 150 ms** (UI frozen) | 37–40 % | 90 fps | 179 ms |

- \* Only the 50k value was measured with the final line storage (`Box<str>` and `Box<[Span]>` with packed colors). The first version used `String`, `Vec` and `Option<u32>` colors: 11.3 / 15.5 / 26.5 MB, about 1 MB more per 10k lines. The storage is the same for every row type, so the memory column barely depends on the row type.
- **Same variant at 60 Hz.** [M] `StyledText` rows with 16 ms batches ran at 62 fps and 13 ms CPU per frame, which is 80 % of a core. 20 Hz (50 ms batches) looks the same while text streams, so use 20 Hz.
- **GPU renderers.** [M] FemtoVG and Skia halve the streaming CPU (14–16 %), but cost ~80 MB more.
- **Memory per line.** [M] ~3.1 MB per 10k lines means ~310 B per line: 136 B of text, 3 × 28 B of spans, and two heap allocations. [I] An arena (one `Vec<u8>` of text plus offsets) would bring it to ~2.3 MB per 10k lines. That is not needed for the budget.
- **Budget check.** [I] Shell 7 MB, plus 50k lines 16 MB, plus a few pages is about 30 MB. That fits 60 MB, and leaves headroom for a 4K framebuffer.

### Screenshots

[M] Screenshots (not committed) confirmed these points:

- `StyledText` with `<font color>` renders ANSI foreground colors.
- Background rectangles at `col × char-width` line up exactly with the `StyledText` glyphs, using Cascadia Mono 13 px.
- Search hits (amber, 55 % alpha) blend correctly over ANSI backgrounds.

### Design

1. **Rust storage.** A `VecDeque<ParsedLine>` capped at N lines.
   - `ParsedLine` is `{ text: Box<str>, spans: Box<[Span]> }`. ANSI is parsed once, on the producer thread. Tabs are expanded, and other control characters are dropped.
   - Default cap: **20k lines** (~6 MB). Allow 50k as a setting (~16 MB).
2. **Model.** A custom `slint::Model` maps a row index to `LogLine` lazily. Slint calls `row_data` only for the ~40 rows that are on screen, so `StyledText` and the highlight runs are built only for those rows.
   - New lines raise `row_added`.
   - Evictions are batched into a single `row_removed(0, n)`.
   - A search change raises `reset()`.
3. **Producer.** A background thread (bollard's log stream in Wisp) accumulates lines. Every **50 ms** it sends one batch with `slint::invoke_from_event_loop`. Never send one closure per line.
4. **Row rendering.** `ListView` with fixed-height rows (18 px), so virtualization is exact. Each row has:
   - `Rectangle`s for ANSI backgrounds and search hits, at `col * char-width`;
   - then one `StyledText` with `<font color="#rrggbb">` runs.

   `char-width` comes from a hidden `Text` with 20 zeros in the monospace font.
5. **Follow mode.**
   - Call `ListView.ensure-row-visible(last, ScrollBehavior.instant)` after each batch while `follow` is true.
   - `ScrollView.scrolled` fires only on user scrolling [S], so use it to turn `follow` off when the user scrolls up, and back on when the user reaches the bottom.
6. **Search.**
   - Case-insensitive match on the Rust side.
   - Hits are column ranges in the row's `hits` model, drawn as rectangles.
   - "Next match" calls `scroll-to-row`.
   - For a filter mode ("only matching lines"), keep a `Vec<usize>` of matching indices and expose a second custom model. Do not use `FilterModel` over 50k rows.
7. **Copy.** [S] `StyledText { selectable: true; }` selects only inside one row. Lines are separate items, so a selection cannot span rows. Use row selection instead: click, Shift+click, and Ctrl+C copies the selected lines' raw text through a clipboard crate (`arboard` or `clipboard-win`). There is no public clipboard API in Slint.
8. **Timestamps toggle and "since" filter.** Keep the timestamp as a separate field in `ParsedLine`. Prepend it in `row_data` only when the toggle is on.
9. **CPU.** [I] Streaming costs ~25 % of one core, because every frame repaints every row.
   - Stop pushing batches to the model while the Logs tab is not visible. Keep buffering in Rust.
   - When follow is off, append without scrolling, so the visible rows do not change. [M] Search and idle then cost ~0 %.

### Snippets that worked

**Ring model** (`src/logs.rs` in the prototype):

```rust
pub struct RingLogModel {
    lines: RefCell<VecDeque<ParsedLine>>,
    cap: usize,
    search: RefCell<String>,
    notify: ModelNotify,
}

impl RingLogModel {
    pub fn push_batch(&self, batch: Vec<ParsedLine>) {
        let added = batch.len();
        let removed = {
            let mut lines = self.lines.borrow_mut();
            lines.extend(batch);
            let overflow = lines.len().saturating_sub(self.cap);
            lines.drain(..overflow);
            overflow
        };
        if removed > 0 {
            self.notify.row_removed(0, removed);
        }
        let len = self.lines.borrow().len();
        self.notify.row_added(len - added.min(len), added.min(len));
    }
}

impl Model for RingLogModel {
    type Data = LogLine;

    fn row_count(&self) -> usize {
        self.lines.borrow().len()
    }

    fn row_data(&self, row: usize) -> Option<LogLine> {
        self.lines.borrow().get(row).map(|p| build_line(p, &self.search.borrow()))
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }
}
```

**Batched producer:**

```rust
std::thread::spawn(move || {
    let mut pending = Vec::new();
    let mut next = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        // pending.extend(next lines from the bollard log stream, parsed with ansi::parse)
        // (sketch: in the prototype a generator produced 50 lines per 50 ms tick)
        if Instant::now() >= next {
            next += Duration::from_millis(50);
            let batch = std::mem::take(&mut pending);
            let app = app_weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                with_store(|s| s.push_batch(batch));
                if let Some(app) = app.upgrade() {
                    if app.get_follow() {
                        app.invoke_scroll_to_end();
                    }
                }
            });
        }
    }
});
```

**ANSI to `StyledText`.** Escape all ASCII punctuation. Turn leading spaces into NBSP, so 4+ spaces are not read as a code block. Trim trailing spaces, so two spaces are not read as a hard break. [M] 20k generated lines and the inputs `"    * x"`, `"# h"`, `"1. x"`, `"a <b> & c"`, `` "`c` _x_ **y**" ``, `"[l](x)"`, `"> q"`, `"---"` and `"| a | b |"` all parsed without error:

```rust
fn md_escape_into(s: &str, out: &mut String, at_line_start: &mut bool) {
    for c in s.chars() {
        if *at_line_start && c == ' ' {
            out.push('\u{a0}');
            continue;
        }
        *at_line_start = false;
        if c.is_ascii_punctuation() {
            out.push('\\');
        }
        out.push(c);
    }
}
// per span: `<font color="#rrggbb">` + escaped text + `</font>`; then
let styled = StyledText::from_markdown(&md).unwrap_or_else(|_| StyledText::from_plain_text(&text));
```

**Row component** (`ui/components/log-view.slint`):

```slint
export struct LogBg { col: int, len: int, color: color }
export struct LogLine { text: string, styled: styled-text, bgs: [LogBg], hits: [LogBg] }

component LogRow inherits Rectangle {
    in property <LogLine> line;
    in property <length> char-width;
    height: Theme.log-row-height;
    accessible-role: AccessibleRole.list-item;
    accessible-label: line.text;

    for run in line.bgs: Rectangle {
        x: run.col * root.char-width;
        width: run.len * root.char-width;
        background: run.color;
    }
    for run in line.hits: Rectangle {
        x: run.col * root.char-width;
        width: run.len * root.char-width;
        background: run.color;
    }
    StyledText {
        x: 0;
        text: line.styled;
        default-color: Theme.fg;
        default-font-family: Theme.mono-family;
        default-font-size: Theme.mono-size;
        vertical-alignment: center;
    }
}

export component MonoMetrics {
    out property <length> char-width: probe.preferred-width / 20;
    out property <length> line-height: probe.preferred-height;
    width: 0;
    height: 0;
    probe := Text {
        visible: false;
        text: "00000000000000000000";
        font-family: Theme.mono-family;
        font-size: Theme.mono-size;
    }
}
```

**Follow mode inside `LogView`:**

```slint
public function scroll-to-end() {
    if lines.length > 0 {
        list.ensure-row-visible(lines.length - 1, ScrollBehavior.instant);
    }
}

list := ListView {
    scrolled => {
        let at-end = list.content-y <= list.visible-height - list.content-height + Theme.log-row-height;
        if root.follow != at-end {
            root.follow = at-end;
            root.follow-changed(at-end);
        }
    }
    for line in root.lines: LogRow { line: line; char-width: metrics.char-width; }
}
```

## 3. Tables (#45 `DataTable`, container and image lists)

### Numbers

Software renderer. Sort means a Rust sort plus `VecModel::set_vec`.

| | `StandardTableView` 500 | custom 500 | `StandardTableView` 2000 | custom 2000 |
|---|---|---|---|---|
| Model build [M] | 2.2 ms | 1.1 ms | 5.7 ms | 5.6 ms |
| Private WS at start / after sort and scroll [M] | 7.6 / 7.8 MB | 7.2 / 7.5 MB | 8.6 / 9.4 MB | 8.2 / 9.1 MB |
| Sort per column [M] | 0.8–2.2 ms | 0.6–1.8 ms | 3.3–8.7 ms | 2.6–4.6 ms |
| Synthetic scroll: CPU ms per frame [M] | 6.0 (91 fps) | 4.6 (80 fps) | 5.2 (119 fps) | 4.5 (120 fps) |
| Selection [S]/[M] | single `current-row` | Ctrl and Shift multi-select; 0.08 ms per click at 500 rows, 0.3 ms at 2000 | same | same |
| Cell content [S] | `StandardListViewItem` text only | any component (badges, buttons, bars) | | |
| Row model [S] | `[[StandardListViewItem]]`, one `VecModel` per row | `[ContainerRow]`, one typed struct per row | | |

Both approaches easily handle 2000 rows, because only the rows on screen are instantiated. The custom table wins on features and typing, not on speed.

### Recommended pattern

- **Generic pieces** in `ui/components/data-table.slint`: `ColumnDef`, `DataTableHeader` (sort arrows, `sort-requested(int)`), `DataTableRow` (selection, hover, alternating background, `clicked(index, ctrl, shift)`, accessibility) and `TextCell`.
- **One row component per page**, such as `ContainerCells`. It lays out typed cells with widths from `columns[i].width`.
- **The page** composes header and `ListView` inside a `FocusScope` that handles Up, Down and Ctrl+A.
- **Sorting and selection state live in Rust.** Keep the sort key, the order and a `HashSet<Id>` of selected IDs. Re-sorting calls `set_vec`, and the selection survives re-sorts because it is keyed by ID.
- **Live updates.** For updates from the events stream (#46), use `set_row_data` on single rows instead of `set_vec`, so the scroll position and focus stay put. [I] If live updates should keep the sort order, `slint::SortModel` over a source `VecModel` is an alternative.

```slint
export component DataTableRow inherits Rectangle {
    in property <int> index;
    in property <bool> selected;
    callback clicked(index: int, ctrl: bool, shift: bool);
    height: Theme.table-row-height;
    background: selected ? Theme.selection : touch.has-hover ? Theme.surface : mod(index, 2) == 1 ? Theme.row-alt : Theme.bg;
    accessible-role: AccessibleRole.list-item;
    accessible-item-selectable: true;
    accessible-item-selected: selected;
    accessible-item-index: index;
    touch := TouchArea {
        pointer-event(e) => {
            if e.kind == PointerEventKind.down && e.button == PointerEventButton.left {
                root.clicked(root.index, e.modifiers.control, e.modifiers.shift);
            }
        }
    }
    HorizontalLayout {
        alignment: start;
        @children
    }
}

// page usage
list := ListView {
    for row[i] in root.rows: DataTableRow {
        index: i;
        selected: row.selected;
        clicked(idx, ctrl, shift) => { keys.focus(); root.row-clicked(idx, ctrl, shift); }
        ContainerCells { item: row; columns: root.columns; }
    }
}
```

```rust
pub fn click(&self, row: usize, ctrl: bool, shift: bool) {
    let data = self.data.borrow();
    let mut sel = self.selected.borrow_mut();
    let range = match (*self.anchor.borrow(), shift) {
        (Some(a), true) => a.min(row)..=a.max(row),
        _ => row..=row,
    };
    if !ctrl {
        sel.clear();
    }
    for i in range {
        let id = &data[i].id;
        if ctrl && !shift && sel.contains(id) {
            sel.remove(id);
        } else {
            sel.insert(id.clone());
        }
    }
    if !shift {
        *self.anchor.borrow_mut() = Some(row);
    }
    for (i, c) in data.iter().enumerate() {
        let want = sel.contains(&c.id);
        if let Some(mut r) = self.model.row_data(i).filter(|r| r.selected != want) {
            r.selected = want;
            self.model.set_row_data(i, r);
        }
    }
}
```

## 4. Terminal feasibility (#63)

### Prototype

The prototype has these parts:

- **PTY.** `portable-pty` 0.9 (ConPTY) runs `cmd.exe`. A reader thread feeds `vt100` 0.18 (`Parser::new(rows, cols, 5000)`) and sets a dirty flag.
- **Update.** A 16 ms `slint::Timer` rebuilds only the changed rows: each row is hashed, and only rows whose hash changed get `set_row_data`.
- **Rows.** Each row is a `TermRow { segs: [LogSeg], bgs: [LogBg] }`, drawn as `Text` runs and `Rectangle`s at `col × char-width` and `row × line-height`, plus a cursor rectangle.
- **Keys.** `FocusScope.key-pressed` forwards `(text, ctrl, alt, shift)` to Rust, which maps them to bytes: arrows (honoring application-cursor mode), Home, End, PgUp, PgDn, Insert, Delete, Esc, Backspace, Tab, Enter, Ctrl+letter and Alt as an ESC prefix.
- **Resize.** `changed grid-cols` and `changed grid-rows` call `master.resize` and `parser.screen_mut().set_size`.

The prototype did these things [M]:

- Keystrokes injected with `window.dispatch_event(KeyPressed/KeyReleased)` went through the `FocusScope` path and ran commands.
- Ctrl+C reached the shell.
- After a window resize, `mode con` reported the new 90×23 grid.
- The output rendered correctly (screenshot checked).

| Window (grid) | fps during `dir /s` (~750 KB/s) [M] | CPU ms per frame [M] | UI thread [M] | Grid-to-model update avg / max [M] | Private WS incl. filled 5000-line scrollback [M] |
|---|---|---|---|---|---|
| 900×560 (116×32) | **59.6** | 8.3 | 50 % | 0.41 / 1.9 ms | 19.2 MB |
| 1900×1000 (247×59) | 50.5 | 19.7 | 99 % (saturated) | 1.43 / 3.8 ms | 37.2 MB |

### Verdict: go, with conditions

- **60 fps is realistic** for a terminal tab of normal size on the software renderer. Near full screen, heavy output drops to ~50 fps, and the frame rate degrades gracefully.
  - Cap redraws at 30–60 Hz.
  - [I] For full-screen use, consider drawing each row as one `StyledText` instead of several `Text` runs. In the log view, `StyledText` rows cost 30 % less than `Text` runs.
- **Scrollback memory.** `vt100` scrollback is heavy: ~30 MB for 5000 lines at 247 columns [M]. Use 1000–2000 lines.
  - [I] `alacritty_terminal` stores cells more compactly, and it includes selection, search and a battle-tested VT implementation (vim, htop, less). It is the better choice for production. `vt100` is fine for a first version.
- **IME.** [S] Slint enables IME only for a focused `TextInput` (`InputMethodRequest::Enable`). A `FocusScope` gets no composition events. There are two workarounds:
  - a 1-pixel transparent `TextInput` that owns the focus. On `edited`, forward the committed text to the PTY and clear the field. Its pre-edit text must be positioned at the cursor cell.
  - or `unstable-winit-030`: call `winit_window.set_ime_allowed(true)` and handle `WindowEvent::Ime::Commit` in `on_winit_window_event`.

  Both are workable, but untested here.
- **Copy and paste.** [S] There is no public clipboard API, so use `arboard` or `clipboard-win`. Mouse selection must be custom: map pointer events to cells, then draw selection rectangles. Support bracketed paste: `screen().bracketed_paste()` is available.
- **ConPTY gotcha.** [M] ConPTY (with portable-pty's inherit-cursor flag) first sends `ESC[6n` and blocks until it gets the cursor-position reply. The reply must arrive in **one** `write_all`. With `write!()`, it was split into several writes, and ConPTY never produced output. In Wisp the exec stream comes from the Docker API (hijacked `POST /exec/{id}/start`), not from a local ConPTY, so this applies only if a local shell tab is ever added.
- **Accessibility.** [I] A terminal grid is opaque to screen readers. At least expose the cursor row's text as `accessible-value`.

### Effort estimate for #63

**12–18 developer days** [I]:

| Task | Days |
|---|---|
| Turn the grid component into a product: theme palette, bold, inverse, underline, cursor styles | 2 |
| Exec stream over the relay: attach, hijack, resize via `/exec/{id}/resize` with debounce | 2–3 |
| Full key mapping: F-keys, modifiers, keypad and application modes | 1–2 |
| Selection, copy and paste, bracketed paste | 2–3 |
| Scrollback view with the mouse wheel | 1–2 |
| IME | 2–3 |
| Mouse reporting for htop and vim (optional) | 1 |
| Tests with vim, htop and less | 1–2 |

## 5. Accessibility (UI Automation)

[S] Slint 1.19 uses AccessKit (`accesskit_windows` 0.35) when the `accessibility` Cargo feature is on. Elements opt in with these properties:

- `accessible-role`, with roles such as `button`, `checkbox`, `combobox`, `list`, `list-item`, `table`, `tab`, `tab-list`, `text`, `text-input`, `progress-indicator`, `switch`, and landmarks such as `navigation`, `main`, `search` and `region`;
- `accessible-label`, `-description`, `-value`, `-placeholder-text`;
- `-checked` and `-checkable`, `-expanded`, `-item-selected` and `-item-selectable`, `-item-index` and `-item-count`, `-read-only`, `-live-region`;
- the actions `accessible-action-default`, `-increment`, `-decrement`, `-set-value` and `-expand`.

Standard widgets set these properties themselves.

[M] The UIA tree of the prototype, dumped with `System.Windows.Automation`:

```text
Window 'Wisp Slint research: shell' [Window,Transform]
  Group 'Main navigation'
    TabItem 'Dashboard' focusable [Invoke]
    …
  Button 'Stop' focusable [Invoke]
  Table 'Containers'
    Button 'Name' [Invoke]            <- sortable header cell
    List '' [Selection]
      ListItem '' selected=False [SelectionItem]
        Text 'svc-api-0'  Text 'ghcr.io/acme/api:7.5'  Text 'running' …
Window 'Wisp Slint research: logs'
  Edit '' [Value,Text]                <- LineEdit (placeholder not exposed as Name)
  CheckBox 'Follow' [Toggle]
  List 'Container logs' [Selection]
    List '' [Selection]
      ListItem '2026-12-11T10:00:04.114Z DEBUG [worker-2] request handled …'  (only on-screen rows)
```

- **What works.**
  - Roles map to UIA control types.
  - Names come from `accessible-label`, and `Invoke` comes from `accessible-action-default`.
  - `Toggle`, `Value` and `SelectionItem` work, so `accessible-item-selected` is reported.
  - Keyboard focus works.
- **What is missing or needs work.**
  - **Virtualization.** Only the instantiated rows (~30–40) exist in the tree. There is no `ScrollItem` or `ItemContainer` pattern, so a screen reader cannot jump to row 1500. Mitigation: label the list with its row count, and keep keyboard navigation (Up, Down, PgUp, PgDn) that scrolls.
  - **Tables appear as `List` and `ListItem`**, not as `DataGrid`/`DataItem`. Set `accessible-label` on each row, for example "svc-api-0, running, 48.5 % CPU", because UIA showed an empty `ListItem` name.
  - **Duplicate text nodes.** Labelled components that contain a `Text` show the text twice (`StatusBadge`, nav items). Set `accessible-role: none` on the inner `Text`.
  - **Nested lists.** A component that wraps a `ListView` and also sets `accessible-role: list` creates a list inside a list. Put the label on the `ListView` instead.
  - `LineEdit` exposed an empty name. Set `accessible-label` on search fields.
- Accessibility Insights was not run. `inspect.exe` exists in Windows Kits 10.0.22621, but the scripted UIA dump gives the same information.

## 6. License notes (Slint 1.19.1)

[S] The crate metadata says `GPL-3.0-only OR LicenseRef-Slint-Royalty-free-2.0 OR LicenseRef-Slint-Software-3.0`. The texts are in `LICENSES/` of the crate.

- **GPLv3.** Allowed, but the distributed app, combined with Slint, falls under the GPL.
- **Royalty-free Desktop, Mobile and Web Applications License 2.0.** Free of charge for closed-source or permissively licensed desktop apps. Attribution is required in one of two forms (§2):
  - (a) show the [`AboutSlint`](https://docs.slint.dev/latest/docs/slint/reference/std-widgets/misc/aboutslint/) widget in an "About" screen or dialog that is reachable from the app's top-level menu. Without an About screen, show it in the splash screen.
  - (b) show the "Made with Slint" badge on a public web page, preferably the download page.

  Limitations (§3): no embedded systems; Slint may not be distributed alone; the app may not expose Slint's APIs (for example, a plugin API that hands out Slint types); license notices must not be removed.
- **Commercial (Slint Software License 3.0).** Paid. Needed only for embedded use or without attribution.
- **Recommendation for #11.** [I] Keep Wisp's own code under its own license (MIT or Apache-2.0 is fine) and use the **royalty-free license**.
  - Add `AboutSlint` to Settings → About, which is reachable from the sidebar.
  - The prototype showed `AboutSlint` with no visible cost [M]: private working set rose by ≤ 0.2 MB over 40 page switches that included it.
  - Also put the badge on the download page. It costs nothing.

## 7. Component patterns and gotchas (Slint 1.19.1)

### Theme global

[M] Follows Windows, with a user override:

```slint
import { Palette } from "std-widgets.slint";
export enum ThemePreference { system, light, dark }
export global Theme {
    in property <ThemePreference> preference;
    out property <bool> dark: preference == ThemePreference.dark ? true
        : preference == ThemePreference.light ? false
        : Palette.color-scheme == ColorScheme.dark;
    out property <color> bg: dark ? #1b1d22 : #ffffff;
    out property <color> fg: dark ? #e6e7ea : #1b1d22;
    out property <string> mono-family: "Cascadia Mono";
    out property <length> mono-size: 13px;
    out property <length> log-row-height: 18px;
}
```

### Gotchas, all hit in this spike [M]

1. **Unqualified role names can be shadowed.** `accessible-role: text;` inside a component that has a `text` property, or `accessible-role: list;` when an element is named `list`, resolves to the property or element and fails to compile. Always write `AccessibleRole.text` and `AccessibleRole.list`.
2. **`HorizontalLayout` already has `row`.** A component that inherits `HorizontalLayout` cannot declare `in property <X> row` ("Cannot override property 'row'"). Name it `item`.
3. **The initial value of a `<=>` binding may not be the one you expect.** `in-out property <bool> follow <=> view.follow` combined with `CheckBox { checked <=> root.follow; }` started as `false`: the CheckBox default won over `follow: true` in the inner component. Declare the default on the owning side (`in-out property <bool> follow: true;`) and bind children to it.
4. **Repeaters in a size-less helper component did not render.** A helper component (no base, no size) that only contained `for run in runs: Rectangle {…}` showed nothing inside a row. The same `for` written directly in the row worked.
5. **`viewport-*` on `ScrollView`, `ListView` and `StandardTableView` is deprecated in 1.19.** Use `content-x`, `content-y`, `content-width` and `content-height`.
6. **`VecModel` has no range removal.** `remove(0)` is O(n), and each call notifies. Do not build ring buffers on `VecModel`. Write a custom `Model` (see above).
7. **`StyledText` takes markdown only.** It supports `<font color>` and `<u>` tags, emphasis, strikethrough, code and links. It has **no background color**, and `**bold**` next to punctuation breaks CommonMark's flanking rules. Escape all punctuation (see the snippet above).
8. **The software renderer has no `set_rendering_notifier`.** It returns `Unsupported`. Measure frames with `on_winit_window_event` (`unstable-winit-030`) if needed.
9. **`KeyEvent` and `KeyboardModifiers` are awkward to name from Rust.** Forward primitives from `.slint`: `key-input(e.text, e.modifiers.control, e.modifiers.alt, e.modifiers.shift)`. Compare special keys with `char::from(slint::platform::Key::UpArrow)`.
10. **`ScrollView.scrolled` and `Flickable.flicked` fire only on user input** [S]. That is good for detecting follow mode, because programmatic `content-y` changes do not fire them.
11. **Skia on Windows also builds `wgpu`.** That costs +8 MiB of binary, long builds, and one rustc crash in parallel builds.
12. **Set the style explicitly.** `with_style("fluent")` in `build.rs` stops the look from depending on `SLINT_STYLE` or defaults.
13. **A Slint project inside a folder that has a parent `Cargo.toml`** needs its own `[workspace]` table, or must be added to the parent workspace. This matters only for throwaway prototypes.

## Open points

- #42 should measure the GUI on an Intel or AMD iGPU laptop at 150 % scale, and a maximized window on a 4K screen. The software framebuffer grows to ~37 MB there [I].
- A live light/dark switch was not tested, because it would have changed the user's setting.
- IME in the terminal (both workarounds) is untested.
- Choose between `vt100` and `alacritty_terminal` at the start of #63. `alacritty_terminal` was not prototyped.
- Screen reader testing with Narrator or NVDA was not done. Only the UIA tree was inspected.
