-- The caller pins search_path to pg_catalog. A null relation name selects
-- the schema, including its views, routines, sequences and named types.
WITH requested(ns, rel) AS (VALUES {requested}),
selected_schemas AS (
    SELECT n.oid FROM pg_namespace n JOIN requested r ON n.nspname::text COLLATE "C" = r.ns
    WHERE r.rel IS NULL
),
roots(classid, objid, kind, ns, name) AS (
    SELECT 'pg_class'::regclass, c.oid,
        CASE
            WHEN c.relkind IN ('p','f') OR c.relispartition OR EXISTS (
                SELECT FROM pg_inherits WHERE inhrelid = c.oid OR inhparent = c.oid
            ) THEN 'unsupported'
            WHEN c.relkind = 'r' THEN 'table'
            WHEN c.relkind = 'v' THEN 'view'
            WHEN c.relkind = 'm' THEN 'materialized view'
            WHEN c.relkind = 'S' THEN 'sequence'
        END, n.nspname::text, c.relname::text
    FROM requested r
    JOIN pg_namespace n ON n.nspname::text COLLATE "C" = r.ns
    JOIN pg_class c ON c.relnamespace = n.oid AND (r.rel IS NULL OR c.relname::text COLLATE "C" = r.rel)
    WHERE c.relkind IN ('r','p','f','v','m','S')
    UNION ALL
    SELECT 'pg_proc'::regclass, p.oid, 'routine', n.nspname, p.proname
    FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
    WHERE n.oid IN (SELECT oid FROM selected_schemas)
    UNION ALL
    SELECT 'pg_type'::regclass, t.oid, 'type', n.nspname, t.typname
    FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace
    WHERE n.oid IN (SELECT oid FROM selected_schemas)
      AND (t.typrelid = 0 OR EXISTS (SELECT FROM pg_class WHERE oid = t.typrelid AND relkind = 'c'))
      AND NOT EXISTS (SELECT FROM pg_type base WHERE base.typarray = t.oid)
),
-- Include constraints, defaults, triggers, view definitions, indexes, row
-- types and owned sequences when walking the selected objects' dependencies.
members(classid, objid) AS (
    SELECT classid, objid FROM roots
    UNION
    SELECT d.classid, d.objid FROM roots r
    JOIN pg_depend d ON d.refclassid = r.classid AND d.refobjid = r.objid
    WHERE d.deptype IN ('a','i')
      AND d.classid IN ('pg_class'::regclass, 'pg_type'::regclass, 'pg_constraint'::regclass,
                        'pg_trigger'::regclass, 'pg_attrdef'::regclass, 'pg_rewrite'::regclass,
                        'pg_policy'::regclass)
),
dependencies(classid, objid) AS (
    SELECT d.refclassid, d.refobjid
    FROM members m JOIN pg_depend d ON d.classid = m.classid AND d.objid = m.objid
    WHERE d.deptype = 'n'
    EXCEPT SELECT classid, objid FROM members
),
external_objects(kind, namespace, name) AS (
    SELECT 'relation', c.relnamespace, c.relname
    FROM dependencies d JOIN pg_class c ON c.oid = d.objid
    WHERE d.classid = 'pg_class'::regclass AND c.relkind NOT IN ('i','I')
    UNION ALL
    SELECT 'routine', p.pronamespace, p.proname
    FROM dependencies d JOIN pg_proc p ON p.oid = d.objid
    WHERE d.classid = 'pg_proc'::regclass
    UNION ALL
    SELECT 'type', t.typnamespace, t.typname
    FROM dependencies d JOIN pg_type t ON t.oid = d.objid
    WHERE d.classid = 'pg_type'::regclass
    UNION ALL
    SELECT 'collation', c.collnamespace, c.collname
    FROM dependencies d JOIN pg_collation c ON c.oid = d.objid
    WHERE d.classid = 'pg_collation'::regclass
)
SELECT kind, ns, name FROM roots
UNION ALL
SELECT 'extension member', r.ns, r.name FROM roots r
JOIN pg_depend d ON d.classid = r.classid AND d.objid = r.objid AND d.deptype = 'e'
UNION ALL
SELECT 'requires ' || e.kind, n.nspname, e.name FROM external_objects e
JOIN pg_namespace n ON n.oid = e.namespace
WHERE n.nspname <> 'pg_catalog' AND n.oid NOT IN (SELECT oid FROM selected_schemas)
