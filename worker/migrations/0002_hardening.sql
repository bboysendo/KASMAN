-- Migration for production D1 (database "kasman"). Additive only: no DROP, no data rewrites.
-- Run ONCE against the remote database, BEFORE `wrangler deploy` of the Worker that uses it:
--   pnpm exec wrangler d1 execute kasman --remote --file worker/migrations/0002_hardening.sql
--
-- D1 has no "ADD COLUMN IF NOT EXISTS". If `attempts` already exists, the ALTER fails with
-- "duplicate column name" and D1 stops there; comment it out and run the file again. Check first:
--   pnpm exec wrangler d1 execute kasman --remote --command "PRAGMA table_info(games);"

-- 1. Games: /api/score verification attempts (capped in worker/index.ts, MAX_SUBMIT_ATTEMPTS).
ALTER TABLE games ADD COLUMN attempts INTEGER NOT NULL DEFAULT 0;

-- 2. Indexes for the daily cleanup cron (worker/index.ts cleanup). Idempotent.
CREATE INDEX IF NOT EXISTS nonces_created ON nonces (created_at);
CREATE INDEX IF NOT EXISTS sessions_created ON sessions (created_at);
CREATE INDEX IF NOT EXISTS orders_unpaid_created ON orders (created_at) WHERE paid_at IS NULL;
