import { spawnSync } from "node:child_process";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import { pathToFileURL } from "node:url";
import { afterAll, describe, expect, it } from "vitest";

// bun-pty opens its native library (rust_pty.dll on Windows) when it is
// imported. Windows keeps a loaded DLL from being deleted, so every bun
// process that had imported it made npm's update leave
// node_modules\.agent-yes-<hash> behind (EPERM in npm's cleanup): `ay claude`
// waiting on the Rust runner, the `ay claude` that runs the update, `ay serve`.
// They imported it only for the names of the CLIs: ./SUPPORTED_CLIS.ts took
// them from ./index.ts, which imports ./pty.ts. The names now come from
// ./clisConfig.ts. Each module below is imported in a bun process of its own,
// which then says which bun-pty files it has evaluated.

const bun = spawnSync("bun", ["--version"], { encoding: "utf8" });
const home = mkdtempSync(path.join(os.tmpdir(), "ay-clisconfig-"));
afterAll(() => rmSync(home, { recursive: true, force: true }));

const probe = `
const mod = await import(process.argv.at(-1));
const loadedFrom = (pkg) =>
  Object.keys(require.cache).filter((k) => k.replaceAll("\\\\", "/").includes("/node_modules/" + pkg + "/"));
const loaded = loadedFrom("bun-pty");
console.log("PROBE " + JSON.stringify({ loaded, yaml: loadedFrom("yaml"), clis: mod.SUPPORTED_CLIS ?? null }));
process.exit(0);
`;

function bunPtyFilesAfterImporting(
  rel: string,
  cwd = home,
): { loaded: string[]; yaml: string[]; clis: string[] | null } {
  const url = pathToFileURL(path.resolve(import.meta.dirname, rel)).href;
  const r = spawnSync("bun", ["-e", probe, url], {
    encoding: "utf8",
    timeout: 60_000,
    cwd,
    // A home of its own: agent-yes.config.ts creates ~/.agent-yes.
    env: { ...process.env, HOME: home, USERPROFILE: home, AGENT_YES_NO_UPDATE: "1" },
  });
  const line = r.stdout.split("\n").find((l) => l.startsWith("PROBE "));
  if (!line) throw new Error(`no probe line for ${rel} (exit ${r.status}): ${r.stdout}${r.stderr}`);
  return JSON.parse(line.slice("PROBE ".length));
}

describe.skipIf(bun.status !== 0)("which modules load bun-pty", () => {
  // The control: the probe sees bun-pty where it is loaded.
  it("./index.ts does (it spawns the agent's PTY)", () => {
    expect(bunPtyFilesAfterImporting("./index.ts").loaded).not.toEqual([]);
  });

  it.each(["./clisConfig.ts", "./SUPPORTED_CLIS.ts", "./serve.ts", "./subcommands.ts"])(
    "%s does not",
    (rel) => {
      expect(bunPtyFilesAfterImporting(rel).loaded).toEqual([]);
    },
  );

  it("./SUPPORTED_CLIS.ts still names the CLIs of the config", () => {
    const { clis } = bunPtyFilesAfterImporting("./SUPPORTED_CLIS.ts");
    expect(clis).toContain("claude");
    expect(clis).toContain("codex");
  });

  // Loading the yaml package costs a launch more than most of what follows.
  it.each(["./subcommands.ts", "./configLoader.ts", "./configShared.ts", "./remotes.ts"])(
    "%s loads the yaml package only to read a YAML file",
    (rel) => {
      expect(bunPtyFilesAfterImporting(rel).yaml).toEqual([]);
    },
  );

  it("./SUPPORTED_CLIS.ts names the CLIs a user's YAML or JSON config adds", () => {
    const project = mkdtempSync(path.join(home, "project-"));
    writeFileSync(
      path.join(project, ".agent-yes.config.yaml"),
      "clis:\n  fromyaml:\n    binary: fromyaml\n",
    );
    const { clis, yaml } = bunPtyFilesAfterImporting("./SUPPORTED_CLIS.ts", project);
    expect(clis).toEqual(expect.arrayContaining(["claude", "fromyaml"]));
    // The control: the probe sees the yaml package where it is loaded.
    expect(yaml).not.toEqual([]);

    const other = mkdtempSync(path.join(home, "project-"));
    writeFileSync(
      path.join(other, ".agent-yes.config.json"),
      JSON.stringify({ clis: { fromjson: { binary: "fromjson" } } }),
    );
    expect(bunPtyFilesAfterImporting("./SUPPORTED_CLIS.ts", other).clis).toEqual(
      expect.arrayContaining(["claude", "fromjson"]),
    );
  });
});
