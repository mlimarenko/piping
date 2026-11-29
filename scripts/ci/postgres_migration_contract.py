"""Server-native catalog and checksum-bound SQLx source history."""

import hashlib
import json
import os
from pathlib import Path
import re
import stat
from types import MappingProxyType


BASELINE_SQLX_SHA384 = "55c65893bff52263eb225d3b54436be85a2fd7af3be2cd36b6c375adb9f154142c25f91d39431ea1610439b657c5081e"
SOURCE_HISTORY_SCHEMA = "piping.sqlx-source-history/v1"


def _unique_object(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError("Duplicate source history key")
        result[key] = value
    return result


def _load_source_migrations(path):
    # O_NOFOLLOW and fstat bind validation to the opened file, not a prior stat.
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    if not stat.S_ISREG(os.fstat(fd).st_mode):
        os.close(fd)
        raise ValueError("Source history must be a regular file")
    with os.fdopen(fd, "rb") as source:
        data = source.read(1024 * 1024 + 1)
    if len(data) > 1024 * 1024:
        raise ValueError("Source history is too large")
    manifest = json.loads(data, object_pairs_hook=_unique_object)
    if (not isinstance(manifest, dict) or set(manifest) != {"schema", "migrations"}
            or manifest["schema"] != SOURCE_HISTORY_SCHEMA
            or not isinstance(manifest["migrations"], list) or not manifest["migrations"]):
        raise ValueError("Invalid source history manifest")
    result = {}
    for version, entry in enumerate(manifest["migrations"], 1):
        if not isinstance(entry, dict) or set(entry) != {"name", "sha384"}:
            raise ValueError("Invalid source history entry")
        name, checksum = entry["name"], entry["sha384"]
        match = re.fullmatch(r"([0-9]{4})_([A-Za-z0-9_]+)\.sql", name) if isinstance(name, str) else None
        if (match is None or int(match[1]) != version or not isinstance(checksum, str)
                or re.fullmatch(r"[0-9a-f]{96}", checksum) is None):
            raise ValueError("Invalid or noncontiguous source history entry")
        result[version] = ("apps/api/migrations/" + name, checksum)
    if result[1] != ("apps/api/migrations/0001_init.sql", BASELINE_SQLX_SHA384):
        raise ValueError("Source history must retain the accepted baseline")
    return MappingProxyType(result)


SOURCE_MIGRATIONS = _load_source_migrations(
    Path(__file__).resolve().parents[2] / "apps/api/migrations/source-history.json")


def source_history_document(checksums):
    return {
        "schema": SOURCE_HISTORY_SCHEMA,
        "migrations": [{"name": name, "sha384": sha} for name, sha in checksums.items()],
    }


def source_migration_history(files):
    """Discover one forward-only SQLx chain; bind names and unmodified SQL bytes."""
    history = []
    for name, content in files:
        match = re.fullmatch(r"([0-9]{4})_([A-Za-z0-9_]+)\.sql", name)
        if match is None or not isinstance(content, bytes):
            raise ValueError("Invalid forward SQLx migration file")
        history.append({"version": int(match[1]), "name": name,
                        "description": match[2].replace("_", " "),
                        "checksum": hashlib.sha384(content).hexdigest()})
    history.sort(key=lambda row: row["version"])
    if (len(history) != len(SOURCE_MIGRATIONS)
            or [row["version"] for row in history] != list(range(1, len(history) + 1))
            or history[0]["name"] != "0001_init.sql"
            or history[0]["checksum"] != BASELINE_SQLX_SHA384):
        raise ValueError("Source must match the full history and retain the accepted baseline")
    _validated_source_prefix(
        {"apps/api/migrations/" + row["name"]: row["checksum"] for row in history}, 1)
    return history

def _validated_source_prefix(prefix_manifest, installed_prefix):
    if (type(installed_prefix) is not int or installed_prefix < 1
            or not isinstance(prefix_manifest, dict) or not prefix_manifest
            or prefix_manifest.get("apps/api/migrations/0001_init.sql") != BASELINE_SQLX_SHA384):
        raise ValueError("Forward schema authority requires a canonical installed prefix")
    versions = {}
    for path, checksum in prefix_manifest.items():
        match = re.fullmatch(r"apps/api/migrations/(0*[1-9][0-9]*)_[^/]+\.sql", path) if isinstance(path, str) else None
        if (match is None or not isinstance(checksum, str)
                or re.fullmatch(r"[0-9a-f]{96}", checksum) is None
                or int(match[1]) in versions):
            raise ValueError("Invalid source migration authority")
        versions[int(match[1])] = path, checksum
    latest = max(versions)
    if sorted(versions) != list(range(1, latest + 1)) or installed_prefix > latest:
        raise ValueError("Forward schema authority requires a contiguous source chain")
    if any(SOURCE_MIGRATIONS.get(version) != identity for version, identity in versions.items()):
        raise ValueError("Unknown checksum-bound source migration")
    return versions

CATALOG_SQL = """
WITH namespaces AS (
 SELECT oid,nspname FROM pg_namespace
 WHERE nspname NOT LIKE 'pg\\_%' ESCAPE '\\' AND nspname <> 'information_schema'
), objects AS (
 SELECT 'namespace' AS kind,nspname::text AS name,to_jsonb(nspname) AS definition
 FROM namespaces
 UNION ALL
 SELECT 'relation',n.nspname || '.' || c.relname,
 jsonb_build_object('kind',c.relkind,'persistence',c.relpersistence,'options',c.reloptions,
                   'row_security',c.relrowsecurity,'force_row_security',c.relforcerowsecurity)
 FROM pg_class c JOIN namespaces n ON n.oid=c.relnamespace
 WHERE c.relkind IN ('r','p','v','m','S','f')
 UNION ALL
 SELECT 'column',n.nspname || '.' || c.relname || '.' || a.attname,
 jsonb_build_object('position',a.attnum,'type',format_type(a.atttypid,a.atttypmod),
 'not_null',a.attnotnull,'identity',a.attidentity,'generated',a.attgenerated,
 'collation',co.collname,'default',pg_get_expr(d.adbin,d.adrelid))
 FROM pg_attribute a JOIN pg_class c ON c.oid=a.attrelid
 JOIN namespaces n ON n.oid=c.relnamespace
 LEFT JOIN pg_attrdef d ON d.adrelid=c.oid AND d.adnum=a.attnum
 LEFT JOIN pg_collation co ON co.oid=a.attcollation
 WHERE a.attnum>0 AND NOT a.attisdropped AND c.relkind IN ('r','p','v','m','f')
 UNION ALL
 SELECT 'constraint',n.nspname || '.' || coalesce(c.relname,t.typname) || '.' || k.conname,
 to_jsonb(pg_get_constraintdef(k.oid))
 FROM pg_constraint k JOIN namespaces n ON n.oid=k.connamespace
 LEFT JOIN pg_class c ON c.oid=k.conrelid LEFT JOIN pg_type t ON t.oid=k.contypid
 UNION ALL
 SELECT 'index',n.nspname || '.' || c.relname,to_jsonb(pg_get_indexdef(c.oid))
 FROM pg_class c JOIN namespaces n ON n.oid=c.relnamespace WHERE c.relkind IN ('i','I')
 UNION ALL
 SELECT 'function',n.nspname || '.' || p.proname || '(' || pg_get_function_identity_arguments(p.oid) || ')',
 to_jsonb(pg_get_functiondef(p.oid))
 FROM pg_proc p JOIN namespaces n ON n.oid=p.pronamespace WHERE p.prokind IN ('f','p')
 UNION ALL
 SELECT 'enum',n.nspname || '.' || t.typname || '.' || e.enumsortorder,to_jsonb(e.enumlabel)
 FROM pg_enum e JOIN pg_type t ON t.oid=e.enumtypid JOIN namespaces n ON n.oid=t.typnamespace
 UNION ALL
 SELECT 'view',n.nspname || '.' || c.relname,to_jsonb(pg_get_viewdef(c.oid))
 FROM pg_class c JOIN namespaces n ON n.oid=c.relnamespace WHERE c.relkind IN ('v','m')
 UNION ALL
 SELECT 'trigger',
 CASE WHEN t.tgisinternal THEN jsonb_build_array(
   n.nspname,c.relname,'internal',kn.nspname,kc.relname,k.conname,
   pn.nspname,p.proname,pg_get_function_identity_arguments(p.oid),t.tgtype
 )::text ELSE n.nspname || '.' || c.relname || '.' || t.tgname END,
 jsonb_build_object(
   'enabled',t.tgenabled,'internal',t.tgisinternal,'events',t.tgtype,
   'function',pn.nspname || '.' || p.proname || '(' || pg_get_function_identity_arguments(p.oid) || ')',
   'deferrable',t.tgdeferrable,'initially_deferred',t.tginitdeferred,
   'constraint',CASE WHEN k.oid IS NULL THEN NULL ELSE jsonb_build_object(
      'schema',kn.nspname,'relation',kc.relname,'name',k.conname,'definition',pg_get_constraintdef(k.oid)) END,
   'referenced_relation',CASE WHEN rc.oid IS NULL THEN NULL ELSE jsonb_build_array(rn.nspname,rc.relname) END,
   'columns',(SELECT coalesce(jsonb_agg(a.attname ORDER BY a.attnum),'[]'::jsonb)
              FROM pg_attribute a WHERE a.attrelid=t.tgrelid AND a.attnum=ANY(t.tgattr)),
   'arguments',encode(t.tgargs,'hex'),'condition_present',t.tgqual IS NOT NULL,
   'parent_relation',CASE WHEN pc.oid IS NULL THEN NULL ELSE jsonb_build_array(pcn.nspname,pc.relname) END,
   'create',CASE WHEN t.tgisinternal THEN NULL ELSE pg_get_triggerdef(t.oid) END
 )
 FROM pg_trigger t JOIN pg_class c ON c.oid=t.tgrelid
 JOIN namespaces n ON n.oid=c.relnamespace
 JOIN pg_proc p ON p.oid=t.tgfoid JOIN pg_namespace pn ON pn.oid=p.pronamespace
 LEFT JOIN pg_constraint k ON k.oid=t.tgconstraint
 LEFT JOIN pg_namespace kn ON kn.oid=k.connamespace LEFT JOIN pg_class kc ON kc.oid=k.conrelid
 LEFT JOIN pg_class rc ON rc.oid=t.tgconstrrelid LEFT JOIN pg_namespace rn ON rn.oid=rc.relnamespace
 LEFT JOIN pg_trigger pt ON pt.oid=t.tgparentid LEFT JOIN pg_class pc ON pc.oid=pt.tgrelid
 LEFT JOIN pg_namespace pcn ON pcn.oid=pc.relnamespace
 UNION ALL
 SELECT 'type',n.nspname || '.' || t.typname,
 jsonb_build_object('kind',t.typtype,'base',format_type(t.typbasetype,t.typtypmod),
                   'not_null',t.typnotnull,'default',t.typdefault)
 FROM pg_type t JOIN namespaces n ON n.oid=t.typnamespace WHERE t.typtype IN ('d','e')
 UNION ALL
 SELECT 'policy',n.nspname || '.' || c.relname || '.' || p.polname,
 jsonb_build_object('command',p.polcmd,'permissive',p.polpermissive,
 'using',pg_get_expr(p.polqual,p.polrelid),'check',pg_get_expr(p.polwithcheck,p.polrelid))
 FROM pg_policy p JOIN pg_class c ON c.oid=p.polrelid JOIN namespaces n ON n.oid=c.relnamespace
 UNION ALL
  SELECT 'extension',e.extname,to_jsonb(e.extversion) FROM pg_extension e
  UNION ALL
  SELECT 'collation',n.nspname || '.' || c.collname,
  jsonb_build_object('provider',c.collprovider,'deterministic',c.collisdeterministic,
                    'encoding',c.collencoding,'collate',c.collcollate,'ctype',c.collctype,
                    'locale',c.colllocale,'rules',c.collicurules,'version',c.collversion)
  FROM pg_collation c JOIN namespaces n ON n.oid=c.collnamespace
  UNION ALL
 SELECT 'sequence',n.nspname || '.' || c.relname,
 jsonb_build_object('type',format_type(s.seqtypid,NULL),'start',s.seqstart,'increment',s.seqincrement,
 'maximum',s.seqmax,'minimum',s.seqmin,'cache',s.seqcache,'cycle',s.seqcycle)
 FROM pg_sequence s JOIN pg_class c ON c.oid=s.seqrelid JOIN namespaces n ON n.oid=c.relnamespace
 UNION ALL
 SELECT 'event_trigger',evtname,
 jsonb_build_object('event',evtevent,'enabled',evtenabled,'tags',evttags,'function',evtfoid::regprocedure::text)
 FROM pg_event_trigger
)
SELECT coalesce(jsonb_agg(to_jsonb(objects) ORDER BY kind COLLATE "C",name COLLATE "C"),'[]'::jsonb)
FROM objects;
"""


def catalog_objects(raw):
    objects = json.loads(raw)
    if not isinstance(objects, list) or any(
        not isinstance(o, dict) or set(o) != {"kind", "name", "definition"}
        or not isinstance(o["kind"], str) or not isinstance(o["name"], str)
        for o in objects
    ):
        raise ValueError("Invalid native catalog")
    if len({(o["kind"], o["name"]) for o in objects}) != len(objects):
        raise ValueError("Schema catalog identities must remain lossless and unique")
    return objects
