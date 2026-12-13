-- Display names (names.rs): shown to opponents instead of the login. name_key is what
-- uniqueness is checked on (lowercase, lookalikes folded, separators dropped), made by
-- names::key. renamed_at: the player's last change; NULL = still the name they were given.
ALTER TABLE players
    ADD COLUMN name       text,
    ADD COLUMN name_key   text,
    ADD COLUMN renamed_at timestamptz;

-- Accounts made before names get "Player 100001" and up, in random order (so the number
-- says nothing about when the account was made). Its key is names::key of that name.
UPDATE players p
SET name = 'Player ' || r.n, name_key = 'player' || r.n
FROM (SELECT id, 100000 + row_number() OVER (ORDER BY random()) AS n FROM players) r
WHERE p.id = r.id;

ALTER TABLE players
    ALTER COLUMN name SET NOT NULL,
    ALTER COLUMN name_key SET NOT NULL;
CREATE UNIQUE INDEX players_name_key ON players (name_key);
