import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";
import YAML from "yaml";

// rust-build.yml compiles eight targets on every pull request that touches the
// native paths, and the same jobs build the binaries of a release. The cache of
// the dependencies serves the first and must never reach the second.
const { jobs } = YAML.parse(readFileSync(".github/workflows/rust-build.yml", "utf8"));
type Step = { name?: string; uses?: string; run?: string; if?: string; with?: Record<string, any> };
const steps: Step[] = jobs.build.steps;
const caches = steps.filter((s) => s.uses?.startsWith("Swatinem/rust-cache@"));
const at = (name: string) => {
  const i = steps.findIndex((s) => s.name === name);
  expect(i, name).toBeGreaterThanOrEqual(0);
  return i;
};

describe("rust-build.yml caches the Rust dependencies", () => {
  it("once per target, before anything is compiled", () => {
    expect(caches).toHaveLength(1);
    expect(caches[0]!.if).toBeUndefined();
    expect(caches[0]!.with).toMatchObject({ workspaces: "rs", key: "${{ matrix.target }}" });
    // After the toolchain: its version is part of the key.
    expect(steps.indexOf(caches[0]!)).toBeGreaterThan(at("Install Rust toolchain"));
    for (const name of [
      "Install cross (for cross-compilation)",
      "Build with cross",
      "Build darwin with cargo-zigbuild (Docker)",
      "Build with cargo",
    ])
      expect(steps.indexOf(caches[0]!), name).toBeLessThan(at(name));
  });

  it("never restores it into a build that is published", () => {
    expect(caches[0]!.with!["lookup-only"]).toBe("${{ github.event_name != 'pull_request' }}");
    // The job `release` uploads on these events only.
    expect(jobs.release.if).not.toContain("pull_request");
  });

  it("saves it from main only", () => {
    expect(caches[0]!.with!["save-if"]).toContain("github.ref == 'refs/heads/main'");
  });

  it("owns what the zigbuild container wrote before it signs or saves it", () => {
    const own = steps[at("Take rs/target back from the container")]!;
    expect(own.if).toBe("matrix.zig");
    expect(own.run).toContain("chown -R");
    expect(at("Take rs/target back from the container")).toBeGreaterThan(
      at("Build darwin with cargo-zigbuild (Docker)"),
    );
    expect(at("Take rs/target back from the container")).toBeLessThan(
      at("Ad-hoc sign darwin binaries (rcodesign)"),
    );
  });
});
