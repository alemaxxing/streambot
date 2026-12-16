import type { APIRoute } from "astro";
import { llmsFull, originOf } from "../data/facts";
import { loadDocs } from "../lib/docs";

export const GET: APIRoute = async ({ site }) => {
  const { pages } = await loadDocs();
  return new Response(llmsFull(originOf(site), pages), {
    headers: { "Content-Type": "text/plain; charset=utf-8" },
  });
};
