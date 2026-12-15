import { defineConfig, fontProviders } from "astro/config";
import sitemap from "@astrojs/sitemap";
import { fileURLToPath } from "node:url";

// The domain is not chosen yet. Set SITE_URL to the origin you will serve,
// with no path, for example https://example.com. Canonical, sitemap, Open
// Graph, robots.txt, and llms.txt all use this value.
const site = process.env.SITE_URL
  ? new URL(process.env.SITE_URL).origin
  : "https://streambot.example";

const repoRoot = fileURLToPath(new URL("..", import.meta.url));

export default defineConfig({
  site,
  output: "static",
  trailingSlash: "never",
  integrations: [
    sitemap({
      filter: (page) => new URL(page).pathname === "/",
    }),
  ],
  security: {
    csp: {
      directives: [
        "default-src 'self'",
        "base-uri 'none'",
        "object-src 'none'",
        "form-action 'none'",
        "img-src 'self' data:",
        "font-src 'self'",
        "connect-src 'self' https://api.github.com",
      ],
    },
  },
  fonts: [
    {
      provider: fontProviders.local(),
      name: "Geist",
      cssVariable: "--font-geist",
      display: "optional",
      fallbacks: ["sans-serif"],
      weights: [400, 500],
      styles: ["normal"],
      options: {
        variants: [
          {
            weight: 400,
            style: "normal",
            src: ["../src/assets/fonts/geist-sans-400.woff2"],
          },
          {
            weight: 500,
            style: "normal",
            src: ["../src/assets/fonts/geist-sans-500.woff2"],
          },
        ],
      },
    },
    {
      provider: fontProviders.local(),
      name: "Geist Mono",
      cssVariable: "--font-geist-mono",
      display: "optional",
      fallbacks: ["monospace"],
      weights: [400],
      styles: ["normal"],
      options: {
        variants: [
          {
            weight: 400,
            style: "normal",
            src: ["../src/assets/fonts/geist-mono-400.woff2"],
          },
        ],
      },
    },
  ],
  vite: {
    build: { sourcemap: false },
    server: { fs: { allow: [repoRoot] } },
  },
});
