# Wisp website

Open [index.html](index.html) directly in a modern browser. [docs.html](docs.html) is the searchable user guide. The homepage also links to individual guides for the first container, comparison, benchmarks, Compose and migration. No build, package installation, backend or API credentials are required.

## Static hosting

Publish the contents of this directory at the root of `https://wisp-stack.org/`, preserving the filenames. The host should serve `index.html` at `/` and return the actual HTML files at their `.html` paths. Serve missing files with HTTP 404. The README is only for maintainers.

- Use HTTPS and choose the apex domain as the preferred host. Where available, configure the static host to redirect HTTP, `www` and an explicit `/index.html` to their canonical URLs. Preserve the other page paths. Internal links stay relative for offline use and subdirectory previews.
- Serve [robots.txt](robots.txt), [sitemap.xml](sitemap.xml) and [llms.txt](llms.txt) at the domain root. The robots policy allows public crawling, including search and AI crawlers. It sets no separate training restrictions. The optional Markdown index in `llms.txt` describes the project and points to sources.
- Once DNS and TLS are working, check that the host allows public requests for each sitemap URL and [the share image](wisp-social.png). Check for unintended `X-Robots-Tag` headers or bot challenges. Submit the sitemap to verified search consoles and check representative URLs. Local tests cannot establish indexing.

## How it works

- `site.css` and `site.js` define the shared appearance, navigation styles and color mode. The site stores only the theme preference in browser storage when available. Browsers can isolate storage between local files.
- `preview.css` and `preview.js` draw the homepage illustration and interactive app preview. All state is fictional and resets on reload. The controls never connect to Wisp, Docker or WSL.
- `docs.html` holds the complete reference. The focused guides share `docs.css` and `docs.js` for responsive navigation, in-page topic search and clipboard controls where supported. The text and topic links also work without scripts.
- `wisp.svg` is the app mark from `crates/wisp-gui/ui/assets/`. The sidebar paths follow `crates/wisp-gui/ui/components/icon.slint`.

## Windows downloads

The Download links lead to [downloads.html](downloads.html). Only that page contacts the [public latest release API](https://docs.github.com/en/rest/releases/releases#get-the-latest-release). It uses no API token. Allow `https://api.github.com` in the host’s `connect-src` policy. A published release needs a fully uploaded `Wisp-<major>.<minor>.<patch>-x64.msi` and the matching SHA-256 file described in [the packaging instructions](../docs/install.md). The script checks the exact pair of nonempty uploaded files against a published `vX.Y.Z` tag, then pins both file links and the release notes to that tag. A change to GitHub’s latest release during the countdown cannot mix versions.

The page waits three seconds after finding both files. A manual download, cancellation or leaving the page stops the timer. If the check fails, times out or scripts are disabled, the warning and manual links in `downloads.html` remain usable. At each release, update those static installer, retry, checksum and notes links together. Keep the instability warning above the controls while Wisp is unstable. The site does not host binaries or verify file contents.

The coffee button and [QR code](buy-me-a-coffee.png) are local. The buttons use ordinary links to avoid loading third-party widgets. Check GitHub Sponsors availability in the account settings separately from the repository’s funding file.

Review the [Impressum](impressum.html) against [the operator’s published details](https://kremer-digital.de/impressum/) and keep both languages of [the privacy notice](privacy.html) aligned with the actual hosting, access log retention, external requests and app telemetry. Confirm the web server and proxy log rotation and deletion rules before publishing a retention period.

## Updating the site

Keep navigation and footers aligned across all HTML pages. Add a link under `#topics` for each new documentation section, using its unique ID. Search indexes the linked sections automatically. Preserve existing fragment IDs for incoming links.

Give each new guide its own title, description, canonical URL, Open Graph and Twitter card tags and JSON-LD. Use the same HTTPS URL in the sitemap, `llms.txt` and page metadata. Link the guide from the homepage and reference. The 1200 × 630 PNG social card uses the site wordmark, heading and wave decoration. Keep simulated dashboard numbers inside the `data-nosnippet` section.

When release status, commands or benchmarks change, check the repository README, `docs/guide/`, `docs/install.md`, `docs/config.md`, `docs/benchmarks.md` and `crates/wisp-cli/src/cli.rs`. Update the site copy, metadata and `llms.txt` together. Keep measurement dates, test conditions and links to the original results.

The homepage chart selector uses native radio controls and works without scripts. Keep the accessible tables, the two [memory](benchmark-v0.3.1-memory.svg) and [image build](benchmark-v0.3.1-build.svg) charts, the comparison guide and repository README aligned with [the data](../docs/benchmarks/2026-12-20/docker-desktop.csv). Take the median of three run medians for Windows process memory, exclude the VM and compare running engines at idle. Use three elapsed times for the image build. The memory axis covers 300 MiB over 840 SVG units. The build axis covers 120 seconds over 930 units. Both charts show the dates for each product. Round only after computing the medians and differences.

The homepage and repository README share [the 0.3.1 comparison](benchmark-v0.3.1.svg). Keep the SVG description, homepage table, benchmark guide and README alt text in sync with the [standard trials](../docs/benchmarks/2026-12-20/standard.csv). Use the three six-second trials per version. Calculate changes from unrounded medians as `100 × (new / old − 1)` and round to one decimal place. Each bar spans `990 × median milliseconds / 5000` SVG units. Keep the 110-second stress case separate and report its timeout as a timeout.

[The earlier Docker Desktop chart](benchmark-comparison.svg) uses the [December 12 comparison](../docs/benchmarks.md#docker-desktop). Its reductions use `100 × (1 − Wisp / Docker Desktop)` and each bar spans `990 × value / axis maximum` SVG units. Use the same scale within each pair. Keep the earlier stopped-engine comparison separate from the latest running-engine chart.

## Smoke test

1. Open every page offline. Check local assets and links. Only the download page should attempt a GitHub release lookup, and only with scripts enabled.
2. Visit all sidebar pages. Stop and start one sample container and the simulated engine. Check that status and counts agree. Reload to reset the sample.
3. Switch themes, follow both homepage actions and navigate with the keyboard. In the guide search for `idle_timeout`, press Enter to open a matching section and clear the search. Check a command copy control where available.
4. Repeat at a narrow width, with reduced motion and with scripts disabled. The guide and links should remain readable.
5. Check every local link and fragment, unique titles and descriptions, and one H1 per page. Parse the XML sitemap and each JSON-LD block. Verify the set of canonical URLs matches all HTML pages, using the root URL for the homepage.
6. From the repository root, run `node --test tests/website/downloads.test.cjs tests/website/benchmarks.test.cjs`. With a simulated latest release, verify one x64 installer request after three seconds. Check manual clicks before and during the timer, retry, cancellation and navigation. Confirm that missing, incomplete or mismatched pairs, an ARM-only release, an API failure or an offline browser never start a download.
7. Select all three homepage chart views with the keyboard. Repeat on a narrow screen and with scripts off. Check that the selected chart, heading, table and links agree.
8. Verify the warning and manual links with and without JavaScript. Check the public GitHub release, follow the MSI link and compare its SHA-256 with the checksum file and packaged software inventory.

Based on Wisp by arellak (https://github.com/arellak/Wisp). See the repository LICENSE and NOTICE for distribution terms.
