// Replay re-simulation runs here, not in the Worker: on Workers Free a request gets 10 ms of
// CPU, a Durable Object request gets 30 s (a normal game takes 0.5-2 s, a 3 h run ~12 s).
import { DurableObject } from "cloudflare:workers";
import { BUY_LIFE, USE_FREEZE, USE_GHOSTHUNT, USE_MAGNET, USE_SHIELD, USE_SPEED, USE_SURGE } from "../src/game/engine/constants";
import { decodeReplay, simulateReplay, type Replay } from "../src/game/engine/replay";

/**
 * Largest encoded replay accepted. A real 3 h run records far fewer than one input per frame; this
 * keeps a hostile body from costing seconds of JSON parsing in the Worker or the Durable Object.
 */
export const MAX_REPLAY_CHARS = 1_500_000;

/** What the run is allowed to be, known before simulating it (`worker/index.ts` submitScore). */
export interface ReplayLimits {
  /** The server seed of this game. */
  seed: number;
  /** Most frames the run can span given the wall time since the game started. */
  maxFrames: number;
  /** Bought lives and potions the player owns right now. */
  owned: { lives: number; shield: number; freeze: number; surge: number; speed: number; magnet: number; ghosthunt: number };
}

/** A rejected replay, with the same messages the Worker uses for these checks. */
export interface Rejected {
  error: string;
}

export interface Verified {
  seed: number;
  /** Frames the client says it played; the wall-time check uses it. */
  frames: number;
  boughtLives: number;
  shieldUsed: number;
  freezeUsed: number;
  surgeUsed: number;
  speedUsed: number;
  magnetUsed: number;
  ghosthuntUsed: number;
  /** Puzzle Shards picked up this game, across every level. */
  shardsCollected: number;
  score: number;
  level: number;
  /** Frame the simulation ended on. */
  frame: number;
  won: boolean;
}

const countInput = (replay: Replay, input: number) => replay.inputs.filter(([, i]) => i === input).length;

/**
 * Checks that cost nothing next to a simulation: seed, run length against wall time, input count,
 * and bought lives / potions against what the player owns. A replay that fails any of them is
 * rejected before `simulateReplay`, so a forged replay full of BUY_LIFE inputs (which keeps the
 * simulation alive up to its 3 h cap) cannot burn Durable Object CPU over and over.
 */
export function precheckReplay(replay: Replay, limits: ReplayLimits): string | null {
  if (replay.seed !== limits.seed) return "Replay is not from this game";
  if (replay.frames < 0 || replay.frames > limits.maxFrames) return "Run finished faster than real time";
  // The recorder pushes at most one input per frame.
  if (replay.inputs.length > replay.frames) return "Invalid replay";
  const owned = limits.owned;
  if (countInput(replay, BUY_LIFE) > owned.lives) return "Replay uses more bought lives than owned";
  if (countInput(replay, USE_SHIELD) > owned.shield) return "Replay uses more Ghost Shield than owned";
  if (countInput(replay, USE_FREEZE) > owned.freeze) return "Replay uses more Ghost Freeze than owned";
  if (countInput(replay, USE_SURGE) > owned.surge) return "Replay uses more Score Surge than owned";
  if (countInput(replay, USE_SPEED) > owned.speed) return "Replay uses more Speed Coffee than owned";
  if (countInput(replay, USE_MAGNET) > owned.magnet) return "Replay uses more Ghost Magnet than owned";
  if (countInput(replay, USE_GHOSTHUNT) > owned.ghosthunt) return "Replay uses more Ghost Hunt than owned";
  return null;
}

/**
 * Re-simulates an encoded replay. Null when it cannot be decoded (or is too large). With `limits`,
 * `precheckReplay` runs first and a failing replay is returned as `{ error }` without simulating.
 */
export function verifyReplay(encoded: string, limits?: ReplayLimits): Verified | Rejected | null {
  if (typeof encoded !== "string" || encoded.length > MAX_REPLAY_CHARS) return null;
  const replay = decodeReplay(encoded);
  if (!replay) return null;
  if (limits) {
    const error = precheckReplay(replay, limits);
    if (error) return { error };
  }
  const s = simulateReplay(replay);
  const count = (input: number) => countInput(replay, input);
  return {
    seed: replay.seed,
    frames: replay.frames,
    boughtLives: count(BUY_LIFE),
    shieldUsed: count(USE_SHIELD),
    freezeUsed: count(USE_FREEZE),
    surgeUsed: count(USE_SURGE),
    speedUsed: count(USE_SPEED),
    magnetUsed: count(USE_MAGNET),
    ghosthuntUsed: count(USE_GHOSTHUNT),
    shardsCollected: s.shardsCollected,
    score: s.score,
    level: s.level,
    frame: s.frame,
    won: s.won,
  };
}

export class Verifier extends DurableObject {
  verify(encoded: string, limits?: ReplayLimits) {
    return verifyReplay(encoded, limits);
  }
}
