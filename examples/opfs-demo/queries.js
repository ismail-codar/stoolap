// The first seven portable queries of client-db's EXAMPLES list, unchanged.
// The eighth needs JSON_GROUP_ARRAY, which Stoolap does not have.
export const QUERIES = [
  {
    label: 'Point lookup: elementin propertyleri',
    sql: `SELECT f.set_name, f.name, f.value_type, p.value
FROM properties p
JOIN fields f ON f.id = p.field_id
WHERE p.element_id = 1500
ORDER BY f.set_name, f.name, p.value;`,
  },
  {
    label: 'Range scan: element araligi',
    sql: `SELECT count(*) AS deger, count(DISTINCT field_id) AS alan, count(DISTINCT element_id) AS eleman
FROM properties
WHERE element_id BETWEEN 1000 AND 2000;`,
  },
  {
    label: 'IFC sinifi bazinda eleman sayisi (4 tablo join)',
    sql: `SELECT m.filename AS model, c.classname, count(*) AS adet
FROM elements e
JOIN model_ifc_class mc ON mc.id = e.model_ifc_class_id
JOIN ifc_classes c ON c.id = mc.ifc_class_id
JOIN models m ON m.id = mc.model_id
GROUP BY m.filename, c.classname
ORDER BY adet DESC, model, c.classname;`,
  },
  {
    label: 'Property set kullanimi (join + group by)',
    sql: `SELECT f.set_name, count(DISTINCT p.element_id) AS eleman, count(*) AS deger
FROM properties p JOIN fields f ON f.id = p.field_id
GROUP BY f.set_name
ORDER BY deger DESC, f.set_name
LIMIT 25;`,
  },
  {
    label: 'Deger tipi istatistikleri (full scan agg)',
    sql: `SELECT f.value_type, count(*) AS adet, count(DISTINCT p.value) AS farkli, round(avg(length(p.value)), 3) AS ort_uzunluk
FROM properties p JOIN fields f ON f.id = p.field_id
GROUP BY f.value_type
ORDER BY adet DESC, f.value_type;`,
  },
  {
    label: 'En sik degerler (group by metin)',
    sql: `SELECT value, count(*) AS adet
FROM properties
GROUP BY value
ORDER BY adet DESC, value
LIMIT 20;`,
  },
  {
    label: 'Metin arama (LIKE)',
    sql: `SELECT e.id, e.name, f.name AS alan, p.value
FROM properties p
JOIN fields f ON f.id = p.field_id
JOIN elements e ON e.id = p.element_id
WHERE lower(p.value) LIKE '%beton%'
ORDER BY e.id, f.name, p.value
LIMIT 100;`,
  },
];
