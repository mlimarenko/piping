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
