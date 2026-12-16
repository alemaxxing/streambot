let pending: Promise<number | null> | undefined;

async function fetchStars(): Promise<number | null> {
  try {
    const ctrl = new AbortController();
    const timer = setTimeout(() => ctrl.abort(), 4000);
    const res = await fetch("https://api.github.com/repos/alemaxxing/streambot", {
      signal: ctrl.signal,
      headers: {
        accept: "application/vnd.github+json",
        "user-agent": "streambot-site",
      },
    });
    clearTimeout(timer);
    if (!res.ok) return null;
    const data = await res.json();
    return typeof data.stargazers_count === "number" ? data.stargazers_count : null;
  } catch {
    return null;
  }
}

export function githubStars(): Promise<number | null> {
  if (!pending) pending = fetchStars();
  return pending;
}
