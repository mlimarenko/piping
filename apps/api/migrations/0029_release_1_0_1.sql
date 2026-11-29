-- Piping.App 1.0.1
SET TRANSACTION ISOLATION LEVEL READ COMMITTED;


-- Selector UUIDs are owned rows. Their selected-IP pairs remain part of the
-- selector's versioned state; existing rows acquire no creation provenance.
ALTER TABLE public.sync_inventory_ownership
    DROP CONSTRAINT sync_inventory_ownership_unit_kind_check,
    DROP CONSTRAINT sync_inventory_ownership_member_check,
    DROP CONSTRAINT sync_inventory_ownership_digest_version_check,
    ADD CONSTRAINT sync_inventory_ownership_unit_kind_check
        CHECK (unit_kind IN ('record', 'tag_membership', 'junction_member',
                             'cable_attachment', 'selector_row')),
    ADD CONSTRAINT sync_inventory_ownership_member_check
        CHECK (CASE unit_kind
            WHEN 'record' THEN member_id = '00000000-0000-0000-0000-000000000000'::uuid AND member_token = ''
            WHEN 'selector_row' THEN member_id = '00000000-0000-0000-0000-000000000000'::uuid
                                     AND member_token = '' AND native_table = 'inventory_dataflow_selector'
            WHEN 'tag_membership' THEN member_id <> '00000000-0000-0000-0000-000000000000'::uuid AND member_token = ''
            WHEN 'junction_member' THEN member_id <> '00000000-0000-0000-0000-000000000000'::uuid AND member_token = ''
            WHEN 'cable_attachment' THEN member_id <> '00000000-0000-0000-0000-000000000000'::uuid AND member_token IN ('A', 'B')
        END),
    ADD CONSTRAINT sync_inventory_ownership_digest_version_check
        CHECK (last_applied_digest_version IN (1, 2));

ALTER TABLE public.sync_inventory_absence
    DROP CONSTRAINT sync_inventory_absence_unit_kind_check,
    DROP CONSTRAINT sync_inventory_absence_member_check,
    ADD CONSTRAINT sync_inventory_absence_unit_kind_check
        CHECK (unit_kind IN ('record', 'tag_membership', 'junction_member',
                             'cable_attachment', 'selector_row')),
    ADD CONSTRAINT sync_inventory_absence_member_check
        CHECK (CASE unit_kind
            WHEN 'record' THEN member_id = '00000000-0000-0000-0000-000000000000'::uuid AND member_token = ''
            WHEN 'selector_row' THEN member_id = '00000000-0000-0000-0000-000000000000'::uuid
                                     AND member_token = '' AND native_table = 'inventory_dataflow_selector'
            WHEN 'tag_membership' THEN member_id <> '00000000-0000-0000-0000-000000000000'::uuid AND member_token = ''
            WHEN 'junction_member' THEN member_id <> '00000000-0000-0000-0000-000000000000'::uuid AND member_token = ''
            WHEN 'cable_attachment' THEN member_id <> '00000000-0000-0000-0000-000000000000'::uuid AND member_token IN ('A', 'B')
        END);

-- Child edits invalidate the parent proof even if a local writer restores the
-- same final selector set. The existing lifecycle ledger remains the owner.
CREATE FUNCTION public.sync_native_selector_track_owner() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP <> 'INSERT' THEN
        IF OLD.dataflow_id IS NOT NULL THEN
            PERFORM public.sync_native_unit_bump('inventory_dataflow', OLD.dataflow_id::text, 'updated');
        ELSE
            PERFORM public.sync_native_unit_bump('inventory_address_group', OLD.group_id::text, 'updated');
        END IF;
    END IF;
    IF TG_OP <> 'DELETE' THEN
        IF NEW.dataflow_id IS NOT NULL THEN
            PERFORM public.sync_native_unit_bump('inventory_dataflow', NEW.dataflow_id::text, 'updated');
        ELSE
            PERFORM public.sync_native_unit_bump('inventory_address_group', NEW.group_id::text, 'updated');
        END IF;
    END IF;
    RETURN NULL;
END
$$;

CREATE TRIGGER sync_selector_owner_lifecycle
    AFTER INSERT OR UPDATE OR DELETE ON public.inventory_dataflow_selector
    FOR EACH ROW EXECUTE FUNCTION public.sync_native_selector_track_owner();

CREATE FUNCTION public.sync_native_selector_ip_track_owner() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE selector_ids uuid[]; selector_id uuid; parent record;
BEGIN
    IF TG_OP = 'INSERT' THEN
        selector_ids := ARRAY[NEW.selector_id];
    ELSIF TG_OP = 'DELETE' THEN
        selector_ids := ARRAY[OLD.selector_id];
    ELSE
        selector_ids := ARRAY[OLD.selector_id, NEW.selector_id];
    END IF;
    FOREACH selector_id IN ARRAY selector_ids LOOP
        PERFORM public.sync_native_unit_bump('inventory_dataflow_selector', selector_id::text, 'updated');
        SELECT dataflow_id, group_id INTO parent
        FROM public.inventory_dataflow_selector s WHERE s.id = selector_id;
        IF FOUND THEN
            IF parent.dataflow_id IS NOT NULL THEN
                PERFORM public.sync_native_unit_bump('inventory_dataflow', parent.dataflow_id::text, 'updated');
            ELSE
                PERFORM public.sync_native_unit_bump('inventory_address_group', parent.group_id::text, 'updated');
            END IF;
        END IF;
    END LOOP;
    RETURN NULL;
END
$$;

CREATE TRIGGER sync_selector_ip_owner_lifecycle
    AFTER INSERT OR UPDATE OR DELETE ON public.inventory_dataflow_selector_ip
    FOR EACH ROW EXECUTE FUNCTION public.sync_native_selector_ip_track_owner();


INSERT INTO inventory_content_type (app_label, model) VALUES
    ('circuits', 'provider'),
    ('circuits', 'provideraccount'),
    ('circuits', 'providernetwork')
ON CONFLICT (app_label, model) DO NOTHING;


INSERT INTO inventory_content_type (app_label, model)
VALUES ('ipam', 'vlangroup')
ON CONFLICT (app_label, model) DO NOTHING;


CREATE TABLE public.dcim_sitetype (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    name text NOT NULL UNIQUE CHECK (length(btrim(name)) > 0),
    slug text NOT NULL UNIQUE CHECK (length(btrim(slug)) > 0),
    description text NOT NULL DEFAULT '',
    custom_field_data jsonb NOT NULL DEFAULT '{}'::jsonb
);

ALTER TABLE public.dcim_site
    ADD COLUMN site_type_id uuid REFERENCES public.dcim_sitetype(id) ON DELETE RESTRICT;

INSERT INTO public.inventory_content_type (app_label, model)
VALUES ('dcim', 'sitetype')
ON CONFLICT (app_label, model) DO NOTHING;

CREATE TABLE public.custom_field_site_type_selector (
    custom_field_id uuid NOT NULL REFERENCES public.custom_field(id) ON DELETE CASCADE,
    site_type_id uuid NOT NULL REFERENCES public.dcim_sitetype(id) ON DELETE RESTRICT,
    PRIMARY KEY (custom_field_id, site_type_id)
);

CREATE TABLE public.custom_field_device_role_selector (
    custom_field_id uuid NOT NULL REFERENCES public.custom_field(id) ON DELETE CASCADE,
    device_role_id uuid NOT NULL REFERENCES public.dcim_devicerole(id) ON DELETE RESTRICT,
    PRIMARY KEY (custom_field_id, device_role_id)
);

CREATE TABLE public.custom_field_device_type_selector (
    custom_field_id uuid NOT NULL REFERENCES public.custom_field(id) ON DELETE CASCADE,
    device_type_id uuid NOT NULL REFERENCES public.dcim_devicetype(id) ON DELETE RESTRICT,
    PRIMARY KEY (custom_field_id, device_type_id)
);

CREATE TRIGGER sync_unit_lifecycle
    AFTER INSERT OR UPDATE OR DELETE ON public.dcim_sitetype
    FOR EACH ROW EXECUTE FUNCTION public.sync_native_unit_track_row();


INSERT INTO public.inventory_content_type (app_label, model)
VALUES ('dcim', 'devicerole'), ('dcim', 'devicetype')
ON CONFLICT (app_label, model) DO NOTHING;


CREATE TABLE playbook_catalog_instance_seed (
    slug text PRIMARY KEY,
    target_set_id uuid NOT NULL UNIQUE,
    schedule_id uuid NOT NULL UNIQUE
);


-- Migration 0032 added a nullable Site field without changing row lifecycle.
-- Translate only intact v1 proofs; never mint, revive or rebind ownership.
-- The framing and junction catalogue mirror record_state and UnitDigest in
-- contexts/sync/infrastructure/persistence/local_inventory_target/ownership.rs
-- and contexts/sync/domain/ownership.rs. This is a one-time migration, not a
-- second runtime digest implementation.
DO $$
DECLARE
    junction record;
    claim record;
    member_text text;
    history_text text;
    part text;
    old_bytes bytea;
    new_bytes bytea;
    suffix bytea;
BEGIN
    -- Match the writer's native-before-ledger lock order. These table locks also
    -- exclude inserts and deletes, including lifecycle history phantoms.
    LOCK TABLE public.dcim_site IN SHARE ROW EXCLUSIVE MODE;
    FOR junction IN
        SELECT DISTINCT j.table_name, a.attname::text AS local_column,
               CASE WHEN a.attname=j.first_column THEN j.second_column ELSE j.first_column END AS remote_column
        FROM public.sync_native_junction_tables() j
        JOIN pg_class c ON c.relname=j.table_name
        JOIN pg_namespace n ON n.oid=c.relnamespace AND n.nspname='public'
        JOIN pg_constraint fk ON fk.conrelid=c.oid AND fk.contype='f' AND array_length(fk.conkey,1)=1
        JOIN pg_attribute a ON a.attrelid=c.oid AND a.attnum=fk.conkey[1]
                           AND a.attname IN (j.first_column,j.second_column)
        JOIN pg_class target ON target.oid=fk.confrelid
        JOIN pg_namespace target_ns ON target_ns.oid=target.relnamespace AND target_ns.nspname='public'
        WHERE target.relname='dcim_site'
        ORDER BY 1,2,3
    LOOP
        EXECUTE format('LOCK TABLE public.%I IN SHARE ROW EXCLUSIVE MODE', junction.table_name);
    END LOOP;
    LOCK TABLE public.sync_inventory_ownership, public.sync_native_unit_lifecycle IN SHARE ROW EXCLUSIVE MODE;

    -- A missing/disabled lifecycle trigger makes record_state unproven.
    IF NOT EXISTS (
        SELECT 1 FROM public.sync_native_row_tables() r
        JOIN pg_class c ON c.relname=r.table_name
        JOIN pg_namespace n ON n.oid=c.relnamespace AND n.nspname='public'
        JOIN pg_trigger t ON t.tgrelid=c.oid
        WHERE r.table_name='dcim_site' AND t.tgname='sync_unit_lifecycle'
          AND t.tgenabled IN ('O','A') AND t.tgfoid='public.sync_native_unit_track_row()'::regprocedure
    ) THEN
        RETURN;
    END IF;

    FOR claim IN
        SELECT o.id, o.native_id, o.last_applied_digest,
               to_jsonb(s)::text AS new_row, (to_jsonb(s)-'site_type_id')::text AS old_row
        FROM public.sync_inventory_ownership o
        JOIN public.dcim_site s ON s.id=o.native_id
        JOIN public.sync_native_unit_lifecycle l ON l.native_table='dcim_site' AND l.native_unit_key=s.id::text
        WHERE o.unit_kind='record' AND o.native_table='dcim_site' AND o.state='active'
          AND o.last_applied_digest_version=1 AND s.site_type_id IS NULL
          AND l.generation=o.last_applied_lifecycle_generation
    LOOP
        old_bytes := int8send(octet_length(convert_to(claim.old_row, 'UTF8'))::bigint) || convert_to(claim.old_row, 'UTF8');
        new_bytes := int8send(octet_length(convert_to(claim.new_row, 'UTF8'))::bigint) || convert_to(claim.new_row, 'UTF8');
        suffix := ''::bytea;
        FOR junction IN
            SELECT DISTINCT j.table_name, a.attname::text AS local_column,
                   CASE WHEN a.attname=j.first_column THEN j.second_column ELSE j.first_column END AS remote_column,
                   EXISTS (SELECT 1 FROM pg_trigger t WHERE t.tgrelid=c.oid AND t.tgname='sync_unit_lifecycle'
                           AND t.tgenabled IN ('O','A') AND t.tgfoid='public.sync_native_unit_track_junction()'::regprocedure) AS covered
            FROM public.sync_native_junction_tables() j
            JOIN pg_class c ON c.relname=j.table_name
            JOIN pg_namespace n ON n.oid=c.relnamespace AND n.nspname='public'
            JOIN pg_constraint fk ON fk.conrelid=c.oid AND fk.contype='f' AND array_length(fk.conkey,1)=1
            JOIN pg_attribute a ON a.attrelid=c.oid AND a.attnum=fk.conkey[1]
                               AND a.attname IN (j.first_column,j.second_column)
            JOIN pg_class target ON target.oid=fk.confrelid
            JOIN pg_namespace target_ns ON target_ns.oid=target.relnamespace AND target_ns.nspname='public'
            WHERE target.relname='dcim_site'
            ORDER BY 1,2,3
        LOOP
            IF NOT junction.covered THEN
                suffix := NULL;
                EXIT;
            END IF;
            EXECUTE format('SELECT COALESCE(jsonb_agg(to_jsonb(member) ORDER BY to_jsonb(member)::text), ''[]''::jsonb)::text FROM public.%I member WHERE %I=$1', junction.table_name, junction.local_column)
                INTO member_text USING claim.native_id;
            SELECT COALESCE(jsonb_agg(jsonb_build_array(native_unit_key,generation) ORDER BY native_unit_key), '[]'::jsonb)::text
              INTO history_text FROM public.sync_native_unit_lifecycle
              WHERE native_table=junction.table_name
                AND split_part(native_unit_key,'/',CASE WHEN junction.local_column < junction.remote_column THEN 1 ELSE 2 END)=claim.native_id::text;
            FOREACH part IN ARRAY ARRAY[junction.table_name, member_text, history_text] LOOP
                suffix := suffix || int8send(octet_length(convert_to(part, 'UTF8'))::bigint) || convert_to(part, 'UTF8');
            END LOOP;
        END LOOP;
        IF suffix IS NOT NULL AND encode(public.digest(old_bytes || suffix, 'sha256'), 'hex')=claim.last_applied_digest THEN
            UPDATE public.sync_inventory_ownership
              SET last_applied_digest=encode(public.digest(new_bytes || suffix, 'sha256'), 'hex')
              WHERE id=claim.id;
        END IF;
    END LOOP;
END
$$;


ALTER TABLE playbook_run_event
    ADD COLUMN server_verified_ingest boolean NOT NULL DEFAULT false;


CREATE TABLE monitoring_search_generation (
    singleton boolean PRIMARY KEY CHECK (singleton),
    generation bigint NOT NULL
);

INSERT INTO monitoring_search_generation (singleton, generation) VALUES (true, 0);

CREATE TABLE monitoring_latest_scalar (
    device_id uuid REFERENCES dcim_device(id) ON DELETE CASCADE,
    virtual_machine_id uuid REFERENCES virtualization_virtualmachine(id) ON DELETE CASCADE,
    metric_query_id uuid NOT NULL REFERENCES monitoring_metric_query(id) ON DELETE CASCADE,
    query_source_id uuid NOT NULL REFERENCES monitoring_query_source(id) ON DELETE CASCADE,
    value_type text NOT NULL,
    text_value text,
    number_value double precision,
    boolean_value boolean,
    label text,
    observed_at timestamptz NOT NULL,
    expires_at timestamptz NOT NULL,
    generation bigint NOT NULL,
    CHECK (num_nonnulls(device_id, virtual_machine_id) = 1),
    CHECK (
        (value_type = 'text' AND text_value IS NOT NULL AND number_value IS NULL AND boolean_value IS NULL)
        OR (value_type = 'number' AND text_value IS NULL AND number_value IS NOT NULL AND boolean_value IS NULL)
        OR (value_type = 'boolean' AND text_value IS NULL AND number_value IS NULL AND boolean_value IS NOT NULL)
    ),
    CHECK (text_value IS NULL OR octet_length(text_value) <= 4096),
    CHECK (label IS NULL OR octet_length(label) <= 1024),
    CHECK (number_value IS NULL OR (number_value > '-Infinity'::float8 AND number_value < 'Infinity'::float8)),
    CHECK (expires_at > observed_at)
);

CREATE UNIQUE INDEX monitoring_latest_scalar_device_metric
    ON monitoring_latest_scalar (device_id, metric_query_id) WHERE device_id IS NOT NULL;
CREATE UNIQUE INDEX monitoring_latest_scalar_vm_metric
    ON monitoring_latest_scalar (virtual_machine_id, metric_query_id) WHERE virtual_machine_id IS NOT NULL;
CREATE INDEX monitoring_latest_scalar_expiry ON monitoring_latest_scalar (expires_at);

CREATE FUNCTION invalidate_monitoring_search_generation() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    UPDATE monitoring_search_generation SET generation = generation + 1 WHERE singleton;
    RETURN NULL;
END;
$$;

DO $$
DECLARE
    relation_name text;
BEGIN
    FOREACH relation_name IN ARRAY ARRAY[
        'monitoring_metric_query', 'monitoring_metric_query_host_override',
        'monitoring_metric_set', 'monitoring_metric_set_assignment', 'monitoring_metric_set_item',
        'monitoring_query_source', 'monitoring_query_source_assignment',
        'monitoring_profile', 'monitoring_profile_item', 'monitoring_profile_assignment',
        'monitoring_exporter',
        'dcim_device', 'virtualization_virtualmachine', 'virtualization_cluster', 'ipam_ipaddress',
        'secret_usage_binding'
    ] LOOP
        EXECUTE format(
            'CREATE TRIGGER monitoring_search_invalidate AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON %I FOR EACH STATEMENT EXECUTE FUNCTION invalidate_monitoring_search_generation()',
            relation_name
        );
    END LOOP;
END;
$$;


-- PIP-639: remove the fictitious blackbox monitoring feature.
--
-- The exporter was never deployed, service discovery carries no target/module
-- parameters, and the preset metrics `ping_rtt_*` are produced by nothing.
-- This migration removes only the exact seeded catalog rows from
-- 0001_init.sql and the seeded generic profile from 0020. Runtime-created
-- profiles are removed by a separate, exact-ID administration step, not here.
-- Foreign keys stay RESTRICT where they gate an unexpected reference: a
-- profile item still pointing at a removed exporter, or a profile assignment
-- still using `network-blackbox`, aborts the transaction.
DELETE FROM monitoring_metric_set_assignment
 WHERE metric_set_id = '019ee0e1-0001-7000-8000-000000000003';
DELETE FROM monitoring_profile
 WHERE slug = 'network-blackbox';
DELETE FROM monitoring_metric_set
 WHERE id = '019ee0e1-0001-7000-8000-000000000003';
DELETE FROM monitoring_metric_query
 WHERE id IN (
   '019ee0e0-6c42-73c0-92f5-8f2d1c95deb0',
   '019ee0e0-6c42-70e7-954c-a6841cb0cb46',
   '019ee0e0-6c42-7383-9e09-e3918290b10f'
 );
DELETE FROM monitoring_exporter
 WHERE id IN (
   '019ee0e0-6bd4-7a9c-8832-2265afd237ef',
   '019ee0e0-7a38-7647-bdc0-ade4dfd056f8'
 );


-- Rules select profile sets without rewriting manual profile assignments.
CREATE TABLE monitoring_target_rule (
    id uuid DEFAULT uuidv7() NOT NULL,
    match jsonb DEFAULT '{}'::jsonb NOT NULL,
    enabled boolean DEFAULT true NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT monitoring_target_rule_pkey PRIMARY KEY (id),
    CONSTRAINT monitoring_target_rule_match_object_check CHECK (jsonb_typeof(match) = 'object')
);

CREATE TABLE monitoring_target_rule_profile (
    id uuid DEFAULT uuidv7() NOT NULL,
    rule_id uuid NOT NULL REFERENCES monitoring_target_rule(id) ON DELETE CASCADE,
    profile_id uuid NOT NULL REFERENCES monitoring_profile(id) ON DELETE RESTRICT,
    sort_order integer DEFAULT 0 NOT NULL,
    CONSTRAINT monitoring_target_rule_profile_pkey PRIMARY KEY (id),
    CONSTRAINT monitoring_target_rule_profile_identity_key UNIQUE (rule_id, profile_id)
);

CREATE INDEX monitoring_target_rule_profile_order_idx
    ON monitoring_target_rule_profile (rule_id, sort_order, id);
CREATE INDEX monitoring_target_rule_profile_profile_idx
    ON monitoring_target_rule_profile (profile_id);


-- PIP-645 Zabbix 7+ provisioning. Forward-only, one transaction, no dual write.
--
-- Monitoring owns the durable binding between a Piping inventory object
-- (device or virtual machine) and a Zabbix host, the typed desired-state
-- policies, the reconcile work queue and the safe journal. The inventory tables
-- stay the only write path: triggers mark affected bindings in the same
-- transaction as bulk/API/MCP/NetBox mutations, so no caller has to remember to
-- enqueue work.

CREATE TABLE monitoring_provisioning_identity (
    singleton boolean PRIMARY KEY CHECK (singleton),
    instance_id uuid NOT NULL DEFAULT gen_random_uuid(),
    created_at timestamptz NOT NULL DEFAULT now()
);

INSERT INTO monitoring_provisioning_identity (singleton) VALUES (true);

-- The provisioning writer credential is a separate usage binding on the same
-- Zabbix query source. Read credentials stay on `bearer_token`; writer
-- activation never inherits the read token.
ALTER TABLE secret_usage_binding
    DROP CONSTRAINT chk_secret_usage_binding_monitoring_query_source_shape;

ALTER TABLE secret_usage_binding
    ADD CONSTRAINT chk_secret_usage_binding_monitoring_query_source_shape CHECK (
        consumer_type <> 'monitoring_query_source'
        OR (
            field_key IN ('bearer_token', 'writer_token')
            AND owner_scope_type = 'monitoring_query_source'
            AND owner_scope_id = consumer_id
        )
    );

CREATE TABLE monitoring_provisioning_policy (
    id uuid DEFAULT uuidv7() NOT NULL,
    query_source_id uuid NOT NULL REFERENCES monitoring_query_source(id) ON DELETE RESTRICT,
    scope_type varchar(64) NOT NULL,
    scope_id uuid,
    name varchar(255),
    enabled boolean NOT NULL DEFAULT true,
    writer_enabled boolean NOT NULL DEFAULT false,
    spec jsonb DEFAULT '{}'::jsonb NOT NULL,
    revision bigint NOT NULL DEFAULT 1,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT monitoring_provisioning_policy_pkey PRIMARY KEY (id),
    CONSTRAINT monitoring_provisioning_policy_scope_check CHECK (
        (scope_type = 'global' AND scope_id IS NULL)
        OR (scope_type IN ('tenant', 'site', 'role', 'device', 'virtual_machine') AND scope_id IS NOT NULL)
    ),
    CONSTRAINT monitoring_provisioning_policy_spec_object_check CHECK (jsonb_typeof(spec) = 'object'),
    CONSTRAINT monitoring_provisioning_policy_revision_check CHECK (revision >= 1)
);

CREATE UNIQUE INDEX monitoring_provisioning_policy_scope_key
    ON monitoring_provisioning_policy (
        query_source_id,
        scope_type,
        COALESCE(scope_id, '00000000-0000-0000-0000-000000000000'::uuid)
    );
CREATE INDEX monitoring_provisioning_policy_scope_idx
    ON monitoring_provisioning_policy (query_source_id, scope_type, scope_id);

CREATE TABLE monitoring_host_binding (
    id uuid DEFAULT uuidv7() NOT NULL,
    query_source_id uuid NOT NULL REFERENCES monitoring_query_source(id) ON DELETE RESTRICT,
    object_kind varchar(16) NOT NULL,
    object_id uuid NOT NULL,
    object_name text NOT NULL,
    ownership_token uuid NOT NULL DEFAULT gen_random_uuid(),
    zabbix_hostid text,
    state varchar(16) NOT NULL DEFAULT 'pending',
    managed boolean NOT NULL DEFAULT true,
    revision bigint NOT NULL DEFAULT 0,
    applied_revision bigint,
    desired_hash text,
    remote_name text,
    remote_groupids jsonb DEFAULT '[]'::jsonb NOT NULL,
    remote_templateids jsonb DEFAULT '[]'::jsonb NOT NULL,
    remote_interfaces jsonb DEFAULT '{}'::jsonb NOT NULL,
    remote_macroids jsonb DEFAULT '{}'::jsonb NOT NULL,
    last_error text,
    last_synced_at timestamptz,
    retired_at timestamptz,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT monitoring_host_binding_pkey PRIMARY KEY (id),
    CONSTRAINT monitoring_host_binding_kind_check CHECK (object_kind IN ('device', 'virtual_machine')),
    CONSTRAINT monitoring_host_binding_state_check CHECK (
        state IN ('pending', 'active', 'paused', 'conflict', 'uncertain', 'missing', 'error', 'retired')
    ),
    CONSTRAINT monitoring_host_binding_hostid_check CHECK (zabbix_hostid IS NULL OR zabbix_hostid ~ '^[0-9]+$'),
    CONSTRAINT monitoring_host_binding_revision_check CHECK (revision >= 0),
    CONSTRAINT monitoring_host_binding_json_check CHECK (
        jsonb_typeof(remote_groupids) = 'array'
        AND jsonb_typeof(remote_templateids) = 'array'
        AND jsonb_typeof(remote_interfaces) = 'object'
        AND jsonb_typeof(remote_macroids) = 'object'
    ),
    CONSTRAINT monitoring_host_binding_object_name_check CHECK (btrim(object_name) <> '')
);

CREATE UNIQUE INDEX monitoring_host_binding_active_object_key
    ON monitoring_host_binding (query_source_id, object_kind, object_id)
    WHERE retired_at IS NULL;
CREATE UNIQUE INDEX monitoring_host_binding_active_hostid_key
    ON monitoring_host_binding (query_source_id, zabbix_hostid)
    WHERE retired_at IS NULL AND zabbix_hostid IS NOT NULL;
CREATE INDEX monitoring_host_binding_state_idx
    ON monitoring_host_binding (state, last_synced_at)
    WHERE retired_at IS NULL;

CREATE TABLE monitoring_provisioning_work (
    id uuid DEFAULT uuidv7() NOT NULL,
    binding_id uuid NOT NULL REFERENCES monitoring_host_binding(id) ON DELETE CASCADE,
    action varchar(16) NOT NULL DEFAULT 'reconcile',
    revision bigint NOT NULL,
    state varchar(16) NOT NULL DEFAULT 'pending',
    attempts integer NOT NULL DEFAULT 0,
    not_before timestamptz NOT NULL DEFAULT now(),
    lease_owner uuid,
    lease_expires_at timestamptz,
    last_error text,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT monitoring_provisioning_work_pkey PRIMARY KEY (id),
    CONSTRAINT monitoring_provisioning_work_action_check CHECK (action IN ('reconcile', 'retire', 'adopt')),
    CONSTRAINT monitoring_provisioning_work_state_check CHECK (
        state IN ('pending', 'leased', 'failed', 'uncertain', 'done')
    ),
    CONSTRAINT monitoring_provisioning_work_attempts_check CHECK (attempts >= 0),
    CONSTRAINT monitoring_provisioning_work_lease_check CHECK (
        (state = 'leased' AND lease_owner IS NOT NULL AND lease_expires_at IS NOT NULL)
        OR (state <> 'leased' AND lease_owner IS NULL AND lease_expires_at IS NULL)
    )
);

CREATE UNIQUE INDEX monitoring_provisioning_work_active_key
    ON monitoring_provisioning_work (binding_id)
    WHERE state IN ('pending', 'leased', 'failed', 'uncertain');
CREATE INDEX monitoring_provisioning_work_due_idx
    ON monitoring_provisioning_work (not_before, id)
    WHERE state IN ('pending', 'failed');

CREATE TABLE monitoring_provisioning_journal (
    id uuid DEFAULT uuidv7() NOT NULL,
    binding_id uuid NOT NULL REFERENCES monitoring_host_binding(id) ON DELETE CASCADE,
    action varchar(32) NOT NULL,
    outcome varchar(32) NOT NULL,
    revision bigint,
    summary text NOT NULL,
    error_code varchar(64),
    details jsonb DEFAULT '{}'::jsonb NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT monitoring_provisioning_journal_pkey PRIMARY KEY (id),
    CONSTRAINT monitoring_provisioning_journal_outcome_check CHECK (
        outcome IN ('planned', 'applied', 'skipped', 'conflict', 'error', 'uncertain', 'retired', 'adopted', 'paused')
    ),
    CONSTRAINT monitoring_provisioning_journal_details_check CHECK (jsonb_typeof(details) = 'object'),
    CONSTRAINT monitoring_provisioning_journal_summary_check CHECK (btrim(summary) <> '')
);

CREATE INDEX monitoring_provisioning_journal_binding_idx
    ON monitoring_provisioning_journal (binding_id, created_at DESC);

CREATE TABLE monitoring_provisioning_operation (
    id uuid DEFAULT uuidv7() NOT NULL,
    binding_id uuid NOT NULL REFERENCES monitoring_host_binding(id) ON DELETE CASCADE,
    method varchar(64) NOT NULL,
    request_hash varchar(64) NOT NULL,
    state varchar(24) NOT NULL,
    zabbix_hostid text,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT monitoring_provisioning_operation_pkey PRIMARY KEY (id),
    CONSTRAINT monitoring_provisioning_operation_state_check CHECK (
        state IN ('prepared', 'sent_unknown', 'succeeded', 'failed_no_send', 'failed_after_send')
    ),
    CONSTRAINT monitoring_provisioning_operation_hash_check CHECK (request_hash ~ '^[0-9a-f]{64}$')
);

CREATE INDEX monitoring_provisioning_operation_binding_idx
    ON monitoring_provisioning_operation (binding_id, created_at DESC);

CREATE TABLE monitoring_zabbix_catalog (
    query_source_id uuid NOT NULL REFERENCES monitoring_query_source(id) ON DELETE CASCADE,
    api_version text NOT NULL,
    groups jsonb DEFAULT '[]'::jsonb NOT NULL,
    templates jsonb DEFAULT '[]'::jsonb NOT NULL,
    proxies jsonb DEFAULT '[]'::jsonb NOT NULL,
    proxy_groups jsonb DEFAULT '[]'::jsonb NOT NULL,
    fetched_at timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT monitoring_zabbix_catalog_pkey PRIMARY KEY (query_source_id),
    CONSTRAINT monitoring_zabbix_catalog_json_check CHECK (
        jsonb_typeof(groups) = 'array'
        AND jsonb_typeof(templates) = 'array'
        AND jsonb_typeof(proxies) = 'array'
        AND jsonb_typeof(proxy_groups) = 'array'
    )
);

CREATE FUNCTION monitoring_provisioning_bump_binding(p_binding uuid, p_action text)
    RETURNS void
    LANGUAGE plpgsql
AS $$
DECLARE
    v_revision bigint;
BEGIN
    UPDATE monitoring_host_binding
    SET revision = revision + 1,
        updated_at = now()
    WHERE id = p_binding
      AND retired_at IS NULL
    RETURNING revision INTO v_revision;

    IF v_revision IS NULL THEN
        RETURN;
    END IF;

    INSERT INTO monitoring_provisioning_work (binding_id, action, revision)
    VALUES (p_binding, p_action, v_revision)
    ON CONFLICT (binding_id)
        WHERE state IN ('pending', 'leased', 'failed', 'uncertain')
    DO UPDATE SET
        action = EXCLUDED.action,
        revision = EXCLUDED.revision,
        state = 'pending',
        not_before = now(),
        lease_owner = NULL,
        lease_expires_at = NULL,
        last_error = NULL,
        updated_at = now();
END;
$$;

CREATE FUNCTION monitoring_provisioning_invalidate_object()
    RETURNS trigger
    LANGUAGE plpgsql
AS $$
DECLARE
    v_object_id uuid;
    v_object_kind text;
    v_action text;
    v_binding uuid;
BEGIN
    IF TG_TABLE_NAME = 'dcim_device' THEN
        v_object_kind := 'device';
    ELSIF TG_TABLE_NAME = 'virtualization_virtualmachine' THEN
        v_object_kind := 'virtual_machine';
    ELSE
        RAISE EXCEPTION 'unexpected provisioning inventory relation %', TG_TABLE_NAME;
    END IF;

    IF TG_OP = 'DELETE' THEN
        v_object_id := OLD.id;
        v_action := 'retire';
    ELSE
        v_object_id := NEW.id;
        v_action := 'reconcile';
    END IF;

    FOR v_binding IN
        SELECT id
        FROM monitoring_host_binding
        WHERE object_kind = v_object_kind
          AND object_id = v_object_id
          AND retired_at IS NULL
    LOOP
        PERFORM monitoring_provisioning_bump_binding(v_binding, v_action);
    END LOOP;
    RETURN NULL;
END;
$$;

CREATE FUNCTION monitoring_provisioning_invalidate_all()
    RETURNS trigger
    LANGUAGE plpgsql
AS $$
DECLARE
    v_binding uuid;
    v_action text := COALESCE(TG_ARGV[0], 'reconcile');
BEGIN
    FOR v_binding IN
        SELECT id
        FROM monitoring_host_binding
        WHERE retired_at IS NULL
    LOOP
        PERFORM monitoring_provisioning_bump_binding(v_binding, v_action);
    END LOOP;
    RETURN NULL;
END;
$$;

CREATE FUNCTION monitoring_provisioning_invalidate_source()
    RETURNS trigger
    LANGUAGE plpgsql
AS $$
DECLARE
    v_source_id uuid;
    v_binding uuid;
    v_action text := 'reconcile';
BEGIN
    IF TG_TABLE_NAME = 'monitoring_provisioning_policy' THEN
        v_source_id := COALESCE(NEW.query_source_id, OLD.query_source_id);
    ELSIF TG_TABLE_NAME = 'monitoring_query_source' THEN
        IF TG_OP = 'DELETE' THEN
            v_source_id := OLD.id;
            v_action := 'retire';
        ELSE
            v_source_id := NEW.id;
        END IF;
    ELSE
        v_source_id := COALESCE(NEW.consumer_id, OLD.consumer_id);
    END IF;

    FOR v_binding IN
        SELECT id
        FROM monitoring_host_binding
        WHERE query_source_id = v_source_id
          AND retired_at IS NULL
    LOOP
        PERFORM monitoring_provisioning_bump_binding(v_binding, v_action);
    END LOOP;
    RETURN NULL;
END;
$$;

CREATE FUNCTION monitoring_provisioning_policy_revision()
    RETURNS trigger
    LANGUAGE plpgsql
AS $$
BEGIN
    IF TG_OP = 'UPDATE' THEN
        NEW.revision := OLD.revision + 1;
        NEW.updated_at := now();
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER monitoring_provisioning_policy_revision
    BEFORE UPDATE ON monitoring_provisioning_policy
    FOR EACH ROW EXECUTE FUNCTION monitoring_provisioning_policy_revision();

CREATE TRIGGER monitoring_provisioning_policy_invalidate
    AFTER INSERT OR UPDATE OR DELETE ON monitoring_provisioning_policy
    FOR EACH ROW EXECUTE FUNCTION monitoring_provisioning_invalidate_source();

CREATE TRIGGER monitoring_provisioning_source_invalidate
    AFTER UPDATE ON monitoring_query_source
    FOR EACH ROW EXECUTE FUNCTION monitoring_provisioning_invalidate_source();

CREATE TRIGGER monitoring_provisioning_writer_invalidate
    AFTER INSERT OR UPDATE ON secret_usage_binding
    FOR EACH ROW
    WHEN (NEW.consumer_type = 'monitoring_query_source'
          AND NEW.field_key = 'writer_token')
    EXECUTE FUNCTION monitoring_provisioning_invalidate_source();

CREATE TRIGGER monitoring_provisioning_writer_delete_invalidate
    AFTER DELETE ON secret_usage_binding
    FOR EACH ROW
    WHEN (OLD.consumer_type = 'monitoring_query_source'
          AND OLD.field_key = 'writer_token')
    EXECUTE FUNCTION monitoring_provisioning_invalidate_source();

CREATE TRIGGER monitoring_provisioning_device_invalidate
    AFTER INSERT OR UPDATE OR DELETE ON dcim_device
    FOR EACH ROW EXECUTE FUNCTION monitoring_provisioning_invalidate_object();

CREATE TRIGGER monitoring_provisioning_vm_invalidate
    AFTER INSERT OR UPDATE OR DELETE ON virtualization_virtualmachine
    FOR EACH ROW EXECUTE FUNCTION monitoring_provisioning_invalidate_object();

CREATE TRIGGER monitoring_provisioning_address_invalidate
    AFTER INSERT OR UPDATE OR DELETE ON ipam_ipaddress
    FOR EACH STATEMENT EXECUTE FUNCTION monitoring_provisioning_invalidate_all('reconcile');

CREATE TRIGGER monitoring_provisioning_site_invalidate
    AFTER UPDATE ON dcim_site
    FOR EACH STATEMENT EXECUTE FUNCTION monitoring_provisioning_invalidate_all('reconcile');

CREATE TRIGGER monitoring_provisioning_role_invalidate
    AFTER UPDATE ON dcim_devicerole
    FOR EACH STATEMENT EXECUTE FUNCTION monitoring_provisioning_invalidate_all('reconcile');

CREATE TRIGGER monitoring_provisioning_tenant_invalidate
    AFTER UPDATE ON tenancy_tenant
    FOR EACH STATEMENT EXECUTE FUNCTION monitoring_provisioning_invalidate_all('reconcile');


-- PIP-645 durable provisioning discovery. Forward-only, one transaction.
--
-- A binding is created by the worker from the canonical inventory/policy join,
-- never by a name match. Inventory saves only mark one sweep row dirty in their
-- own transaction; no Zabbix call happens on the save path.

CREATE TABLE monitoring_provisioning_sweep (
    singleton boolean PRIMARY KEY CHECK (singleton),
    dirty boolean NOT NULL DEFAULT true,
    revision bigint NOT NULL DEFAULT 0,
    last_sweep_at timestamptz,
    updated_at timestamptz NOT NULL DEFAULT now()
);

INSERT INTO monitoring_provisioning_sweep (singleton) VALUES (true);

CREATE FUNCTION monitoring_provisioning_mark_dirty()
    RETURNS trigger
    LANGUAGE plpgsql
AS $$
BEGIN
    UPDATE monitoring_provisioning_sweep
    SET dirty = true,
        revision = revision + 1,
        updated_at = now()
    WHERE singleton;
    RETURN NULL;
END;
$$;

CREATE TRIGGER monitoring_provisioning_device_sweep
    AFTER INSERT OR UPDATE OR DELETE ON dcim_device
    FOR EACH STATEMENT EXECUTE FUNCTION monitoring_provisioning_mark_dirty();

CREATE TRIGGER monitoring_provisioning_vm_sweep
    AFTER INSERT OR UPDATE OR DELETE ON virtualization_virtualmachine
    FOR EACH STATEMENT EXECUTE FUNCTION monitoring_provisioning_mark_dirty();

CREATE TRIGGER monitoring_provisioning_address_sweep
    AFTER INSERT OR UPDATE OR DELETE ON ipam_ipaddress
    FOR EACH STATEMENT EXECUTE FUNCTION monitoring_provisioning_mark_dirty();

CREATE TRIGGER monitoring_provisioning_site_sweep
    AFTER UPDATE ON dcim_site
    FOR EACH STATEMENT EXECUTE FUNCTION monitoring_provisioning_mark_dirty();

CREATE TRIGGER monitoring_provisioning_role_sweep
    AFTER UPDATE ON dcim_devicerole
    FOR EACH STATEMENT EXECUTE FUNCTION monitoring_provisioning_mark_dirty();

CREATE TRIGGER monitoring_provisioning_tenant_sweep
    AFTER UPDATE ON tenancy_tenant
    FOR EACH STATEMENT EXECUTE FUNCTION monitoring_provisioning_mark_dirty();

CREATE TRIGGER monitoring_provisioning_policy_sweep
    AFTER INSERT OR UPDATE OR DELETE ON monitoring_provisioning_policy
    FOR EACH STATEMENT EXECUTE FUNCTION monitoring_provisioning_mark_dirty();

CREATE TRIGGER monitoring_provisioning_source_sweep
    AFTER UPDATE ON monitoring_query_source
    FOR EACH STATEMENT EXECUTE FUNCTION monitoring_provisioning_mark_dirty();


-- Session creation time, so a local password change can retire the sessions
-- that were opened under the previous password. Session resolution compares it
-- with `auth_user_credential.password_changed_at`.
--
-- The backfill is the migration instant, which is later than any credential
-- change already recorded: existing sessions therefore stay valid and no
-- operator is signed out by the migration itself.
ALTER TABLE public.auth_session
    ADD COLUMN created_at timestamp with time zone NOT NULL DEFAULT now();


INSERT INTO public.inventory_content_type (app_label, model)
VALUES ('dcim', 'manufacturer'), ('dcim', 'platform'), ('extras', 'tag')
ON CONFLICT (app_label, model) DO NOTHING;

CREATE OR REPLACE FUNCTION inventory_content_type_table(app_label text, model text)
RETURNS text LANGUAGE sql IMMUTABLE AS $$
    SELECT CASE
        WHEN app_label = 'inventory' AND model = 'applicationrole'
            THEN 'inventory_application_role'
        WHEN app_label = 'inventory' AND model = 'dataflowgroup'
            THEN 'inventory_dataflow_group'
        WHEN app_label = 'inventory' AND model = 'addressgroup'
            THEN 'inventory_address_group'
        WHEN app_label = 'extras' AND model = 'tag'
            THEN 'inventory_tag'
        ELSE app_label || '_' || model
    END
$$;


-- Generic-FK content types for every physical public inventory CRUD table the
-- registry resolves, so an ObjectRef to one of them carries a label instead of
-- the token alone.
--
-- The registry (`inventory/domain/content_type.rs`) is the single owner of each
-- `app_label.model → table` mapping; this migration only seeds the matching
-- `inventory_content_type` rows. Every table name below derives from the default
-- `app_label || '_' || model` projection of `inventory_content_type_table()`
-- (0040), so no mapping function change is needed. `ipam.vlangroup` was already
-- seeded by 0031: `ON CONFLICT DO NOTHING` keeps that row and its id.
--
-- Seeding a content type grants no tags, custom fields or permissions on its own;
-- tag scope and custom-field ownership stay with their own tables.
INSERT INTO inventory_content_type (app_label, model) VALUES
    ('circuits', 'circuitgroup'),
    ('circuits', 'circuittermination'),
    ('circuits', 'circuittype'),
    ('circuits', 'virtualcircuittype'),
    ('dcim', 'cable'),
    ('dcim', 'inventoryitemrole'),
    ('dcim', 'macaddress'),
    ('dcim', 'powerfeed'),
    ('dcim', 'powerpanel'),
    ('dcim', 'rackreservation'),
    ('dcim', 'rackrole'),
    ('dcim', 'racktype'),
    ('dcim', 'virtualchassis'),
    ('dcim', 'virtualdevicecontext'),
    ('ipam', 'aggregate'),
    ('ipam', 'asn'),
    ('ipam', 'asnrange'),
    ('ipam', 'iprange'),
    ('ipam', 'rir'),
    ('ipam', 'role'),
    ('ipam', 'routetarget'),
    ('ipam', 'servicetemplate'),
    ('ipam', 'vlangroup'),
    ('ipam', 'vrf'),
    ('tenancy', 'contact'),
    ('tenancy', 'contactassignment'),
    ('tenancy', 'contactgroup'),
    ('tenancy', 'contactrole'),
    ('tenancy', 'tenantgroup'),
    ('virtualization', 'clustertype'),
    ('vpn', 'ikepolicy'),
    ('vpn', 'ikeproposal'),
    ('vpn', 'ipsecpolicy'),
    ('vpn', 'ipsecprofile'),
    ('vpn', 'ipsecproposal'),
    ('vpn', 'tunnel'),
    ('vpn', 'tunnelgroup'),
    ('vpn', 'tunneltermination')
ON CONFLICT (app_label, model) DO NOTHING;


-- Existing Zabbix alert sources have no trustworthy host mapping. Keep their
-- configuration and credential bindings, but require an administrator to
-- configure the metric source before enabling them again.
ALTER TABLE monitoring_alert_source
    ADD COLUMN query_source_id uuid REFERENCES monitoring_query_source(id) ON DELETE RESTRICT;

UPDATE monitoring_alert_source SET enabled = false WHERE source_type = 'zabbix';

ALTER TABLE monitoring_alert_source
    ADD CONSTRAINT monitoring_alert_source_host_mapping_check CHECK (
        (source_type = 'zabbix' AND (NOT enabled OR query_source_id IS NOT NULL))
        OR (source_type <> 'zabbix' AND query_source_id IS NULL)
    );


-- The metric source UUID identifies one Zabbix instance for the lifetime of
-- that source. Host IDs and managed bindings cannot move to another instance.
CREATE FUNCTION monitoring_zabbix_source_endpoint_immutable() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF (OLD.source_type = 'zabbix' AND NEW.query_url <> OLD.query_url)
       OR (NEW.source_type <> OLD.source_type
           AND (OLD.source_type = 'zabbix' OR NEW.source_type = 'zabbix')) THEN
        RAISE EXCEPTION 'Zabbix source endpoint is immutable; create a new source'
            USING ERRCODE = '23514',
                  CONSTRAINT = 'monitoring_zabbix_source_endpoint_immutable';
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER monitoring_zabbix_source_endpoint_immutable
BEFORE UPDATE OF source_type, query_url ON monitoring_query_source
FOR EACH ROW EXECUTE FUNCTION monitoring_zabbix_source_endpoint_immutable();

-- Existing alert URLs remain stored as historical configuration, but Zabbix
-- reads never use them. New Zabbix alerts have no independent endpoint.
ALTER TABLE monitoring_alert_source ALTER COLUMN query_url DROP NOT NULL;
ALTER TABLE monitoring_alert_source ADD CONSTRAINT monitoring_alert_source_non_zabbix_url_required
    CHECK (source_type = 'zabbix' OR query_url IS NOT NULL);


-- A transactionally maintained alert-cache generation. Any changed input can
-- affect the effective source or host identity, including a competing object's
-- mapping, so the generation covers the whole fleet rather than one host.
CREATE TABLE monitoring_alert_generation (
    singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    generation bigint NOT NULL
);
INSERT INTO monitoring_alert_generation (singleton, generation) VALUES (true, 0);

CREATE FUNCTION invalidate_monitoring_alert_generation() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    UPDATE monitoring_alert_generation SET generation = generation + 1 WHERE singleton;
    RETURN NULL;
END;
$$;

DO $$
DECLARE
    relation_name text;
BEGIN
    FOREACH relation_name IN ARRAY ARRAY[
        'monitoring_alert_source', 'monitoring_alert_source_assignment',
        'monitoring_query_source', 'monitoring_query_source_assignment',
        'secret_usage_binding', 'secrets_variable',
        'secrets_store',
        'rbac_policy', 'rbac_role', 'rbac_role_assignment',
        'identity_user', 'identity_group', 'identity_group_membership',
        'auth_user_api_token_scope'
    ] LOOP
        EXECUTE format(
            'CREATE TRIGGER monitoring_alert_membership AFTER INSERT OR DELETE ON %I FOR EACH ROW EXECUTE FUNCTION invalidate_monitoring_alert_generation()',
            relation_name
        );
        EXECUTE format(
            'CREATE TRIGGER monitoring_alert_update AFTER UPDATE ON %I FOR EACH ROW WHEN (OLD.* IS DISTINCT FROM NEW.*) EXECUTE FUNCTION invalidate_monitoring_alert_generation()',
            relation_name
        );
        EXECUTE format(
            'CREATE TRIGGER monitoring_alert_truncate AFTER TRUNCATE ON %I FOR EACH STATEMENT EXECUTE FUNCTION invalidate_monitoring_alert_generation()',
            relation_name
        );
    END LOOP;
END;
$$;

-- Discovery uses these typed fields for host identity, scope and row
-- visibility. Unrelated collected facts must not churn every alert cache.
DO $$
DECLARE relation_name text;
BEGIN
    FOREACH relation_name IN ARRAY ARRAY[
        'dcim_device', 'virtualization_virtualmachine', 'virtualization_cluster',
        'dcim_site', 'ipam_ipaddress'
    ] LOOP
        EXECUTE format(
            'CREATE TRIGGER monitoring_alert_inventory_membership AFTER INSERT OR DELETE ON %I FOR EACH ROW EXECUTE FUNCTION invalidate_monitoring_alert_generation()',
            relation_name
        );
        EXECUTE format(
            'CREATE TRIGGER monitoring_alert_inventory_truncate AFTER TRUNCATE ON %I FOR EACH STATEMENT EXECUTE FUNCTION invalidate_monitoring_alert_generation()',
            relation_name
        );
    END LOOP;
END;
$$;

CREATE TRIGGER monitoring_alert_device_identity
AFTER UPDATE OF id, name, site_id, tenant_id, role_id, status, platform_id, cluster_id, primary_ip4_id, primary_ip6_id
ON dcim_device FOR EACH ROW
WHEN ((OLD.id, OLD.name, OLD.site_id, OLD.tenant_id, OLD.role_id, OLD.status, OLD.platform_id, OLD.cluster_id, OLD.primary_ip4_id, OLD.primary_ip6_id)
      IS DISTINCT FROM
      (NEW.id, NEW.name, NEW.site_id, NEW.tenant_id, NEW.role_id, NEW.status, NEW.platform_id, NEW.cluster_id, NEW.primary_ip4_id, NEW.primary_ip6_id))
EXECUTE FUNCTION invalidate_monitoring_alert_generation();

CREATE TRIGGER monitoring_alert_vm_identity
AFTER UPDATE OF id, name, site_id, tenant_id, role_id, status, platform_id, cluster_id, primary_ip4_id, primary_ip6_id
ON virtualization_virtualmachine FOR EACH ROW
WHEN ((OLD.id, OLD.name, OLD.site_id, OLD.tenant_id, OLD.role_id, OLD.status, OLD.platform_id, OLD.cluster_id, OLD.primary_ip4_id, OLD.primary_ip6_id)
      IS DISTINCT FROM
      (NEW.id, NEW.name, NEW.site_id, NEW.tenant_id, NEW.role_id, NEW.status, NEW.platform_id, NEW.cluster_id, NEW.primary_ip4_id, NEW.primary_ip6_id))
EXECUTE FUNCTION invalidate_monitoring_alert_generation();

CREATE TRIGGER monitoring_alert_cluster_site
AFTER UPDATE OF id, _site_id ON virtualization_cluster FOR EACH ROW
WHEN ((OLD.id, OLD._site_id) IS DISTINCT FROM (NEW.id, NEW._site_id))
EXECUTE FUNCTION invalidate_monitoring_alert_generation();

CREATE TRIGGER monitoring_alert_site_region
AFTER UPDATE OF id, region_id ON dcim_site FOR EACH ROW
WHEN ((OLD.id, OLD.region_id) IS DISTINCT FROM (NEW.id, NEW.region_id))
EXECUTE FUNCTION invalidate_monitoring_alert_generation();

CREATE TRIGGER monitoring_alert_primary_ip
AFTER UPDATE OF id, address ON ipam_ipaddress FOR EACH ROW
WHEN ((OLD.id, OLD.address) IS DISTINCT FROM (NEW.id, NEW.address))
EXECUTE FUNCTION invalidate_monitoring_alert_generation();

-- Polling refreshes binding metadata, and authentication touches last_used_at.
-- Neither operation changes identity or access and must not churn the cache.
CREATE TRIGGER monitoring_alert_binding_membership
AFTER INSERT OR DELETE ON monitoring_host_binding
FOR EACH ROW EXECUTE FUNCTION invalidate_monitoring_alert_generation();
CREATE TRIGGER monitoring_alert_binding_truncate
AFTER TRUNCATE ON monitoring_host_binding
FOR EACH STATEMENT EXECUTE FUNCTION invalidate_monitoring_alert_generation();
CREATE TRIGGER monitoring_alert_binding_identity
AFTER UPDATE OF query_source_id, object_kind, object_id, zabbix_hostid, state, revision, retired_at
ON monitoring_host_binding
FOR EACH ROW WHEN (
    (OLD.query_source_id, OLD.object_kind, OLD.object_id, OLD.zabbix_hostid, OLD.state, OLD.revision, OLD.retired_at)
    IS DISTINCT FROM
    (NEW.query_source_id, NEW.object_kind, NEW.object_id, NEW.zabbix_hostid, NEW.state, NEW.revision, NEW.retired_at)
) EXECUTE FUNCTION invalidate_monitoring_alert_generation();
CREATE TRIGGER monitoring_alert_token_membership
AFTER INSERT OR DELETE ON auth_user_api_token
FOR EACH ROW EXECUTE FUNCTION invalidate_monitoring_alert_generation();
CREATE TRIGGER monitoring_alert_token_truncate
AFTER TRUNCATE ON auth_user_api_token
FOR EACH STATEMENT EXECUTE FUNCTION invalidate_monitoring_alert_generation();
CREATE TRIGGER monitoring_alert_token_access
AFTER UPDATE OF user_id, token_hash, status, expires_at, revoked_at
ON auth_user_api_token
FOR EACH ROW WHEN (
    (OLD.user_id, OLD.token_hash, OLD.status, OLD.expires_at, OLD.revoked_at)
    IS DISTINCT FROM
    (NEW.user_id, NEW.token_hash, NEW.status, NEW.expires_at, NEW.revoked_at)
) EXECUTE FUNCTION invalidate_monitoring_alert_generation();


-- PIP-466: one forward migration after the canonical 1..47 tail.
--
-- It re-authors the never-published old-branch schema semantics (versions
-- 0020..0024 of a competing numbering) on the canonical schema, without
-- importing that history. The deployed prefix 1..47 is not modified.
--
-- A provider remains the transport identity used by mappings/jobs/outbox.
-- sync_domain is the durable remote-inventory identity used by bindings and
-- live observations; for every existing provider its id is the original
-- provider UUID, so UUIDv5 namespace bytes and existing explicit bindings are
-- conserved.

CREATE TABLE sync_domain (
    id uuid PRIMARY KEY,
    name character varying(255) NOT NULL,
    created_at timestamp with time zone NOT NULL DEFAULT now(),
    updated_at timestamp with time zone NOT NULL DEFAULT now()
);

INSERT INTO sync_domain (id, name)
SELECT id, name FROM sync_provider;

ALTER TABLE sync_provider ADD COLUMN domain_id uuid;
UPDATE sync_provider SET domain_id = id;
ALTER TABLE sync_provider ALTER COLUMN domain_id SET NOT NULL;
ALTER TABLE sync_provider
    ADD CONSTRAINT sync_provider_domain_id_fkey
    FOREIGN KEY (domain_id) REFERENCES sync_domain (id) ON DELETE RESTRICT;

-- At most one enabled writer per domain. Additional transports may attach the
-- same domain only while disabled; enabling a second writer fails closed.
CREATE UNIQUE INDEX sync_provider_one_enabled_writer
    ON sync_provider (domain_id) WHERE is_enabled;
CREATE INDEX idx_sync_provider_domain ON sync_provider (domain_id);

-- Bindings describe remote identity, so they belong to the domain and survive
-- removal of the transport that created them.
ALTER TABLE sync_inventory_binding RENAME COLUMN source_provider_id TO domain_id;
ALTER TABLE sync_inventory_binding
    DROP CONSTRAINT sync_inventory_binding_source_provider_fkey;
ALTER TABLE sync_inventory_binding
    ADD CONSTRAINT sync_inventory_binding_domain_fkey
    FOREIGN KEY (domain_id) REFERENCES sync_domain (id) ON DELETE RESTRICT;

-- Live history is independent of native rows and bindings.
CREATE TABLE sync_live_state (
    domain_id uuid NOT NULL REFERENCES sync_domain (id) ON DELETE RESTRICT,
    source_entity text NOT NULL,
    local_id uuid NOT NULL,
    target_entity text NOT NULL,
    external_id text,
    mapping_fingerprint text NOT NULL,
    local_generation bigint NOT NULL DEFAULT 0 CHECK (local_generation >= 0),
    acknowledged_generation bigint NOT NULL DEFAULT 0
        CHECK (acknowledged_generation >= 0 AND acknowledged_generation <= local_generation),
    sync_revision bigint NOT NULL DEFAULT 0 CHECK (sync_revision >= 0),
    lifecycle text NOT NULL DEFAULT 'active'
        CHECK (lifecycle IN ('active', 'delete_pending', 'retired')),
    local_modified_at timestamp with time zone,
    PRIMARY KEY (domain_id, source_entity, local_id),
    UNIQUE (domain_id, source_entity, external_id)
);

CREATE TABLE sync_live_field (
    domain_id uuid NOT NULL,
    source_entity text NOT NULL,
    local_id uuid NOT NULL,
    source_field text NOT NULL,
    field_fingerprint text NOT NULL,
    local_present boolean NOT NULL,
    local_value jsonb,
    remote_present boolean NOT NULL,
    remote_value jsonb,
    local_observed_at timestamp with time zone,
    remote_observed_at timestamp with time zone,
    PRIMARY KEY (domain_id, source_entity, local_id, source_field),
    FOREIGN KEY (domain_id, source_entity, local_id)
        REFERENCES sync_live_state (domain_id, source_entity, local_id),
    CHECK (local_present OR local_value IS NULL),
    CHECK (remote_present OR remote_value IS NULL),
    CHECK (NOT local_present OR local_value IS NOT NULL),
    CHECK (NOT remote_present OR remote_value IS NOT NULL)
);

CREATE TABLE sync_live_conflict (
    id uuid PRIMARY KEY,
    domain_id uuid NOT NULL,
    source_entity text NOT NULL,
    local_id uuid NOT NULL,
    observation_revision bigint NOT NULL CHECK (observation_revision >= 0),
    mapping_fingerprint text NOT NULL,
    reason text NOT NULL,
    observation jsonb NOT NULL,
    created_at timestamp with time zone NOT NULL DEFAULT now(),
    resolved_at timestamp with time zone,
    decision_command_id uuid UNIQUE,
    decision_command jsonb,
    decision_result jsonb,
    FOREIGN KEY (domain_id, source_entity, local_id)
        REFERENCES sync_live_state (domain_id, source_entity, local_id),
    UNIQUE (domain_id, source_entity, local_id, observation_revision)
);
CREATE UNIQUE INDEX sync_live_conflict_one_unresolved
    ON sync_live_conflict (domain_id, source_entity, local_id) WHERE resolved_at IS NULL;

-- Claim generation fences one outbox delivery attempt against a newer writer.
ALTER TABLE sync_outbound_event ADD COLUMN claim_id uuid;
ALTER TABLE sync_outbound_event ADD COLUMN claim_generation bigint NOT NULL DEFAULT 0
    CHECK (claim_generation >= 0);

-- Native change capture is committed in the same transaction as the native
-- effect. Triggers are attached from the closed inventory catalogue, not here.
CREATE TABLE sync_captured_change (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    transaction_id bigint NOT NULL,
    source_entity text NOT NULL,
    local_id uuid NOT NULL,
    operation text NOT NULL CHECK (operation IN ('insert', 'update', 'delete', 'noop')),
    first_preimage jsonb,
    final_state jsonb,
    junction_preimages jsonb NOT NULL DEFAULT '{}',
    junction_final_states jsonb NOT NULL DEFAULT '{}',
    has_junction_changes boolean NOT NULL DEFAULT false,
    origin text NOT NULL,
    actor_id uuid,
    correlation_id text,
    created_at timestamp with time zone NOT NULL DEFAULT now(),
    coalesced_at timestamp with time zone NOT NULL DEFAULT now(),
    UNIQUE (transaction_id, source_entity, local_id)
);
CREATE INDEX sync_captured_change_entity_idx ON sync_captured_change (source_entity, local_id);
CREATE INDEX sync_captured_change_coalesced_idx ON sync_captured_change (coalesced_at);

-- Capture functions. Triggers are attached only after the mutation-provenance
-- owner covers every inventory writer; the one forward migration owns both.
CREATE FUNCTION sync_capture_native_origin() RETURNS boolean LANGUAGE plpgsql AS $$
DECLARE
    origin text := current_setting('piping.inventory_origin', true);
    operation_id uuid;
BEGIN
    IF origin = 'native' THEN
        RETURN true;
    END IF;
    IF origin IN ('inbound_event', 'snapshot_run', 'transfer_job', 'resolution_command', 'restore_run') THEN
        operation_id := NULLIF(current_setting('piping.inventory_origin_id', true), '')::uuid;
        IF operation_id IS NOT NULL AND operation_id <> '00000000-0000-0000-0000-000000000000'::uuid THEN
            RETURN false;
        END IF;
    END IF;
    RAISE EXCEPTION 'missing or invalid inventory mutation provenance'
        USING ERRCODE = 'check_violation';
END $$;

CREATE FUNCTION sync_capture_refresh(transaction_id_arg bigint, source_entity_arg text, local_id_arg uuid)
RETURNS void LANGUAGE sql AS $$
    UPDATE sync_captured_change
    SET has_junction_changes = junction_preimages <> junction_final_states,
        operation = CASE
            WHEN first_preimage IS NULL AND final_state IS NULL THEN 'noop'
            WHEN first_preimage IS NULL THEN 'insert'
            WHEN final_state IS NULL THEN 'delete'
            WHEN first_preimage = final_state AND junction_preimages = junction_final_states THEN 'noop'
            ELSE 'update'
        END,
        coalesced_at = clock_timestamp()
    WHERE transaction_id = transaction_id_arg AND source_entity = source_entity_arg AND local_id = local_id_arg;
$$;

CREATE FUNCTION sync_capture_inventory_row() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    source_key text := TG_ARGV[0];
    transaction_key bigint;
    local_key uuid;
    before_row jsonb;
    after_row jsonb;
BEGIN
    IF NOT sync_capture_native_origin() THEN
        RETURN COALESCE(NEW, OLD);
    END IF;
    transaction_key := pg_current_xact_id()::text::bigint;
    IF TG_OP <> 'INSERT' THEN
        before_row := to_jsonb(OLD);
        local_key := OLD.id;
    END IF;
    IF TG_OP <> 'DELETE' THEN
        after_row := to_jsonb(NEW);
        local_key := NEW.id;
    END IF;
    IF TG_OP = 'UPDATE' AND OLD.id IS DISTINCT FROM NEW.id THEN
        RAISE EXCEPTION 'inventory capture requires immutable row identity' USING ERRCODE = 'check_violation';
    END IF;
    INSERT INTO sync_captured_change (
        transaction_id, source_entity, local_id, operation, first_preimage, final_state,
        origin, actor_id, correlation_id
    ) VALUES (
        transaction_key, source_key, local_key, 'noop', before_row, after_row,
        'native', NULLIF(current_setting('piping.inventory_actor', true), '')::uuid,
        NULLIF(current_setting('piping.inventory_correlation', true), '')
    ) ON CONFLICT (transaction_id, source_entity, local_id) DO UPDATE
        SET final_state = EXCLUDED.final_state;
    PERFORM sync_capture_refresh(transaction_key, source_key, local_key);
    RETURN COALESCE(NEW, OLD);
END $$;

CREATE FUNCTION sync_capture_inventory_junction() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    source_key text := TG_ARGV[0];
    owner_table text := TG_ARGV[1];
    local_column text := TG_ARGV[2];
    remote_column text := TG_ARGV[3];
    field_key text := TG_ARGV[4];
    transaction_key bigint;
    owner_key uuid;
    old_owner uuid;
    new_owner uuid;
    owner_row jsonb;
    member_values jsonb;
BEGIN
    IF NOT sync_capture_native_origin() THEN
        RETURN COALESCE(NEW, OLD);
    END IF;
    transaction_key := pg_current_xact_id()::text::bigint;
    IF TG_OP <> 'INSERT' THEN
        old_owner := (to_jsonb(OLD) ->> local_column)::uuid;
    END IF;
    IF TG_OP <> 'DELETE' THEN
        new_owner := (to_jsonb(NEW) ->> local_column)::uuid;
    END IF;
    FOR owner_key IN SELECT DISTINCT key FROM unnest(ARRAY[old_owner, new_owner]) AS owners(key) WHERE key IS NOT NULL ORDER BY key LOOP
        -- Serialize membership-only edits with other membership and row writers.
        EXECUTE format('SELECT to_jsonb(t) FROM public.%I t WHERE id=$1 FOR UPDATE', owner_table)
            INTO owner_row USING owner_key;
        EXECUTE format('SELECT coalesce(jsonb_agg(to_jsonb(%I) ORDER BY %I::text), ''[]''::jsonb) FROM public.%I WHERE %I=$1',
                       remote_column, remote_column, TG_TABLE_NAME, local_column)
            INTO member_values USING owner_key;
        -- BEFORE retains the actual first membership set, including for multirow
        -- statements and INSERT ... ON CONFLICT. AFTER reads the applied result.
        -- A skipped insert leaves equal sets, not a fabricated outbound edit.
        IF TG_WHEN = 'AFTER' AND NOT EXISTS (
            SELECT 1 FROM sync_captured_change
            WHERE transaction_id=transaction_key AND source_entity=source_key AND local_id=owner_key
              AND junction_preimages ? field_key
        ) THEN
            RAISE EXCEPTION 'inventory capture is missing its membership preimage' USING ERRCODE = 'check_violation';
        END IF;
        INSERT INTO sync_captured_change (
            transaction_id, source_entity, local_id, operation, first_preimage, final_state,
            junction_preimages, junction_final_states, origin, actor_id, correlation_id
        ) VALUES (
            transaction_key, source_key, owner_key, 'noop', owner_row, owner_row,
            jsonb_build_object(field_key, member_values), jsonb_build_object(field_key, member_values),
            'native', NULLIF(current_setting('piping.inventory_actor', true), '')::uuid,
            NULLIF(current_setting('piping.inventory_correlation', true), '')
        ) ON CONFLICT (transaction_id, source_entity, local_id) DO UPDATE SET
            junction_preimages = EXCLUDED.junction_preimages || sync_captured_change.junction_preimages,
            junction_final_states = sync_captured_change.junction_final_states || EXCLUDED.junction_final_states;
        PERFORM sync_capture_refresh(transaction_key, source_key, owner_key);
    END LOOP;
    RETURN COALESCE(NEW, OLD);
END $$;

CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON dcim_devicerole FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('dcim.device-roles');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON dcim_devicetype FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('dcim.device-types');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON dcim_device FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('dcim.devices');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON dcim_interface FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('dcim.interfaces');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON dcim_inventoryitem FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('dcim.inventory-items');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON dcim_macaddress FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('dcim.mac-addresses');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON dcim_manufacturer FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('dcim.manufacturers');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON dcim_moduletypeprofile FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('dcim.module-type-profiles');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON dcim_platform FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('dcim.platforms');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON dcim_region FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('dcim.regions');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON dcim_sitegroup FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('dcim.site-groups');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON dcim_site FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('dcim.sites');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON inventory_tag FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('extras.tags');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON custom_field FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('extras.custom-fields');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON ipam_ipaddress FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('ipam.ip-addresses');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON ipam_prefix FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('ipam.prefixes');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON ipam_service FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('ipam.services');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON ipam_vrf FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('ipam.vrfs');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON tenancy_tenant FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('tenancy.tenants');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON virtualization_clustergroup FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('virtualization.cluster-groups');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON virtualization_clustertype FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('virtualization.cluster-types');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON virtualization_cluster FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('virtualization.clusters');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON virtualization_vminterface FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('virtualization.interfaces');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON virtualization_virtualdisk FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('virtualization.virtual-disks');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON virtualization_virtualmachine FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('virtualization.virtual-machines');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON dcim_rackgroup FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('dcim.rack-groups');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON dcim_cablebundle FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('dcim.cable-bundles');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON dcim_modulebaytype FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('dcim.module-bay-types');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON dcim_coolingsource FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('dcim.cooling-sources');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON dcim_coolingfeed FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('dcim.cooling-feeds');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON dcim_coolingintake FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('dcim.cooling-intakes');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON dcim_coolingoutflow FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('dcim.cooling-outflows');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON dcim_coolingintaketemplate FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('dcim.cooling-intake-templates');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON dcim_coolingoutflowtemplate FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('dcim.cooling-outflow-templates');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON dcim_location FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('dcim.locations');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON dcim_rack FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('dcim.racks');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON dcim_cable FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('dcim.cables');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON dcim_moduletype FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('dcim.module-types');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON dcim_modulebaytemplate FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('dcim.module-bay-templates');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON dcim_modulebay FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('dcim.module-bays');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON dcim_module FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('dcim.modules');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON ipam_vlantranslationpolicy FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('ipam.vlan-translation-policies');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON users_ownergroup FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('users.owner-groups');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON users_owner FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('users.owners');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON tenancy_tenantgroup FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('tenancy.tenant-groups');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON dcim_consoleporttemplate FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('dcim.console-port-templates');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON dcim_consoleserverporttemplate FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('dcim.console-server-port-templates');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON dcim_devicebaytemplate FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('dcim.device-bay-templates');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON dcim_frontporttemplate FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('dcim.front-port-templates');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON dcim_interfacetemplate FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('dcim.interface-templates');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON dcim_inventoryitemtemplate FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('dcim.inventory-item-templates');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON dcim_poweroutlettemplate FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('dcim.power-outlet-templates');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON dcim_powerporttemplate FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('dcim.power-port-templates');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON dcim_rearporttemplate FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('dcim.rear-port-templates');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON dcim_porttemplatemapping FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('dcim.port-template-mappings');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON ipam_vlan FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('ipam.vlans');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON tenancy_contact FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('tenancy.contacts');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON tenancy_contactgroup FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('tenancy.contact-groups');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON tenancy_contactrole FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('tenancy.contact-roles');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON tenancy_contactassignment FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('tenancy.contact-assignments');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON inventory_application_role FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('data-flows.application-roles');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON inventory_application FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('data-flows.applications');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON inventory_dataflow_group FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('data-flows.dataflow-groups');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON inventory_dataflow FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('data-flows.dataflows');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON inventory_address_group FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('data-flows.objectalias');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON circuits_provider FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('circuits.providers');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON circuits_provideraccount FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('circuits.provider-accounts');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON circuits_providernetwork FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('circuits.provider-networks');
CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON ipam_vlangroup FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('ipam.vlan-groups');

-- Junction capture targets derived from the closed ENTITIES catalogue.
CREATE TRIGGER sync_capture_j_contact_groups_before BEFORE INSERT OR UPDATE OR DELETE ON tenancy_contact_groups FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_junction('tenancy.contacts','tenancy_contact','contact_id','contactgroup_id','groups');
CREATE TRIGGER sync_capture_j_contact_groups_after AFTER INSERT OR UPDATE OR DELETE ON tenancy_contact_groups FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_junction('tenancy.contacts','tenancy_contact','contact_id','contactgroup_id','groups');
CREATE TRIGGER sync_capture_j_interface_tagged_vlans_before BEFORE INSERT OR UPDATE OR DELETE ON dcim_interface_tagged_vlans FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_junction('dcim.interfaces','dcim_interface','interface_id','vlan_id','tagged_vlans');
CREATE TRIGGER sync_capture_j_interface_tagged_vlans_after AFTER INSERT OR UPDATE OR DELETE ON dcim_interface_tagged_vlans FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_junction('dcim.interfaces','dcim_interface','interface_id','vlan_id','tagged_vlans');
CREATE TRIGGER sync_capture_j_tag_object_types_before BEFORE INSERT OR UPDATE OR DELETE ON inventory_tag_object_type FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_junction('extras.tags','inventory_tag','tag_id','content_type_id','object_types');
CREATE TRIGGER sync_capture_j_tag_object_types_after AFTER INSERT OR UPDATE OR DELETE ON inventory_tag_object_type FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_junction('extras.tags','inventory_tag','tag_id','content_type_id','object_types');
CREATE TRIGGER sync_capture_j_custom_field_object_types_before BEFORE INSERT OR UPDATE OR DELETE ON custom_field_object_type FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_junction('extras.custom-fields','custom_field','custom_field_id','content_type_id','object_types');
CREATE TRIGGER sync_capture_j_custom_field_object_types_after AFTER INSERT OR UPDATE OR DELETE ON custom_field_object_type FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_junction('extras.custom-fields','custom_field','custom_field_id','content_type_id','object_types');
CREATE TRIGGER sync_capture_j_vm_interface_tagged_vlans_before BEFORE INSERT OR UPDATE OR DELETE ON virtualization_vminterface_tagged_vlans FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_junction('virtualization.interfaces','virtualization_vminterface','vminterface_id','vlan_id','tagged_vlans');
CREATE TRIGGER sync_capture_j_vm_interface_tagged_vlans_after AFTER INSERT OR UPDATE OR DELETE ON virtualization_vminterface_tagged_vlans FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_junction('virtualization.interfaces','virtualization_vminterface','vminterface_id','vlan_id','tagged_vlans');

-- Provider-neutral conflict vocabulary. Data and CHECK move in this one
-- version; no alias or dual wire value remains.
ALTER TABLE mapping_configurations
    DROP CONSTRAINT mapping_configurations_conflict_mode_check;
UPDATE mapping_configurations
SET conflict_mode = CASE conflict_mode
    WHEN 'netbox_wins' THEN 'source_wins'
    WHEN 'piping_wins' THEN 'target_wins'
    ELSE conflict_mode
END;
ALTER TABLE mapping_configurations
    ADD CONSTRAINT mapping_configurations_conflict_mode_check
    CHECK (conflict_mode IN ('source_wins', 'target_wins', 'last_write_wins', 'field_level'));


-- PIP-678: restore the true owner preimage when a captured junction cascades.
--
-- 0048's junction capture can create the journal row before the parent AFTER
-- trigger (custom_field and inventory_tag object-type scope). The owner row is
-- already absent there, so the row starts with NULL preimage and final state.
-- The parent trigger then updated only final_state, and sync_capture_refresh
-- classified NULL/NULL as noop. Fill first_preimage only when the stored row
-- has neither a preimage nor a final state (junction-created) and the parent
-- event carries a real OLD. A row created earlier in the same transaction has
-- final_state set, so create+delete stays noop. No table or data change; only
-- this function is replaced.

CREATE OR REPLACE FUNCTION public.sync_capture_inventory_row()
 RETURNS trigger
 LANGUAGE plpgsql
AS $function$
DECLARE
    source_key text := TG_ARGV[0];
    transaction_key bigint;
    local_key uuid;
    before_row jsonb;
    after_row jsonb;
BEGIN
    IF NOT sync_capture_native_origin() THEN
        RETURN COALESCE(NEW, OLD);
    END IF;
    transaction_key := pg_current_xact_id()::text::bigint;
    IF TG_OP <> 'INSERT' THEN
        before_row := to_jsonb(OLD);
        local_key := OLD.id;
    END IF;
    IF TG_OP <> 'DELETE' THEN
        after_row := to_jsonb(NEW);
        local_key := NEW.id;
    END IF;
    IF TG_OP = 'UPDATE' AND OLD.id IS DISTINCT FROM NEW.id THEN
        RAISE EXCEPTION 'inventory capture requires immutable row identity' USING ERRCODE = 'check_violation';
    END IF;
    INSERT INTO sync_captured_change (
        transaction_id, source_entity, local_id, operation, first_preimage, final_state,
        origin, actor_id, correlation_id
    ) VALUES (
        transaction_key, source_key, local_key, 'noop', before_row, after_row,
        'native', NULLIF(current_setting('piping.inventory_actor', true), '')::uuid,
        NULLIF(current_setting('piping.inventory_correlation', true), '')
    ) ON CONFLICT (transaction_id, source_entity, local_id) DO UPDATE
        SET final_state = EXCLUDED.final_state,
            first_preimage = CASE
                WHEN sync_captured_change.first_preimage IS NULL
                 AND sync_captured_change.final_state IS NULL
                 AND EXCLUDED.first_preimage IS NOT NULL
                THEN EXCLUDED.first_preimage
                ELSE sync_captured_change.first_preimage
            END;
    PERFORM sync_capture_refresh(transaction_key, source_key, local_key);
    RETURN COALESCE(NEW, OLD);
END $function$;


-- PIP-261 static monitoring target groups. Additive only: two new tables and
-- their indexes. No row of `monitoring_exporter_assignment` is read, rewritten
-- or deleted, so existing service-discovery configuration is untouched.
--
-- Rollback: export the group and target rows first, then
--   DROP TABLE monitoring_static_target;
--   DROP TABLE monitoring_static_target_group;

CREATE TABLE monitoring_static_target_group (
    id uuid DEFAULT uuidv7() NOT NULL,
    name varchar(255) NOT NULL,
    slug varchar(128) NOT NULL,
    exporter_id uuid NOT NULL,
    description text,
    owner text,
    scheme varchar(16) NOT NULL DEFAULT 'http',
    default_port integer,
    metrics_path varchar(255) NOT NULL DEFAULT '/metrics',
    job varchar(128),
    labels jsonb NOT NULL DEFAULT '{}'::jsonb,
    enabled boolean NOT NULL DEFAULT true,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT monitoring_static_target_group_pkey PRIMARY KEY (id),
    CONSTRAINT monitoring_static_target_group_slug_key UNIQUE (slug),
    CONSTRAINT monitoring_static_target_group_exporter_fkey
        FOREIGN KEY (exporter_id) REFERENCES monitoring_exporter(id) ON DELETE RESTRICT,
    CONSTRAINT monitoring_static_target_group_name_check
        CHECK (length(btrim(name)) BETWEEN 1 AND 255),
    CONSTRAINT monitoring_static_target_group_scheme_check
        CHECK (scheme IN ('http', 'https')),
    CONSTRAINT monitoring_static_target_group_default_port_check
        CHECK (default_port IS NULL OR (default_port >= 1 AND default_port <= 65535)),
    CONSTRAINT monitoring_static_target_group_metrics_path_check
        CHECK (length(btrim(metrics_path)) > 0),
    CONSTRAINT monitoring_static_target_group_job_check
        CHECK (job IS NULL OR length(btrim(job)) BETWEEN 1 AND 128),
    CONSTRAINT monitoring_static_target_group_labels_object_check
        CHECK (jsonb_typeof(labels) = 'object')
);

CREATE TABLE monitoring_static_target (
    id uuid DEFAULT uuidv7() NOT NULL,
    group_id uuid NOT NULL,
    address varchar(255) NOT NULL,
    labels jsonb NOT NULL DEFAULT '{}'::jsonb,
    enabled boolean NOT NULL DEFAULT true,
    sort_order integer NOT NULL DEFAULT 0,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT monitoring_static_target_pkey PRIMARY KEY (id),
    CONSTRAINT monitoring_static_target_group_address_key UNIQUE (group_id, address),
    CONSTRAINT monitoring_static_target_group_fkey
        FOREIGN KEY (group_id) REFERENCES monitoring_static_target_group(id) ON DELETE CASCADE,
    CONSTRAINT monitoring_static_target_address_check
        CHECK (length(btrim(address)) BETWEEN 1 AND 255),
    CONSTRAINT monitoring_static_target_labels_object_check
        CHECK (jsonb_typeof(labels) = 'object')
);

CREATE INDEX monitoring_static_target_group_id_idx
    ON monitoring_static_target (group_id);


-- Cohesive inventory saved-filter owner (PIP-390 / PIP-418).
-- Stores typed query AST objects scoped to canonical inventory content types
-- with explicit private/shared visibility and owner enforcement.

CREATE TABLE inventory_saved_filter (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    name TEXT NOT NULL CHECK (char_length(btrim(name)) BETWEEN 1 AND 120),
    slug TEXT NOT NULL CHECK (char_length(btrim(slug)) BETWEEN 1 AND 120),
    description TEXT NOT NULL DEFAULT '',
    object_types TEXT[] NOT NULL CHECK (cardinality(object_types) >= 1),
    visibility TEXT NOT NULL CHECK (visibility IN ('private', 'shared')),
    owner_user_id UUID NOT NULL REFERENCES public.identity_user(id) ON DELETE CASCADE,
    is_default BOOLEAN NOT NULL DEFAULT FALSE,
    query_ast JSONB NOT NULL CHECK (jsonb_typeof(query_ast) = 'object'),
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE UNIQUE INDEX uq_inventory_saved_filter_private_slug
    ON inventory_saved_filter (owner_user_id, slug)
    WHERE visibility = 'private';

CREATE UNIQUE INDEX uq_inventory_saved_filter_shared_slug
    ON inventory_saved_filter (slug)
    WHERE visibility = 'shared';

CREATE INDEX idx_inventory_saved_filter_owner
    ON inventory_saved_filter (owner_user_id, visibility);

CREATE INDEX idx_inventory_saved_filter_object_types
    ON inventory_saved_filter USING GIN (object_types);


-- Inventory custom links with strict fixed-origin HTTP(S) URL policy (PIP-393).

CREATE TABLE inventory_custom_link (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    name TEXT NOT NULL CHECK (char_length(btrim(name)) BETWEEN 1 AND 120),
    slug TEXT NOT NULL UNIQUE CHECK (char_length(btrim(slug)) BETWEEN 1 AND 120),
    object_types TEXT[] NOT NULL CHECK (cardinality(object_types) >= 1),
    label_template TEXT NOT NULL CHECK (char_length(btrim(label_template)) BETWEEN 1 AND 120),
    origin TEXT NOT NULL CHECK (char_length(btrim(origin)) BETWEEN 1 AND 256),
    path_template TEXT NOT NULL DEFAULT '/' CHECK (char_length(path_template) <= 1024),
    query_template JSONB NOT NULL DEFAULT '{}'::jsonb CHECK (jsonb_typeof(query_template) = 'object'),
    new_window BOOLEAN NOT NULL DEFAULT TRUE,
    enabled BOOLEAN NOT NULL DEFAULT TRUE,
    weight INTEGER NOT NULL DEFAULT 100,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX idx_inventory_custom_link_object_types
    ON inventory_custom_link USING GIN (object_types);


-- PIP-253: Add explicit mode (include / exclude / override) and priority
-- to monitoring_profile_assignment. Existing rows migrate cleanly as 'include'
-- with priority 0, preserving additive baseline behavior.

ALTER TABLE monitoring_profile_assignment
    ADD COLUMN IF NOT EXISTS mode character varying(16) NOT NULL DEFAULT 'include',
    ADD COLUMN IF NOT EXISTS priority integer NOT NULL DEFAULT 0;

ALTER TABLE monitoring_profile_assignment
    DROP CONSTRAINT IF EXISTS monitoring_profile_assignment_mode_check;

ALTER TABLE monitoring_profile_assignment
    ADD CONSTRAINT monitoring_profile_assignment_mode_check
    CHECK (mode IN ('include', 'exclude', 'override'));


-- PIP-257: Reusable monitoring_access_profile describing exporter transport
-- (direct_http, mtls_gateway, static), target source, scheme, port, metrics
-- path template, labels, and collector-side TLS file references (never secret
-- values). Existing profiles/assignments with NULL access_profile_id remain
-- implicit direct_http.

CREATE TABLE IF NOT EXISTS monitoring_access_profile (
    id uuid DEFAULT uuidv7() NOT NULL,
    name character varying(128) NOT NULL,
    slug character varying(128) NOT NULL,
    description text DEFAULT ''::text NOT NULL,
    mode character varying(32) DEFAULT 'direct_http'::character varying NOT NULL,
    target_source character varying(64) DEFAULT 'primary_ip'::character varying NOT NULL,
    scheme character varying(16) DEFAULT 'http'::character varying NOT NULL,
    port integer,
    metrics_path_template character varying(255) DEFAULT '/metrics'::character varying NOT NULL,
    labels jsonb DEFAULT '{}'::jsonb NOT NULL,
    tls_ca_file character varying(255),
    tls_cert_file character varying(255),
    tls_key_file character varying(255),
    tls_server_name character varying(255),
    tls_insecure_skip_verify boolean DEFAULT false NOT NULL,
    enabled boolean DEFAULT true NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT monitoring_access_profile_pkey PRIMARY KEY (id),
    CONSTRAINT monitoring_access_profile_slug_key UNIQUE (slug),
    CONSTRAINT monitoring_access_profile_mode_check CHECK (
        mode IN ('direct_http', 'mtls_gateway', 'static')
    ),
    CONSTRAINT monitoring_access_profile_scheme_check CHECK (
        scheme IN ('http', 'https')
    ),
    CONSTRAINT monitoring_access_profile_port_check CHECK (
        port IS NULL OR (port >= 1 AND port <= 65535)
    )
);

ALTER TABLE monitoring_profile
    ADD COLUMN IF NOT EXISTS access_profile_id uuid
    REFERENCES monitoring_access_profile(id) ON DELETE RESTRICT;


-- PIP-445 / PIP-446: Cohesive inventory BGP session owner supporting both
-- explicit `static` (remote_ip_id) and `listen_prefix` (remote_prefix_id)
-- modes with DB-enforced mutual exclusion and local Device/VM XOR.

CREATE TABLE IF NOT EXISTS inventory_bgp_session (
    id uuid DEFAULT uuidv7() NOT NULL,
    name character varying(128) NOT NULL,
    status character varying(32) DEFAULT 'active'::character varying NOT NULL,
    mode character varying(32) DEFAULT 'static'::character varying NOT NULL,
    address_family character varying(16) DEFAULT 'ipv4_unicast'::character varying NOT NULL,
    local_device_id uuid REFERENCES dcim_device(id) ON DELETE RESTRICT,
    local_vm_id uuid REFERENCES virtualization_virtualmachine(id) ON DELETE RESTRICT,
    local_asn_id uuid NOT NULL REFERENCES ipam_asn(id) ON DELETE RESTRICT,
    remote_asn_id uuid NOT NULL REFERENCES ipam_asn(id) ON DELETE RESTRICT,
    local_ip_id uuid NOT NULL REFERENCES ipam_ipaddress(id) ON DELETE RESTRICT,
    remote_ip_id uuid REFERENCES ipam_ipaddress(id) ON DELETE RESTRICT,
    remote_prefix_id uuid REFERENCES ipam_prefix(id) ON DELETE RESTRICT,
    description text DEFAULT ''::text NOT NULL,
    comments text DEFAULT ''::text NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT inventory_bgp_session_pkey PRIMARY KEY (id),
    CONSTRAINT inventory_bgp_session_status_check CHECK (
        status IN ('draft', 'active', 'disabled')
    ),
    CONSTRAINT inventory_bgp_session_mode_check CHECK (
        mode IN ('static', 'listen_prefix')
    ),
    CONSTRAINT inventory_bgp_session_family_check CHECK (
        address_family IN ('ipv4_unicast', 'ipv6_unicast')
    ),
    CONSTRAINT inventory_bgp_session_local_host_xor CHECK (
        (local_device_id IS NOT NULL AND local_vm_id IS NULL)
        OR (local_device_id IS NULL AND local_vm_id IS NOT NULL)
    ),
    CONSTRAINT inventory_bgp_session_remote_mode_xor CHECK (
        (mode = 'static' AND remote_ip_id IS NOT NULL AND remote_prefix_id IS NULL)
        OR (mode = 'listen_prefix' AND remote_prefix_id IS NOT NULL AND remote_ip_id IS NULL)
    )
);

CREATE INDEX IF NOT EXISTS inventory_bgp_session_local_device_idx
    ON inventory_bgp_session (local_device_id) WHERE local_device_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS inventory_bgp_session_local_vm_idx
    ON inventory_bgp_session (local_vm_id) WHERE local_vm_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS inventory_bgp_session_asns_idx
    ON inventory_bgp_session (local_asn_id, remote_asn_id);


-- Transactional DB-backed uniqueness for scalar non-secret custom fields (PIP-386).
--
-- Scope: (custom_field_id, content_type_id, normalized_value).
-- Null, empty, secret, boolean, JSON, and multi-value fields are excluded.
-- Triggers on every inventory table with `custom_field_data jsonb` and `id uuid`
-- keep reservations atomically in sync across direct, bulk, import, and sync writes.
-- Rolling back or disabling `enforce_unique` drops only reservations and preserves
-- all values in `custom_field_data`.

CREATE TABLE IF NOT EXISTS custom_field_unique_value (
    custom_field_id UUID NOT NULL REFERENCES custom_field(id) ON DELETE CASCADE,
    content_type_id UUID NOT NULL REFERENCES inventory_content_type(id) ON DELETE CASCADE,
    entity_id UUID NOT NULL,
    normalized_value TEXT NOT NULL,
    PRIMARY KEY (custom_field_id, content_type_id, entity_id),
    CONSTRAINT uq_custom_field_unique_value
        UNIQUE (custom_field_id, content_type_id, normalized_value)
);

CREATE INDEX IF NOT EXISTS idx_custom_field_unique_value_entity
    ON custom_field_unique_value (content_type_id, entity_id);

CREATE OR REPLACE FUNCTION custom_field_unique_key(
    p_field_type TEXT,
    p_value JSONB
) RETURNS TEXT
LANGUAGE plpgsql
IMMUTABLE
AS $$
DECLARE
    v_text TEXT;
BEGIN
    IF p_value IS NULL OR jsonb_typeof(p_value) = 'null' THEN
        RETURN NULL;
    END IF;

    IF p_field_type IN ('text', 'longtext', 'url', 'select', 'date', 'datetime', 'object') THEN
        v_text := btrim(p_value #>> '{}');
        IF v_text IS NULL OR v_text = '' THEN
            RETURN NULL;
        END IF;
        RETURN v_text;
    END IF;

    IF p_field_type IN ('integer', 'decimal') THEN
        v_text := btrim(p_value #>> '{}');
        IF v_text IS NULL OR v_text = '' THEN
            RETURN NULL;
        END IF;
        RETURN trim_scale(v_text::numeric)::text;
    END IF;

    -- boolean, json, multiselect, multiobject do not participate in uniqueness.
    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION trg_enforce_custom_field_uniqueness()
RETURNS TRIGGER
LANGUAGE plpgsql
AS $$
DECLARE
    v_content_type_id UUID := TG_ARGV[0]::uuid;
    v_cf RECORD;
    v_key TEXT;
BEGIN
    IF TG_OP = 'DELETE' THEN
        DELETE FROM custom_field_unique_value
         WHERE content_type_id = v_content_type_id
           AND entity_id = OLD.id;
        RETURN OLD;
    END IF;

    IF TG_OP = 'UPDATE' AND NEW.custom_field_data IS NOT DISTINCT FROM OLD.custom_field_data THEN
        RETURN NEW;
    END IF;

    FOR v_cf IN
        SELECT cf.id, cf.name, cf.field_type
          FROM custom_field cf
          JOIN custom_field_object_type cfot
            ON cfot.custom_field_id = cf.id
         WHERE cfot.content_type_id = v_content_type_id
           AND cf.enforce_unique = TRUE
           AND cf.is_secret = FALSE
    LOOP
        v_key := custom_field_unique_key(v_cf.field_type, NEW.custom_field_data -> v_cf.name);
        IF v_key IS NULL THEN
            DELETE FROM custom_field_unique_value
             WHERE custom_field_id = v_cf.id
               AND content_type_id = v_content_type_id
               AND entity_id = NEW.id;
        ELSE
            INSERT INTO custom_field_unique_value (
                custom_field_id,
                content_type_id,
                entity_id,
                normalized_value
            ) VALUES (
                v_cf.id,
                v_content_type_id,
                NEW.id,
                v_key
            )
            ON CONFLICT (custom_field_id, content_type_id, entity_id)
            DO UPDATE SET normalized_value = EXCLUDED.normalized_value;
        END IF;
    END LOOP;

    RETURN NEW;
END;
$$;

DO $$
DECLARE
    v_subject RECORD;
BEGIN
    FOR v_subject IN
        SELECT c.id AS content_type_id, r.relname::text AS table_name
          FROM inventory_content_type c
          JOIN pg_class r
            ON r.relname = inventory_content_type_table(c.app_label, c.model)
          JOIN pg_namespace n
            ON n.oid = r.relnamespace
         WHERE n.nspname = 'public'
           AND r.relkind IN ('r', 'p')
           AND EXISTS (
               SELECT 1
                 FROM pg_attribute a
                WHERE a.attrelid = r.oid
                  AND a.attname = 'custom_field_data'
                  AND a.atttypid = 'jsonb'::regtype
                  AND NOT a.attisdropped
           )
           AND EXISTS (
               SELECT 1
                 FROM pg_attribute a
                 JOIN pg_index i
                   ON i.indrelid = r.oid
                  AND i.indisprimary
                  AND i.indnatts = 1
                  AND a.attnum = ANY(i.indkey)
                WHERE a.attrelid = r.oid
                  AND a.attname = 'id'
                  AND a.atttypid = 'uuid'::regtype
                  AND NOT a.attisdropped
           )
    LOOP
        EXECUTE format(
            'DROP TRIGGER IF EXISTS trg_custom_field_unique_value ON %I',
            v_subject.table_name
        );
        EXECUTE format(
            'CREATE TRIGGER trg_custom_field_unique_value '
            'AFTER INSERT OR UPDATE OR DELETE ON %I '
            'FOR EACH ROW EXECUTE FUNCTION trg_enforce_custom_field_uniqueness(%L)',
            v_subject.table_name,
            v_subject.content_type_id::text
        );
    END LOOP;
END;
$$;


-- Run inside the caller's READ COMMITTED transaction. Lock the Site before
-- deciding whether its ASN array needs a rewrite without capture.
SELECT pg_catalog.set_config('piping.site_asn_guard_lock_timeout', pg_catalog.current_setting('lock_timeout'), true);
SELECT pg_catalog.set_config('piping.site_asn_guard_search_path', pg_catalog.current_setting('search_path'), true);
SELECT pg_catalog.set_config('piping.site_asn_guard_rewrite', 'off', true);
SELECT pg_catalog.set_config('lock_timeout', '5s', true);

LOCK TABLE public.dcim_site IN SHARE ROW EXCLUSIVE MODE;

DO $$
BEGIN
    IF NOT COALESCE(
        pg_catalog.to_regclass('dcim_site') = 'public.dcim_site'::pg_catalog.regclass
        AND pg_catalog.to_regclass('ipam_asn') = 'public.ipam_asn'::pg_catalog.regclass
        AND pg_catalog.to_regclass('dcim_site_asns') = 'public.dcim_site_asns'::pg_catalog.regclass
        AND pg_catalog.to_regclass('_sqlx_migrations') = 'public._sqlx_migrations'::pg_catalog.regclass,
        false
    ) THEN
        RAISE EXCEPTION 'Site–ASN migration requires the public inventory and SQLx ledger';
    END IF;

    PERFORM pg_catalog.set_config('search_path', 'pg_catalog, public, pg_temp', true);

    IF NOT EXISTS (
        SELECT FROM pg_catalog.pg_trigger
        WHERE tgrelid = 'public.dcim_site'::pg_catalog.regclass
          AND tgname = 'sync_capture_row'
          AND tgfoid = 'public.sync_capture_inventory_row()'::pg_catalog.regprocedure
          AND tgenabled = 'O' AND NOT tgisinternal AND tgparentid = 0
          AND tgtype = 29 AND tgqual IS NULL AND tgnargs = 1
          AND tgargs = convert_to('dcim.sites', 'UTF8') || decode('00', 'hex')
    ) THEN
        RAISE EXCEPTION 'unexpected Site synchronization capture trigger';
    END IF;

    IF EXISTS (SELECT FROM public.dcim_site WHERE cardinality(asns) > 0) THEN
        PERFORM pg_catalog.set_config('piping.site_asn_guard_rewrite', 'on', true);
        LOCK TABLE public.ipam_asn, public.dcim_site_asns IN SHARE ROW EXCLUSIVE MODE;
        ALTER TABLE public.dcim_site DISABLE TRIGGER sync_capture_row;
    END IF;
END;
$$;


-- Reconcile Site-ASN relation onto canonical UUID join table `dcim_site_asns` (PIP-444).
--
-- Preflights every legacy numeric entry in `dcim_site.asns` against `ipam_asn.asn`:
--   - 0 matches (unknown ASN): aborts transaction atomically without creating ASNs.
--   - >1 matches (ambiguous ASN): aborts transaction atomically without guessing.
--   - 1 match: inserts `(site_id, asn_id)` into `dcim_site_asns` idempotently.
-- Clears legacy `dcim_site.asns` array once all rows are migrated so `dcim_site_asns`
-- is the single canonical owner.

DO $$
DECLARE
    v_site RECORD;
    v_asn_num BIGINT;
    v_match_count INTEGER;
    v_asn_id UUID;
BEGIN
    FOR v_site IN
        SELECT id, name, asns
          FROM dcim_site
         WHERE cardinality(asns) > 0
         ORDER BY id
    LOOP
        FOREACH v_asn_num IN ARRAY v_site.asns
        LOOP
            SELECT COUNT(*), MIN(id::text)::uuid
              INTO v_match_count, v_asn_id
              FROM ipam_asn
             WHERE asn = v_asn_num;

            IF v_match_count = 0 THEN
                RAISE EXCEPTION
                    'PIP-444 preflight failed: site % (%) references unknown ASN %',
                    v_site.id, v_site.name, v_asn_num;
            ELSIF v_match_count > 1 THEN
                RAISE EXCEPTION
                    'PIP-444 preflight failed: site % (%) references ambiguous ASN % (% matches)',
                    v_site.id, v_site.name, v_asn_num, v_match_count;
            END IF;

            INSERT INTO dcim_site_asns (site_id, asn_id)
            VALUES (v_site.id, v_asn_id)
            ON CONFLICT (site_id, asn_id) DO NOTHING;
        END LOOP;
    END LOOP;

    UPDATE dcim_site
       SET asns = '{}'::bigint[]
     WHERE cardinality(asns) > 0;
END;
$$;


-- Restore the guard's trigger and transaction settings before later SQL runs.
DO $$
DECLARE
    v_rewrite BOOLEAN;
BEGIN
    v_rewrite := pg_catalog.current_setting('piping.site_asn_guard_rewrite') = 'on';
    IF v_rewrite THEN
        ALTER TABLE public.dcim_site ENABLE TRIGGER sync_capture_row;

        IF NOT EXISTS (
            SELECT FROM pg_catalog.pg_trigger
            WHERE tgrelid = 'public.dcim_site'::pg_catalog.regclass
              AND tgname = 'sync_capture_row'
              AND tgfoid = 'public.sync_capture_inventory_row()'::pg_catalog.regprocedure
              AND tgenabled = 'O' AND NOT tgisinternal AND tgparentid = 0
              AND tgtype = 29 AND tgqual IS NULL AND tgnargs = 1
              AND tgargs = convert_to('dcim.sites', 'UTF8') || decode('00', 'hex')
        ) THEN
            RAISE EXCEPTION 'unexpected Site synchronization capture trigger';
        END IF;
    END IF;

    PERFORM pg_catalog.set_config(
        'search_path',
        pg_catalog.current_setting('piping.site_asn_guard_search_path'),
        true
    );
    PERFORM pg_catalog.set_config(
        'lock_timeout',
        pg_catalog.current_setting('piping.site_asn_guard_lock_timeout'),
        true
    );
END;
$$;


-- Config Context Profiles backed by shared offline JSON Schema compiler (PIP-376, PIP-375).
-- `profile_id` on `config_context` is optional so existing rows remain valid.

CREATE TABLE IF NOT EXISTS config_context_profile (
    id UUID PRIMARY KEY DEFAULT uuidv7(),
    name VARCHAR(100) NOT NULL UNIQUE,
    description TEXT NOT NULL DEFAULT '',
    schema JSONB NOT NULL,
    revision BIGINT NOT NULL DEFAULT 1,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

ALTER TABLE config_context
    ADD COLUMN IF NOT EXISTS profile_id UUID
    REFERENCES config_context_profile(id) ON DELETE SET NULL;

CREATE INDEX IF NOT EXISTS idx_config_context_profile_id
    ON config_context (profile_id)
    WHERE profile_id IS NOT NULL;


-- Config templates backed by the shared bounded MiniJinja renderer (PIP-374, PIP-373, PIP-384).

CREATE TABLE IF NOT EXISTS config_template (
    id UUID PRIMARY KEY DEFAULT uuidv7(),
    name VARCHAR(100) NOT NULL UNIQUE,
    description TEXT NOT NULL DEFAULT '',
    template_code TEXT NOT NULL,
    mime_type VARCHAR(100) NOT NULL DEFAULT 'text/plain; charset=utf-8',
    file_extension VARCHAR(32) NOT NULL DEFAULT '',
    output_policy VARCHAR(32) NOT NULL DEFAULT 'text'
        CHECK (output_policy IN ('text', 'json', 'csv', 'yaml')),
    environment_params JSONB NOT NULL DEFAULT '{}'::jsonb,
    revision BIGINT NOT NULL DEFAULT 1,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);


-- Export templates sharing the canonical bounded MiniJinja renderer (PIP-384).

CREATE TABLE IF NOT EXISTS export_template (
    id UUID PRIMARY KEY DEFAULT uuidv7(),
    name VARCHAR(100) NOT NULL UNIQUE,
    object_type VARCHAR(100) NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    template_code TEXT NOT NULL,
    mime_type VARCHAR(100) NOT NULL DEFAULT 'text/plain; charset=utf-8',
    file_extension VARCHAR(32) NOT NULL DEFAULT 'txt',
    output_policy VARCHAR(32) NOT NULL DEFAULT 'text'
        CHECK (output_policy IN ('text', 'json', 'csv', 'yaml')),
    as_attachment BOOLEAN NOT NULL DEFAULT true,
    revision BIGINT NOT NULL DEFAULT 1,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS idx_export_template_object_type
    ON export_template (object_type);


-- Atomic object change history (safe diff projection) and manual journal entries (PIP-369, PIP-370).
--
-- Trigger-backed recording ensures:
--   - Every CRUD, bulk, import, and sync mutation writes history in the same DB transaction.
--   - Transaction rollback creates zero history rows.
--   - Secret/credential fields are stripped before persisting prechange_data/postchange_data.

CREATE TABLE IF NOT EXISTS inventory_object_change (
    id UUID PRIMARY KEY DEFAULT uuidv7(),
    content_type_id UUID REFERENCES inventory_content_type(id) ON DELETE SET NULL,
    object_type VARCHAR(100) NOT NULL,
    object_id UUID NOT NULL,
    object_repr VARCHAR(255) NOT NULL DEFAULT '',
    action VARCHAR(16) NOT NULL CHECK (action IN ('create', 'update', 'delete')),
    actor_id VARCHAR(128),
    request_id VARCHAR(128),
    prechange_data JSONB,
    postchange_data JSONB,
    changed_fields TEXT[] NOT NULL DEFAULT '{}'::text[],
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS idx_inventory_object_change_subject
    ON inventory_object_change (object_type, object_id, created_at DESC, id DESC);

CREATE INDEX IF NOT EXISTS idx_inventory_object_change_created
    ON inventory_object_change (created_at DESC, id DESC);

CREATE TABLE IF NOT EXISTS inventory_journal_entry (
    id UUID PRIMARY KEY DEFAULT uuidv7(),
    content_type_id UUID REFERENCES inventory_content_type(id) ON DELETE SET NULL,
    object_type VARCHAR(100) NOT NULL,
    object_id UUID NOT NULL,
    kind VARCHAR(32) NOT NULL DEFAULT 'info'
        CHECK (kind IN ('info', 'success', 'warning', 'danger')),
    comments TEXT NOT NULL,
    author_id VARCHAR(128) NOT NULL,
    author_name VARCHAR(255) NOT NULL DEFAULT '',
    edit_history JSONB NOT NULL DEFAULT '[]'::jsonb,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS idx_inventory_journal_entry_subject
    ON inventory_journal_entry (object_type, object_id, created_at DESC, id DESC);

CREATE OR REPLACE FUNCTION inventory_safe_change_projection(p_row JSONB)
RETURNS JSONB
LANGUAGE plpgsql
IMMUTABLE
AS $$
DECLARE
    v_result JSONB := '{}'::jsonb;
    v_key TEXT;
    v_val JSONB;
BEGIN
    IF p_row IS NULL OR jsonb_typeof(p_row) <> 'object' THEN
        RETURN NULL;
    END IF;

    FOR v_key, v_val IN SELECT key, value FROM jsonb_each(p_row)
    LOOP
        -- Never store secret/credential fields or raw custom_field_data in history diffs.
        IF v_key ~* '(password|secret|token|auth_key|private_key|encrypted|credential)'
           OR v_key = 'custom_field_data' THEN
            CONTINUE;
        END IF;
        v_result := v_result || jsonb_build_object(v_key, v_val);
    END LOOP;

    RETURN v_result;
END;
$$;

CREATE OR REPLACE FUNCTION trg_record_inventory_object_change()
RETURNS TRIGGER
LANGUAGE plpgsql
AS $$
DECLARE
    v_object_type TEXT := TG_ARGV[0];
    v_content_type_id UUID := NULLIF(TG_ARGV[1], '')::uuid;
    v_actor_id TEXT := NULLIF(current_setting('piping.actor_id', true), '');
    v_request_id TEXT := NULLIF(current_setting('piping.request_id', true), '');
    v_pre JSONB;
    v_post JSONB;
    v_changed TEXT[];
    v_object_id UUID;
    v_repr TEXT;
    v_action TEXT;
BEGIN
    IF TG_OP = 'INSERT' THEN
        v_action := 'create';
        v_object_id := NEW.id;
        v_post := inventory_safe_change_projection(to_jsonb(NEW));
        v_repr := left(COALESCE(v_post ->> 'name', v_post ->> 'address', v_post ->> 'prefix', v_post ->> 'cid', v_object_id::text), 255);
        v_changed := ARRAY(SELECT jsonb_object_keys(v_post) ORDER BY 1);
    ELSIF TG_OP = 'DELETE' THEN
        v_action := 'delete';
        v_object_id := OLD.id;
        v_pre := inventory_safe_change_projection(to_jsonb(OLD));
        v_repr := left(COALESCE(v_pre ->> 'name', v_pre ->> 'address', v_pre ->> 'prefix', v_pre ->> 'cid', v_object_id::text), 255);
        v_changed := ARRAY(SELECT jsonb_object_keys(v_pre) ORDER BY 1);
    ELSE
        v_action := 'update';
        v_object_id := NEW.id;
        v_pre := inventory_safe_change_projection(to_jsonb(OLD));
        v_post := inventory_safe_change_projection(to_jsonb(NEW));
        v_repr := left(COALESCE(v_post ->> 'name', v_post ->> 'address', v_post ->> 'prefix', v_post ->> 'cid', v_object_id::text), 255);
        v_changed := ARRAY(
            SELECT k
              FROM (
                  SELECT jsonb_object_keys(v_pre) AS k
                  UNION
                  SELECT jsonb_object_keys(v_post) AS k
              ) keys
             WHERE (v_pre -> k) IS DISTINCT FROM (v_post -> k)
               AND k NOT IN ('updated_at', 'last_updated', 'piping_synced_at')
             ORDER BY k
        );
        IF cardinality(v_changed) = 0 THEN
            RETURN NEW;
        END IF;
    END IF;

    INSERT INTO inventory_object_change (
        content_type_id,
        object_type,
        object_id,
        object_repr,
        action,
        actor_id,
        request_id,
        prechange_data,
        postchange_data,
        changed_fields
    ) VALUES (
        v_content_type_id,
        v_object_type,
        v_object_id,
        v_repr,
        v_action,
        v_actor_id,
        v_request_id,
        v_pre,
        v_post,
        COALESCE(v_changed, '{}'::text[])
    );

    IF TG_OP = 'DELETE' THEN
        RETURN OLD;
    END IF;
    RETURN NEW;
END;
$$;

DO $$
DECLARE
    v_target RECORD;
BEGIN
    FOR v_target IN
        SELECT c.id AS content_type_id,
               c.app_label || '.' || c.model AS object_type,
               r.relname::text AS table_name
          FROM inventory_content_type c
          JOIN pg_class r
            ON r.relname = inventory_content_type_table(c.app_label, c.model)
          JOIN pg_namespace n
            ON n.oid = r.relnamespace
         WHERE n.nspname = 'public'
           AND r.relkind IN ('r', 'p')
           AND r.relname IN (
               'dcim_device',
               'dcim_site',
               'ipam_ipaddress',
               'ipam_prefix',
               'virtualization_virtualmachine',
               'dcim_rack',
               'circuits_circuit',
               'ipam_vlan',
               'ipam_asn',
               'dcim_interface'
           )
    LOOP
        EXECUTE format(
            'DROP TRIGGER IF EXISTS trg_inventory_object_change ON %I',
            v_target.table_name
        );
        EXECUTE format(
            'CREATE TRIGGER trg_inventory_object_change '
            'AFTER INSERT OR UPDATE OR DELETE ON %I '
            'FOR EACH ROW EXECUTE FUNCTION trg_record_inventory_object_change(%L, %L)',
            v_target.table_name,
            v_target.object_type,
            v_target.content_type_id::text
        );
    END LOOP;
END;
$$;


-- Codify owner/owner-group semantics separately from tenancy/ACL and preflight
-- all existing `owner_id` references across inventory tables (PIP-371).
--
-- Fail-closed preflight: any dangling/unresolvable `owner_id` aborts the
-- migration atomically with table + count diagnostics, without heuristic
-- reassignment. Rollback preserves all existing `owner_id` references.

DO $$
DECLARE
    v_tbl RECORD;
    v_dangling BIGINT;
BEGIN
    FOR v_tbl IN
        SELECT c.app_label || '.' || c.model AS object_type,
               r.relname::text AS table_name
          FROM inventory_content_type c
          JOIN pg_class r
            ON r.relname = inventory_content_type_table(c.app_label, c.model)
          JOIN pg_namespace n
            ON n.oid = r.relnamespace
         WHERE n.nspname = 'public'
           AND r.relkind IN ('r', 'p')
           AND EXISTS (
               SELECT 1
                 FROM pg_attribute a
                WHERE a.attrelid = r.oid
                  AND a.attname = 'owner_id'
                  AND a.atttypid = 'uuid'::regtype
                  AND NOT a.attisdropped
           )
         ORDER BY r.relname
    LOOP
        EXECUTE format(
            'SELECT COUNT(*) FROM %I t WHERE t.owner_id IS NOT NULL '
            'AND NOT EXISTS (SELECT 1 FROM users_owner o WHERE o.id = t.owner_id)',
            v_tbl.table_name
        ) INTO v_dangling;

        IF v_dangling > 0 THEN
            RAISE EXCEPTION
                'PIP-371 preflight failed: table % (%) has % dangling owner_id reference(s) missing from users_owner',
                v_tbl.table_name, v_tbl.object_type, v_dangling;
        END IF;
    END LOOP;
END;
$$;


-- Cohesive DNS inventory owner: views, zones, and records (PIP-438, PIP-437, PIP-439, PIP-440).
-- Does not touch or backfill legacy scalar `ipam_ipaddress.dns_name`.

CREATE TABLE IF NOT EXISTS inventory_dns_view (
    id UUID PRIMARY KEY DEFAULT uuidv7(),
    name VARCHAR(100) NOT NULL UNIQUE,
    description TEXT NOT NULL DEFAULT '',
    is_default BOOLEAN NOT NULL DEFAULT false,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS inventory_dns_zone (
    id UUID PRIMARY KEY DEFAULT uuidv7(),
    view_id UUID NOT NULL REFERENCES inventory_dns_view(id) ON DELETE RESTRICT,
    name VARCHAR(255) NOT NULL,
    normalized_name VARCHAR(255) NOT NULL,
    status VARCHAR(32) NOT NULL DEFAULT 'active'
        CHECK (status IN ('active', 'disabled', 'reserved')),
    default_ttl INTEGER NOT NULL DEFAULT 3600
        CHECK (default_ttl >= 60 AND default_ttl <= 86400),
    description TEXT NOT NULL DEFAULT '',
    comments TEXT NOT NULL DEFAULT '',
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT uq_inventory_dns_zone_view_name UNIQUE (view_id, normalized_name)
);

CREATE INDEX IF NOT EXISTS idx_inventory_dns_zone_view
    ON inventory_dns_zone (view_id);

CREATE TABLE IF NOT EXISTS inventory_dns_record (
    id UUID PRIMARY KEY DEFAULT uuidv7(),
    zone_id UUID NOT NULL REFERENCES inventory_dns_zone(id) ON DELETE RESTRICT,
    name VARCHAR(255) NOT NULL,
    fqdn VARCHAR(255) NOT NULL,
    record_type VARCHAR(16) NOT NULL
        CHECK (record_type IN ('A', 'AAAA', 'CNAME', 'PTR')),
    value TEXT NOT NULL,
    normalized_value TEXT NOT NULL,
    ip_address_id UUID REFERENCES ipam_ipaddress(id) ON DELETE SET NULL,
    ttl INTEGER CHECK (ttl IS NULL OR (ttl >= 60 AND ttl <= 86400)),
    status VARCHAR(32) NOT NULL DEFAULT 'active'
        CHECK (status IN ('active', 'disabled', 'draft')),
    description TEXT NOT NULL DEFAULT '',
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT uq_inventory_dns_record_rr
        UNIQUE (zone_id, fqdn, record_type, normalized_value)
);

CREATE INDEX IF NOT EXISTS idx_inventory_dns_record_zone_fqdn
    ON inventory_dns_record (zone_id, fqdn);

CREATE INDEX IF NOT EXISTS idx_inventory_dns_record_ip
    ON inventory_dns_record (ip_address_id)
    WHERE ip_address_id IS NOT NULL;


-- Authoritative IPAM <-> DNS A/AAAA link safeguards (PIP-439):
--   1. Deleting an ipam_ipaddress with linked DNS records is forbidden (ON DELETE RESTRICT)
--      until records are explicitly detached or migrated via plan.
--   2. Changing ipam_ipaddress.address family (IPv4 <-> IPv6) is rejected if dependent
--      linked A/AAAA records exist.

ALTER TABLE inventory_dns_record
    DROP CONSTRAINT IF EXISTS inventory_dns_record_ip_address_id_fkey;

ALTER TABLE inventory_dns_record
    ADD CONSTRAINT inventory_dns_record_ip_address_id_fkey
    FOREIGN KEY (ip_address_id)
    REFERENCES ipam_ipaddress(id)
    ON DELETE RESTRICT;

CREATE OR REPLACE FUNCTION trg_guard_ip_address_dns_links()
RETURNS TRIGGER
LANGUAGE plpgsql
AS $$
DECLARE
    v_new_family INTEGER := family(NEW.address);
    v_conflict_count BIGINT;
BEGIN
    IF family(OLD.address) = v_new_family THEN
        RETURN NEW;
    END IF;

    SELECT COUNT(*)
      INTO v_conflict_count
      FROM inventory_dns_record
     WHERE ip_address_id = NEW.id
       AND (
           (record_type = 'A' AND v_new_family <> 4)
           OR (record_type = 'AAAA' AND v_new_family <> 6)
       );

    IF v_conflict_count > 0 THEN
        RAISE EXCEPTION
            'PIP-439 guard: cannot change IP % family to IPv%: % linked DNS record(s) would become incompatible',
            NEW.id, v_new_family, v_conflict_count
            USING ERRCODE = '23514';
    END IF;

    RETURN NEW;
END;
$$;

DROP TRIGGER IF EXISTS trg_ipam_ipaddress_dns_link_guard ON ipam_ipaddress;
CREATE TRIGGER trg_ipam_ipaddress_dns_link_guard
    BEFORE UPDATE OF address ON ipam_ipaddress
    FOR EACH ROW
    EXECUTE FUNCTION trg_guard_ip_address_dns_links();


-- Cohesive inventory remote data-source owner: HTTPS and Git HTTPS immutable
-- snapshot revisions with atomic promotion and cancellation lifecycle (PIP-378, PIP-377, PIP-379).

CREATE TABLE IF NOT EXISTS inventory_data_source (
    id UUID PRIMARY KEY DEFAULT uuidv7(),
    name VARCHAR(100) NOT NULL UNIQUE,
    source_type VARCHAR(32) NOT NULL CHECK (source_type IN ('https', 'git_https')),
    source_url TEXT NOT NULL,
    git_ref VARCHAR(255) NOT NULL DEFAULT '',
    description TEXT NOT NULL DEFAULT '',
    enabled BOOLEAN NOT NULL DEFAULT true,
    active_revision_id UUID,
    last_attempt_status VARCHAR(32) NOT NULL DEFAULT 'idle'
        CHECK (last_attempt_status IN ('idle', 'running', 'succeeded', 'failed', 'canceled')),
    last_attempt_error TEXT NOT NULL DEFAULT '',
    last_attempt_request_id VARCHAR(128),
    last_attempt_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS inventory_data_source_revision (
    id UUID PRIMARY KEY DEFAULT uuidv7(),
    data_source_id UUID NOT NULL REFERENCES inventory_data_source(id) ON DELETE CASCADE,
    commit_sha VARCHAR(128) NOT NULL DEFAULT '',
    manifest_sha256 VARCHAR(64) NOT NULL,
    status VARCHAR(32) NOT NULL DEFAULT 'staged'
        CHECK (status IN ('staged', 'accepted', 'failed', 'canceled')),
    error_message TEXT NOT NULL DEFAULT '',
    request_id VARCHAR(128),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    promoted_at TIMESTAMPTZ
);

CREATE INDEX IF NOT EXISTS idx_inventory_data_source_revision_ds
    ON inventory_data_source_revision (data_source_id, created_at DESC, id DESC);

CREATE TABLE IF NOT EXISTS inventory_data_file (
    id UUID PRIMARY KEY DEFAULT uuidv7(),
    revision_id UUID NOT NULL REFERENCES inventory_data_source_revision(id) ON DELETE CASCADE,
    path VARCHAR(512) NOT NULL,
    sha256 VARCHAR(64) NOT NULL,
    size_bytes INTEGER NOT NULL CHECK (size_bytes >= 0),
    content_text TEXT NOT NULL,
    CONSTRAINT uq_inventory_data_file_rev_path UNIQUE (revision_id, path)
);

CREATE INDEX IF NOT EXISTS idx_inventory_data_file_rev
    ON inventory_data_file (revision_id);


-- Transactional inventory event outbox, event rules, object subscriptions,
-- and durable in-app notifications (PIP-395, PIP-394, PIP-399, PIP-398).
--
-- The outbox trigger attaches directly to `inventory_object_change`, guaranteeing
-- a single transaction boundary for CRUD, bulk, import, and sync mutations:
-- rollback produces zero events; committed events survive restart and dedup on change_id.

CREATE TABLE IF NOT EXISTS inventory_event_outbox (
    id UUID PRIMARY KEY DEFAULT uuidv7(),
    event_version INTEGER NOT NULL DEFAULT 1,
    change_id UUID NOT NULL UNIQUE REFERENCES inventory_object_change(id) ON DELETE CASCADE,
    object_type VARCHAR(100) NOT NULL,
    object_id UUID NOT NULL,
    object_repr VARCHAR(255) NOT NULL DEFAULT '',
    action VARCHAR(16) NOT NULL CHECK (action IN ('create', 'update', 'delete')),
    actor_id VARCHAR(128),
    request_id VARCHAR(128),
    changed_fields TEXT[] NOT NULL DEFAULT '{}'::text[],
    safe_projection JSONB,
    status VARCHAR(32) NOT NULL DEFAULT 'pending'
        CHECK (status IN ('pending', 'dispatched', 'failed')),
    attempts INTEGER NOT NULL DEFAULT 0,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    dispatched_at TIMESTAMPTZ
);

CREATE INDEX IF NOT EXISTS idx_inventory_event_outbox_pending
    ON inventory_event_outbox (status, created_at ASC, id ASC);

CREATE TABLE IF NOT EXISTS inventory_event_rule (
    id UUID PRIMARY KEY DEFAULT uuidv7(),
    name VARCHAR(100) NOT NULL UNIQUE,
    description TEXT NOT NULL DEFAULT '',
    object_types TEXT[] NOT NULL DEFAULT '{}'::text[],
    event_types TEXT[] NOT NULL DEFAULT '{create,update,delete}'::text[],
    conditions JSONB NOT NULL DEFAULT '[]'::jsonb,
    action_type VARCHAR(32) NOT NULL DEFAULT 'webhook'
        CHECK (action_type IN ('webhook', 'native_job', 'notification')),
    action_config JSONB NOT NULL DEFAULT '{}'::jsonb,
    enabled BOOLEAN NOT NULL DEFAULT true,
    revision BIGINT NOT NULL DEFAULT 1,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS inventory_object_subscription (
    id UUID PRIMARY KEY DEFAULT uuidv7(),
    user_id VARCHAR(128) NOT NULL,
    object_type VARCHAR(100) NOT NULL,
    object_id UUID NOT NULL,
    event_types TEXT[] NOT NULL DEFAULT '{create,update,delete}'::text[],
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT uq_inventory_object_subscription_user_obj
        UNIQUE (user_id, object_type, object_id)
);

CREATE INDEX IF NOT EXISTS idx_inventory_object_subscription_obj
    ON inventory_object_subscription (object_type, object_id);

CREATE TABLE IF NOT EXISTS inventory_user_notification (
    id UUID PRIMARY KEY DEFAULT uuidv7(),
    user_id VARCHAR(128) NOT NULL,
    event_id UUID NOT NULL REFERENCES inventory_event_outbox(id) ON DELETE CASCADE,
    object_type VARCHAR(100) NOT NULL,
    object_id UUID NOT NULL,
    object_repr VARCHAR(255) NOT NULL DEFAULT '',
    action VARCHAR(16) NOT NULL,
    title VARCHAR(255) NOT NULL,
    is_read BOOLEAN NOT NULL DEFAULT false,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT uq_inventory_user_notification_dedup
        UNIQUE (user_id, event_id)
);

CREATE INDEX IF NOT EXISTS idx_inventory_user_notification_inbox
    ON inventory_user_notification (user_id, is_read, created_at DESC, id DESC);

CREATE OR REPLACE FUNCTION trg_enqueue_inventory_event_outbox()
RETURNS TRIGGER
LANGUAGE plpgsql
AS $$
DECLARE
    v_event_id UUID := uuidv7();
    v_projection JSONB := COALESCE(NEW.postchange_data, NEW.prechange_data);
    v_title TEXT := left(NEW.action || ' ' || NEW.object_type || ' ' || NEW.object_repr, 255);
BEGIN
    INSERT INTO inventory_event_outbox (
        id,
        event_version,
        change_id,
        object_type,
        object_id,
        object_repr,
        action,
        actor_id,
        request_id,
        changed_fields,
        safe_projection
    ) VALUES (
        v_event_id,
        1,
        NEW.id,
        NEW.object_type,
        NEW.object_id,
        NEW.object_repr,
        NEW.action,
        NEW.actor_id,
        NEW.request_id,
        NEW.changed_fields,
        v_projection
    )
    ON CONFLICT (change_id) DO NOTHING;

    -- Fan out minimal, secret-free in-app notifications to subscribed users.
    INSERT INTO inventory_user_notification (
        user_id,
        event_id,
        object_type,
        object_id,
        object_repr,
        action,
        title
    )
    SELECT s.user_id,
           v_event_id,
           NEW.object_type,
           NEW.object_id,
           NEW.object_repr,
           NEW.action,
           v_title
      FROM inventory_object_subscription s
     WHERE s.object_type = NEW.object_type
       AND s.object_id = NEW.object_id
       AND NEW.action = ANY(s.event_types)
    ON CONFLICT (user_id, event_id) DO NOTHING;

    RETURN NEW;
END;
$$;

DROP TRIGGER IF EXISTS trg_inventory_object_change_outbox ON inventory_object_change;
CREATE TRIGGER trg_inventory_object_change_outbox
    AFTER INSERT ON inventory_object_change
    FOR EACH ROW
    EXECUTE FUNCTION trg_enqueue_inventory_event_outbox();


-- Event rule action deliveries (webhook & restricted-principal native job)
-- with stable idempotency keys, bounded retries/dead-letter, and loop-depth cap
-- (PIP-396, PIP-397).

CREATE TABLE IF NOT EXISTS inventory_event_delivery (
    id UUID PRIMARY KEY DEFAULT uuidv7(),
    event_id UUID NOT NULL REFERENCES inventory_event_outbox(id) ON DELETE CASCADE,
    rule_id UUID NOT NULL REFERENCES inventory_event_rule(id) ON DELETE CASCADE,
    action_type VARCHAR(32) NOT NULL CHECK (action_type IN ('webhook', 'native_job')),
    idempotency_key VARCHAR(128) NOT NULL UNIQUE,
    principal_id VARCHAR(128),
    target_ref TEXT NOT NULL DEFAULT '',
    status VARCHAR(32) NOT NULL DEFAULT 'queued'
        CHECK (status IN ('queued', 'delivered', 'failed', 'dead_letter', 'canceled')),
    attempts INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    max_attempts INTEGER NOT NULL DEFAULT 5 CHECK (max_attempts >= 1 AND max_attempts <= 20),
    last_status_code INTEGER,
    last_error TEXT NOT NULL DEFAULT '',
    correlation_depth INTEGER NOT NULL DEFAULT 0
        CHECK (correlation_depth >= 0 AND correlation_depth <= 3),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS idx_inventory_event_delivery_status
    ON inventory_event_delivery (status, created_at DESC, id DESC);

CREATE INDEX IF NOT EXISTS idx_inventory_event_delivery_rule
    ON inventory_event_delivery (rule_id, created_at DESC);


-- PIP-380 / PIP-381 / PIP-383 / PIP-382:
-- Typed inventory bulk patch operations with per-item receipts/cancellation
-- and preflighted CSV/YAML import plans with immutable digests and idempotency receipts.

CREATE TABLE IF NOT EXISTS inventory_bulk_operation (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    idempotency_key TEXT UNIQUE,
    entity_type TEXT NOT NULL CHECK (entity_type IN ('devices', 'sites', 'virtual_machines')),
    status TEXT NOT NULL DEFAULT 'running'
        CHECK (status IN ('running', 'completed', 'partial', 'cancelled', 'failed')),
    requested_by TEXT,
    total_items INT NOT NULL DEFAULT 0 CHECK (total_items >= 0),
    committed_count INT NOT NULL DEFAULT 0 CHECK (committed_count >= 0),
    failed_count INT NOT NULL DEFAULT 0 CHECK (failed_count >= 0),
    cancelled_count INT NOT NULL DEFAULT 0 CHECK (cancelled_count >= 0),
    patch_summary JSONB NOT NULL DEFAULT '{}'::jsonb,
    cancel_requested BOOLEAN NOT NULL DEFAULT FALSE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    finished_at TIMESTAMPTZ
);

CREATE TABLE IF NOT EXISTS inventory_bulk_operation_item (
    operation_id UUID NOT NULL REFERENCES inventory_bulk_operation(id) ON DELETE CASCADE,
    item_index INT NOT NULL CHECK (item_index >= 0),
    object_id UUID NOT NULL,
    object_name TEXT,
    status TEXT NOT NULL CHECK (status IN ('committed', 'failed', 'cancelled', 'preview')),
    error_code TEXT,
    error_message TEXT,
    before_snapshot JSONB,
    after_snapshot JSONB,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (operation_id, item_index)
);

CREATE INDEX IF NOT EXISTS idx_inventory_bulk_operation_created
    ON inventory_bulk_operation (created_at DESC);

CREATE TABLE IF NOT EXISTS inventory_import_plan (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    entity_type TEXT NOT NULL CHECK (entity_type IN ('devices', 'sites', 'virtual_machines')),
    source_format TEXT NOT NULL CHECK (source_format IN ('csv', 'yaml')),
    mode TEXT NOT NULL CHECK (mode IN ('create', 'update', 'upsert')),
    file_sha256 TEXT NOT NULL,
    schema_digest TEXT NOT NULL,
    plan_digest TEXT NOT NULL,
    total_rows INT NOT NULL DEFAULT 0 CHECK (total_rows >= 0),
    valid_rows INT NOT NULL DEFAULT 0 CHECK (valid_rows >= 0),
    blocked_rows INT NOT NULL DEFAULT 0 CHECK (blocked_rows >= 0),
    status TEXT NOT NULL DEFAULT 'ready'
        CHECK (status IN ('ready', 'blocked', 'applied', 'cancelled')),
    column_mapping JSONB NOT NULL DEFAULT '{}'::jsonb,
    planned_rows JSONB NOT NULL DEFAULT '[]'::jsonb,
    diagnostics JSONB NOT NULL DEFAULT '[]'::jsonb,
    created_by TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE IF NOT EXISTS inventory_import_receipt (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    plan_id UUID NOT NULL REFERENCES inventory_import_plan(id) ON DELETE CASCADE,
    idempotency_key TEXT UNIQUE,
    status TEXT NOT NULL DEFAULT 'running'
        CHECK (status IN ('running', 'applied', 'partial', 'rolled_back', 'cancelled', 'failed')),
    requested_by TEXT,
    batch_size INT NOT NULL DEFAULT 50 CHECK (batch_size > 0 AND batch_size <= 500),
    committed_count INT NOT NULL DEFAULT 0 CHECK (committed_count >= 0),
    failed_count INT NOT NULL DEFAULT 0 CHECK (failed_count >= 0),
    cancelled_count INT NOT NULL DEFAULT 0 CHECK (cancelled_count >= 0),
    batch_results JSONB NOT NULL DEFAULT '[]'::jsonb,
    cancel_requested BOOLEAN NOT NULL DEFAULT FALSE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    finished_at TIMESTAMPTZ
);

CREATE INDEX IF NOT EXISTS idx_inventory_import_plan_created
    ON inventory_import_plan (created_at DESC);
CREATE INDEX IF NOT EXISTS idx_inventory_import_receipt_plan
    ON inventory_import_receipt (plan_id, created_at DESC);


-- PIP-756: one `service_principal` identity for playbook and inventory-source
-- services.
--
-- The playbook-only table becomes the shared machine identity: `kind` tells a
-- playbook principal from an inventory-source principal, and an inventory
-- source owns exactly one sync domain. Audit actors move onto real foreign
-- keys, sync providers and schedules name the principal they act as, and the
-- policy and consumer vocabularies drop the retired spelling in place.
--
-- SQLx applies this file in one transaction.


-- ── 1. One identity table ───────────────────────────────────────────────────
ALTER TABLE playbook_service_principal RENAME TO service_principal;
ALTER TABLE playbook_service_principal_credential_binding
    RENAME TO service_principal_credential_binding;

-- Constraint, index and NOT NULL names follow their table. Renaming a primary
-- key or a unique constraint also renames its index, so indexes are collected
-- afterwards and only while the retired prefix survives.
DO $$
DECLARE
    item record;
BEGIN
    FOR item IN
        SELECT c.conrelid::regclass AS relation, c.conname
          FROM pg_constraint c
         WHERE c.conname LIKE '%playbook\_service\_principal%'
    LOOP
        EXECUTE format(
            'ALTER TABLE %s RENAME CONSTRAINT %I TO %I',
            item.relation,
            item.conname,
            replace(item.conname, 'playbook_service_principal', 'service_principal')
        );
    END LOOP;
    FOR item IN
        SELECT c.oid::regclass AS index_name, c.relname
          FROM pg_class c
          JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE n.nspname = 'public'
           AND c.relkind = 'i'
           AND c.relname LIKE '%playbook\_service\_principal%'
    LOOP
        EXECUTE format(
            'ALTER INDEX %s RENAME TO %I',
            item.index_name,
            replace(item.relname, 'playbook_service_principal', 'service_principal')
        );
    END LOOP;
END $$;

ALTER TABLE service_principal
    ADD COLUMN kind text NOT NULL DEFAULT 'playbook',
    ADD COLUMN owner_domain_id uuid,
    ADD COLUMN owner_tenant_id uuid,
    ADD CONSTRAINT chk_service_principal_kind
        CHECK (kind IN ('playbook', 'inventory_source')),
    ADD CONSTRAINT chk_service_principal_source_domain
        CHECK ((kind = 'inventory_source') = (owner_domain_id IS NOT NULL)),
    ADD CONSTRAINT service_principal_owner_domain_id_fkey
        FOREIGN KEY (owner_domain_id) REFERENCES sync_domain (id) ON DELETE RESTRICT,
    ADD CONSTRAINT service_principal_owner_tenant_id_fkey
        FOREIGN KEY (owner_tenant_id) REFERENCES tenancy_tenant (id) ON DELETE RESTRICT,
    ADD CONSTRAINT uq_service_principal_id_domain UNIQUE (id, owner_domain_id);
-- New writes name their kind explicitly; the default only carried existing rows.
ALTER TABLE service_principal ALTER COLUMN kind DROP DEFAULT;

CREATE UNIQUE INDEX uq_service_principal_one_source_per_domain
    ON service_principal (owner_domain_id) WHERE kind = 'inventory_source';


-- ── 2. Credential consumer vocabulary ───────────────────────────────────────
-- The old CHECK admits only the retired value, so it is dropped before the
-- values move and re-added once they are consistent.
ALTER TABLE service_principal_credential_binding
    DROP CONSTRAINT chk_service_principal_credential_consumer_type;
ALTER TABLE service_principal_credential_binding
    ALTER COLUMN consumer_type SET DEFAULT 'service_principal:credential';
UPDATE service_principal_credential_binding
   SET consumer_type = 'service_principal:credential'
 WHERE consumer_type = 'playbook_service_principal:credential';
ALTER TABLE service_principal_credential_binding
    ADD CONSTRAINT chk_service_principal_credential_consumer_type
        CHECK (consumer_type = 'service_principal:credential');

-- The usage projection carries the consumer type and the owner scope it was
-- written with; both move together.
UPDATE secret_usage_binding
   SET consumer_type = 'service_principal:credential',
       owner_scope_type = 'service_principal'
 WHERE consumer_type = 'playbook_service_principal:credential';
UPDATE secret_usage_binding
   SET owner_scope_type = 'service_principal'
 WHERE owner_scope_type = 'playbook_service_principal';

DO $$
DECLARE
    retired bigint;
BEGIN
    SELECT count(*) INTO retired
      FROM service_principal_credential_binding
     WHERE consumer_type <> 'service_principal:credential';
    IF retired > 0 THEN
        RAISE EXCEPTION 'PIP-756: % service principal credential bindings keep an unaccepted consumer_type', retired;
    END IF;
    SELECT count(*) INTO retired
      FROM secret_usage_binding
     WHERE consumer_type = 'playbook_service_principal:credential'
        OR owner_scope_type = 'playbook_service_principal';
    IF retired > 0 THEN
        RAISE EXCEPTION 'PIP-756: % secret usage bindings keep the retired service principal token', retired;
    END IF;
END $$;


-- ── 3. Policy vocabulary ────────────────────────────────────────────────────
-- Q6: the rewrite is counted, not truncated. A policy that carries the retired
-- token outside a JSON array is refused instead of half-rewritten.
DO $$
DECLARE
    rewritten bigint;
    remaining bigint;
BEGIN
    SELECT count(*) INTO remaining
      FROM rbac_policy
     WHERE resource_types::text LIKE '%PLAYBOOK_SERVICE_PRINCIPAL%'
       AND jsonb_typeof(resource_types) <> 'array';
    IF remaining > 0 THEN
        RAISE EXCEPTION 'PIP-756: % rbac_policy rows carry the retired token outside a resource_types array', remaining;
    END IF;

    SELECT count(*) INTO rewritten
      FROM rbac_policy
     WHERE resource_types::text LIKE '%"PLAYBOOK_SERVICE_PRINCIPAL"%';
    RAISE NOTICE 'PIP-756: rewriting % rbac_policy rows from PLAYBOOK_SERVICE_PRINCIPAL', rewritten;

    UPDATE rbac_policy
       SET resource_types = replace(
               resource_types::text,
               '"PLAYBOOK_SERVICE_PRINCIPAL"',
               '"SERVICE_PRINCIPAL"'
           )::jsonb
     WHERE resource_types::text LIKE '%"PLAYBOOK_SERVICE_PRINCIPAL"%';

    SELECT count(*) INTO remaining
      FROM rbac_policy
     WHERE resource_types::text LIKE '%PLAYBOOK_SERVICE_PRINCIPAL%';
    IF remaining > 0 THEN
        RAISE EXCEPTION 'PIP-756: % rbac_policy rows still carry PLAYBOOK_SERVICE_PRINCIPAL', remaining;
    END IF;
    RAISE NOTICE 'PIP-756: % rbac_policy rows rewritten, none remaining', rewritten;

    SELECT count(*) INTO remaining
      FROM rbac_policy p
     WHERE strpos(p.resources::text, 'playbook_service_principal:') > 0
       AND (jsonb_typeof(p.resources) <> 'array' OR EXISTS (
           SELECT 1
             FROM jsonb_array_elements(
                 CASE WHEN jsonb_typeof(p.resources) = 'array' THEN p.resources ELSE '[]'::jsonb END
             ) AS e(value)
            WHERE strpos(e.value::text, 'playbook_service_principal:') > 0
              AND (jsonb_typeof(e.value) <> 'string'
                   OR left(e.value #>> '{}', length('playbook_service_principal:')) <> 'playbook_service_principal:'
                   OR strpos(substr(e.value #>> '{}', length('playbook_service_principal:') + 1),
                             'playbook_service_principal:') > 0)
       ));
    IF remaining > 0 THEN
        RAISE EXCEPTION 'PIP-756: % rbac_policy rows contain ambiguous retired resource selectors', remaining;
    END IF;

    SELECT count(*) INTO rewritten
      FROM rbac_policy
     WHERE strpos(resources::text, 'playbook_service_principal:') > 0;
    UPDATE rbac_policy p
       SET resources = (
           SELECT jsonb_agg(
               CASE WHEN left(e.value #>> '{}', length('playbook_service_principal:')) = 'playbook_service_principal:'
                    THEN to_jsonb('service_principal:' || substr(e.value #>> '{}', length('playbook_service_principal:') + 1))
                    ELSE e.value END ORDER BY e.ordinality)
             FROM jsonb_array_elements(p.resources) WITH ORDINALITY AS e(value, ordinality)
       )
     WHERE strpos(p.resources::text, 'playbook_service_principal:') > 0;
    SELECT count(*) INTO remaining
      FROM rbac_policy
     WHERE strpos(resources::text, 'playbook_service_principal:') > 0;
    IF remaining > 0 THEN
        RAISE EXCEPTION 'PIP-756: % rbac_policy rows still contain retired resource selectors', remaining;
    END IF;
    RAISE NOTICE 'PIP-756: % rbac_policy resource selector rows rewritten, none remaining', rewritten;
END $$;


-- ── 4. Audit actors as real foreign keys ────────────────────────────────────
ALTER TABLE audit_event
    ADD COLUMN actor_user_id uuid,
    ADD COLUMN actor_service_principal_id uuid;

-- A recorded actor that no longer resolves is refused, not silently nulled.
DO $$
DECLARE
    orphan bigint;
BEGIN
    SELECT count(*) INTO orphan
      FROM audit_event a
     WHERE a.actor_kind = 'service_principal'
       AND a.actor_id IS NOT NULL
       AND NOT EXISTS (SELECT 1 FROM service_principal sp WHERE sp.id = a.actor_id);
    IF orphan > 0 THEN
        RAISE EXCEPTION 'PIP-756: % audit rows name a missing service principal actor', orphan;
    END IF;
    SELECT count(*) INTO orphan
      FROM audit_event a
     WHERE a.actor_kind <> 'service_principal'
       AND a.actor_id IS NOT NULL
       AND NOT EXISTS (SELECT 1 FROM identity_user u WHERE u.id = a.actor_id);
    IF orphan > 0 THEN
        RAISE EXCEPTION 'PIP-756: % audit rows name a missing user actor', orphan;
    END IF;
END $$;

UPDATE audit_event
   SET actor_service_principal_id = actor_id
 WHERE actor_kind = 'service_principal' AND actor_id IS NOT NULL;
UPDATE audit_event
   SET actor_user_id = actor_id
 WHERE actor_kind <> 'service_principal' AND actor_id IS NOT NULL;

ALTER TABLE audit_event
    DROP CONSTRAINT audit_event_actor_id_fkey,
    DROP COLUMN actor_id,
    ADD CONSTRAINT audit_event_actor_user_id_fkey
        FOREIGN KEY (actor_user_id) REFERENCES identity_user (id) ON DELETE SET NULL,
    -- Deleting a principal that authored audit rows is refused: revoking is the
    -- retirement path, and a SET NULL would contradict the actor-kind check.
    ADD CONSTRAINT audit_event_actor_service_principal_id_fkey
        FOREIGN KEY (actor_service_principal_id) REFERENCES service_principal (id) ON DELETE RESTRICT,
    ADD CONSTRAINT chk_audit_event_actor_principal
        CHECK (
            (actor_kind = 'service_principal') = (actor_service_principal_id IS NOT NULL)
            AND (actor_service_principal_id IS NULL OR actor_user_id IS NULL)
        );

CREATE INDEX idx_audit_event_actor_user_id
    ON audit_event (actor_user_id) WHERE actor_user_id IS NOT NULL;
CREATE INDEX idx_audit_event_actor_service_principal_id
    ON audit_event (actor_service_principal_id)
    WHERE actor_service_principal_id IS NOT NULL;


-- A domain can outlive its transport and still needs an identity on reattachment.
ALTER TABLE sync_provider ADD COLUMN service_principal_id uuid;

DO $$
DECLARE
    collision text;
BEGIN
    SELECT string_agg(d.id::text, ', ') INTO collision
       FROM sync_domain d
     WHERE EXISTS (
               SELECT 1
                 FROM service_principal sp
                WHERE sp.name = left(COALESCE(NULLIF(btrim(d.name), ''), 'sync domain'), 150)
                                   || ' [' || replace(d.id::text, '-', '') || ']'
                   OR sp.slug = 'sync-' || replace(d.id::text, '-', '')
           );
    IF collision IS NOT NULL THEN
        RAISE EXCEPTION 'PIP-756: deterministic inventory-source identity collides with a service principal for domain(s) %', collision;
    END IF;
END $$;

INSERT INTO service_principal (name, slug, description, kind, owner_domain_id)
SELECT left(COALESCE(NULLIF(btrim(d.name), ''), 'sync domain'), 150)
           || ' [' || replace(d.id::text, '-', '') || ']',
       'sync-' || replace(d.id::text, '-', ''),
       'Inventory source principal for sync domain ' || d.id::text,
       'inventory_source',
       d.id
  FROM sync_domain d;

UPDATE sync_provider p
   SET service_principal_id = sp.id
  FROM service_principal sp
 WHERE sp.kind = 'inventory_source'
   AND sp.owner_domain_id = p.domain_id;

DO $$
DECLARE
    missing bigint;
BEGIN
    SELECT count(*) INTO missing
      FROM sync_provider
     WHERE service_principal_id IS NULL;
    IF missing > 0 THEN
        RAISE EXCEPTION 'PIP-756: % sync providers have no service principal', missing;
    END IF;
END $$;

ALTER TABLE sync_provider
    ALTER COLUMN service_principal_id SET NOT NULL,
    ADD CONSTRAINT sync_provider_service_principal_domain_fkey
        FOREIGN KEY (service_principal_id, domain_id)
        REFERENCES service_principal (id, owner_domain_id) ON DELETE RESTRICT;

-- Existing transports get the scoped default. A detached domain gets no grant.
INSERT INTO rbac_policy (name, effect, actions, resource_types, constraints, subjects, resources)
SELECT 'inventory-source-default:' || sp.owner_domain_id::text,
       'allow',
       '["READ","CREATE","UPDATE","DELETE","EXECUTE"]'::jsonb,
       '["INVENTORY"]'::jsonb,
       jsonb_build_object('sync_domain_id', sp.owner_domain_id::text),
       jsonb_build_array('service_principal:' || sp.id::text),
       '["inventory:*"]'::jsonb
  FROM service_principal sp
 WHERE EXISTS (SELECT 1 FROM sync_provider p WHERE p.service_principal_id = sp.id);


-- ── 6. Pull schedules ───────────────────────────────────────────────────────
-- A schedule has exactly one principal: the source principal of a scheduled
-- pull, or the recorded session/OIDC/token user of a user-owned schedule.
ALTER TABLE sync_pull_schedule
    ADD COLUMN service_principal_id uuid,
    ALTER COLUMN principal_method DROP NOT NULL,
    ALTER COLUMN principal_user_id DROP NOT NULL,
    ADD CONSTRAINT chk_sync_pull_schedule_principal
        CHECK (
            (service_principal_id IS NULL
                AND principal_user_id IS NOT NULL
                AND principal_method IS NOT NULL)
            OR (service_principal_id IS NOT NULL
                AND principal_user_id IS NULL
                AND principal_method IS NULL
                AND principal_token_id IS NULL)
        ),
    ADD CONSTRAINT sync_pull_schedule_service_principal_id_fkey
        FOREIGN KEY (service_principal_id) REFERENCES service_principal (id) ON DELETE RESTRICT;


-- ── 7. Playbook schedules ───────────────────────────────────────────────────
ALTER TABLE playbook_schedule
    ADD COLUMN service_principal_id uuid,
    ALTER COLUMN owner_user_id DROP NOT NULL,
    ADD CONSTRAINT chk_playbook_schedule_principal
        CHECK ((owner_user_id IS NULL) <> (service_principal_id IS NULL)),
    ADD CONSTRAINT playbook_schedule_service_principal_id_fkey
        FOREIGN KEY (service_principal_id) REFERENCES service_principal (id) ON DELETE RESTRICT;
CREATE INDEX idx_playbook_schedule_service_principal
    ON playbook_schedule (service_principal_id, enabled);


-- ── 8. Event rule deliveries ────────────────────────────────────────────────
ALTER TABLE inventory_event_delivery ADD COLUMN principal_kind text;

-- Q5: a principal id that is not a UUID stops the migration. No VARCHAR
-- fallback and no silent NULL.
DO $$
DECLARE
    bad_count bigint;
    bad_example text;
BEGIN
    SELECT count(*), min(d.principal_id) INTO bad_count, bad_example
      FROM inventory_event_delivery d
     WHERE d.principal_id IS NOT NULL
       AND d.principal_id !~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$';
    IF bad_count > 0 THEN
        RAISE EXCEPTION 'PIP-756: % inventory_event_delivery rows carry a non-UUID principal_id (first: %)', bad_count, bad_example;
    END IF;
END $$;

ALTER TABLE inventory_event_delivery
    ALTER COLUMN principal_id TYPE uuid USING principal_id::uuid;

-- A recorded delivery principal is a kind AND an id, never one of them. The
-- kind cannot be derived from the id, so a pre-existing id without a kind stops
-- the migration: labelling it `service_principal` (or any other kind) would be a
-- guess about who a queued delivery was restricted to.
DO $$
DECLARE
    unpaired bigint;
BEGIN
    SELECT count(*) INTO unpaired
      FROM inventory_event_delivery d
     WHERE d.principal_id IS NOT NULL
       AND d.principal_kind IS NULL;
    IF unpaired > 0 THEN
        RAISE EXCEPTION 'PIP-756: % inventory_event_delivery rows carry a principal_id without a principal_kind', unpaired;
    END IF;
END $$;

ALTER TABLE inventory_event_delivery
    ADD CONSTRAINT chk_inventory_event_delivery_principal
        CHECK (
            (principal_kind IS NULL) = (principal_id IS NULL)
            AND (
                principal_kind IS NULL
                OR principal_kind IN ('user', 'service_principal')
            )
        );


-- ── 9. No retired name survives ─────────────────────────────────────────────
DO $$
DECLARE
    leftover text;
BEGIN
    SELECT string_agg(retired_name, ', ') INTO leftover
      FROM (
            SELECT c.relname AS retired_name
              FROM pg_class c
              JOIN pg_namespace n ON n.oid = c.relnamespace
             WHERE n.nspname = 'public'
               AND c.relname LIKE '%playbook\_service\_principal%'
            UNION ALL
            SELECT c.conname
              FROM pg_constraint c
             WHERE c.conname LIKE '%playbook\_service\_principal%'
           ) retired;
    IF leftover IS NOT NULL THEN
        RAISE EXCEPTION 'PIP-756: retired playbook_service_principal names survive: %', leftover;
    END IF;
END $$;


-- PIP-756: native event-rule dispatch on the canonical `service_principal`.
--
-- An inventory event rule may be armed to launch one playbook job template as
-- one playbook service principal on behalf of one author user. The database
-- owns three invariants and nothing else: a configured native identity is
-- complete or absent, activation exists only for a configured native rule that
-- is enabled, and only a transaction-authenticated human inventory write
-- becomes an eligible event.
--
-- No existing row is rewritten. Historical rules stay unconfigured, historical
-- events stay ineligible, historical deliveries keep their stored values and
-- NULL new fields, and no rule gains authority by being migrated.
--
-- SQLx applies this file in one transaction.


-- ── 1. Configured native identity of an event rule ──────────────────────────
--
-- Every foreign key is RESTRICT: a referenced template, principal or author
-- user cannot disappear underneath a configured rule, because losing one arm
-- would silently turn a configured rule into a partly configured one. Releasing
-- a reference requires deleting or reconfiguring the rule, never an implicit
-- cascade or `SET NULL`.
--
-- The referenced service principal is not constrained to `kind='playbook'`
-- here: a foreign key cannot read the kind, and the loader that resolves the
-- principal re-checks kind, status and owner domain at every use.
ALTER TABLE inventory_event_rule
    ADD COLUMN native_job_template_id uuid,
    ADD COLUMN native_job_service_principal_id uuid,
    ADD COLUMN native_job_author_user_id uuid,
    ADD COLUMN native_job_activated_at timestamptz,
    ADD CONSTRAINT inventory_event_rule_native_job_template_id_fkey
        FOREIGN KEY (native_job_template_id)
        REFERENCES playbook_job_template (id) ON DELETE RESTRICT,
    ADD CONSTRAINT inventory_event_rule_native_job_service_principal_id_fkey
        FOREIGN KEY (native_job_service_principal_id)
        REFERENCES service_principal (id) ON DELETE RESTRICT,
    ADD CONSTRAINT inventory_event_rule_native_job_author_user_id_fkey
        FOREIGN KEY (native_job_author_user_id)
        REFERENCES identity_user (id) ON DELETE RESTRICT,
    -- Complete or absent: a rule never holds half of the identity that decides
    -- whose authority a launched job carries.
    ADD CONSTRAINT chk_inventory_event_rule_native_identity
        CHECK ((native_job_template_id IS NULL)
                   = (native_job_service_principal_id IS NULL)
               AND (native_job_template_id IS NULL)
                   = (native_job_author_user_id IS NULL)),
    -- A configured identity is only meaningful for a native job rule, so a
    -- webhook or notification rule cannot carry a dormant launch identity.
    ADD CONSTRAINT chk_inventory_event_rule_native_action
        CHECK (native_job_template_id IS NULL OR action_type = 'native_job'),
    -- Activation requires the configured identity and an enabled rule. The
    -- constraint therefore also states the disable path: disabling an armed
    -- rule ends its activation in the same statement instead of leaving an
    -- armed-looking row whose `enabled` flag silently stopped matching it.
    ADD CONSTRAINT chk_inventory_event_rule_native_activation
        CHECK (native_job_activated_at IS NULL
               OR (native_job_template_id IS NOT NULL AND enabled));


-- ── 2. Event eligibility and correlation depth ──────────────────────────────
ALTER TABLE inventory_event_outbox
    ADD COLUMN native_job_eligible boolean NOT NULL DEFAULT false,
    ADD COLUMN correlation_depth integer NOT NULL DEFAULT 0,
    ADD CONSTRAINT chk_inventory_event_outbox_correlation_depth
        CHECK (correlation_depth >= 0 AND correlation_depth <= 3);

-- The dispatcher's only claim: eligible events that are still pending, oldest
-- event time first. Partial, so ineligible rows and already dispatched rows
-- never enter the scan.
CREATE INDEX idx_inventory_event_outbox_native_job_pending
    ON inventory_event_outbox (created_at ASC, id ASC)
    WHERE native_job_eligible AND status = 'pending';


-- ── 3. Native provenance of a new event ─────────────────────────────────────
--
-- `trg_record_inventory_object_change` (0061) reads `piping.actor_id` and
-- `piping.request_id`, which no writer in this tree sets, so an event enqueued
-- from those settings carries no attributable actor at all. Native inventory
-- writes establish a different provenance for the duration of their
-- transaction in `write_transaction::initialize`: `piping.inventory_origin`,
-- `piping.inventory_origin_id`, `piping.inventory_actor`,
-- `piping.inventory_correlation`, and `piping.inventory_origin_txid` stamped
-- with `pg_current_xact_id()`.
--
-- Eligibility is exactly that provenance and nothing else: the origin is
-- `native`, the stamped transaction id is this transaction's own xid (a value
-- left behind on a pooled connection fails the comparison), and the actor is a
-- UUID. `RequestContext.user_id` is that UUID, and authentication fills it only
-- for a session, an OIDC login or a personal API token. A playbook job token
-- authenticates with `user_id = NULL` and a run/target binding
-- (`middleware/auth.rs:345`), so a job callback, a playbook run write or any
-- other internal writer stays ineligible; its actor and correlation are still
-- recorded for inspection from the change journal.
--
-- A request header, a config value or the legacy `piping.actor_id` setting
-- never grants eligibility.
--
-- `created_at` of an eligible event is `clock_timestamp()`, the actual event
-- time rather than the transaction start that `now()` returns, because
-- activation of a rule compares event time against `native_job_activated_at`
-- and a long transaction would otherwise look like an event from before it.
CREATE OR REPLACE FUNCTION trg_enqueue_inventory_event_outbox()
RETURNS TRIGGER
LANGUAGE plpgsql
AS $$
DECLARE
    v_event_id UUID := uuidv7();
    v_projection JSONB := COALESCE(NEW.postchange_data, NEW.prechange_data);
    v_title TEXT := left(NEW.action || ' ' || NEW.object_type || ' ' || NEW.object_repr, 255);
    v_origin TEXT := COALESCE(current_setting('piping.inventory_origin', true), '');
    v_origin_txid TEXT := COALESCE(current_setting('piping.inventory_origin_txid', true), '');
    v_origin_actor TEXT := COALESCE(current_setting('piping.inventory_actor', true), '');
    v_origin_correlation TEXT := COALESCE(current_setting('piping.inventory_correlation', true), '');
    v_native_actor BOOLEAN;
    v_actor_id VARCHAR(128) := NEW.actor_id;
    v_request_id VARCHAR(128) := NEW.request_id;
    v_created_at TIMESTAMPTZ := now();
BEGIN
    v_native_actor :=
        v_origin = 'native'
        AND v_origin_txid = pg_current_xact_id()::text
        AND v_origin_actor ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$';

    IF v_native_actor THEN
        v_actor_id := v_origin_actor;
        -- The inbound request ID can be arbitrary text. Retain only a UUID for
        -- audit correlation; it is not a source of authority.
        v_request_id := CASE
            WHEN v_origin_correlation ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
             AND v_origin_correlation <> '00000000-0000-0000-0000-000000000000'
            THEN v_origin_correlation
        END;
        v_created_at := clock_timestamp();
    END IF;

    INSERT INTO inventory_event_outbox (
        id,
        event_version,
        change_id,
        object_type,
        object_id,
        object_repr,
        action,
        actor_id,
        request_id,
        changed_fields,
        safe_projection,
        native_job_eligible,
        correlation_depth,
        created_at
    ) VALUES (
        v_event_id,
        1,
        NEW.id,
        NEW.object_type,
        NEW.object_id,
        NEW.object_repr,
        NEW.action,
        v_actor_id,
        v_request_id,
        NEW.changed_fields,
        v_projection,
        v_native_actor,
        0,
        v_created_at
    )
    ON CONFLICT (change_id) DO NOTHING;

    -- Fan out minimal, secret-free in-app notifications to subscribed users.
    INSERT INTO inventory_user_notification (
        user_id,
        event_id,
        object_type,
        object_id,
        object_repr,
        action,
        title
    )
    SELECT s.user_id,
           v_event_id,
           NEW.object_type,
           NEW.object_id,
           NEW.object_repr,
           NEW.action,
           v_title
      FROM inventory_object_subscription s
     WHERE s.object_type = NEW.object_type
       AND s.object_id = NEW.object_id
       AND NEW.action = ANY(s.event_types)
    ON CONFLICT (user_id, event_id) DO NOTHING;

    RETURN NEW;
END;
$$;


-- ── 4. A managed native delivery names its rule revision and run group ──────
--
-- `native_job_rule_revision` is written only by the native dispatcher, and only
-- on a typed service-principal delivery: it is the rule revision the delivery
-- was evaluated against, so a rule edited after the fact does not rewrite the
-- meaning of an existing delivery.
--
-- `run_group_id` is required exactly on a delivered managed native row.
-- Unmanaged webhook and legacy native rows cannot claim a run group.
-- RESTRICT keeps the link: pruning a run group while a delivery
-- still points at it is refused, and pruning the event chain removes the
-- delivery first through the existing `event_id` cascade.
ALTER TABLE inventory_event_delivery
    ADD COLUMN native_job_rule_revision bigint,
    ADD COLUMN run_group_id uuid,
    ADD CONSTRAINT chk_inventory_event_delivery_native_job_revision
        CHECK (native_job_rule_revision IS NULL
                OR (action_type = 'native_job'
                    AND principal_kind = 'service_principal'
                    AND principal_id IS NOT NULL
                    AND native_job_rule_revision > 0)),
    ADD CONSTRAINT chk_inventory_event_delivery_native_job_run_group
        CHECK ((run_group_id IS NOT NULL)
               = (native_job_rule_revision IS NOT NULL AND status = 'delivered')),
    ADD CONSTRAINT inventory_event_delivery_run_group_id_fkey
        FOREIGN KEY (run_group_id) REFERENCES playbook_run_group (id) ON DELETE RESTRICT;

-- One managed native delivery per event and rule. Webhook, notification and
-- legacy native job rows keep their existing `idempotency_key` uniqueness only.
CREATE UNIQUE INDEX uq_inventory_event_delivery_native_event_rule
    ON inventory_event_delivery (event_id, rule_id)
    WHERE action_type = 'native_job' AND native_job_rule_revision IS NOT NULL;

CREATE UNIQUE INDEX uq_inventory_event_delivery_native_run_group
    ON inventory_event_delivery (run_group_id)
    WHERE run_group_id IS NOT NULL;

-- The dispatcher's claim scan: queued managed native deliveries, oldest first.
CREATE INDEX idx_inventory_event_delivery_native_queue
    ON inventory_event_delivery (updated_at ASC, id ASC)
    WHERE status = 'queued'
      AND action_type = 'native_job'
      AND native_job_rule_revision IS NOT NULL;


-- ── 5. An event-caused run group acts as a service principal ────────────────
--
-- `event` joins the trigger kinds, and it never carries a requested user: an
-- event-caused launch acts as the configured playbook principal, not as any
-- person, so the row states one principal explicitly.
ALTER TABLE playbook_run_group
    DROP CONSTRAINT chk_playbook_run_group_trigger,
    ADD CONSTRAINT chk_playbook_run_group_trigger
        CHECK (trigger_kind IN ('manual', 'schedule', 'api', 'mcp', 'bulk', 'event')),
    ADD CONSTRAINT chk_playbook_run_group_event_principal
        CHECK (trigger_kind <> 'event'
               OR (service_principal_id IS NOT NULL AND requested_by_user_id IS NULL));


ALTER TABLE playbook_run_group
    ADD COLUMN requested_by_api_token_id uuid;


ALTER TABLE public.mapping_configurations
    ADD COLUMN selection jsonb,
    ADD CONSTRAINT mapping_configurations_selection_shape_check
        CHECK (selection IS NULL OR jsonb_typeof(selection) = 'object');

COMMENT ON COLUMN public.mapping_configurations.selection IS
    'Pull selection for this immutable mapping version. SQL NULL preserves the full rule.';


-- The transport can disappear without deleting or reassigning the observation.
ALTER TABLE sync_live_conflict
    ADD COLUMN origin_provider_id uuid,
    ADD COLUMN origin_external_id text,
    ADD COLUMN origin_target_entity text,
    ADD CONSTRAINT sync_live_conflict_origin_complete CHECK (
        (origin_provider_id IS NULL AND origin_external_id IS NULL AND origin_target_entity IS NULL)
        OR (origin_provider_id IS NOT NULL AND origin_external_id IS NOT NULL
            AND origin_external_id <> '' AND origin_target_entity IS NOT NULL AND origin_target_entity <> '')
    );

