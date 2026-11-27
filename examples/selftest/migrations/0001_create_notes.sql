-- Rows the page writes under its run prefix (`run`), removed at the end.
CREATE TABLE notes (
  id INTEGER PRIMARY KEY,
  run TEXT NOT NULL,
  body TEXT NOT NULL,
  n INTEGER,
  pic BLOB
);
CREATE INDEX notes_run ON notes (run);
