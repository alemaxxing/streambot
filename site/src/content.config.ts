import { defineCollection } from "astro:content";
import { glob } from "astro/loaders";

const docs = defineCollection({
  loader: glob({
    pattern: "**/*.md",
    base: new URL("../../docs/", import.meta.url),
    generateId: ({ entry }) => entry.replace(/\\/g, "/").replace(/\.md$/, ""),
  }),
});

export const collections = { docs };
