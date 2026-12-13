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

The Download links lead to [downloads.html](downloads.html). Only that page contacts the [public latest release API](https://docs.github.com/en/rest/releases/releases#get-the-latest-release). It uses no API token. Allow `https://api.github.com` in the host’s `connect-src` policy. A published release needs a fully uploaded `Wisp-<major>.<minor>.<patch>-x64.msi` and the matching SHA-256 file described in [the packaging instructions](../docs/install.md). The browser uses [GitHub’s latest asset URL](https://docs.github.com/en/repositories/releasing-projects-on-github/linking-to-releases) so there is no version to update here.

The page waits three seconds after finding the installer. A manual click or cancellation stops the timer. Until an installer exists, the page offers GitHub or source instructions. With scripts disabled, visitors can select the MSI on GitHub themselves. The site does not host binaries or verify downloaded files.

The coffee button and [QR code](buy-me-a-coffee.png) are local. The buttons use ordinary links to avoid loading third-party widgets. Check GitHub Sponsors availability in the account settings separately from the repository’s funding file.

Review the [Impressum](impressum.html) against [the operator’s published details](https://kremer-digital.de/impressum/) and keep both languages of [the privacy notice](privacy.html) aligned with the actual hosting, access log retention, external requests and app telemetry. Confirm the web server and proxy log rotation and deletion rules before publishing a retention period.

## Updating the site

Keep navigation and footers aligned across all HTML pages. Add a link under `#topics` for each new documentation section, using its unique ID. Search indexes the linked sections automatically. Preserve existing fragment IDs for incoming links.

Give each new guide its own title, description, canonical URL, Open Graph and Twitter card tags and JSON-LD. Use the same HTTPS URL in the sitemap, `llms.txt` and page metadata. Link the guide from the homepage and reference. The 1200 × 630 PNG social card uses the site wordmark, heading and wave decoration. Keep simulated dashboard numbers inside the `data-nosnippet` section.

When release status, commands or benchmarks change, check the repository README, `docs/guide/`, `docs/install.md`, `docs/config.md`, `docs/benchmarks.md` and `crates/wisp-cli/src/cli.rs`. Update the site copy, metadata and `llms.txt` together. Keep measurement dates, test conditions and links to the original results.

The homepage and repository README share [benchmark-comparison.svg](benchmark-comparison.svg). When updating the chart, check the medians in [the benchmark report](../docs/benchmarks.md). Keep the SVG description, homepage table and README alt text in sync. Calculate the reduction as `100 × (1 − Wisp / Docker Desktop)` and round to one decimal place. Each bar spans `990 × value / axis maximum` SVG units. Use the same scale for both products and update the axis labels and value positions together.

## Smoke test

1. Open every page offline. Check local assets and links. Only the download page should attempt a GitHub release lookup, and only with scripts enabled.
2. Visit all sidebar pages. Stop and start one sample container and the simulated engine. Check that status and counts agree. Reload to reset the sample.
3. Switch themes, follow both homepage actions and navigate with the keyboard. In the guide search for `idle_timeout`, press Enter to open a matching section and clear the search. Check a command copy control where available.
4. Repeat at a narrow width, with reduced motion and with scripts disabled. The guide and links should remain readable.
5. Check every local link and fragment, unique titles and descriptions, and one H1 per page. Parse the XML sitemap and each JSON-LD block. Verify the set of canonical URLs matches all HTML pages, using the root URL for the homepage.
6. With a simulated latest release, verify one x64 installer request after three seconds. Test a manual click before the timer, a retry, cancellation, leaving the page, a missing release, an ARM-only release, a rate limit and an offline browser. Confirm that none of the failure cases start a download.

Based on Wisp by arellak (https://github.com/arellak/Wisp). See the repository LICENSE and NOTICE for distribution terms.
