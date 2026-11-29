CREATE TABLE {schema}.inventory_collected_field (
    inventory_kind text NOT NULL,
    inventory_id uuid NOT NULL,
    field_key text NOT NULL,
    source_kind text NOT NULL,
    source_id uuid NOT NULL,
    observed_at timestamp with time zone NOT NULL,
    observed_value jsonb,
    absent boolean NOT NULL DEFAULT false,
    updated_at timestamp with time zone NOT NULL DEFAULT now(),
    PRIMARY KEY (inventory_kind, inventory_id, field_key)
)
