CREATE TABLE work_state_revisions (
 session_id TEXT NOT NULL REFERENCES sessions(id),
 revision INTEGER NOT NULL CHECK(revision > 0),
 body TEXT NOT NULL,
 created_at INTEGER NOT NULL,
 PRIMARY KEY(session_id, revision)
);
