// SPDX-License-Identifier: Apache-2.0
// Node.js loader for declarative suite descriptors under suites/<id>/suite.json.

import { existsSync, readdirSync, readFileSync, statSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { BUILTIN_SUITES } from "./suite-registry.mjs";

const HERE = dirname(fileURLToPath(import.meta.url));
const DEFAULT_ROOT = join(HERE, "..");

export function validateSuiteDescriptor(suite, source = "suite.json") {
  if (!suite || typeof suite !== "object") throw new Error(`${source}: must be a JSON object`);
  for (const key of ["id", "label", "title", "route_prefix", "snapshot_dir", "data_bundle"]) {
    if (typeof suite[key] !== "string" || !suite[key].trim()) {
      throw new Error(`${source}: missing required string field "${key}"`);
    }
  }
  if (!suite.axes || !Array.isArray(suite.axes.ingress) || !suite.axes.ingress.length) {
    throw new Error(`${source}: axes.ingress must be a non-empty array`);
  }
  if (!Array.isArray(suite.axes.egress) || !suite.axes.egress.length) {
    throw new Error(`${source}: axes.egress must be a non-empty array`);
  }
  if (!Array.isArray(suite.frontier_bounds_ms) || !suite.frontier_bounds_ms.length) {
    throw new Error(`${source}: frontier_bounds_ms must be a non-empty array`);
  }
  if (!Array.isArray(suite.representative_priority) || !suite.representative_priority.length) {
    throw new Error(`${source}: representative_priority must be a non-empty array`);
  }
  if (!suite.sweep_tokens || typeof suite.sweep_tokens !== "object") {
    throw new Error(`${source}: sweep_tokens must be an object`);
  }
  for (const tok of ["primary", "bridge", "stream_primary", "memory"]) {
    if (typeof suite.sweep_tokens[tok] !== "string" || !suite.sweep_tokens[tok].trim()) {
      throw new Error(`${source}: sweep_tokens.${tok} must be a non-empty string`);
    }
  }
  return suite;
}

export function loadSuite(id = "llm", root = DEFAULT_ROOT) {
  const path = join(root, "suites", id, "suite.json");
  if (existsSync(path)) {
    const parsed = JSON.parse(readFileSync(path, "utf8"));
    validateSuiteDescriptor(parsed, path);
    if (parsed.id !== id) {
      throw new Error(`${path}: suite id "${parsed.id}" does not match directory "${id}"`);
    }
    return parsed;
  }
  if (BUILTIN_SUITES[id]) return BUILTIN_SUITES[id];
  throw new Error(`Unknown suite "${id}": ${path} does not exist`);
}

export function listSuites(root = DEFAULT_ROOT) {
  const dir = join(root, "suites");
  if (!existsSync(dir)) return Object.values(BUILTIN_SUITES);
  const ids = readdirSync(dir)
    .filter((d) => {
      try {
        return statSync(join(dir, d)).isDirectory() && existsSync(join(dir, d, "suite.json"));
      } catch {
        return false;
      }
    })
    .sort((a, b) => (a === "llm" ? -1 : b === "llm" ? 1 : a.localeCompare(b)));
  return ids.map((id) => loadSuite(id, root));
}

export function assertRegistryMatchesDisk(root = DEFAULT_ROOT) {
  const disk = listSuites(root);
  const mismatches = [];
  for (const s of disk) {
    const builtin = BUILTIN_SUITES[s.id];
    if (!builtin) {
      mismatches.push(`suite "${s.id}" exists on disk (suites/${s.id}/suite.json) but is missing from site/suite-registry.mjs`);
      continue;
    }
    if (JSON.stringify(builtin) !== JSON.stringify(s)) {
      mismatches.push(`suite "${s.id}" in site/suite-registry.mjs diverges from suites/${s.id}/suite.json`);
    }
  }
  return mismatches;
}
