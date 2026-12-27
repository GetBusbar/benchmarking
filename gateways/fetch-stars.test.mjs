// SPDX-License-Identifier: Apache-2.0
import test from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { tmpdir } from "node:os";
import { refreshStars } from "./fetch-stars.mjs";

function makeFixture(gateways, existingStars = null) {
  const dir = mkdtempSync(join(tmpdir(), "otb-fetch-stars-"));
  for (const [key, repo] of Object.entries(gateways)) {
    mkdirSync(join(dir, key));
    writeFileSync(join(dir, key, "definition.json"), JSON.stringify({ repo }));
  }
  const outPath = join(dir, "stars.json");
  if (existingStars) writeFileSync(outPath, JSON.stringify(existingStars, null, 1) + "\n");
  return { dir, outPath };
}

test("reuses existing first_commit dates without querying /commits", async () => {
  const { dir, outPath } = makeFixture(
    {
      alpha: "https://github.com/org/alpha",
      beta: "https://github.com/org/alpha",
    },
    {
      alpha: { stars: 10, first_commit: "2024-01-15", as_of: "2026-12-01" },
      beta: { stars: 10, first_commit: "2024-01-15", as_of: "2026-12-01" },
    },
  );
  try {
    const calls = [];
    const fetcher = async (url, init) => {
      calls.push({ url, auth: init?.headers?.authorization ?? null });
      if (url === "https://api.github.com/repos/org/alpha") {
        return Response.json({ stargazers_count: 42 });
      }
      throw new Error(`unexpected fetch: ${url}`);
    };
    const out = await refreshStars({ dir, outPath, token: "tok", asOf: "2026-12-22", fetcher, sleep: async () => {} });
    assert.equal(calls.length, 1);
    assert.equal(calls[0].auth, "Bearer tok");
    assert.deepEqual(out, {
      alpha: { repo: "org/alpha", stars: 42, first_commit: "2024-01-15", as_of: "2026-12-22" },
      beta: { repo: "org/alpha", stars: 42, first_commit: "2024-01-15", as_of: "2026-12-22" },
    });
    assert.deepEqual(JSON.parse(readFileSync(outPath, "utf8")), out);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("falls back to unauthenticated when repo-scoped token gets 403 and fetches first_commit for new gateways", async () => {
  const { dir, outPath } = makeFixture({
    bifrost: "https://github.com/maximhq/bifrost",
  });
  try {
    const calls = [];
    const fetcher = async (url, init) => {
      const auth = init?.headers?.authorization ?? null;
      calls.push({ url, auth });
      if (url === "https://api.github.com/repos/maximhq/bifrost") {
        return Response.json({ stargazers_count: 10609 });
      }
      if (url === "https://api.github.com/repos/maximhq/bifrost/commits?per_page=1") {
        if (auth) return new Response(JSON.stringify({ message: "Resource not accessible by integration" }), { status: 403 });
        return new Response(JSON.stringify([{ commit: { committer: { date: "2026-12-22T00:00:00Z" } } }]), {
          status: 200,
          headers: { link: '<https://api.github.com/repositories/1/commits?per_page=1&page=10290>; rel="last"' },
        });
      }
      if (url === "https://api.github.com/repos/maximhq/bifrost/commits?per_page=1&page=10290") {
        if (auth) return new Response(JSON.stringify({ message: "Resource not accessible by integration" }), { status: 403 });
        return Response.json([{ commit: { committer: { date: "2025-03-19T12:00:00Z" } } }]);
      }
      throw new Error(`unexpected fetch: ${url}`);
    };
    const out = await refreshStars({ dir, outPath, token: "ghs_scoped", asOf: "2026-12-22", fetcher, sleep: async () => {} });
    assert.deepEqual(out, {
      bifrost: { repo: "maximhq/bifrost", stars: 10609, first_commit: "2025-03-19", as_of: "2026-12-22" },
    });
    assert.ok(calls.some((c) => c.url.includes("/commits") && c.auth === null));
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("leaves existing stars.json untouched when an API call fails", async () => {
  const initial = {
    alpha: { stars: 10, first_commit: "2024-01-15", as_of: "2026-12-01" },
  };
  const { dir, outPath } = makeFixture({ alpha: "https://github.com/org/alpha" }, initial);
  try {
    const fetcher = async () => new Response("rate limit", { status: 403, headers: { "x-ratelimit-remaining": "0" } });
    await assert.rejects(
      refreshStars({ dir, outPath, token: "tok", asOf: "2026-12-22", fetcher, sleep: async () => {} }),
      /GitHub API 403 for org\/alpha \(remaining=0/,
    );
    assert.deepEqual(JSON.parse(readFileSync(outPath, "utf8")), initial);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
