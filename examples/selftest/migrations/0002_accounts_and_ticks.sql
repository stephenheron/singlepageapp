-- A CHECK constraint the page trips on purpose, and a foreign key.
CREATE TABLE accounts (run TEXT NOT NULL, name TEXT NOT NULL, bal INTEGER NOT NULL CHECK (bal >= 0), PRIMARY KEY (run, name));
CREATE TABLE entries (id INTEGER PRIMARY KEY, run TEXT NOT NULL, name TEXT NOT NULL, FOREIGN KEY (run, name) REFERENCES accounts (run, name));
-- One row per cron job, updated by every run.
CREATE TABLE ticks (job TEXT PRIMARY KEY, runs INTEGER NOT NULL, at INTEGER NOT NULL);
