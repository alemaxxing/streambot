# Stream Bot site

Static landing page. Astro writes it to `dist/`. This directory does not deploy anything.

## Domain

The domain is not decided. Set `SITE_URL` to the origin you will serve, with no path:

```bash
export SITE_URL=https://example.com
```

If `SITE_URL` is unset, the build uses `https://streambot.example`. The canonical URL, sitemap, Open Graph image URL, `robots.txt`, and `llms.txt` all use that origin. Set the real origin before you publish.

## Docs

`/docs` is built from the markdown files in `../docs`. The sidebar follows the link order in `docs/README.md`. A page that is not in the tree yet is left out, and the build still finishes. `llms.txt` lists the pages that were built. `llms-full.txt` includes their text.

A `mermaid` fence is rendered to SVG during the build. That step uses local Chrome (`CHROME_PATH`, or `google-chrome` on `PATH`).

## Build and preview

Node 22.24 or newer. From `site/`:

```bash
npm ci
npm run build
npm run preview
```

`npm run build` writes `public/og.png` (1200×630), copies the Geist license, then builds the site.

`npm run check` reads `dist/` and fails if JSON-LD, the canonical URL, Open Graph tags, the sitemap, `robots.txt`, `llms.txt`, a docs page, or an internal link is missing.
