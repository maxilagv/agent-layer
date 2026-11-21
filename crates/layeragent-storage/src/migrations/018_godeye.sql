ALTER TABLE teams ADD COLUMN godeye TEXT;
CREATE TABLE team_godeye_plans (
    id TEXT PRIMARY KEY,
    team_id TEXT NOT NULL REFERENCES teams(id),
    document TEXT NOT NULL
);
CREATE INDEX team_godeye_plans_team ON team_godeye_plans(team_id);
