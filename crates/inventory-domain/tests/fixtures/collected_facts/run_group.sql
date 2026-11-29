CREATE TABLE {schema}.playbook_run_group (
    id uuid PRIMARY KEY,
    status text NOT NULL DEFAULT 'running',
    finished_at timestamptz,
    event_sequence_counter bigint NOT NULL DEFAULT 0,
    updated_at timestamptz NOT NULL DEFAULT now(),
    requested_by_user_id uuid,
    launch_spec jsonb
)
