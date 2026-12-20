-- 0x · Step 3 "Hardened Surface" (directive 0X-EXEC-STEP-3-70PCT)
--
-- scanner_state gains the observed chain tip so the API can report an honest
-- block lag (tip_block − last_scanned_block) to the Founder Flight Deck
-- without the HTTP process ever touching the RPC transport. The worker writes
-- it every tick (3 s cadence) — the cursor write doubles as the worker's
-- durable heartbeat, which /api/admin/stats ages into a health verdict.

ALTER TABLE scanner_state ADD COLUMN tip_block INTEGER NOT NULL DEFAULT 0;
