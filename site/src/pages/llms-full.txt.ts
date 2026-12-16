import type { APIRoute } from "astro";
import { llmsFull, originOf } from "../data/facts";

export const GET: APIRoute = ({ site }) =>
  new Response(llmsFull(originOf(site)), {
    headers: { "Content-Type": "text/plain; charset=utf-8" },
  });
