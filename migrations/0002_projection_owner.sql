-- Who shared the entry: "gm" (a GM-run PNJ) or "player". Mirrors Alembic 0002.
ALTER TABLE projections ADD COLUMN owner VARCHAR(8) DEFAULT 'player' NOT NULL;
