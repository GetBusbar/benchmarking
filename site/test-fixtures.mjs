// SPDX-License-Identifier: Apache-2.0
// Test-only ASSETS wrapper: lists one extra, synthetic run for a gateway family beside the built ones.
// How many runs a family really has depends on the field's state (one between opening a field and
// publishing it), so a pagination test must bring its own second run instead of relying on the board.
export function withExtraRun(assets, family) {
  const extend = runs => {
    const row = runs.find(r => r.gateway_family === family);
    if (!row) throw new Error(`No published run for ${family}`);
    return [...runs, { ...row, id: `run-${family}-${"0".repeat(64)}`, sha256: "0".repeat(64) }];
  };
  return { async fetch(request) {
    const response = await assets.fetch(request), path = new URL(request.url).pathname;
    if (!response.ok) return response;
    if (path === "/_publication/runs.json") return Response.json(extend(await response.json()));
    if (path === "/_publication/history/catalog.json") {
      const catalog = await response.json();
      return Response.json({ ...catalog, runs: extend(catalog.runs) });
    }
    return response;
  } };
}
