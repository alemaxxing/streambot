import type { APIRoute } from "astro";
import { llmsTxt, originOf } from "../data/facts";
import { loadDocs } from "../lib/docs";

export const GET: APIRoute = async ({ site }) => {
  const { pages } = await loadDocs();
  return new Response(llmsTxt(originOf(site), pages), {
    headers: { "Content-Type": "text/plain; charset=utf-8" },
  });
};
