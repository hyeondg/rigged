import { hash } from "./core";

const colors = [
  "#0f766e",
  "#6250b5",
  "#b44459",
  "#2764ac",
  "#a14e18",
  "#327248",
];

export function avatarUri(author: string): string {
  const name = author.replace(/^(github|member):/, "").trim();
  const color =
    colors[parseInt(hash(name.toLowerCase()).slice(0, 4), 16) % colors.length];
  // Only a single letter can enter the SVG, even for untrusted shared comments.
  const initial = name.toUpperCase().match(/^\p{L}/u)?.[0];
  const mark =
    initial && !/^(Prompt|Queued|uid:\d+)$/.test(name)
      ? `<text x="20" y="28" text-anchor="middle" font-family="sans-serif" font-size="23" font-weight="600">${initial}</text>`
      : '<circle cx="20" cy="14" r="6"/><path d="M8 32a12 10 0 0 1 24 0Z"/>';
  const svg = `<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 40 40"><circle cx="20" cy="20" r="20" fill="${color}"/><g fill="white">${mark}</g></svg>`;
  return "data:image/svg+xml;base64," + Buffer.from(svg).toString("base64");
}
