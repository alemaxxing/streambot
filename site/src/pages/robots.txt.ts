import type { APIRoute } from "astro";
import { originOf, robotsTxt } from "../data/facts";

export const GET: APIRoute = ({ site }) =>
  new Response(robotsTxt(originOf(site)), {
    headers: { "Content-Type": "text/plain; charset=utf-8" },
  });
