// Recipient-side quota state + the `ay send` delivery receipt built from it.
//
// WHO WRITES WHAT. Only the recipient's own agent-yes wrapper knows whether its
// CLI is usage/quota-limited (it sees the CLI's screen). It publishes that fact to
// `<agent-yes home>/quota/<pid>.json`, refreshed while it holds and cleared when
// the CLI recovers. The sender merely READS it. A sender never infers "limited"
// from a timeout, an unread message or its own queue write.
//
// THREE QUOTA STATES, never conflated:
//   limited      the recipient wrote a fresh `limited: true`
//   not_limited  the recipient wrote a fresh `limited: false` (it recovered)
//   unknown      no file, an unreadable file, or one older than QUOTA_STATE_TTL_MS
//                (a crashed wrapper must not leave a stale "limited" behind)

import { rmSync } from "node:fs";
import { mkdir, readFile, rename, rm, writeFile } from "node:fs/promises";
import { randomBytes } from "node:crypto";
import path from "node:path";
import { agentYesHome } from "./agentYesHome.ts";

/** A state older than this is not trusted; the wrapper refreshes well inside it. */
export const QUOTA_STATE_TTL_MS = 5 * 60_000;

export interface QuotaFile {
  limited: boolean;
  /** When the recipient wrote this (ms). Freshness is judged on it. */
  updatedAt: number;
  /** When the current limited spell was first seen (ms). */
  since?: number;
  /** Verbatim reset wording the CLI printed ("resets 3pm"). Absent when it printed none. */
  resetHint?: string;
}

export type RecipientQuota =
  | { state: "limited"; since?: number; resetHint?: string; source: "recipient" }
  | { state: "not_limited"; source: "recipient" }
  | { state: "unknown" };

export function quotaStatePath(pid: number): string {
  return path.join(agentYesHome(), "quota", `${pid}.json`);
}

/** Recipient side: publish the current state atomically. */
export async function writeQuotaState(pid: number, q: QuotaFile): Promise<void> {
  const file = quotaStatePath(pid);
  await mkdir(path.dirname(file), { recursive: true, mode: 0o700 });
  const tmp = `${file}.${randomBytes(4).toString("hex")}.tmp`;
  await writeFile(tmp, JSON.stringify(q), { mode: 0o600 });
  await rename(tmp, file);
}

/** Recipient side: forget the state on exit so a dead pid never reads as limited. */
export async function clearQuotaState(pid: number): Promise<void> {
  await rm(quotaStatePath(pid), { force: true }).catch(() => {});
}

/** Exit-hook variant: process 'exit' handlers cannot await. */
export function clearQuotaStateSync(pid: number): void {
  try {
    rmSync(quotaStatePath(pid), { force: true });
  } catch {}
}

/**
 * Recipient side: fold one observed screen into the published state. `limited` is
 * whether the CLI's usage-limit banner is on screen. Writes on a change and as a
 * refresh before the TTL lapses; otherwise a no-op. Returns the new tracker.
 */
export interface QuotaTracker {
  limited: boolean | null;
  since?: number;
  wroteAt: number;
}
export async function trackQuota(
  pid: number,
  t: QuotaTracker,
  limited: boolean,
  screen: string,
  now = Date.now(),
): Promise<QuotaTracker> {
  const changed = t.limited !== limited;
  if (!changed && now - t.wroteAt < QUOTA_STATE_TTL_MS / 3) return t;
  // Never publish "not limited" before we have ever seen a limit: that would claim a
  // verified-healthy recipient the wrapper never checked.
  if (!limited && t.limited === null) return t;
  const since = limited ? (t.limited ? (t.since ?? now) : now) : undefined;
  const hint = limited ? extractResetHint(screen) : undefined;
  await writeQuotaState(pid, {
    limited,
    updatedAt: now,
    ...(since !== undefined ? { since } : {}),
    ...(hint ? { resetHint: hint } : {}),
  }).catch(() => {});
  return { limited, since, wroteAt: now };
}

/** Pull a short, verbatim reset phrase off a limit banner — or nothing. */
export function extractResetHint(screen: string): string | undefined {
  const m = /\b(resets?\b[^\n\r]{0,60})/i.exec(screen);
  return m?.[1]?.trim().replace(/\s+/g, " ").slice(0, 80);
}

/** Sender side: read the recipient's published state. Anything doubtful is `unknown`. */
export async function readRecipientQuota(pid: number, now = Date.now()): Promise<RecipientQuota> {
  let q: Partial<QuotaFile>;
  try {
    q = JSON.parse(await readFile(quotaStatePath(pid), "utf-8"));
  } catch {
    return { state: "unknown" };
  }
  if (typeof q?.limited !== "boolean" || typeof q.updatedAt !== "number")
    return { state: "unknown" };
  if (now - q.updatedAt > QUOTA_STATE_TTL_MS || q.updatedAt - now > QUOTA_STATE_TTL_MS)
    return { state: "unknown" };
  if (!q.limited) return { state: "not_limited", source: "recipient" };
  return {
    state: "limited",
    source: "recipient",
    ...(typeof q.since === "number" ? { since: q.since } : {}),
    ...(typeof q.resetHint === "string" && q.resetHint ? { resetHint: q.resetHint } : {}),
  };
}

// ---------------------------------------------------------------------------
// The receipt
// ---------------------------------------------------------------------------

/**
 * What the SENDER can honestly say about the message:
 *   accepted      the recipient's CLI took it (submit confirmed, or it is in the CLI's
 *                 own queue). Nothing weaker earns this word.
 *   queued_local  parked in the sender-side queue, waiting for a clear input box. Not
 *                 delivered; says nothing about the recipient's quota.
 *   not_received  nothing reached the recipient (unreachable, duplicate-guarded send
 *                 that never landed).
 *   unconfirmed   bytes may be in the recipient's input but nothing confirms it acted.
 */
export type DeliveryStatus = "accepted" | "queued_local" | "not_received" | "unconfirmed";

export interface SendReceipt {
  /** The `<ay-msg …>` nonce — the original message id; stable across a deduped retry. */
  message_id: string | null;
  to_pid: number;
  status: DeliveryStatus;
  /** Present only with status=accepted AND a fresh recipient-published limit. */
  recipient_quota_limited?: boolean;
  recipient_quota: RecipientQuota["state"];
  quota_since?: number;
  /** Verbatim from the recipient's banner; never computed or guessed. */
  reset_hint?: string;
  /** Next step for the sender, only where one is known. */
  next?: string;
}

export function buildSendReceipt(
  o: {
    messageId: string | null;
    pid: number;
    status: DeliveryStatus;
  },
  quota: RecipientQuota,
): SendReceipt {
  const r: SendReceipt = {
    message_id: o.messageId,
    to_pid: o.pid,
    status: o.status,
    recipient_quota: quota.state,
  };
  // A limited recipient only matters for a message it actually took.
  if (o.status === "accepted" && quota.state === "limited") {
    r.recipient_quota_limited = true;
    if (quota.since !== undefined) r.quota_since = quota.since;
    if (quota.resetHint) r.reset_hint = quota.resetHint;
    r.next = "do not resend; it will be processed after the quota resets";
  } else if (o.status === "accepted" && quota.state === "not_limited") {
    r.recipient_quota_limited = false;
  }
  if (o.status === "not_received") r.next = "not delivered; safe to resend";
  return r;
}

/** One human line for stderr; null when the plain legacy output already says enough. */
export function humanReceiptLine(r: SendReceipt): string | null {
  if (r.status === "accepted" && r.recipient_quota_limited) {
    return (
      `发送成功：对方额度受限，等待处理 (accepted by pid ${r.to_pid}; recipient quota-limited` +
      (r.reset_hint ? `; ${r.reset_hint}` : "") +
      `). Do not resend.`
    );
  }
  return null;
}
