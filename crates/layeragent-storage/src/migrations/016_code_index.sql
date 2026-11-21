CREATE TABLE code_indexes (
 principal TEXT NOT NULL,
 workspace TEXT NOT NULL,
 body TEXT NOT NULL,
 PRIMARY KEY(principal, workspace)
);
