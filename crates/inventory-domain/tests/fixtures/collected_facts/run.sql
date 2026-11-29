CREATE TABLE {schema}.playbook_run (
    id uuid PRIMARY KEY,
    run_group_id uuid NOT NULL,
    status text NOT NULL DEFAULT 'running',
    finished_at timestamptz,
    target_kind text NOT NULL,
    target_id uuid NOT NULL,
    source_kind text NOT NULL,
    source_id uuid NOT NULL,
    hostname text NOT NULL DEFAULT 'host'
)
