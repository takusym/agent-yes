import { mkdtemp, rm } from "fs/promises";
import { tmpdir } from "os";
import path from "path";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { findRecentDuplicate, noteRecentSend } from "./composerGuard.ts";
import {
  QUOTA_STATE_TTL_MS,
  buildSendReceipt,
  clearQuotaState,
  extractResetHint,
  humanReceiptLine,
  quotaStatePath,
  readRecipientQuota,
  trackQuota,
  writeQuotaState,
} from "./quotaState.ts";

let home: string;
const prev = process.env.AGENT_YES_HOME;
beforeEach(async () => {
  home = await mkdtemp(path.join(tmpdir(), "ay-quota-"));
  process.env.AGENT_YES_HOME = home;
});
afterEach(async () => {
  if (prev === undefined) delete process.env.AGENT_YES_HOME;
  else process.env.AGENT_YES_HOME = prev;
  await rm(home, { recursive: true, force: true });
});

const PID = 1111;
const base = { messageId: "ab12cd34", pid: PID };

describe("send receipt: the four honest outcomes", () => {
  it("normal accept: recipient healthy -> accepted, no quota claim in the human line", async () => {
    await writeQuotaState(PID, { limited: false, updatedAt: Date.now() });
    const r = buildSendReceipt({ ...base, status: "accepted" }, await readRecipientQuota(PID));
    expect(r).toMatchObject({
      message_id: "ab12cd34",
      status: "accepted",
      recipient_quota: "not_limited",
      recipient_quota_limited: false,
    });
    expect(humanReceiptLine(r)).toBeNull();
  });

  it("accepted-but-limited: only a fresh recipient-published limit says so, with its own reset wording", async () => {
    const since = Date.now() - 60_000;
    await writeQuotaState(PID, {
      limited: true,
      updatedAt: Date.now(),
      since,
      resetHint: "resets 3pm",
    });
    const r = buildSendReceipt({ ...base, status: "accepted" }, await readRecipientQuota(PID));
    expect(r).toMatchObject({
      status: "accepted",
      recipient_quota: "limited",
      recipient_quota_limited: true,
      quota_since: since,
      reset_hint: "resets 3pm",
    });
    expect(humanReceiptLine(r)).toContain("发送成功：对方额度受限，等待处理");
    expect(humanReceiptLine(r)).toContain("resets 3pm");
  });

  it("no reset time is shown when the recipient printed none", async () => {
    await writeQuotaState(PID, { limited: true, updatedAt: Date.now() });
    const r = buildSendReceipt({ ...base, status: "accepted" }, await readRecipientQuota(PID));
    expect(r.reset_hint).toBeUndefined();
    expect(humanReceiptLine(r)).not.toContain("resets");
  });

  it("not received: never claims accepted or limited, even if the recipient is limited", async () => {
    await writeQuotaState(PID, { limited: true, updatedAt: Date.now() });
    const r = buildSendReceipt({ ...base, status: "not_received" }, await readRecipientQuota(PID));
    expect(r.status).toBe("not_received");
    expect(r.recipient_quota_limited).toBeUndefined();
    expect(r.next).toContain("safe to resend");
    expect(humanReceiptLine(r)).toBeNull();
  });

  it("local queue / unconfirmed writes are neither delivered nor quota-limited", async () => {
    await writeQuotaState(PID, { limited: true, updatedAt: Date.now() });
    const q = await readRecipientQuota(PID);
    for (const status of ["queued_local", "unconfirmed"] as const) {
      const r = buildSendReceipt({ ...base, status }, q);
      expect(r.status).toBe(status);
      expect(r.recipient_quota_limited).toBeUndefined();
      expect(humanReceiptLine(r)).toBeNull();
    }
  });
});

describe("recipient quota is unknown unless the recipient said so, freshly", () => {
  it("no file", async () => {
    expect(await readRecipientQuota(PID)).toEqual({ state: "unknown" });
    const r = buildSendReceipt({ ...base, status: "accepted" }, { state: "unknown" });
    expect(r.recipient_quota).toBe("unknown");
    expect(r.recipient_quota_limited).toBeUndefined();
    expect(humanReceiptLine(r)).toBeNull();
  });

  it("stale limited file from a dead wrapper is ignored", async () => {
    const now = Date.now();
    await writeQuotaState(PID, { limited: true, updatedAt: now - QUOTA_STATE_TTL_MS - 1 });
    expect(await readRecipientQuota(PID, now)).toEqual({ state: "unknown" });
  });

  it("garbage / wrong-typed file", async () => {
    const { writeFile, mkdir } = await import("fs/promises");
    await mkdir(path.dirname(quotaStatePath(PID)), { recursive: true });
    await writeFile(quotaStatePath(PID), "{not json");
    expect(await readRecipientQuota(PID)).toEqual({ state: "unknown" });
    await writeFile(quotaStatePath(PID), JSON.stringify({ limited: "yes", updatedAt: 1 }));
    expect(await readRecipientQuota(PID)).toEqual({ state: "unknown" });
  });

  it("clear removes it", async () => {
    await writeQuotaState(PID, { limited: true, updatedAt: Date.now() });
    await clearQuotaState(PID);
    expect(await readRecipientQuota(PID)).toEqual({ state: "unknown" });
  });
});

describe("recipient-side tracker", () => {
  it("never publishes 'not limited' before it has seen a limit", async () => {
    const t = await trackQuota(PID, { limited: null, wroteAt: 0 }, false, "all good");
    expect(t.limited).toBeNull();
    expect(await readRecipientQuota(PID)).toEqual({ state: "unknown" });
  });

  it("limit -> recovery publishes limited then not_limited; steady state is not rewritten", async () => {
    const t0 = 1_000_000;
    let t = await trackQuota(
      PID,
      { limited: null, wroteAt: 0 },
      true,
      "Usage limit reached · resets 5pm",
      Date.now(),
    );
    expect(await readRecipientQuota(PID)).toMatchObject({
      state: "limited",
      resetHint: "resets 5pm",
    });
    const same = await trackQuota(PID, t, true, "x", t.wroteAt + 1000);
    expect(same).toBe(t);
    t = await trackQuota(PID, t, false, "ready", Date.now());
    expect(await readRecipientQuota(PID)).toMatchObject({ state: "not_limited" });
    void t0;
  });
});

describe("retry does not double-deliver and keeps the original message id", () => {
  it("a deduped retry echoes the first send's id and status", async () => {
    await noteRecentSend(PID, "alice", "hello", "sent", Date.now(), {
      id: "ab12cd34",
      status: "accepted",
    });
    const dup = await findRecentDuplicate(PID, "alice", "hello");
    expect(dup).toMatchObject({ id: "ab12cd34", status: "accepted" });
    const r = buildSendReceipt(
      { messageId: dup!.id ?? null, pid: PID, status: dup!.status as "accepted" },
      { state: "limited", source: "recipient" },
    );
    expect(r.message_id).toBe("ab12cd34");
    expect(r.recipient_quota_limited).toBe(true);
  });
});

describe("extractResetHint", () => {
  it("quotes the banner verbatim, or nothing", () => {
    expect(extractResetHint("5-hour limit reached ∙ resets 3pm (UTC)\nmore")).toBe(
      "resets 3pm (UTC)",
    );
    expect(extractResetHint("Usage limit reached")).toBeUndefined();
  });
});
