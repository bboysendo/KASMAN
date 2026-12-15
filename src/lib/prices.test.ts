import { expect, it } from "vitest";
import { PAYOUT_PERCENT, PRIZE_SPLIT, payoutSompi, prizeSplit, rarityOf } from "./prices";

it("maps token ids to rarity ranges 50/30/15/5 %", () => {
  const r = (id: number | null) => rarityOf(id).id;
  expect([null, 1, 175, 176, 280, 281, 325, 326, 350].map(r)).toEqual([
    "none", "common", "common", "rare", "rare", "epic", "epic", "legendary", "legendary",
  ]);
});

it("splits a pool exactly like KasmanPool v2: 45/27/18, the treasury keeps the rest", () => {
  // Same percentages the display table promises: 50/30/20 of the 90 % left after 10 %.
  expect(PAYOUT_PERCENT).toEqual([PRIZE_SPLIT.first, PRIZE_SPLIT.second, PRIZE_SPLIT.third].map((s) => Math.round(s * (1 - PRIZE_SPLIT.treasuryShare) * 100)));
  // 301 KAS + 7 sompi (contracts/tool `payout_pays_45_27_18_and_the_treasury_keeps_the_rest`): rounding goes to the treasury.
  const total = 30_100_000_007n;
  const s = payoutSompi(total);
  expect(s).toEqual({ first: 13_545_000_003n, second: 8_127_000_001n, third: 5_418_000_001n, treasury: 3_010_000_002n });
  expect(s.first + s.second + s.third + s.treasury).toBe(total);
  expect(s.treasury * 10n >= total).toBe(true);
  expect(prizeSplit(100)).toEqual({ first: 45, second: 27, third: 18, treasury: 10 });
});
