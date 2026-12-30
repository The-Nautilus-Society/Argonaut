-- Read database records only. A path is not a verified physical file.
-- ?1: normalized configured download root (without trailing slash).
-- ?2: Windows path semantics (ASCII case-insensitive and separator-insensitive).
WITH members AS (
    SELECT l.extracted_to AS folder,
           CASE WHEN ?2 THEN replace(m.rel_path, char(92), '/') ELSE m.rel_path END AS rel,
           m.sha256 AS sha, m.size
    FROM archive_files m JOIN library_files l ON l.id = m.archive_id
    WHERE l.extracted_to IS NOT NULL AND l.extracted_missing_at IS NULL
),
raw AS (
    SELECT dest AS path, sha256 AS sha, size
    FROM library_files
    WHERE missing_at IS NULL AND dest <> '' AND (extracted_to IS NULL OR
        CASE WHEN ?2 THEN lower(replace(dest, char(92), '/')) <> lower(replace(extracted_to, char(92), '/'))
             ELSE dest <> extracted_to END)
    UNION ALL
    SELECT rtrim(folder, CASE WHEN ?2 THEN '/' || char(92) ELSE '/' END) || '/' || rel, sha, size
    FROM members
    WHERE folder <> '' AND rel <> '' AND substr(rel, 1, 1) <> '/'
      AND substr(rel, -1) <> '/' AND instr(rel, '//') = 0
      AND instr('/' || rel || '/', '/../') = 0 AND instr('/' || rel || '/', '/./') = 0
      AND (NOT ?2 OR instr(rel, ':') = 0)
),
normalized AS (
    SELECT path, CASE WHEN ?2 THEN lower(replace(path, char(92), '/')) ELSE path END AS normalized_path,
           lower(sha) AS sha, CASE WHEN size >= 0 THEN size END AS size
    FROM raw
    WHERE length(sha) = 64 AND sha NOT GLOB '*[^0-9A-Fa-f]*'
),
paths AS (
    SELECT path, CASE
        WHEN ?2 AND substr(normalized_path, 1, 8) = '//?/unc/' THEN '//' || substr(normalized_path, 9)
        WHEN ?2 AND substr(normalized_path, 1, 4) = '//?/' THEN substr(normalized_path, 5)
        ELSE normalized_path END AS path_key, sha, size
    FROM normalized
),
by_path AS (
    SELECT path_key, min(path) AS display_path, min(sha) AS sha,
           COUNT(*) AS refs, COUNT(DISTINCT sha) AS hash_count, min(size) AS min_size, max(size) AS max_size
    FROM paths
    WHERE substr(path_key, 1, length(?1) + 1) = ?1 || '/'
      AND length(path_key) > length(?1) + 1 AND substr(path_key, -1) <> '/'
      AND instr(path_key, '/../') = 0 AND instr(path_key, '/./') = 0
      AND substr(path_key, length(?1) + 2, 1) <> '/'
      AND instr(substr(path_key, length(?1) + 2), '//') = 0
    GROUP BY path_key
),
groups AS (
    SELECT sha, COUNT(*) AS paths, COUNT(min_size) AS sized_paths,
           min(min_size) AS min_size, max(max_size) AS max_size
    FROM by_path
    WHERE hash_count = 1
    GROUP BY sha
    HAVING COUNT(*) > 1
),
matches AS (
    SELECT sha, paths, sized_paths,
           CASE WHEN sized_paths = paths THEN min_size * (paths - 1) ELSE 0 END AS extra_bytes
    FROM groups
    WHERE min_size IS NULL OR min_size = max_size
),
sample_groups AS (
    SELECT sha FROM matches ORDER BY extra_bytes DESC, sha LIMIT 20
),
sample_paths AS (
    SELECT sha, display_path, ROW_NUMBER() OVER (PARTITION BY sha ORDER BY path_key) AS position
    FROM by_path WHERE hash_count = 1 AND sha IN (SELECT sha FROM sample_groups)
)
SELECT COUNT(*), COALESCE(SUM(paths), 0), COALESCE(SUM(paths - 1), 0),
       COALESCE(SUM(extra_bytes), 0),
       (SELECT COUNT(*) FROM by_path WHERE hash_count > 1),
       (SELECT COUNT(*) FROM groups WHERE min_size <> max_size),
       COALESCE(SUM(sized_paths <> paths), 0),
       (SELECT COALESCE(SUM(refs - 1), 0) FROM by_path WHERE hash_count = 1),
       (SELECT json_group_array(json(paths_json)) FROM (
           SELECT json_group_array(display_path) AS paths_json
           FROM sample_paths WHERE position <= 8 GROUP BY sha ORDER BY sha
       ))
FROM matches
