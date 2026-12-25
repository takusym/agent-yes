import { readFileSync, readdirSync } from "fs";
import path from "path";
import picomatch from "picomatch";
import { describe, expect, it } from "vitest";
import { PRECOMPILED_DEFAULTS } from "./configShared.ts";

// `ay serve` (TS and ayrs) serves the console straight from the installed
// package's lab/ui. Anything the page loads but package.json "files" omits is a
// 404 in every npm install while working fine from a git checkout — e.g. a
// missing rtc.js fails the console's module graph and it never boots.
const root = path.join(import.meta.dirname, "..");
const ui = path.join(root, "lab", "ui");

function consoleAssets(): string[] {
  const refs = new Set<string>();
  for (const page of ["index.html", "sw.js"]) {
    const src = readFileSync(path.join(ui, page), "utf8");
    for (const m of src.matchAll(/["'](\.\/[\w./-]+\.(?:js|css|svg|webmanifest|html))["']/g))
      refs.add(path.posix.normalize(m[1]!));
  }
  return [...refs].sort();
}

const files: string[] = JSON.parse(readFileSync(path.join(root, "package.json"), "utf8")).files;

describe("npm package files", () => {
  it("ships every asset the console loads", () => {
    const isMatch = picomatch(files.filter((f) => !f.startsWith("!")));
    const assets = consoleAssets();
    expect(assets).toContain("rtc.js");
    expect(assets).toContain("vendor/xterm.min.js");
    expect(assets.filter((a) => !isMatch(`lab/ui/${a}`))).toEqual([]);
  });

  it("ships the TypeScript sources, but no spec file", () => {
    // As npm reads the list: in order, and the last pattern that matches wins.
    const rules = files.map((f) => ({
      ships: !f.startsWith("!"),
      isMatch: picomatch(f.replace(/^!/, "")),
    }));
    const ships = (file: string) => rules.findLast((r) => r.isMatch(file))?.ships ?? false;
    const sources = readdirSync(path.join(root, "ts"), { recursive: true })
      .map((f) => `ts/${String(f).replaceAll("\\", "/")}`)
      .filter(ships);
    // `types` and `module` point at them.
    expect(sources).toContain("ts/index.ts");
    expect(sources).toContain("ts/channels/browser.ts");
    expect(sources).toContain("ts/terminal/browser.ts");
    expect(sources.filter((f) => f.includes(".spec."))).toEqual([]);
  });

  it("builds and ships the precompiled CLI defaults next to their YAML", () => {
    const isMatch = picomatch(files.filter((f) => !f.startsWith("!")));
    expect(isMatch("default.config.yaml")).toBe(true);
    expect(isMatch(PRECOMPILED_DEFAULTS)).toBe(true);
    const { scripts } = JSON.parse(readFileSync(path.join(root, "package.json"), "utf8"));
    expect(scripts.build).toContain("ts/buildDefaultConfig.ts");
  });
});
