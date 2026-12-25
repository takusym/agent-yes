import { mkdir, mkdtemp, rm, utimes, writeFile } from "fs/promises";
import { tmpdir } from "os";
import path from "path";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { isUserTyping, lastStdinAt } from "./subcommands.ts";
import {
  inputActivityFile,
  lastInputAt,
  newestInputAt,
  touchInputActivity,
} from "./stdinActivity.ts";

describe("touchInputActivity", () => {
  let home = "";
  let prev: string | undefined;
  beforeEach(async () => {
    prev = process.env.AGENT_YES_HOME;
    home = await mkdtemp(path.join(tmpdir(), "ay-input-activity-"));
    process.env.AGENT_YES_HOME = home;
  });
  afterEach(async () => {
    if (prev === undefined) delete process.env.AGENT_YES_HOME;
    else process.env.AGENT_YES_HOME = prev;
    await rm(home, { recursive: true, force: true });
  });

  it("stamps activity/<pid>.input, never the human .stdin marker", async () => {
    await touchInputActivity(1111);
    expect(inputActivityFile(1111)).toBe(path.join(home, "activity", "1111.input"));
    expect(await lastInputAt(1111)).toBeGreaterThan(0);
    expect(await lastStdinAt(1111)).toBeNull();
    expect(await isUserTyping(1111)).toBe(false);
  });

  it("last_stdin_at takes the newest of .stdin and .input without marking the user as typing", async () => {
    await touchInputActivity(2222, 5_000);
    const inputAt = await lastInputAt(2222);
    const stdinAt = await lastStdinAt(2222);
    expect(stdinAt).toBeNull();
    expect(newestInputAt(stdinAt, inputAt)).toBe(5_000);
    expect(await isUserTyping(2222)).toBe(false);
    expect(newestInputAt(9_000, 5_000)).toBe(9_000);
    expect(newestInputAt(1_000, 5_000)).toBe(5_000);
    expect(newestInputAt(null, null)).toBeNull();
  });

  // The runner truncates the marker and then writes it. A reader that lands in
  // between must not conclude "not typing", or `ay send` pastes into the user's line.
  it("reads an empty .stdin marker as a keystroke at its mtime", async () => {
    const marker = path.join(home, "activity", "3333.stdin");
    await mkdir(path.dirname(marker), { recursive: true });
    await writeFile(marker, "");
    expect(await isUserTyping(3333)).toBe(true);
    // Left behind empty by a crash: old, so nobody is typing.
    const old = new Date(Date.now() - 60_000);
    await utimes(marker, old, old);
    expect(await isUserTyping(3333)).toBe(false);
  });
});
