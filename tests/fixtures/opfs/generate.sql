-- Builds tests/fixtures/opfs/small, the native database the browser tests
-- import. From the repository root, with a build that has the zstd feature:
--   stoolap --db "file://tests/fixtures/opfs/small?volume_codec=zstd" -f tests/fixtures/opfs/generate.sql
CREATE TABLE elements (
    id INTEGER PRIMARY KEY,
    guid TEXT NOT NULL,
    ifc_class TEXT NOT NULL,
    storey INTEGER,
    created TIMESTAMP
);
CREATE INDEX elements_class ON elements (ifc_class);
INSERT INTO elements
SELECT g.value,
       'guid-' || g.value,
       CASE g.value % 5
           WHEN 0 THEN 'IfcWall'
           WHEN 1 THEN 'IfcSlab'
           WHEN 2 THEN 'IfcDoor'
           WHEN 3 THEN 'IfcWindow'
           ELSE 'IfcBeam'
       END,
       g.value % 12,
       TIMESTAMP '2024-01-01 00:00:00' + INTERVAL '1 minute' * g.value
FROM generate_series(1, 5000) g;
CREATE TABLE properties (
    id INTEGER PRIMARY KEY,
    element_id INTEGER NOT NULL,
    name TEXT NOT NULL,
    value TEXT
);
INSERT INTO properties
SELECT g.value,
       (g.value % 5000) + 1,
       CASE g.value % 3 WHEN 0 THEN 'FireRating' WHEN 1 THEN 'LoadBearing' ELSE 'IsExternal' END,
       CASE g.value % 4 WHEN 0 THEN 'REI60' WHEN 1 THEN 'true' WHEN 2 THEN 'false' ELSE NULL END
FROM generate_series(1, 15000) g;
PRAGMA CHECKPOINT;
