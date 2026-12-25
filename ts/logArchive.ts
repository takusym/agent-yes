import {
  closeSync,
  mkdirSync,
  openSync,
  writeFileSync,
  createReadStream,
  createWriteStream,
  existsSync,
  unlinkSync,
} from "node:fs";
import { open, readdir, readFile, rename, stat, unlink, writeFile } from "node:fs/promises";
import path from "node:path";
import { createGzip } from "node:zlib";
import { pipeline } from "node:stream/promises";
import { lock } from "proper-lockfile";

/** UTC millisecond stem, reserved by a permanent metadata file across runtimes. */
export function createSessionLogBase(dir: string, pid: number, startedAt = Date.now()): string {
  mkdirSync(dir, { recursive: true });
  for (let offset = 0; offset < 10_000; offset++) {
    const stamp = new Date(startedAt + offset).toISOString().replace(/[-:]/g, "").replace("T", ".");
    const base = path.join(dir, stamp);
    let fd: number;
    try {
      fd = openSync(`${base}.session.json`, "wx");
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code === "EEXIST") continue;
      throw error;
    }
    if ([".raw.log", ".raw.log.gz", ".log"].some((suffix) => existsSync(base + suffix))) {
      closeSync(fd);
      unlinkSync(`${base}.session.json`);
      continue;
    }
    try {
      writeFileSync(fd, JSON.stringify({ version: 1, pid, started_at: startedAt }));
    } finally {
      closeSync(fd);
    }
    return base;
  }
  throw new Error("Could not reserve a unique session timestamp");
}

export async function logOwner(file: string): Promise<number | null> {
  const stem = path
    .basename(file)
    .replace(/\.(?:raw\.log(?:\.gz)?|lines\.log|debug\.log|log)$/, "");
  if (/^\d+$/.test(stem)) return Number(stem);
  if (!/^\d{8}\.\d{6}\.\d{3}Z$/.test(stem)) return null;
  try {
    const record = JSON.parse(
      await readFile(path.join(path.dirname(file), `${stem}.session.json`), "utf8"),
    );
    return Number.isSafeInteger(record.pid) && record.pid > 0 ? record.pid : null;
  } catch {
    return null;
  }
}

/** Write the complete `<raw>.gz`. The raw log is only read: its caller removes it. */
async function gzipRawLog(raw: string): Promise<void> {
  const tmp = `${raw}.gz.${process.pid}.tmp`;
  await pipeline(createReadStream(raw), createGzip(), createWriteStream(tmp));
  const handle = await open(tmp, "r+");
  try {
    await handle.sync();
  } finally {
    await handle.close();
  }
  await rename(tmp, `${raw}.gz`);
}

/** Preserve all replay bytes when a final viewport cannot stand in for history. */
export async function archiveLog(
  raw: string,
  rendered: string,
  preserveRaw: boolean,
): Promise<string> {
  if (!raw.endsWith(".raw.log")) throw new Error("Not a raw session log");
  const target = raw.replace(/\.raw\.log$/, ".log");
  preserveRaw ||= !rendered.trim();
  if (preserveRaw) {
    await gzipRawLog(raw);
    rendered =
      "[Final terminal view; complete terminal replay is preserved in the sibling .raw.log.gz file.]\n\n" +
      rendered;
  }
  const tmp = `${target}.${process.pid}.tmp`;
  await writeFile(tmp, rendered);
  const handle = await open(tmp, "r+");
  try {
    await handle.sync();
  } finally {
    await handle.close();
  }
  await rename(tmp, target);
  await unlink(raw);
  return target;
}

function isProcessAlive(pid: number): boolean {
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    return (error as NodeJS.ErrnoException).code !== "ESRCH";
  }
}

/**
 * A temp file of an archive whose writer was killed: `<log>.<pid>.tmp`. A live
 * writer keeps touching its file, so an old one is abandoned even when its pid
 * now names another process. Mirrors `is_abandoned_tmp` in rs/src/log_files.rs.
 */
async function isAbandonedTmp(file: string, now: number): Promise<boolean> {
  const pid = file.match(/(?:\.raw\.log\.gz|\.log)\.(\d+)\.tmp$/)?.[1];
  if (!pid) return false;
  const minAge = isProcessAlive(Number(pid)) ? 3_600_000 : 60_000;
  const meta = await stat(file).catch(() => null);
  return meta !== null && now - meta.mtimeMs > minAge;
}

/** One workspace, no registry dependency. Missing exit records are not crashes. */
export async function compactWorkspaceLogs(
  cwd: string,
  now = Date.now(),
): Promise<{ files: number; savedBytes: number }> {
  const dir = path.resolve(cwd, ".agent-yes");
  const result = { files: 0, savedBytes: 0 };
  const entries = await readdir(dir, { withFileTypes: true }).catch(() => []);
  for (const entry of entries) {
    if (!entry.isFile()) continue;
    const raw = path.join(dir, entry.name);
    if (await isAbandonedTmp(raw, now)) {
      await unlink(raw).catch(() => {});
      continue;
    }
    if (!entry.name.endsWith(".raw.log")) continue;
    const pid = await logOwner(raw);
    if (!pid) continue;
    // A timestamp log with a rendered sibling was closed by its wrapper, so the
    // pid says nothing: it may be a wrapper that restarted its agent, or
    // another process by now. A legacy PID stem can be shared by two sessions,
    // so there the pid still decides.
    const target = raw.replace(/\.raw\.log$/, ".log");
    const closed = existsSync(target) && !/^\d+\.raw\.log$/.test(entry.name);
    if (!closed && isProcessAlive(pid)) continue;
    let release: (() => Promise<void>) | undefined;
    try {
      release = await lock(raw, { realpath: false, retries: 0 });
      const before = await stat(raw);
      if (now - before.mtimeMs < 300_000) continue;
      let rendered = target;
      if (existsSync(target)) {
        // The session did finalize and only its replay is left to compress
        // (the runner's detached helper was killed): keep its render.
        await gzipRawLog(raw);
        await unlink(raw);
      } else {
        rendered = await archiveLog(raw, "Exit details unavailable (orphaned log).\n", true);
      }
      const { readGlobalPids, updateGlobalPidStatus } = await import("./globalPidIndex.ts");
      const records = await readGlobalPids();
      for (const record of records) {
        if (record.log_file === raw)
          await updateGlobalPidStatus(record.pid, { log_file: rendered });
      }
      result.files++;
      result.savedBytes +=
        before.size - (await stat(`${raw}.gz`)).size - (await stat(rendered)).size;
    } catch {
      /* Best effort: unfinished archives leave the raw file available. */
    } finally {
      await release?.();
    }
  }
  return result;
}
