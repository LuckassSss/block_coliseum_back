-- Deck presets: a player keeps PRESETS (3) decks and plays the active one.
-- `deck` stays and always holds the active preset, so it reads the same as before.
-- A profile from before presets has decks '[]': the server fills every preset with
-- `deck` when it loads it (Profile::stored_decks).
ALTER TABLE profiles
    ADD COLUMN decks       jsonb NOT NULL DEFAULT '[]',  -- [[look per shape], ...]
    ADD COLUMN active_deck smallint NOT NULL DEFAULT 0 CHECK (active_deck >= 0);
