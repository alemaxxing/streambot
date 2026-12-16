export const repoUrl = "https://github.com/alemaxxing/streambot";
export const authorGithub = "https://github.com/alemaxxing";
export const authorX = "https://x.com/iamavalex";
export const licenseMit = `${repoUrl}/blob/dev/LICENSE-MIT`;
export const licenseApache = `${repoUrl}/blob/dev/LICENSE-APACHE`;

export const title = "Stream Bot: free self-hosted multistreaming software";

export const description =
  "Stream Bot (streambot) is free multistreaming software you run yourself. Send one OBS or ffmpeg stream to YouTube and Twitch at the same time.";

export const commands = {
  dockerBuild: "docker build -t streambot .",
  dockerRun: `export STREAMBOT_DASHBOARD_TOKEN=choose-a-long-token
export STREAMBOT_INGEST_KEY=choose-an-ingest-key
docker run --name streambot --rm \\
  -e STREAMBOT_DASHBOARD_TOKEN \\
  -e STREAMBOT_INGEST_KEY \\
  -p 127.0.0.1:1935:1935 \\
  -p 127.0.0.1:8080:8080 \\
  -v streambot-data:/data \\
  streambot`,
  compose: "docker compose up --build",
  cargoRun: "cargo run --release",
  cargo: `cargo build --release
./target/release/streambot`,
} as const;

export const selfHost = [
  {
    title: "Your keys stay on your machine",
    body: "Stream keys are encrypted at rest with XChaCha20-Poly1305. Logs and the status API show [redacted], not the key.",
  },
  {
    title: "Free",
    body: "The price is 0. The license is MIT OR Apache-2.0. You pay for the computer and the bandwidth you upload.",
  },
  {
    title: "No account",
    body: "You run the binary. There is no sign-up and no separate control service.",
  },
] as const;

export const platforms = [
  {
    name: "YouTube",
    detail:
      "Preset server rtmps://a.rtmps.youtube.com:443/live2. Paste the stream key from YouTube Studio.",
  },
  {
    name: "Twitch",
    detail:
      "Preset server rtmps://ingest.global-contribute.live-video.net:443/app. Paste the stream key from your Twitch dashboard.",
  },
  {
    name: "Facebook",
    detail:
      "Preset server rtmps://rtmp-api.facebook.com:443/rtmp. Paste the stream key Facebook shows you.",
  },
  {
    name: "Kick",
    detail: "No preset server. Paste the stream URL Kick shows you, then the stream key.",
  },
  {
    name: "X",
    detail: "No preset server. Paste the RTMP URL X shows you, then the stream key.",
  },
  {
    name: "LinkedIn",
    detail: "No preset server. Paste the ingest URL LinkedIn shows you, then the stream key.",
  },
  {
    name: "Custom",
    detail: "Any RTMP or RTMPS server URL, plus the stream key. Leave the key out of the server field.",
  },
] as const;

export const features = [
  {
    title: "Passthrough from OBS",
    body: "An OBS or ffmpeg ingest is forwarded as sent. Stream Bot does not decode or re-encode that stream. Your encoder picks the codec, the bitrate, and the resolution.",
  },
  {
    title: "Browser camera and screen",
    body: "The dashboard can capture a camera, or a screen, window, or tab. Area lets you drag a box and stream that part of the screen. Video stays H264. Audio arrives as Opus and is encoded to AAC.",
  },
  {
    title: "Per-destination toggle",
    body: "Turn one destination off without stopping the others. Turn it back on when you want that output again.",
  },
  {
    title: "Auto-reconnect",
    body: "A destination that fails waits 1 second, then 2, then 4, then 8, and keeps trying while you are publishing and the relay is running.",
  },
  {
    title: "Encrypted stream keys",
    body: "Keys are encrypted at rest with XChaCha20-Poly1305. Logs and the status API replace a key with [redacted].",
  },
  {
    title: "Local dashboard",
    body: "The dashboard listens on 127.0.0.1:8080 by default. A bind outside loopback requires STREAMBOT_DASHBOARD_TOKEN.",
  },
  {
    title: "One binary, one image",
    body: "Build streambot with cargo, or run the Docker image of the same name. There is no account and no separate control service.",
  },
] as const;

export const comparison = [
  {
    topic: "Software cost",
    self: "Free. The license is MIT OR Apache-2.0. You pay for your computer and your bandwidth.",
    hosted: "Usually a paid plan. A free tier, when one exists, sets its own limits.",
  },
  {
    topic: "Where the relay runs",
    self: "On a computer you control.",
    hosted: "On the service's servers.",
  },
  {
    topic: "Account",
    self: "None.",
    hosted: "An account with that service.",
  },
  {
    topic: "Stream keys",
    self: "Encrypted on your disk. Logs and the status API show [redacted], not the key.",
    hosted: "You give the keys to the service.",
  },
  {
    topic: "Transcoding",
    self: "An OBS or ffmpeg ingest is forwarded unchanged. Browser video stays H264. Browser audio is encoded from Opus to AAC.",
    hosted: "Often available. Some services can also forward without re-encoding.",
  },
  {
    topic: "Destinations",
    self: "YouTube, Twitch, Kick, X, LinkedIn, Facebook, and any RTMP or RTMPS URL you add.",
    hosted: "Whichever destinations that service supports on your plan.",
  },
  {
    topic: "One destination off",
    self: "Yes. The others keep going.",
    hosted: "Depends on the product.",
  },
  {
    topic: "Browser publishing",
    self: "Yes. A camera, a screen, window, or tab, or an area you drag on the preview, from the dashboard on localhost.",
    hosted: "Often included.",
  },
] as const;

export const faq = [
  {
    q: "What is Stream Bot?",
    a: "Stream Bot is free, self-hosted multistreaming software. It takes one RTMP stream from OBS or ffmpeg and relays that stream, unchanged, to each destination you add. The repository, the binary, and the Docker image are named streambot.",
  },
  {
    q: "Is Stream Bot free?",
    a: "Yes. The price is zero, and the license is MIT OR Apache-2.0. You run it on your own computer, so you pay for that machine and for the bandwidth you upload.",
  },
  {
    q: "Can I stream to YouTube and Twitch at the same time?",
    a: "Yes. Add YouTube and Twitch, publish once from OBS or ffmpeg, and both receive the same stream while they are enabled. Kick, X, LinkedIn, Facebook, and any other RTMP or RTMPS server work the same way.",
  },
  {
    q: "Does Stream Bot transcode?",
    a: "An OBS or ffmpeg ingest is not transcoded. The codecs, bitrate, and resolution are whatever your encoder sends. A browser source keeps H264 video, and Stream Bot encodes the Opus audio to AAC.",
  },
  {
    q: "Which platforms can I send to?",
    a: "YouTube, Twitch, Kick, X, LinkedIn, Facebook, and any custom RTMP or RTMPS URL. YouTube, Twitch, and Facebook have a preset server. Kick, X, LinkedIn, and custom ask you for the server URL and the stream key.",
  },
  {
    q: "How do I point OBS at Stream Bot?",
    a: "Set the OBS service to Custom, the server to rtmp://127.0.0.1:1935/live, and the stream key to live. Use that address when OBS is on the same machine as Stream Bot. streambot accepts one publisher. On the default loopback address any stream name is accepted. Set STREAMBOT_INGEST_KEY when you want that name checked. A listen address off loopback requires that key.",
  },
  {
    q: "What happens if a destination drops?",
    a: "That destination retries on its own. Stream Bot waits 1 second, then 2, then 4, then 8 seconds, and keeps retrying while you are publishing and the relay is running. Other destinations stay up.",
  },
  {
    q: "Can I turn one destination off?",
    a: "Yes. Each destination has its own on/off control. Turning one off stops that output only. Stop the relay when you want all of them to stop.",
  },
  {
    q: "Where do my stream keys go?",
    a: "On your machine. Stream Bot encrypts them at rest with XChaCha20-Poly1305. The key file is master.key in the data directory. Logs and the status API replace a stream key with [redacted].",
  },
  {
    q: "How is this different from hosted multistreaming?",
    a: "Stream Bot runs on a computer you control. It is free, and your stream keys stay there. A hosted service runs the relay for you, usually behind an account and a plan, and you give that service your stream keys.",
  },
  {
    q: "Can I go live from the browser?",
    a: "Yes. Open the dashboard at http://127.0.0.1:8080 or http://localhost:8080, then pick a camera or share a screen, window, or tab. Click Area and drag a box on the preview to send that rectangle instead of the whole share. Video stays H264, Stream Bot encodes the Opus audio to AAC, and only those loopback names count as a secure page.",
  },
  {
    q: "What do I need to expose on a network?",
    a: "Port 1935 is the RTMP ingest and port 8080 is the dashboard. The Docker image also binds UDP 5004 for a browser source. The image binds ingest and the dashboard on 0.0.0.0, and it will not start if STREAMBOT_DASHBOARD_TOKEN or STREAMBOT_INGEST_KEY is empty.",
  },
] as const;

export function originOf(site: URL | undefined): string {
  return site?.origin ?? "https://streambot.example";
}

export function jsonLd(origin: string) {
  const page = `${origin}/`;
  return {
    "@context": "https://schema.org",
    "@graph": [
      {
        "@type": "SoftwareApplication",
        "@id": `${page}#software`,
        name: "Stream Bot",
        alternateName: "streambot",
        applicationCategory: "MultimediaApplication",
        operatingSystem: "Linux, macOS, Windows",
        url: page,
        description,
        softwareVersion: "0.1.0",
        isAccessibleForFree: true,
        license: "MIT OR Apache-2.0",
        codeRepository: repoUrl,
        featureList: features.map((feature) => feature.title),
        offers: {
          "@type": "Offer",
          price: "0",
          priceCurrency: "USD",
        },
        author: { "@id": `${page}#author` },
      },
      {
        "@type": "FAQPage",
        "@id": `${page}#faq`,
        url: `${page}#faq`,
        mainEntity: faq.map((item) => ({
          "@type": "Question",
          name: item.q,
          acceptedAnswer: {
            "@type": "Answer",
            text: item.a,
          },
        })),
      },
      {
        "@type": "Person",
        "@id": `${page}#author`,
        name: "Alex",
        alternateName: "iamavalex",
        url: authorX,
        sameAs: [authorGithub, authorX],
      },
    ],
  };
}

export function robotsTxt(origin: string): string {
  const agents = [
    "*",
    "GPTBot",
    "OAI-SearchBot",
    "ChatGPT-User",
    "Google-Extended",
    "Googlebot",
    "Bingbot",
    "anthropic-ai",
    "ClaudeBot",
    "Claude-SearchBot",
    "PerplexityBot",
    "Amazonbot",
    "Applebot",
    "Applebot-Extended",
    "Bytespider",
    "CCBot",
    "cohere-ai",
    "meta-externalagent",
    "FacebookBot",
  ];
  const groups = agents
    .map((agent) => `User-agent: ${agent}\nAllow: /`)
    .join("\n\n");
  return `${groups}\n\nSitemap: ${origin}/sitemap-index.xml\n`;
}

export function llmsTxt(origin: string, docs: LlmsDoc[] = []): string {
  return `# Stream Bot

> Stream Bot (streambot) is free, self-hosted multistreaming software. It relays one RTMP ingest, unchanged, to each RTMP or RTMPS destination you enable.

Stream Bot is one Rust binary and one Docker image. There is no account. The price is 0. The license is MIT OR Apache-2.0. An OBS or ffmpeg ingest is forwarded unchanged. A browser source can capture a camera, a screen, window, or tab, or an area you drag on the preview. Video stays H264 and Opus audio is encoded to AAC. Stream keys are encrypted at rest with XChaCha20-Poly1305 and shown as [redacted] in logs.

## Links

- [Home](${origin}/): landing page
- [Repository](${repoUrl}): source for alemaxxing/streambot
- [X](${authorX}): built by @iamavalex
- [GitHub](${authorGithub}): Alex (alemaxxing)
- [Docs](${origin}/docs): install, configuration, and reference
- [Full facts](${origin}/llms-full.txt): platforms, commands, comparison, FAQ, and the docs
${docsSection(origin, docs)}
## Facts

- Display name: Stream Bot
- Binary, Docker image, and repository: streambot
- Ingest: RTMP, default 127.0.0.1:1935, one publisher. An ingest key is optional on loopback and required on any other address
- OBS on the same machine: server rtmp://127.0.0.1:1935/live, stream key live
- Dashboard: default 127.0.0.1:8080. A non-loopback bind requires STREAMBOT_DASHBOARD_TOKEN
- Docker image binds ingest and the dashboard on 0.0.0.0 and exits if STREAMBOT_DASHBOARD_TOKEN or STREAMBOT_INGEST_KEY is empty
- Destinations: YouTube, Twitch, Kick, X, LinkedIn, Facebook, custom RTMP/RTMPS
- YouTube: rtmps://a.rtmps.youtube.com:443/live2
- Twitch: rtmps://ingest.global-contribute.live-video.net:443/app
- Facebook: rtmps://rtmp-api.facebook.com:443/rtmp
- Kick, X, LinkedIn, custom: you paste the server URL and the stream key
- Per-destination enable and disable
- Reconnect backoff: 1s, 2s, 4s, 8s, while publishing and the relay is running
- master.key: 32 random bytes, mode 0600, encrypts saved stream keys
- Browser source: camera, or a screen, window, or tab, on http://127.0.0.1:8080 or http://localhost:8080. Area uses that share, then you drag a box on the preview and Stream Bot sends the rectangle instead of the whole share. Video H264 is passed through. Opus audio is encoded to AAC. The Docker image binds UDP 5004 for that source.

## Commands

Docker image:

\`\`\`
${commands.dockerBuild}
\`\`\`

\`\`\`
${commands.dockerRun}
\`\`\`

Replace choose-a-long-token and choose-an-ingest-key with long random strings before you start.

\`\`\`
${commands.compose}
\`\`\`

Local binary, from a checkout of the repository:

\`\`\`
${commands.cargoRun}
\`\`\`

Or build it, then run it:

\`\`\`
${commands.cargo}
\`\`\`
`;
}

export type LlmsDoc = {
  href: string;
  title: string;
  description: string;
  body: string;
};

function docsSection(origin: string, docs: LlmsDoc[]): string {
  if (!docs.length) return "\n";
  const lines = docs.map(
    (doc) => `- [${doc.title}](${origin}${doc.href}): ${doc.description}`,
  );
  return `\n## Docs\n\n${lines.join("\n")}\n`;
}

export function llmsFull(origin: string, docs: LlmsDoc[] = []): string {
  const platformLines = platforms
    .map((platform) => `- ${platform.name}: ${platform.detail}`)
    .join("\n");
  const featureLines = features
    .map((feature) => `- ${feature.title}. ${feature.body}`)
    .join("\n");
  const compareLines = comparison
    .map((row) => `- ${row.topic}. Stream Bot: ${row.self} Hosted multistreaming: ${row.hosted}`)
    .join("\n");
  const faqLines = faq.map((item) => `### ${item.q}\n\n${item.a}`).join("\n\n");

  const docText = docs
    .map((doc) => `## ${doc.title}\n\n${origin}${doc.href}\n\n${doc.body.trim()}`)
    .join("\n\n");

  return `${llmsTxt(origin, docs)}
## What it does

One publisher connects to streambot. Stream Bot forwards that same stream to every destination you leave enabled. A second publisher is rejected until the first one disconnects. Nothing is transcoded.

${featureLines}

## Platforms

Plain names. Stream Bot does not ship third-party logos.

${platformLines}

## Self-hosted vs hosted multistreaming

Stream Bot runs on a computer you control. A hosted multistreaming service runs the relay on its own servers. This comparison states how Stream Bot behaves, and describes the hosted category without claiming a specific vendor's price or limit.

${compareLines}

## Quickstart notes

Open the dashboard at http://127.0.0.1:8080. If you set a token, paste it into the token field. Saved keys and master.key stay in the data directory. In Docker that directory is /data on the streambot-data volume. The process runs as uid 65532.

If you lose master.key, saved destinations cannot be decrypted. streambot will not create a new master key while destinations.json is still there.

\`--dest\` and STREAMBOT_DEST are not saved, and \`--dest\` does not accept rtmps://. Add RTMPS destinations in the dashboard.

## FAQ

${faqLines}

## License

MIT OR Apache-2.0. Copyright 2026 Alexandros Avlastimidis. Texts: ${licenseMit} and ${licenseApache}.
Author: Alex (@iamavalex), ${authorX}, ${authorGithub}.
${docText ? `\n${docText}\n` : ""}`;
}
