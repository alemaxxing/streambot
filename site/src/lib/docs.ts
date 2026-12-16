import { getCollection } from "astro:content";
import { orderDocs } from "../../scripts/docs-nav.mjs";

export interface DocPage {
  href: string;
  title: string;
  navTitle: string;
  description: string;
  body: string;
  entryId: string | null;
}

export async function loadDocs(): Promise<{ index: DocPage; pages: DocPage[] }> {
  const entries = await getCollection("docs");
  return orderDocs(
    entries.map((entry) => ({
      id: entry.id,
      body: entry.body ?? "",
      data: {
        title: typeof entry.data.title === "string" ? entry.data.title : undefined,
        description: typeof entry.data.description === "string" ? entry.data.description : undefined,
      },
    })),
  );
}
