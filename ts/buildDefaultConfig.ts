#! /usr/bin/env bun
/**
 * Build step: write default.config.yaml as JSON to dist/default.config.json,
 * so that a launch does not load the yaml package and parse 36 KB of YAML for
 * the table of CLIs (parseSharedDefaults in ts/configShared.ts). The YAML stays
 * the source, for Rust too. The output depends on the YAML alone.
 */
import { mkdir, readFile, writeFile } from "node:fs/promises";
import path from "node:path";
import { parse } from "yaml";
import { PRECOMPILED_DEFAULTS, sourceDigest, type PrecompiledDefaults } from "./configShared.ts";

export function precompileDefaults(yamlText: string): string {
  const built: PrecompiledDefaults = { source: sourceDigest(yamlText), config: parse(yamlText) };
  return JSON.stringify(built) + "\n";
}

if (import.meta.main) {
  const root = path.join(import.meta.dirname, "..");
  const out = path.join(root, PRECOMPILED_DEFAULTS);
  await mkdir(path.dirname(out), { recursive: true });
  const text = await readFile(path.join(root, "default.config.yaml"), "utf8");
  await writeFile(out, precompileDefaults(text));
  console.log(`${PRECOMPILED_DEFAULTS} written`);
}
