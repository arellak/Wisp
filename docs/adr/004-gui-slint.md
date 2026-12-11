# ADR-004: GUI toolkit: Slint

- Status: Accepted (2026-12-11)
- Issue: [#5](https://github.com/arellak/Wisp/issues/5)

## Context
Low resource use is the product's main promise (#10). Web-based GUIs (Electron, or WebView2 via Tauri) cost tens to hundreds of MB while open. The owner chose a native Rust toolkit.

## Decision (owner, 2026-12-11)
- The GUI uses **Slint** (`.slint` markup plus Rust), with its software or Skia renderer (pick whichever is lighter in #43).
- UI structure:
  - Every page is composed from small, reusable components in `crates/wisp-gui/ui/components/` (buttons, tables, status badges, resource bars, log view, empty states, dialogs).
  - Pages live in `ui/pages/`. A page file composes components and holds no business logic.
  - Design tokens (colors, spacing, typography, light/dark) live in one global `Theme`.
- State lives in Rust (an app state store fed by the Docker events stream, #46) and is exposed to Slint through models and callbacks.
- Terminal-heavy features (embedded `docker exec` terminal) are not in the MVP. The MVP opens Windows Terminal instead (#49), and an embedded terminal follows in #63 after research in #43.

## Alternatives considered
- Tauri 2 with React/TS: the quickest way to a polished UI, but WebView2 costs ~40–80 MB while open.
- iced or egui: also pure Rust, but less mature theming and accessibility for a desktop app of this kind.
- Tray and TUI only: not enough for the target audience.

## Consequences
- Licensing: Slint is offered under GPLv3, a royalty-free license (which requires attribution, e.g. an "About Slint" badge) or a commercial license. This affects #11.
- Large virtualized lists, ANSI logs and a terminal widget need custom work (#43).

## Related
- Related: [#4](https://github.com/arellak/Wisp/issues/4), [#11](https://github.com/arellak/Wisp/issues/11) (license), [#43](https://github.com/arellak/Wisp/issues/43), [#45](https://github.com/arellak/Wisp/issues/45).
