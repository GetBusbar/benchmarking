#!/usr/bin/env node
// SPDX-License-Identifier: Apache-2.0
// fetch-stars.mjs: refresh the committed GitHub star snapshot (gateways/stars.json).
//
// The site's Gateways overview shows a star count per gateway. That count comes from
// THIS committed snapshot, never from a live API call: the site build stays
// reproducible and needs no network in CI. Re-run this script whenever the snapshot
// should be refreshed, then commit the updated stars.json:
//
//   node gateways/fetch-stars.mjs && git add gateways/stars.json
//
// Reads each gateways/*/definition.json manifest's repo, hits the GitHub API
// (set GITHUB_TOKEN to use authenticated rate limits; falls back to unauthenticated
// if a repo-scoped Actions token receives 401/403 on an external public repo), and
// writes { "<gateway-key>": { "repo": "owner/name", "stars": N, "first_commit": "YYYY-MM-DD", "as_of": "YYYY-MM-DD" } }.
// Two gateways may share one upstream repo; each still gets that repo's count under its
// OWN key, so gen-data stays a plain key lookup.
//
// Immutable first_commit dates already present in gateways/stars.json are preserved while the
// entry's repo is still the manifest's (an entry without a repo counts as unchanged), so nightly
// runs only query /repos/<slug> (1 call per unique repo, 0 /commits calls).
// Pass --refresh-first-commit to re-query root commit dates for every gateway.

import { readdirSync, readFileSync, realpathSync, statSync, existsSync, writeFileSync } from "node:fs";
import { join, dirname } from "node:path";
import { fileURLToPath } from "node:url";

const HERE = dirname(fileURLToPath(import.meta.url));
const OUT = join(HERE, "stars.json");
const BASE_HEADERS = {
  "user-agent": "onthebench-stars-snapshot",
  accept: "application/vnd.github+json",
  "x-github-api-version": "2022-11-28",
};
const ISO_DATE_RE = /^\d{4}-\d{2}-\d{2}$/;

const defaultSleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

export async function ghFetch(url, label, { fetcher = fetch, token = "", sleep = defaultSleep } = {}) {
  const authedHeaders = token ? { ...BASE_HEADERS, authorization: `Bearer ${token}` } : BASE_HEADERS;
  let activeHeaders = authedHeaders;
  let r = await fetcher(url, { headers: activeHeaders });

  // A repo-scoped GitHub Actions GITHUB_TOKEN can receive 401/403 from external orgs or
  // endpoints (for example /commits on third-party repos). Retry once unauthenticated
  // because every gateway manifest points to a public repository.
  if ((r.status === 401 || r.status === 403) && token) {
    const snippet = (await r.text().catch(() => "")).slice(0, 160).replace(/\s+/g, " ");
    console.warn(`fetch-stars: HTTP ${r.status} with token for ${label} (${snippet}); retrying unauthenticated`);
    activeHeaders = BASE_HEADERS;
    r = await fetcher(url, { headers: activeHeaders });
  }

  // Retry once on transient rate limits (429) or server errors (5xx).
  if (r.status === 429 || (r.status >= 500 && r.status < 600)) {
    const retryAfter = Number(r.headers?.get?.("retry-after"));
    const delayMs = Number.isFinite(retryAfter) && retryAfter > 0
      ? Math.min(retryAfter, 60) * 1000
      : 2000;
    await sleep(delayMs);
    r = await fetcher(url, { headers: activeHeaders });
  }

  if (!r.ok) {
    const body = (await r.text().catch(() => "")).slice(0, 200).replace(/\s+/g, " ");
    const rem = r.headers?.get?.("x-ratelimit-remaining") ?? "?";
    const reset = r.headers?.get?.("x-ratelimit-reset") ?? "?";
    throw new Error(`GitHub API ${r.status} for ${label} (remaining=${rem}, reset=${reset}): ${body}`);
  }
  return r;
}

// The date of a repo's FIRST commit (project age), deliberately NOT `created_at`, which resets
// on renames/re-imports (one entrant in this field was renamed, and `created_at` would show it
// as newborn while its real history runs years earlier). GitHub's commits list is newest-first
// with no reverse order, so page the list at per_page=1, read the `last` page number from the
// Link header, and fetch that page: its single commit is the root.
export async function firstCommitDate(slug, opts = {}) {
  const url = `https://api.github.com/repos/${slug}/commits?per_page=1`;
  const r = await ghFetch(url, `${slug} commits`, opts);
  const last = r.headers?.get?.("link")?.match(/[?&]page=(\d+)>; rel="last"/)?.[1];
  const page = last
    ? await (await ghFetch(`${url}&page=${last}`, `${slug} root commit`, opts)).json()
    : await r.json();
  return page[0]?.commit?.committer?.date?.slice(0, 10) ?? null;
}

function readExistingSnapshot(path) {
  if (!existsSync(path)) return {};
  try {
    const parsed = JSON.parse(readFileSync(path, "utf8"));
    return parsed && typeof parsed === "object" ? parsed : {};
  } catch {
    return {};
  }
}

export async function refreshStars({
  dir = HERE,
  outPath = join(dir, "stars.json"),
  token = process.env.GITHUB_TOKEN || "",
  refreshFirstCommit = false,
  asOf = new Date().toISOString().slice(0, 10),
  fetcher = fetch,
  sleep = defaultSleep,
} = {}) {
  const keys = readdirSync(dir).filter((d) => {
    try {
      return statSync(join(dir, d)).isDirectory() && existsSync(join(dir, d, "definition.json"));
    } catch { return false; }
  }).sort();

  const existing = readExistingSnapshot(outPath);
  const fetchOpts = { fetcher, token, sleep };

  // Seed immutable first_commit dates by repo slug from the existing snapshot unless forced.
  const firstCommitBySlug = new Map();
  const entries = [];
  for (const key of keys) {
    // The manifest is JSON, and it is the same one the engine runs from. Regex-scraping a shell
    // variable out of it would match nothing and silently drop every gateway's star count.
    let repo = null;
    try {
      repo = JSON.parse(readFileSync(join(dir, key, "definition.json"), "utf8")).repo ?? null;
    } catch {
      console.warn(`skip ${key}: definition.json is unreadable or not JSON`);
      continue;
    }
    const slug = repo && repo.match(/github\.com\/([^/]+\/[^/\s#?]+)/)?.[1];
    if (!slug) {
      console.warn(`skip ${key}: no parsable github repo (${repo})`);
      continue;
    }
    if (!refreshFirstCommit) {
      const prior = existing[key]?.first_commit;
      const sameRepo = (existing[key]?.repo ?? slug) === slug;
      if (sameRepo && typeof prior === "string" && ISO_DATE_RE.test(prior) && !firstCommitBySlug.has(slug)) {
        firstCommitBySlug.set(slug, prior);
      }
    }
    entries.push({ key, slug });
  }

  const out = {};
  const starsBySlug = new Map(); // owner/repo -> stars (shared repos fetched once)
  for (const { key, slug } of entries) {
    if (!starsBySlug.has(slug)) {
      const r = await ghFetch(`https://api.github.com/repos/${slug}`, slug, fetchOpts);
      const stars = (await r.json()).stargazers_count;
      if (!Number.isInteger(stars) || stars < 0) {
        throw new Error(`GitHub API returned invalid stargazers_count (${stars}) for ${slug}`);
      }
      starsBySlug.set(slug, stars);
    }
    if (!firstCommitBySlug.has(slug)) {
      firstCommitBySlug.set(slug, await firstCommitDate(slug, fetchOpts));
    }
    out[key] = { repo: slug, stars: starsBySlug.get(slug), first_commit: firstCommitBySlug.get(slug), as_of: asOf };
    console.log(`${key}: ${out[key].stars} stars, since ${out[key].first_commit} (${slug})`);
  }

  writeFileSync(outPath, JSON.stringify(out, null, 1) + "\n");
  console.log(`wrote ${Object.keys(out).length} entries -> ${outPath}`);
  return out;
}

if (process.argv[1] && realpathSync(process.argv[1]) === realpathSync(fileURLToPath(import.meta.url))) {
  await refreshStars({
    dir: HERE,
    outPath: OUT,
    token: process.env.GITHUB_TOKEN || "",
    refreshFirstCommit: process.argv.includes("--refresh-first-commit"),
  });
}
