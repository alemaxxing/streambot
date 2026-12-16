import assert from "node:assert/strict";
import test from "node:test";
import { orderDocs } from "./docs-nav.mjs";

test("readme order skips a missing page and appends the rest", () => {
  const { pages } = orderDocs([
    {
      id: "README",
      body: "# Docs\n\nStart here.\n\n- [Start](getting-started.md)\n- [Gone](missing.md)\n- [Choices](decisions.md)\n\n![skip](pic.md)\n",
      data: {},
    },
    {
      id: "decisions",
      body: "# Decisions\n\nWhy the relay is shaped this way.\n",
      data: {},
    },
    {
      id: "getting-started",
      body: "# Getting started\n\nInstall Stream Bot and publish.\n",
      data: {},
    },
    {
      id: "v1-proof",
      body: "# v1 proof\n\nA recorded run.\n",
      data: {},
    },
    {
      id: "notes",
      body: "# Notes\n\nExtra notes.\n",
      data: {},
    },
  ]);
  assert.deepEqual(
    pages.map((page) => page.href),
    ["/docs", "/docs/getting-started", "/docs/decisions", "/docs/v1-proof", "/docs/notes"],
  );
  assert.equal(pages[1].navTitle, "Start");
  assert.equal(pages[1].title, "Getting started");
  assert.equal(pages[2].navTitle, "Choices");
  assert.equal(pages[3].title, "v1 proof");
  assert.match(pages[0].description, /Start here/);
  assert.equal(pages.some((page) => page.href.includes("missing")), false);
  assert.equal(pages.some((page) => page.href.includes("pic")), false);
});

test("without a readme, preferred order then everything else", () => {
  const { index, pages } = orderDocs([
    { id: "v1-proof", body: "# v1 proof\n\nA recorded run.\n", data: {} },
    { id: "notes", body: "# Notes\n\nExtra.\n", data: {} },
    { id: "decisions", body: "# Decisions\n\nWhy.\n", data: {} },
  ]);
  assert.equal(index.entryId, null);
  assert.equal(index.href, "/docs");
  assert.equal(index.title, "Docs");
  assert.deepEqual(
    pages.map((page) => page.entryId),
    [null, "decisions", "v1-proof", "notes"],
  );
  assert.match(index.body, /\/docs\/decisions/);
});
