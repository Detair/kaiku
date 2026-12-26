/**
 * Which `voice_join` a server answer belongs to.
 *
 * The server answers every `voice_join` exactly once, on the socket that
 * carried it and in the order the joins were sent: with the room state (the
 * seat is there) or with a `voice_error`. A `voice_error` names no channel
 * and no session, so this keeps the joins that are still unanswered, oldest
 * first; an answer always belongs to the oldest one it can be for. That way
 * the late refusal of a join that was left meanwhile is never taken for the
 * refusal of a newer one, and the same codes answering something else (a
 * share or camera start) find no open join.
 */

import type { VoiceSessionHandle } from "./voiceSession";

/** The final answers to a join: trying again changes nothing. */
const FINAL_CODES = ["CHANNEL_FULL", "UNAUTHORIZED", "JOIN_REFUSED", "CHANNEL_NOT_FOUND"] as const;

/** Why the server refused the seat for good. */
export type JoinRefusal = (typeof FINAL_CODES)[number];

/**
 * Answers to a join that a later attempt may not get. Codes that can also
 * answer an offer or a candidate of a seated session (`WEBRTC_ERROR`,
 * `ROOM_NOT_FOUND`) are not listed: taking such an error for the answer to
 * a join would hand that join's real answer to the join after it.
 */
const TEMPORARY_CODES: readonly string[] = ["RATE_LIMITED", "INTERNAL_ERROR", "DATABASE_ERROR"];

function isJoinRefusal(code: string): code is JoinRefusal {
  return (FINAL_CODES as readonly string[]).includes(code);
}

/** The joins of this window the server still owes an answer. */
export class OpenJoins {
  private open: VoiceSessionHandle[] = [];

  /** The `voice_join` of `session` went out. */
  sent(session: VoiceSessionHandle): void {
    this.open.push(session);
  }

  /** The room state of `channelId` arrived: the oldest join of that channel has its seat. */
  seated(channelId: string): void {
    this.answeredThrough(this.open.findIndex((s) => s.channelId === channelId));
  }

  /** The media of `session` is connected, which takes a seat. */
  connected(session: VoiceSessionHandle): void {
    this.answeredThrough(this.open.findIndex((s) => s.token === session.token));
  }

  /**
   * A `voice_error` arrived. Returns the join it refuses for good, or null
   * if it is temporary or no answer to a join.
   */
  refused(code: string, message: string): { session: VoiceSessionHandle; code: JoinRefusal } | null {
    if (isJoinRefusal(code)) {
      const session = this.open.shift();
      return session ? { session, code } : null;
    }
    // The rate limit names the request it is about.
    if (TEMPORARY_CODES.includes(code) && !/voice_stats|media_start/.test(message)) {
      this.open.shift();
    }
    return null;
  }

  /** The socket is gone, and with it every answer it still owed. */
  clear(): void {
    this.open = [];
  }

  /** The answers come in order: with this join, every older one is settled. */
  private answeredThrough(index: number): void {
    this.open.splice(0, index + 1);
  }
}
