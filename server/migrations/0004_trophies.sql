-- Trophies from online 1 vs 1 (content.json "trophies": win +30, loss -20, draw 0).
-- Only finished online matches change them (routes::record_online_match); never below 0.
ALTER TABLE profiles ADD COLUMN trophies integer NOT NULL DEFAULT 0 CHECK (trophies >= 0);
