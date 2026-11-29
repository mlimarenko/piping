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
