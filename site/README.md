# Stream Bot site

Static landing page. Astro writes it to `dist/`. This directory does not deploy anything.

## Domain

The domain is not decided. Set `SITE_URL` to the origin you will serve, with no path:

```bash
export SITE_URL=https://example.com
```

If `SITE_URL` is unset, the build uses `https://streambot.example`. The canonical URL, sitemap, Open Graph image URL, `robots.txt`, and `llms.txt` all use that origin. Set the real origin before you publish.

## Build and preview

Node 22.24 or newer. From `site/`:

```bash
npm ci
npm run build
npm run preview
```

`npm run build` writes `public/og.png` (1200×630), copies the Geist license, then builds the site.

`npm run check` reads `dist/` and fails if JSON-LD, the canonical URL, Open Graph tags, the sitemap, `robots.txt`, `llms.txt`, or an internal link is missing.
