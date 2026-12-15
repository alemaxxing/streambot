import type { APIRoute } from "astro";
import { llmsTxt, originOf } from "../data/facts";

export const GET: APIRoute = ({ site }) =>
  new Response(llmsTxt(originOf(site)), {
    headers: { "Content-Type": "text/plain; charset=utf-8" },
  });
