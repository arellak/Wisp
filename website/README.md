# Wisp website

Open [index.html](index.html) directly in a modern browser. [docs.html](docs.html) is the searchable user guide. No build, package installation, backend or API credentials are required.

For a static host, publish this directory together, preserving the filenames. All asset and page links are relative, including links between the homepage and guide. Hosting in a subdirectory works. GitHub links leave the site when clicked.

## How it works

- `site.css` and `site.js` define the shared appearance, navigation styles and color mode. The site stores only the theme preference in browser storage when available. Browsers can isolate storage between local files.
- `preview.css` and `preview.js` draw the homepage illustration and interactive app preview. All state is fictional and resets on reload. The controls never connect to Wisp, Docker or WSL.
- `docs.html` holds the entire guide. `docs.css` and `docs.js` add responsive navigation, in-page topic search and clipboard controls where supported. The text and topic links also work without scripts.
- `wisp.svg` is the app mark from `crates/wisp-gui/ui/assets/`. The sidebar paths follow `crates/wisp-gui/ui/components/icon.slint`.

## Updating the site

Keep the shared navigation and footer in both HTML pages aligned. Add a link under `#topics` for each new documentation section, using its unique ID. Search indexes the linked sections automatically. When release status or commands change, check the repository README, `docs/guide/`, `docs/install.md`, `docs/config.md`, `docs/benchmarks.md` and `crates/wisp-cli/src/cli.rs` before updating examples.

## Smoke test

1. Open both pages offline. Check that the local icon and styles load and no external requests are attempted.
2. Visit all sidebar pages. Stop and start one sample container and the simulated engine. Check that status and counts agree. Reload to reset the sample.
3. Switch themes, follow both homepage actions and navigate with the keyboard. In the guide search for `idle_timeout`, press Enter to open a matching section and clear the search. Check a command copy control where available.
4. Repeat at a narrow width, with reduced motion and with scripts disabled. The guide and links should remain readable.

Based on Wisp by arellak (https://github.com/arellak/Wisp). See the repository LICENSE and NOTICE for distribution terms.
