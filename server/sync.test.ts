import assert from "node:assert/strict";
import { test } from "node:test";

import type { Pool } from "mysql2/promise";

import type { Espn, GameSummary } from "./espn.ts";
import { syncGames } from "./sync.ts";

/** A database with no stored games that accepts every statement. */
const pool = { execute: async () => [[]] } as unknown as Pool;

/** ESPN listing games 1 to `games` in the current regular season; `summary` answers for each. */
function espn(games: number, summary: (id: string) => GameSummary): Espn {
  const ids = Array.from({ length: games }, (_, i) => ({ id: String(i + 1), note: null }));
  return {
    schedule: async (_slug: string, year: number | null) => ({
      seasonYear: 2027,
      completedGames: year === null ? ids : [],
    }),
    gameSummary: async (id: string) => summary(id),
  } as unknown as Espn;
}

/** A game the sync reads and then leaves alone. */
const unfinished = { completed: false } as GameSummary;

test("a game that can't be read doesn't keep the games after it out", async () => {
  const asked: string[] = [];
  const lines: string[] = [];
  const result = await syncGames(
    pool,
    espn(4, (id) => {
      asked.push(id);
      if (id === "2") throw new Error("summary.boxscore: bad\n\u001b[2Jshape");
      return unfinished;
    }),
    (line) => lines.push(line),
  );
  assert.deepEqual(asked, ["1", "2", "3", "4"]);
  assert.deepEqual(result, { completed: 4, added: 0, updated: 0, failed: 1 });
  assert.deepEqual(
    lines.filter((line) => line.startsWith("Failed")),
    ["Failed game 2: summary.boxscore: bad  [2Jshape"],
  );
});

test("a sync gives up when several games fail", async () => {
  const asked: string[] = [];
  const failing = espn(6, (id) => {
    asked.push(id);
    throw new Error(`no answer for ${id}`);
  });
  await assert.rejects(
    syncGames(pool, failing, () => {}),
    /no answer for 3/,
  );
  assert.deepEqual(asked, ["1", "2", "3"]);
});
