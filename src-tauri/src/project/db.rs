//! SQLite persistence for a translation project: units, TM, glossary, meta.
//! All functions take a borrowed [`Connection`]; the project module owns it.

use crate::model::{Status, TransUnit, UnitKind};
use anyhow::{anyhow, Result};
use rusqlite::{
    functions::{Context, FunctionFlags},
    params, Connection, OptionalExtension,
};
use serde::{Deserialize, Serialize};

/// Create tables + indexes if absent. Safe to call on every open.
pub fn init_schema(conn: &Connection) -> Result<()> {
    register_connection_functions(conn)?;
    conn.execute_batch(
        r#"
        PRAGMA journal_mode = WAL;
        -- Fold the WAL back sooner (default 1000 pages) so a long write-heavy Run
        -- doesn't let the -wal file grow large and slow every read that scans it.
        PRAGMA wal_autocheckpoint = 400;

        CREATE TABLE IF NOT EXISTS unit (
            id          INTEGER PRIMARY KEY,
            file        TEXT NOT NULL,
            pointer     TEXT NOT NULL,
            kind        TEXT NOT NULL,
            context     TEXT,
            grp         TEXT,
            source      TEXT NOT NULL,
            translation TEXT,
            status      TEXT NOT NULL DEFAULT 'Untranslated',
            UNIQUE(file, pointer)
        );

        CREATE TABLE IF NOT EXISTS tm (
            id          INTEGER PRIMARY KEY,
            source      TEXT NOT NULL UNIQUE,
            translation TEXT NOT NULL,
            hits        INTEGER NOT NULL DEFAULT 0
        );

        CREATE TABLE IF NOT EXISTS glossary (
            id             INTEGER PRIMARY KEY,
            term           TEXT NOT NULL,
            translation    TEXT NOT NULL,
            note           TEXT,
            case_sensitive INTEGER NOT NULL DEFAULT 0
        );

        CREATE TABLE IF NOT EXISTS meta (
            key   TEXT PRIMARY KEY,
            value TEXT
        );

        -- Speaker → gender, so the AI can pick the right gendered Thai sentence
        -- particle (ครับ / ค่ะ) and first-person pronoun (ผม / ฉัน) per line. `name`
        -- matches a unit's `context` (the speaker). `gender` is male|female|neutral.
        -- `note` is a free-text persona/register hint (who they are, how they speak,
        -- relationships) fed to the Run prompt so pronouns/politeness fit the character.
        CREATE TABLE IF NOT EXISTS character (
            name   TEXT PRIMARY KEY,
            gender TEXT NOT NULL,
            note   TEXT
        );

        CREATE INDEX IF NOT EXISTS idx_unit_status ON unit(status);
        CREATE INDEX IF NOT EXISTS idx_unit_file   ON unit(file);
        -- apply_tm() joins units by source; without this it is O(n^2).
        CREATE INDEX IF NOT EXISTS idx_unit_source ON unit(source);
        "#,
    )?;
    // Migrations for pre-existing project DBs (there is no version framework; every
    // open re-runs init_schema, so these must be idempotent).
    add_column_if_missing(conn, "character", "note", "TEXT")?;
    trim_stray_padding(conn)?;
    Ok(())
}

/// Install the Unicode-aware whole-word matcher used by the unit grid. SQLite's
/// `LIKE` has no portable word-boundary operator; doing this in SQL keeps paging
/// and counts correct without loading every translation unit into the frontend.
fn register_connection_functions(conn: &Connection) -> rusqlite::Result<()> {
    conn.create_scalar_function(
        "whole_word_contains",
        3,
        FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx: &Context<'_>| {
            let haystack: Option<String> = ctx.get(0)?;
            let needle: String = ctx.get(1)?;
            let match_case: bool = ctx.get(2)?;
            Ok(haystack
                .as_deref()
                .is_some_and(|text| whole_word_contains(text, &needle, match_case)))
        },
    )?;
    conn.create_scalar_function(
        "translation_usable",
        5,
        FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx: &Context<'_>| {
            let engine: String = ctx.get(0)?;
            let target: String = ctx.get(1)?;
            let context: Option<String> = ctx.get(2)?;
            let source: String = ctx.get(3)?;
            let translation: Option<String> = ctx.get(4)?;
            let grammar = crate::ai::validation::grammar_for_context(&engine, context.as_deref());
            Ok(translation.as_deref().is_some_and(|text| {
                crate::engine::protect::codes_match(grammar, &source, text)
                    && crate::ai::validation::accepts_for_source(grammar, &target, &source, text)
            }))
        },
    )
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn is_thai_char(c: char) -> bool {
    ('\u{0e00}'..='\u{0e7f}').contains(&c)
}

fn whole_word_contains(haystack: &str, needle: &str, match_case: bool) -> bool {
    if needle.is_empty() {
        return false;
    }
    // `to_ascii_lowercase` retains all non-ASCII bytes and their boundaries, so the
    // match offsets remain valid for Thai while preserving SQLite's prior ASCII-only
    // case-insensitive search behavior for English source text.
    let (text, query) = if match_case {
        (haystack.to_owned(), needle.to_owned())
    } else {
        (haystack.to_ascii_lowercase(), needle.to_ascii_lowercase())
    };
    // Thai does not put spaces between words, so generic Unicode boundaries treat
    // an entire sentence as one word. Without a dictionary segmenter, treating a
    // Thai query as a literal term is the useful behavior: searching `มา` still
    // finds `เขามาหาฉัน`. Latin-script queries retain strict word boundaries.
    if query.chars().any(is_thai_char) {
        return text.contains(&query);
    }
    text.match_indices(&query).any(|(start, found)| {
        let before = text[..start].chars().next_back();
        let after = text[start + found.len()..].chars().next();
        before.map_or(true, |c| !is_word_char(c)) && after.map_or(true, |c| !is_word_char(c))
    })
}

/// Drop the leading/trailing whitespace a model invented, on rows stored before
/// `ai::align_outer_whitespace` existed. Only rows whose **source** carries no
/// padding of its own are touched, so a string that pads deliberately (a menu label
/// aligned with a leading space) keeps it. Runs on every open and is a no-op once
/// clean — TM rows matter most, since reuse hands them straight back without ever
/// calling the model.
fn trim_stray_padding(conn: &Connection) -> Result<()> {
    for table in ["unit", "tm"] {
        conn.execute(
            &format!(
                "UPDATE {table} SET translation = TRIM(translation)
                  WHERE translation IS NOT NULL
                    AND translation <> TRIM(translation)
                    AND source = TRIM(source)"
            ),
            [],
        )?;
    }
    // The glossary is different: an entry is a *word* matched against text, so
    // padding is never meaningful there — a padded entry simply never matches.
    // Trim both sides unconditionally, source included.
    conn.execute(
        "UPDATE glossary SET term = TRIM(term), translation = TRIM(translation)
          WHERE term <> TRIM(term) OR translation <> TRIM(translation)",
        [],
    )?;
    Ok(())
}

/// Add `<column> <decl>` to `<table>` unless it already exists. Idempotent — safe to
/// run on every open (SQLite `ALTER TABLE ADD COLUMN` errors if the column is present).
fn add_column_if_missing(conn: &Connection, table: &str, column: &str, decl: &str) -> Result<()> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let exists = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .filter_map(|c| c.ok())
        .any(|c| c == column);
    if !exists {
        conn.execute(
            &format!("ALTER TABLE {table} ADD COLUMN {column} {decl}"),
            [],
        )?;
    }
    Ok(())
}

pub fn set_meta(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO meta(key, value) VALUES(?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

pub fn get_meta(conn: &Connection, key: &str) -> Result<Option<String>> {
    let v = conn
        .query_row("SELECT value FROM meta WHERE key = ?1", params![key], |r| {
            r.get::<_, String>(0)
        })
        .ok();
    Ok(v)
}

pub fn unit_count(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row("SELECT COUNT(*) FROM unit", [], |r| r.get(0))?)
}

/// Bulk-insert freshly extracted units in one transaction. Existing rows for
/// the same (file, pointer) are left untouched so a re-extract keeps edits.
pub fn insert_units(conn: &mut Connection, units: &[TransUnit]) -> Result<usize> {
    let tx = conn.transaction()?;
    let mut inserted = 0usize;
    {
        let mut stmt = tx.prepare(
            "INSERT OR IGNORE INTO unit(file, pointer, kind, context, grp, source, translation, status)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?;
        for u in units {
            inserted += stmt.execute(params![
                u.file,
                u.pointer,
                u.kind.as_str(),
                u.context,
                u.group,
                u.source,
                u.translation,
                u.status.as_str(),
            ])?;
        }
    }
    tx.commit()?;
    Ok(inserted)
}

/// Merge a fresh extraction into an existing project (a "rescan"): insert any new
/// `(file, pointer)` units — e.g. a tier the engine gained since the project was created —
/// and refresh extractor-owned metadata (`kind`, `context`, and `group`) without
/// touching an existing unit's translation or status. Returns `(inserted, metadata_updated)`.
pub fn merge_units(conn: &mut Connection, units: &[TransUnit]) -> Result<(usize, usize)> {
    let tx = conn.transaction()?;
    let mut inserted = 0usize;
    let mut filled = 0usize;
    {
        let mut ins = tx.prepare(
            "INSERT OR IGNORE INTO unit(file, pointer, kind, context, grp, source, translation, status)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?;
        // These fields are extractor-owned (the UI never edits them), so a newer
        // scan may replace an implementation id such as `jas` with `Jasmine (jas)`
        // or reclassify a formerly generic string as narrative dialogue. `IS NOT`
        // deliberately treats NULL as a value: GameCreator's old extractor stored
        // a locale key as context, and the corrected extractor must be able to clear it.
        let mut upd = tx.prepare(
            "UPDATE unit SET kind = ?3, context = ?4, grp = ?5
             WHERE file = ?1 AND pointer = ?2
               AND (kind IS NOT ?3 OR context IS NOT ?4 OR grp IS NOT ?5)",
        )?;
        for u in units {
            let n = ins.execute(params![
                u.file,
                u.pointer,
                u.kind.as_str(),
                u.context,
                u.group,
                u.source,
                u.translation,
                u.status.as_str()
            ])?;
            inserted += n;
            if n == 0 {
                filled += upd.execute(params![
                    u.file,
                    u.pointer,
                    u.kind.as_str(),
                    u.context,
                    u.group
                ])?;
            }
        }
    }
    tx.commit()?;
    Ok((inserted, filled))
}

/// Re-point translations after a game patch or update moved the source offsets.
///
/// `merge_units` matches by `(file, pointer)`, so when a mod appends bytes to the
/// story (or a game update rewrites it) every later pointer changes and the
/// existing work no longer meets a fresh row. Stale translated rows are paired
/// with fresh units of the same file and source, in pointer order — a uniform
/// shift preserves that order — and the fresh units inherit the translation.
/// Returns the stale row ids to delete once merged. Rows whose source vanished
/// stay untouched (never delete work guessing).
pub fn rekey_shifted_units(conn: &Connection, fresh: &mut [TransUnit]) -> Result<Vec<i64>> {
    use std::collections::{HashMap, HashSet};

    struct Stale {
        id: i64,
        file: String,
        pointer: String,
        source: String,
        translation: String,
        status: Status,
    }

    let existing_keys: HashSet<(String, String)> = {
        let mut stmt = conn.prepare("SELECT file, pointer FROM unit")?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let fresh_keys: HashSet<(String, String)> = fresh
        .iter()
        .map(|unit| (unit.file.clone(), unit.pointer.clone()))
        .collect();
    let mut stale: Vec<Stale> = {
        let mut stmt = conn.prepare(
            "SELECT id, file, pointer, source, translation, status FROM unit
              WHERE translation IS NOT NULL AND translation <> ''",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(Stale {
                id: row.get(0)?,
                file: row.get(1)?,
                pointer: row.get(2)?,
                source: row.get(3)?,
                translation: row.get(4)?,
                status: Status::from_str(&row.get::<_, String>(5)?),
            })
        })?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    stale.retain(|row| !fresh_keys.contains(&(row.file.clone(), row.pointer.clone())));
    if stale.is_empty() {
        return Ok(Vec::new());
    }

    let mut fresh_by_key: HashMap<(String, String), Vec<usize>> = HashMap::new();
    for (index, unit) in fresh.iter().enumerate() {
        // Only rows the merge will insert: a pointer that already exists keeps
        // its own translation, so pairing a shifted row with it wastes the work.
        if unit.translation.is_none()
            && !existing_keys.contains(&(unit.file.clone(), unit.pointer.clone()))
        {
            fresh_by_key
                .entry((unit.file.clone(), unit.source.clone()))
                .or_default()
                .push(index);
        }
    }
    for indexes in fresh_by_key.values_mut() {
        indexes.sort_by_key(|&index| pointer_order(&fresh[index].pointer));
    }
    stale.sort_by_key(|row| {
        (
            row.file.clone(),
            row.source.clone(),
            pointer_order(&row.pointer),
        )
    });

    let mut used: HashMap<(String, String), usize> = HashMap::new();
    let mut merged = Vec::new();
    for row in stale {
        let key = (row.file.clone(), row.source.clone());
        let Some(indexes) = fresh_by_key.get(&key) else {
            continue;
        };
        let cursor = used.entry(key).or_insert(0);
        if *cursor >= indexes.len() {
            continue;
        }
        let target = &mut fresh[indexes[*cursor]];
        *cursor += 1;
        if target.translation.is_none() {
            target.translation = Some(row.translation);
            target.status = row.status;
            merged.push(row.id);
        }
    }
    Ok(merged)
}

/// Numeric order of a `"start:len"` span pointer.
fn pointer_order(pointer: &str) -> (u64, u64) {
    let (start, len) = pointer.split_once(':').unwrap_or((pointer, "0"));
    (
        start.parse().unwrap_or(u64::MAX),
        len.parse().unwrap_or(u64::MAX),
    )
}

/// Delete units by id (used after [`rekey_shifted_units`] carried their work).
pub fn delete_units(conn: &mut Connection, ids: &[i64]) -> Result<usize> {
    if ids.is_empty() {
        return Ok(0);
    }
    let tx = conn.transaction()?;
    {
        let mut del = tx.prepare("DELETE FROM unit WHERE id = ?1")?;
        for id in ids {
            del.execute(params![id])?;
        }
    }
    tx.commit()?;
    Ok(ids.len())
}

/// Delete units a fresh extraction no longer produces **and** that hold no work —
/// no translation, and a status of Untranslated or Failed.
///
/// The extractors get stricter over time (an `image <name>:` ATL block used to
/// yield its frame filenames as dialogue, so a project carried rows like
/// `images/GYM/Training 1/4.jpg` that can only ever fail). Merging alone never
/// removed them, because a rescan only inserts. Anything translated, drafted,
/// reviewed or locked is kept whatever the extractor now thinks — a user's work
/// is never deleted to satisfy a scan.
pub fn prune_stale_units(conn: &mut Connection, fresh: &[TransUnit]) -> Result<usize> {
    use std::collections::HashSet;
    let keep: HashSet<(&str, &str)> = fresh
        .iter()
        .map(|u| (u.file.as_str(), u.pointer.as_str()))
        .collect();
    let doomed: Vec<i64> = {
        let mut stmt = conn.prepare(
            "SELECT id, file, pointer FROM unit
              WHERE (translation IS NULL OR translation = '')
                AND status IN ('Untranslated', 'Failed')",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        rows.filter_map(|r| r.ok())
            .filter(|(_, f, p)| !keep.contains(&(f.as_str(), p.as_str())))
            .map(|(id, _, _)| id)
            .collect()
    };
    if doomed.is_empty() {
        return Ok(0);
    }
    let tx = conn.transaction()?;
    {
        let mut del = tx.prepare("DELETE FROM unit WHERE id = ?1")?;
        for id in &doomed {
            del.execute(params![id])?;
        }
    }
    tx.commit()?;
    Ok(doomed.len())
}

/// Remove a very specific class of applied stale rows created by older rescans:
/// a project was exported in place, the translated bytes were read back as a
/// new source, and that row kept the same Thai value in both columns. A real
/// translated row in the same file still carries a different original source
/// with that Thai translation, which makes this pattern distinguishable from
/// the user's work. Only rows absent from the current pristine extraction are
/// eligible; genuine Thai-source games therefore remain untouched.
pub fn prune_rescan_echoes(conn: &mut Connection, fresh: &[TransUnit]) -> Result<usize> {
    use std::collections::HashSet;

    let valid: HashSet<(&str, &str, &str)> = fresh
        .iter()
        .map(|unit| {
            (
                unit.file.as_str(),
                unit.pointer.as_str(),
                unit.source.as_str(),
            )
        })
        .collect();
    let rows: Vec<(i64, String, String, String, Option<String>, Status)> = {
        let mut stmt =
            conn.prepare("SELECT id, file, pointer, source, translation, status FROM unit")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                Status::from_str(&row.get::<_, String>(5)?),
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let translated_values: HashSet<(&str, &str)> = rows
        .iter()
        .filter_map(|(_, file, _, source, translation, status)| {
            let translation = translation.as_deref()?;
            (status.is_applied() && source != translation).then_some((file.as_str(), translation))
        })
        .collect();
    let doomed: Vec<i64> = rows
        .iter()
        .filter_map(|(id, file, pointer, source, translation, status)| {
            let translation = translation.as_deref()?;
            (status.is_applied()
                && source == translation
                && !valid.contains(&(file, pointer, source))
                && translated_values.contains(&(file, source)))
            .then_some(*id)
        })
        .collect();
    if doomed.is_empty() {
        return Ok(0);
    }
    let tx = conn.transaction()?;
    {
        let mut del = tx.prepare("DELETE FROM unit WHERE id = ?1")?;
        for id in &doomed {
            del.execute(params![id])?;
        }
    }
    tx.commit()?;
    Ok(doomed.len())
}

/// Filter/paginate the unit grid. All fields optional.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnitFilter {
    pub file: Option<String>,
    pub status: Option<String>,
    pub search: Option<String>,
    /// Which columns the `search` substring runs against. Any of "source",
    /// "translation", "context"; unknown names ignored. None/empty ⇒ the legacy
    /// default of source+translation.
    pub search_fields: Option<Vec<String>>,
    /// Use exact uppercase/lowercase matching for an active text search.
    pub match_case: Option<bool>,
    /// Only match when the query begins and ends on a Unicode word boundary.
    pub match_whole_word: Option<bool>,
    /// Exact speaker/character filter (`context = ?`) — the sidebar's character
    /// dropdown; the value comes from the known cast, not free text.
    pub context: Option<String>,
    /// Only the units that belong to no character: no speaker at all, or a
    /// context outside the cast the sidebar dropdown lists (screen text, plugin
    /// UI, term keys, group/system speakers). The "No character" option.
    pub no_context: Option<bool>,
    /// Only translated units whose translation has MORE lines than the source —
    /// the model echoing the neighbouring lines it was shown as context. The
    /// sidebar's QA entry; the inspector can trim such a row to its first line.
    pub line_mismatch: Option<bool>,
    pub untranslated_only: Option<bool>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

fn row_to_unit(r: &rusqlite::Row) -> rusqlite::Result<TransUnit> {
    Ok(TransUnit {
        id: r.get("id")?,
        file: r.get("file")?,
        pointer: r.get("pointer")?,
        kind: UnitKind::from_str(&r.get::<_, String>("kind")?),
        context: r.get("context")?,
        group: r.get("grp")?,
        source: r.get("source")?,
        translation: r.get("translation")?,
        status: Status::from_str(&r.get::<_, String>("status")?),
    })
}

/// "The translation carries more lines than its source", ignoring outer
/// newlines. Shared by the QA filter and the bulk trim so both always select the
/// same rows. SQLite counts line feeds, hence the two `length - replace` pairs.
const LINE_MISMATCH_SQL: &str = "translation IS NOT NULL AND translation <> '' \
     AND (length(trim(translation, char(10) || char(13))) \
          - length(replace(trim(translation, char(10) || char(13)), char(10), ''))) \
       > (length(trim(source, char(10) || char(13))) \
          - length(replace(trim(source, char(10) || char(13)), char(10), '')))";

/// Build the shared `WHERE …` clause + bound args for the unit-grid filters.
/// Reused by `list_units` and `count_units` so they always agree. Needs the
/// connection only for the "no character" option, which compares against the
/// live cast.
fn unit_where(
    conn: &Connection,
    filter: &UnitFilter,
) -> Result<(String, Vec<Box<dyn rusqlite::ToSql>>)> {
    let mut sql = String::from(" WHERE 1=1");
    let mut args: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();

    if let Some(f) = &filter.file {
        sql.push_str(" AND file = ?");
        args.push(Box::new(f.clone()));
    }
    if let Some(s) = &filter.status {
        sql.push_str(" AND status = ?");
        args.push(Box::new(s.clone()));
    }
    if filter.untranslated_only.unwrap_or(false) {
        sql.push_str(" AND status = 'Untranslated'");
    }
    // Exact character (speaker) filter — value picked from the known cast, not typed.
    if let Some(c) = &filter.context {
        if !c.is_empty() {
            sql.push_str(" AND context = ?");
            args.push(Box::new(c.clone()));
        }
    }
    // "No character": anything the cast dropdown cannot show. The cast is the
    // same list the dropdown is built from — dialogue speakers minus group /
    // system labels — so the two options always partition the grid.
    if filter.no_context.unwrap_or(false) {
        let cast: Vec<String> = distinct_speakers(conn)?
            .into_iter()
            .filter(|name| !is_non_character_speaker(name))
            .collect();
        // An empty cast means every row belongs to "no character", so the
        // absence clause would be pointless (and `NOT IN ()` is invalid SQL).
        if cast.is_empty() {
            sql.push_str(" AND (context IS NULL OR trim(context) = '')");
        } else {
            let slots = vec!["?"; cast.len()].join(", ");
            sql.push_str(&format!(
                " AND (context IS NULL OR trim(context) = '' OR context NOT IN ({slots}))"
            ));
            for name in cast {
                args.push(Box::new(name));
            }
        }
    }
    // QA: the model echoed the neighbouring lines it was shown as context, so a
    // one-line source came back as several lines. The set can be re-translated, or
    // bulk-trimmed to its first line by `trim_line_mismatch` (the grid's button).
    // Outer newlines are ignored: a stray trailing `\n` is not an extra line, and
    // counting it would keep a row in the filter after it was fixed.
    if filter.line_mismatch.unwrap_or(false) {
        sql.push_str(" AND ");
        sql.push_str(LINE_MISMATCH_SQL);
    }
    if let Some(q) = &filter.search {
        if !q.is_empty() {
            // Escape LIKE metacharacters so a literal % or _ isn't a wildcard.
            let esc = q
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_");
            let match_case = filter.match_case.unwrap_or(false);
            let match_whole_word = filter.match_whole_word.unwrap_or(false);
            let like = format!("%{esc}%");
            // Map each requested field to a FIXED column literal (never interpolate
            // the raw string → no injection surface). None/empty/all-unknown ⇒ the
            // legacy source+translation default.
            let cols: Vec<&str> = match &filter.search_fields {
                Some(fields) if !fields.is_empty() => fields
                    .iter()
                    .filter_map(|f| match f.as_str() {
                        "source" => Some("source"),
                        "translation" => Some("translation"),
                        "context" => Some("context"),
                        _ => None,
                    })
                    .collect(),
                _ => Vec::new(),
            };
            let cols = if cols.is_empty() {
                vec!["source", "translation"]
            } else {
                cols
            };
            let ors: Vec<String> = cols
                .iter()
                .map(|c| {
                    if match_whole_word {
                        format!("whole_word_contains({c}, ?, ?)")
                    } else if match_case {
                        format!("instr({c}, ?) > 0")
                    } else {
                        format!("{c} LIKE ? ESCAPE '\\'")
                    }
                })
                .collect();
            sql.push_str(" AND (");
            sql.push_str(&ors.join(" OR "));
            sql.push(')');
            for _ in &cols {
                args.push(Box::new(if match_whole_word || match_case {
                    q.clone()
                } else {
                    like.clone()
                }));
                if match_whole_word {
                    args.push(Box::new(match_case));
                }
            }
        }
    }
    Ok((sql, args))
}

pub fn list_units(conn: &Connection, filter: &UnitFilter) -> Result<Vec<TransUnit>> {
    let (where_sql, mut args) = unit_where(conn, filter)?;
    let mut sql = String::from(
        "SELECT id, file, pointer, kind, context, grp, source, translation, status FROM unit",
    );
    sql.push_str(&where_sql);
    sql.push_str(" ORDER BY id");
    // Grid pages are windowed; the ceiling is high so a whole-project translate
    // chunk that passes an explicit large limit is never silently truncated.
    let limit = filter.limit.unwrap_or(500).clamp(1, 200_000);
    let offset = filter.offset.unwrap_or(0).max(0);
    sql.push_str(" LIMIT ? OFFSET ?");
    args.push(Box::new(limit));
    args.push(Box::new(offset));

    let mut stmt = conn.prepare(&sql)?;
    let params: Vec<&dyn rusqlite::ToSql> = args.iter().map(|b| b.as_ref()).collect();
    let rows = stmt.query_map(params.as_slice(), row_to_unit)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Count units matching a filter — the windowed grid's total (scrollbar) size.
/// Same WHERE as `list_units`, no ORDER/LIMIT/OFFSET.
pub fn count_units(conn: &Connection, filter: &UnitFilter) -> Result<i64> {
    let (where_sql, args) = unit_where(conn, filter)?;
    let sql = format!("SELECT COUNT(*) FROM unit{where_sql}");
    let params: Vec<&dyn rusqlite::ToSql> = args.iter().map(|b| b.as_ref()).collect();
    Ok(conn.query_row(&sql, params.as_slice(), |r| r.get(0))?)
}

/// Bulk-fill every filter-matching **Untranslated/Failed** unit with its own source
/// text (status → Draft), so a human can hand-edit from the source — useful when
/// heavy inline markup makes an AI pass unreliable (keep the codes, change only the
/// words). Units that already carry a translation (Draft/Translated/Reviewed/Locked)
/// are left untouched. Reuses the shared `unit_where`. Returns the row count changed.
pub fn copy_source_to_translation(conn: &Connection, filter: &UnitFilter) -> Result<usize> {
    let (where_sql, args) = unit_where(conn, filter)?;
    let sql = format!(
        "UPDATE unit SET translation = source, status = 'Draft'{where_sql} \
         AND status IN ('Untranslated', 'Failed')"
    );
    let params: Vec<&dyn rusqlite::ToSql> = args.iter().map(|b| b.as_ref()).collect();
    Ok(conn.execute(&sql, params.as_slice())?)
}

/// Cut every QA line-mismatch row down to the number of lines its source has —
/// the model echoed the neighbouring lines it was shown as context. A one-line
/// source (a name box, a short line) therefore keeps its first line; a source that
/// is itself two or three lines keeps that many. Status is kept (this is a
/// mechanical repair of an already accepted translation). Rows whose kept text
/// would be empty are left untouched. One transaction, so a few thousand rows are
/// cheap. Returns the rows changed.
pub fn trim_line_mismatch(conn: &mut Connection) -> Result<usize> {
    let mut stmt = conn.prepare(&format!(
        "SELECT id, source, translation FROM unit WHERE {LINE_MISMATCH_SQL}"
    ))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);
    let tx = conn.transaction()?;
    let mut changed = 0;
    for (id, source, translation) in rows {
        let want = source_lines(&source);
        if want == 0 {
            continue;
        }
        let kept = keep_lines(&translation, want);
        if kept.is_empty() || kept == translation {
            continue;
        }
        changed += tx.execute(
            "UPDATE unit SET translation = ?1 WHERE id = ?2",
            params![kept, id],
        )?;
    }
    tx.commit()?;
    Ok(changed)
}

/// How many lines a string has, ignoring outer newlines — the same rule the QA
/// filter counts with.
fn source_lines(text: &str) -> usize {
    let body = text.trim_matches(|c| c == '\n' || c == '\r');
    if body.is_empty() {
        0
    } else {
        body.split('\n').count()
    }
}

/// The first `want` lines of `text`, with a CRLF's `\r` stripped.
fn keep_lines(text: &str, want: usize) -> String {
    let body = text.trim_matches(|c| c == '\n' || c == '\r');
    body.split('\n')
        .take(want)
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Load specific units by id (used to translate a selection).
pub fn units_by_ids(conn: &Connection, ids: &[i64]) -> Result<Vec<TransUnit>> {
    if ids.is_empty() {
        return Ok(vec![]);
    }
    let placeholders = std::iter::repeat("?")
        .take(ids.len())
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        "SELECT id, file, pointer, kind, context, grp, source, translation, status
           FROM unit WHERE id IN ({placeholders}) ORDER BY id"
    );
    let mut stmt = conn.prepare(&sql)?;
    let params: Vec<&dyn rusqlite::ToSql> = ids.iter().map(|i| i as &dyn rusqlite::ToSql).collect();
    let rows = stmt.query_map(params.as_slice(), row_to_unit)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Load every unit (used by export/inject).
pub fn all_units(conn: &Connection) -> Result<Vec<TransUnit>> {
    let mut stmt = conn.prepare(
        "SELECT id, file, pointer, kind, context, grp, source, translation, status FROM unit ORDER BY id",
    )?;
    let rows = stmt.query_map([], row_to_unit)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Set only a unit's status, leaving its translation untouched. Used to flag a
/// unit `Failed` after an AI attempt without clobbering any existing text.
pub fn set_status(conn: &Connection, id: i64, status: &str) -> Result<()> {
    let status = Status::from_str(status).as_str();
    conn.execute(
        "UPDATE unit SET status = ?1 WHERE id = ?2",
        params![status, id],
    )?;
    Ok(())
}

pub fn update_unit(
    conn: &Connection,
    id: i64,
    translation: Option<&str>,
    status: &str,
) -> Result<()> {
    // Normalize the status so an unknown string can never poison stats()/export.
    let status = Status::from_str(status).as_str();
    conn.execute(
        "UPDATE unit SET translation = ?1, status = ?2 WHERE id = ?3",
        params![translation, status, id],
    )?;
    Ok(())
}

/// Repair the `{%}` runtime-name placeholder used by some RPGMaker RCSV files.
///
/// Older builds treated it as prose, so a model could return `{%` without the
/// closing brace. Only repair a row when its source expects the placeholder and
/// every expected placeholder is still present in the translation (some merely
/// miss their closing brace). A placeholder that was genuinely omitted stays
/// untouched for the user to review instead of being guessed into the text.
pub fn repair_unclosed_mvmz_placeholders(conn: &Connection) -> Result<usize> {
    let mut stmt = conn.prepare(
        "SELECT id, source, translation FROM unit \
         WHERE source LIKE '%{%}%' AND translation LIKE '%{%'",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;

    let mut repaired_rows = 0;
    for row in rows {
        let (id, source, translation) = row?;
        let (repaired, unclosed) = close_percent_placeholders(&translation);
        let expected = source.matches("{%}").count();
        if unclosed > 0 && repaired.matches("{%}").count() == expected {
            conn.execute(
                "UPDATE unit SET translation = ?1 WHERE id = ?2",
                params![repaired, id],
            )?;
            repaired_rows += 1;
        }
    }
    Ok(repaired_rows)
}

/// Insert a missing `}` after every `{%` token. The caller verifies the number of
/// resulting tokens against the source before writing anything to the database.
fn close_percent_placeholders(text: &str) -> (String, usize) {
    let mut out = String::with_capacity(text.len());
    let mut remaining = text;
    let mut unclosed = 0;
    while let Some(pos) = remaining.find("{%") {
        out.push_str(&remaining[..pos + 2]);
        remaining = &remaining[pos + 2..];
        if remaining.starts_with('}') {
            out.push('}');
            remaining = &remaining[1..];
        } else {
            out.push('}');
            unclosed += 1;
        }
    }
    out.push_str(remaining);
    (out, unclosed)
}

/// Fold the WAL back into the main DB file. Called periodically during a long
/// Run so the `-wal` file doesn't bloat over thousands of continuous writes
/// (which slows every read that must scan it). PASSIVE never blocks on a reader,
/// so it's safe to call mid-Run; it simply does as much as it can and returns.
pub fn wal_checkpoint(conn: &Connection) -> Result<()> {
    conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);")?;
    Ok(())
}

/// Counts per status plus total, for the dashboard.
#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Stats {
    pub total: i64,
    pub untranslated: i64,
    pub failed: i64,
    pub draft: i64,
    pub translated: i64,
    pub reviewed: i64,
    pub locked: i64,
}

pub fn stats(conn: &Connection) -> Result<Stats> {
    let mut s = Stats::default();
    let mut stmt = conn.prepare("SELECT status, COUNT(*) FROM unit GROUP BY status")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
    for row in rows {
        let (status, n) = row?;
        s.total += n;
        match status.as_str() {
            "Untranslated" => s.untranslated = n,
            "Failed" => s.failed = n,
            "Draft" => s.draft = n,
            "Translated" => s.translated = n,
            "Reviewed" => s.reviewed = n,
            "Locked" => s.locked = n,
            _ => {}
        }
    }
    Ok(s)
}

/// Distinct files with their unit counts, for the sidebar filter.
#[derive(Debug, Serialize)]
pub struct FileCount {
    pub file: String,
    pub count: i64,
}

pub fn files_with_counts(conn: &Connection) -> Result<Vec<FileCount>> {
    let mut stmt = conn.prepare("SELECT file, COUNT(*) FROM unit GROUP BY file ORDER BY file")?;
    let rows = stmt.query_map([], |r| {
        Ok(FileCount {
            file: r.get(0)?,
            count: r.get(1)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

// ---------------------------------------------------------------------------
// Translation memory
// ---------------------------------------------------------------------------

/// Remember a confirmed translation so identical source strings can reuse it.
pub fn tm_upsert(conn: &Connection, source: &str, translation: &str) -> Result<()> {
    if source.is_empty() || translation.is_empty() {
        return Ok(());
    }
    let target = get_meta(conn, "target_lang")?.unwrap_or_else(|| "Thai".into());
    let engine = get_meta(conn, "engine_id")?.unwrap_or_default();
    let context: Option<String> = conn.query_row(
        "SELECT context FROM unit WHERE source = ?1 AND context LIKE 'DKTools locale %' LIMIT 1",
        [source], |row| row.get(0),
    ).optional()?;
    let grammar = crate::ai::validation::grammar_for_context(&engine, context.as_deref());
    if !crate::engine::protect::codes_match(grammar, source, translation)
        || !crate::ai::validation::accepts_for_source(grammar, &target, source, translation)
    {
        return Ok(());
    }
    conn.execute(
        "INSERT INTO tm(source, translation, hits) VALUES(?1, ?2, 0)
         ON CONFLICT(source) DO UPDATE SET translation = excluded.translation",
        params![source, translation],
    )?;
    Ok(())
}

pub fn tm_lookup(conn: &Connection, source: &str) -> Result<Option<String>> {
    let v = conn
        .query_row(
            "SELECT translation FROM tm WHERE source = ?1",
            params![source],
            |r| r.get::<_, String>(0),
        )
        .ok();
    Ok(v)
}

/// Fill every untranslated unit whose source exactly matches a TM entry (or a
/// sibling unit that is already translated). Fills as `Draft`. Returns the
/// number of units filled.
pub fn apply_tm(conn: &mut Connection) -> Result<usize> {
    let engine = get_meta(conn, "engine_id")?.unwrap_or_default();
    let target = get_meta(conn, "target_lang")?.unwrap_or_else(|| "Thai".into());
    let tx = conn.transaction()?;
    // 1) From the persisted TM table.
    let n1 = tx.execute(
        "UPDATE unit
            SET translation = (SELECT translation FROM tm WHERE tm.source = unit.source),
                status = 'Draft'
          WHERE status = 'Untranslated'
            AND EXISTS (SELECT 1 FROM tm WHERE tm.source = unit.source
                        AND translation_usable(?1, ?2, unit.context, unit.source, tm.translation))",
        params![engine, target],
    )?;
    // 2) From sibling units already translated in this project (duplicates).
    let n2 = tx.execute(
        "UPDATE unit
            SET translation = (
                    SELECT s.translation FROM unit s
                     WHERE s.source = unit.source
                       AND s.translation IS NOT NULL
                       AND s.status IN ('Draft', 'Translated', 'Reviewed', 'Locked')
                       AND translation_usable(?1, ?2, unit.context, unit.source, s.translation)
                     LIMIT 1
                ),
                status = 'Draft'
          WHERE status = 'Untranslated'
            AND EXISTS (
                    SELECT 1 FROM unit s
                     WHERE s.source = unit.source
                       AND s.translation IS NOT NULL
                       AND s.status IN ('Draft', 'Translated', 'Reviewed', 'Locked')
                       AND translation_usable(?1, ?2, unit.context, unit.source, s.translation)
                )",
        params![engine, target],
    )?;
    tx.commit()?;
    Ok(n1 + n2)
}

// ---------------------------------------------------------------------------
// Glossary
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GlossaryEntry {
    pub id: i64,
    pub term: String,
    pub translation: String,
    pub note: Option<String>,
    pub case_sensitive: bool,
}

pub fn glossary_list(conn: &Connection) -> Result<Vec<GlossaryEntry>> {
    let mut stmt = conn.prepare(
        "SELECT id, term, translation, note, case_sensitive FROM glossary ORDER BY term",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(GlossaryEntry {
            id: r.get(0)?,
            term: r.get(1)?,
            translation: r.get(2)?,
            note: r.get(3)?,
            case_sensitive: r.get::<_, i64>(4)? != 0,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

pub fn glossary_add(
    conn: &Connection,
    term: &str,
    translation: &str,
    note: Option<&str>,
    case_sensitive: bool,
) -> Result<i64> {
    if term.trim().is_empty() || translation.trim().is_empty() {
        return Err(anyhow!("glossary term and translation must not be empty"));
    }
    // Store trimmed: a glossary entry is a word matched against text, so outer
    // whitespace is never meaningful and a padded copy would simply never match.
    conn.execute(
        "INSERT INTO glossary(term, translation, note, case_sensitive) VALUES(?1, ?2, ?3, ?4)",
        params![term.trim(), translation.trim(), note, case_sensitive as i64],
    )?;
    Ok(conn.last_insert_rowid())
}

pub fn glossary_update(
    conn: &Connection,
    id: i64,
    term: &str,
    translation: &str,
    note: Option<&str>,
    case_sensitive: bool,
) -> Result<()> {
    conn.execute(
        "UPDATE glossary SET term=?1, translation=?2, note=?3, case_sensitive=?4 WHERE id=?5",
        params![term, translation, note, case_sensitive as i64, id],
    )?;
    Ok(())
}

pub fn glossary_delete(conn: &Connection, id: i64) -> Result<()> {
    conn.execute("DELETE FROM glossary WHERE id=?1", params![id])?;
    Ok(())
}

// --- characters (speaker → gender) ------------------------------------------

/// Speaker labels that describe a group, system voice, or unknown narrator rather
/// than one person. Keep their dialogue context intact, but omit them from the
/// character-management and AI gender/persona workflows.
pub fn is_non_character_speaker(name: &str) -> bool {
    let label = name
        .trim()
        .split(" (")
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    matches!(
        label.as_str(),
        "" | "???"
            | "all"
            | "everyone"
            | "both"
            | "narrator"
            | "unknown"
            | "phone"
            | "male voice"
            | "female voice"
    )
}

/// Move stored gender/persona settings from an old extractor speaker label to its
/// refreshed label during a rescan. Existing settings on the new label win, so a
/// user's newer manual edit is never overwritten.
pub fn migrate_character_contexts(conn: &mut Connection, units: &[TransUnit]) -> Result<usize> {
    let mut lookup = conn.prepare("SELECT context FROM unit WHERE file = ?1 AND pointer = ?2")?;
    let mut mappings: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut ambiguous: std::collections::HashSet<String> = std::collections::HashSet::new();
    for unit in units.iter().filter(|u| u.kind == UnitKind::Dialogue) {
        let Some(new) = unit
            .context
            .as_deref()
            .filter(|name| !name.trim().is_empty())
        else {
            continue;
        };
        let old: Option<String> = lookup
            .query_row(params![unit.file, unit.pointer], |r| {
                r.get::<_, Option<String>>(0)
            })
            .optional()?
            .flatten();
        let Some(old) = old.filter(|name| !name.trim().is_empty() && name != new) else {
            continue;
        };
        match mappings.get(&old) {
            Some(existing) if existing != new => {
                ambiguous.insert(old);
            }
            Some(_) => {}
            None => {
                mappings.insert(old, new.to_string());
            }
        }
    }
    drop(lookup);
    for old in &ambiguous {
        mappings.remove(old);
    }
    if mappings.is_empty() {
        return Ok(0);
    }

    let tx = conn.transaction()?;
    let mut moved = 0usize;
    for (old, new) in mappings {
        let row: Option<(String, String)> = tx
            .query_row(
                "SELECT gender, COALESCE(note, '') FROM character WHERE name = ?1",
                params![old],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((gender, note)) = row else { continue };
        tx.execute(
            "INSERT INTO character(name, gender, note) VALUES(?1, ?2, ?3)
             ON CONFLICT(name) DO UPDATE SET
               gender = CASE WHEN character.gender = '' THEN excluded.gender ELSE character.gender END,
               note = CASE WHEN COALESCE(character.note, '') = '' THEN excluded.note ELSE character.note END",
            params![new, gender, note],
        )?;
        tx.execute("DELETE FROM character WHERE name = ?1", params![old])?;
        moved += 1;
    }
    tx.commit()?;
    Ok(moved)
}

#[derive(Debug, Clone, Serialize)]
pub struct Character {
    pub name: String,
    /// "male" | "female" | "neutral".
    pub gender: String,
    /// Free-text persona/register hint (who they are, how they speak, relationships).
    /// Empty when unset. Fed to the Run prompt via `persona_directive`.
    pub note: String,
}

pub fn characters_list(conn: &Connection) -> Result<Vec<Character>> {
    let mut stmt =
        conn.prepare("SELECT name, gender, COALESCE(note, '') FROM character ORDER BY name")?;
    let rows = stmt.query_map([], |r| {
        Ok(Character {
            name: r.get(0)?,
            gender: r.get(1)?,
            note: r.get(2)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Upsert one speaker's gender (empty gender clears the row instead).
pub fn character_set(conn: &Connection, name: &str, gender: &str) -> Result<()> {
    let name = name.trim();
    if name.is_empty() {
        return Ok(());
    }
    if gender.trim().is_empty() {
        conn.execute("DELETE FROM character WHERE name=?1", params![name])?;
    } else {
        conn.execute(
            "INSERT INTO character(name, gender) VALUES(?1, ?2)
             ON CONFLICT(name) DO UPDATE SET gender = excluded.gender",
            params![name, gender.trim()],
        )?;
    }
    Ok(())
}

/// Upsert one speaker's persona/register `note`, preserving any existing gender (or an
/// empty gender for a brand-new speaker row). Clears the note when empty, and deletes the
/// row entirely if that leaves both gender and note empty (matches `character_set` cleanup).
pub fn character_set_note(conn: &Connection, name: &str, note: &str) -> Result<()> {
    let name = name.trim();
    if name.is_empty() {
        return Ok(());
    }
    let note = note.trim();
    conn.execute(
        "INSERT INTO character(name, gender, note) VALUES(?1, '', ?2)
         ON CONFLICT(name) DO UPDATE SET note = excluded.note",
        params![name, note],
    )?;
    // Drop a row that now carries no information at all.
    conn.execute(
        "DELETE FROM character WHERE name=?1 AND (gender IS NULL OR gender='')
           AND (note IS NULL OR note='')",
        params![name],
    )?;
    Ok(())
}

/// Upsert several (name, gender, note) rows in one transaction (auto-classify output).
pub fn characters_set_bulk(
    conn: &mut Connection,
    items: &[(String, String, String)],
) -> Result<usize> {
    let tx = conn.transaction()?;
    let mut n = 0usize;
    {
        let mut stmt = tx.prepare(
            "INSERT INTO character(name, gender, note) VALUES(?1, ?2, ?3)
             ON CONFLICT(name) DO UPDATE SET gender = excluded.gender, note = excluded.note",
        )?;
        for (name, gender, note) in items {
            let (name, gender, note) = (name.trim(), gender.trim(), note.trim());
            if name.is_empty() || gender.is_empty() {
                continue;
            }
            stmt.execute(params![name, gender, note])?;
            n += 1;
        }
    }
    tx.commit()?;
    Ok(n)
}

/// Upsert several (name, note) rows in one transaction, setting ONLY `note` and
/// preserving each existing row's gender (a brand-new speaker row gets an empty gender).
/// Used by the AI persona-fill pass so it never overwrites a manually chosen gender.
/// Skips blank names and blank notes.
pub fn characters_set_notes_bulk(
    conn: &mut Connection,
    items: &[(String, String)],
) -> Result<usize> {
    let tx = conn.transaction()?;
    let mut n = 0usize;
    {
        let mut stmt = tx.prepare(
            "INSERT INTO character(name, gender, note) VALUES(?1, '', ?2)
             ON CONFLICT(name) DO UPDATE SET note = excluded.note",
        )?;
        for (name, note) in items {
            let (name, note) = (name.trim(), note.trim());
            if name.is_empty() || note.is_empty() {
                continue;
            }
            stmt.execute(params![name, note])?;
            n += 1;
        }
    }
    tx.commit()?;
    Ok(n)
}

/// Delete every stored character→gender row (a fresh start before re-classifying).
pub fn characters_clear(conn: &Connection) -> Result<usize> {
    Ok(conn.execute("DELETE FROM character", [])?)
}

/// Distinct speaker names seen on Dialogue units (the `context` field), so the UI
/// and the auto-classify pass know who speaks. Skips empties.
pub fn distinct_speakers(conn: &Connection) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT DISTINCT context FROM unit
         WHERE context IS NOT NULL AND context <> '' AND kind = 'Dialogue'
         ORDER BY context",
    )?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// For each distinct dialogue speaker, up to `per` of their source lines joined by
/// newlines — the corpus the gender-classify pass reads to judge each speaker.
pub fn speaker_samples(conn: &Connection, per: usize) -> Result<Vec<(String, String)>> {
    let mut stmt = conn.prepare(
        "SELECT context, source FROM unit
         WHERE context IS NOT NULL AND context <> '' AND kind = 'Dialogue'
           AND source IS NOT NULL AND source <> ''
         ORDER BY context, id",
    )?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    // Group in order; keep the first `per` lines per speaker.
    let mut out: Vec<(String, String)> = Vec::new();
    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for row in rows {
        let (name, source) = row?;
        let c = counts.entry(name.clone()).or_insert(0);
        if *c >= per {
            continue;
        }
        *c += 1;
        match out.last_mut() {
            Some((n, s)) if *n == name => {
                s.push('\n');
                s.push_str(source.trim());
            }
            _ => out.push((name, source.trim().to_string())),
        }
    }
    // Rows arrive grouped by context, but a speaker seen again after another would
    // start a second entry; merge any splits so each speaker appears once.
    let mut merged: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    for (n, s) in out {
        merged
            .entry(n)
            .and_modify(|e| {
                e.push('\n');
                e.push_str(&s);
            })
            .or_insert(s);
    }
    Ok(merged.into_iter().collect())
}

/// Insert several glossary entries in one transaction. Skips empties and any
/// term already in the glossary (case-insensitive), so a re-add — or an
/// accidental double-click of "Add selected" — never creates duplicates. Also
/// dedups within the batch itself.
pub fn glossary_add_bulk(conn: &mut Connection, items: &[(String, String)]) -> Result<usize> {
    let mut seen: std::collections::HashSet<String> = {
        let mut stmt = conn.prepare("SELECT term FROM glossary")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.filter_map(|r| r.ok())
            .map(|t| t.trim().to_lowercase())
            .collect()
    };
    let tx = conn.transaction()?;
    let mut added = 0usize;
    {
        let mut stmt = tx.prepare(
            "INSERT INTO glossary(term, translation, note, case_sensitive) VALUES(?1, ?2, NULL, 0)",
        )?;
        for (term, translation) in items {
            let key = term.trim().to_lowercase();
            if key.is_empty() || translation.trim().is_empty() || !seen.insert(key) {
                continue;
            }
            added += stmt.execute(params![term.trim(), translation.trim()])?;
        }
    }
    tx.commit()?;
    Ok(added)
}

/// A proposed glossary entry mined from the game: a proper noun (character /
/// enemy name) or a System term, with any translation the game already has.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GlossCandidate {
    pub term: String,
    pub translation: Option<String>,
    pub kind: String,
    pub count: i64,
}

/// Mine glossary candidates from the extracted units: actor names/nicknames,
/// enemy names, and System terms. Excludes anything already in the glossary and
/// pre-fills the translation from an already-translated instance when present.
pub fn suggest_glossary(conn: &Connection) -> Result<Vec<GlossCandidate>> {
    // Prefill each candidate's translation from a translated unit if one exists,
    // else from TM — that is where glossary auto-translate persists its results
    // (via remember_texts), so previously-translated terms come back filled and
    // are never re-billed.
    let mut stmt = conn.prepare(
        "SELECT u.source,
                COALESCE(MAX(u.translation), t.translation) AS tr,
                MIN(u.kind) AS k,
                COUNT(*) AS c
           FROM unit u
           LEFT JOIN tm t ON t.source = u.source
          WHERE u.source <> ''
            AND ( (u.file = 'Actors.json'  AND u.kind IN ('Name','Nickname'))
               OR (u.file = 'Enemies.json' AND u.kind = 'Name')
               OR (u.file = 'Classes.json' AND u.kind = 'Name')
               OR u.kind = 'Term' )
            AND u.source NOT IN (SELECT term FROM glossary)
          GROUP BY u.source
          ORDER BY c DESC, u.source
          LIMIT 500",
    )?;
    let rows = stmt.query_map([], |r| {
        // A glossary entry is a *word*, matched against text — leading/trailing
        // whitespace carries no meaning here and only confuses the panel. Some
        // game strings pad on purpose (Ren'Py's own SDK screens indent with
        // spaces: `old "        (default properties omitted)"`), which made a
        // candidate's translation look like the AI had added a space. Unit
        // translations keep their padding; only the glossary view trims.
        let term: String = r.get(0)?;
        let tr: Option<String> = r.get(1)?;
        Ok(GlossCandidate {
            term: term.trim().to_string(),
            translation: tr.map(|t| t.trim().to_string()).filter(|t| !t.is_empty()),
            kind: r.get(2)?,
            count: r.get(3)?,
        })
    })?;
    // Trimming can collapse two candidates onto the same term (a padded and an
    // unpadded copy of one string); keep the first, which is the more frequent.
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    Ok(rows
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .filter(|c| !c.term.is_empty() && seen.insert(c.term.clone()))
        .collect())
}

/// Sample distinct narrative source lines for AI glossary mining: the most
/// frequent dialogue / choice / description / map-name text, capped at
/// `max_lines`. Frequency-ranked so recurring proper nouns surface, with longer
/// lines breaking ties for richer context. The structured Name/Term fields are
/// already covered by [`suggest_glossary`]; this feeds the model the free text
/// where that heuristic is blind (names spoken in dialogue, place names, …).
pub fn sample_text_for_mining(conn: &Connection, max_lines: i64) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT source, COUNT(*) AS c
           FROM unit
          WHERE source <> ''
            AND kind IN ('Dialogue','ScrollText','Choice','Description','Profile','MapName')
          GROUP BY source
          ORDER BY c DESC, LENGTH(source) DESC
          LIMIT ?",
    )?;
    let rows = stmt.query_map([max_lines], |r| r.get::<_, String>(0))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// The unit kinds that carry free narrative text worth sampling for AI context /
/// glossary work (as a SQL `IN (...)` list).
const NARRATIVE_KINDS: &str = "'Dialogue','ScrollText','Choice','Description','Profile','MapName'";

/// Build a diverse, code-stripped text sample for AI game-context drafting. Unlike
/// [`sample_text_for_mining`] (frequency-ranked, which over-weights repeated UI
/// strings), this mixes three buckets so the brief sees real narrative: the opening
/// passages (setting / character intros), the longest lines (substantive prose, not
/// menu labels), and an even spread across the whole game (mid / late plot). Lines
/// are code-stripped ([`crate::engine::protect::strip_codes`]), de-duplicated,
/// short / UI lines (<3 words) dropped, and interleaved round-robin so all three
/// buckets survive the `char_budget` cap that keeps the sample inside a small
/// context window.
pub fn sample_corpus(
    conn: &Connection,
    engine_id: &str,
    char_budget: usize,
) -> Result<Vec<String>> {
    let per_bucket = 600usize;
    let total: i64 = conn.query_row(
        &format!("SELECT COUNT(*) FROM unit WHERE source<>'' AND kind IN ({NARRATIVE_KINDS})"),
        [],
        |r| r.get(0),
    )?;
    let stride = (total as usize / per_bucket).max(1);

    let fetch = |sql: String| -> Result<Vec<String>> {
        let mut st = conn.prepare(&sql)?;
        let rows = st.query_map([], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    };
    let intro = fetch(format!(
        "SELECT source FROM unit WHERE source<>'' AND kind IN ({NARRATIVE_KINDS}) \
         ORDER BY id ASC LIMIT {per_bucket}"
    ))?;
    let longest = fetch(format!(
        "SELECT source FROM unit WHERE source<>'' AND kind IN ({NARRATIVE_KINDS}) \
         ORDER BY LENGTH(source) DESC LIMIT {per_bucket}"
    ))?;
    // Stratified: every `stride`-th row across the whole id order.
    let spread = fetch(format!(
        "SELECT source FROM (SELECT source, ROW_NUMBER() OVER (ORDER BY id) AS rn \
           FROM unit WHERE source<>'' AND kind IN ({NARRATIVE_KINDS})) \
         WHERE (rn - 1) % {stride} = 0 LIMIT {per_bucket}"
    ))?;

    let mut buckets = [intro.into_iter(), longest.into_iter(), spread.into_iter()];
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut out: Vec<String> = Vec::new();
    let mut used = 0usize;
    loop {
        let mut drew = false;
        for b in buckets.iter_mut() {
            let Some(raw) = b.next() else { continue };
            drew = true;
            let clean = crate::engine::protect::strip_codes(engine_id, &raw);
            let clean = clean.trim();
            // Drop UI labels / one-word choices. Count letters, not whitespace
            // words — CJK text has no spaces, so a whole sentence is one "word";
            // splitting on whitespace would wrongly discard every Chinese/Japanese
            // line as too short (→ an empty sample, "no context could be drafted").
            if clean.chars().filter(|c| c.is_alphabetic()).count() < 6 {
                continue;
            }
            if !seen.insert(clean.to_lowercase()) {
                continue;
            }
            if used + clean.len() > char_budget && !out.is_empty() {
                return Ok(out); // budget reached
            }
            used += clean.len() + 1;
            out.push(clean.to_string());
        }
        if !drew {
            break; // all buckets drained
        }
    }
    Ok(out)
}

/// A glossary candidate mined locally from the *whole* game (not a sample): a
/// proper-noun-shaped term, its total occurrences, how many are mid-sentence (a
/// strong proper-noun signal — see [`mine_glossary_candidates`]), and one short
/// example line for the classifier's context.
#[derive(Debug, Clone)]
pub struct MinedCandidate {
    pub term: String,
    pub count: i64,
    pub mid: i64,
    pub example: String,
}

/// A term must recur at least this many times across the game to be a candidate —
/// a one-off capitalized word is almost never a glossary term.
const MIN_TERM_FREQ: i64 = 3;

/// Scan every unit's source (codes stripped) for proper-noun-shaped terms and rank
/// them by how often they appear *mid-sentence* (where a capitalized word is a name,
/// not just a sentence start), then by raw frequency. Also folds in every distinct
/// **speaker name** (the `context` column) — proper nouns by construction, and the
/// primary name signal for a language without capitalization (Japanese/Chinese),
/// where the source scan alone finds nothing. Reads the whole DB cheaply (no AI) so
/// the returned shortlist covers the entire game; the caller sends it to a model
/// only to filter + classify + translate.
pub fn mine_glossary_candidates(
    conn: &Connection,
    engine_id: &str,
    limit: usize,
) -> Result<Vec<MinedCandidate>> {
    let existing: std::collections::HashSet<String> = glossary_list(conn)?
        .into_iter()
        .map(|g| g.term.trim().to_lowercase())
        .collect();

    struct Agg {
        surface: String,
        total: i64,
        mid: i64,
        example: String,
    }
    let mut agg: std::collections::HashMap<String, Agg> = std::collections::HashMap::new();

    let mut stmt = conn.prepare(
        "SELECT source, COUNT(*) AS c
           FROM unit
          WHERE source <> ''
            AND kind IN ('Dialogue','ScrollText','Choice','Description','Profile',
                         'MapName','Name','Nickname')
          GROUP BY source",
    )?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
    for row in rows {
        let (source, count) = row?;
        let clean = crate::engine::protect::strip_codes(engine_id, &source);
        let example = clean.trim();
        for (term, mid) in proper_nouns(&clean) {
            let key = term.to_lowercase();
            if existing.contains(&key) {
                continue;
            }
            let e = agg.entry(key).or_insert_with(|| Agg {
                surface: term.clone(),
                total: 0,
                mid: 0,
                example: example.to_string(),
            });
            e.total += count;
            if mid {
                e.mid += count;
            }
            // Prefer a shorter example that still contains the term — clearer context.
            if example.len() < e.example.len() && example.len() >= term.len() {
                e.example = example.to_string();
            }
        }
    }

    // Speaker names (the `context` column) are proper nouns by construction — each
    // engine records the current speaker there (RPGMaker's 101 header, Hendrix's
    // Name column, Ren'Py's say prefix, Tyrano's `#name`). Add them directly: no
    // capitalization is needed, so this is the primary name signal for CJK games the
    // Latin proper-noun scan above can't read. A speaker that is only a control code
    // (e.g. RPGMaker's `\N[1]` actor reference) strips to empty / a bare code and is
    // skipped. Weighted like a mid-sentence hit so real names outrank incidental
    // frequency matches.
    let mut spk = conn.prepare(
        "SELECT context, COUNT(*) AS c
           FROM unit
          WHERE context IS NOT NULL AND context <> '' AND ?1 <> 'twine-sugarcube'
          GROUP BY context",
    )?;
    let speaker_engine = if engine_id == "twine-sugarcube"
        && get_meta(conn, "twine_speaker_context_v1")?.is_some()
    {
        "verified-sugarcube"
    } else {
        engine_id
    };
    let spk_rows = spk.query_map([speaker_engine], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
    })?;
    for row in spk_rows {
        let (name, count) = row?;
        let clean = crate::engine::protect::strip_codes(engine_id, &name);
        let clean = clean.trim();
        if clean.is_empty() || clean.starts_with('\\') {
            continue; // pure control code / placeholder speaker
        }
        let key = clean.to_lowercase();
        if existing.contains(&key) {
            continue;
        }
        let e = agg.entry(key).or_insert_with(|| Agg {
            surface: clean.to_string(),
            total: 0,
            mid: 0,
            example: clean.to_string(),
        });
        e.total += count;
        e.mid += count;
    }

    let mut out: Vec<MinedCandidate> = agg
        .into_values()
        .filter(|a| a.total >= MIN_TERM_FREQ)
        .map(|a| MinedCandidate {
            term: a.surface,
            count: a.total,
            mid: a.mid,
            example: a.example,
        })
        .collect();
    // Mid-sentence hits first (names), then raw frequency, then stable by term.
    out.sort_by(|a, b| {
        b.mid
            .cmp(&a.mid)
            .then(b.count.cmp(&a.count))
            .then(a.term.cmp(&b.term))
    });
    out.truncate(limit);
    Ok(out)
}

/// Extract proper-noun-shaped phrases from one line: maximal runs of consecutive
/// capitalized words (≤4), with leading/trailing stopwords trimmed and a trailing
/// possessive (`'s`) removed. Each result is `(term, mid_sentence)` where
/// `mid_sentence` is true when the run does not begin its sentence — the signal
/// that distinguishes a name from a merely sentence-initial capital.
fn proper_nouns(line: &str) -> Vec<(String, bool)> {
    // Tokenize into (word, capitalized, sentence_start, joinable) where `joinable`
    // means only spaces separated this word from the previous one — so a comma or
    // period breaks a phrase (`Later, Karen` is two terms, not one).
    struct W {
        text: String,
        cap: bool,
        ss: bool,
        joinable: bool,
    }
    let mut words: Vec<W> = Vec::new();
    let mut cur = String::new();
    let mut sentence_start = true;
    let mut gap_clean = true; // separator since the last word held only spaces
    let mut joinable = true;
    for ch in line.chars() {
        if ch.is_alphabetic() || ((ch == '\'' || ch == '\u{2019}') && !cur.is_empty()) {
            if cur.is_empty() {
                joinable = gap_clean;
            }
            cur.push(ch);
        } else {
            if !cur.is_empty() {
                let cap = cur.chars().next().unwrap().is_uppercase();
                words.push(W {
                    text: std::mem::take(&mut cur),
                    cap,
                    ss: sentence_start,
                    joinable,
                });
                sentence_start = false;
                gap_clean = true;
            }
            if matches!(ch, '.' | '!' | '?' | ':' | ';' | '\n' | '\r') {
                sentence_start = true;
            }
            if !matches!(ch, ' ' | '\t') {
                gap_clean = false;
            }
        }
    }
    if !cur.is_empty() {
        let cap = cur.chars().next().unwrap().is_uppercase();
        words.push(W {
            text: cur,
            cap,
            ss: sentence_start,
            joinable,
        });
    }

    let mut out = Vec::new();
    let mut i = 0;
    while i < words.len() {
        if !words[i].cap {
            i += 1;
            continue;
        }
        let group_start_ss = words[i].ss;
        let start = i;
        let mut phrase: Vec<String> = vec![words[i].text.clone()];
        i += 1;
        while i < words.len() && words[i].cap && words[i].joinable && (i - start) < 4 {
            phrase.push(words[i].text.clone());
            i += 1;
        }
        // Trim stopwords off both ends; a trimmed leading stopword means the real
        // term sits mid-sentence even if the sentence itself started capitalized.
        let mut trimmed_leading = false;
        while phrase.first().is_some_and(|w| is_stopword(w)) {
            phrase.remove(0);
            trimmed_leading = true;
        }
        while phrase.last().is_some_and(|w| is_stopword(w)) {
            phrase.pop();
        }
        if phrase.is_empty() {
            continue;
        }
        let mut term = phrase.join(" ");
        for suf in ["'s", "\u{2019}s", "'S", "\u{2019}S"] {
            if let Some(t) = term.strip_suffix(suf) {
                term = t.to_string();
                break;
            }
        }
        let term = term.trim().to_string();
        if term.chars().filter(|c| c.is_alphabetic()).count() < 2 {
            continue; // a lone initial isn't a term
        }
        out.push((term, !group_start_ss || trimmed_leading));
    }
    out
}

/// Common English words that are capitalized only because they start a sentence
/// (or are pronouns/particles) — never glossary terms.
const STOPWORDS: &[&str] = &[
    "a",
    "about",
    "after",
    "again",
    "against",
    "ah",
    "all",
    "also",
    "always",
    "am",
    "an",
    "and",
    "another",
    "any",
    "anything",
    "are",
    "as",
    "at",
    "away",
    "be",
    "because",
    "been",
    "before",
    "being",
    "but",
    "by",
    "came",
    "can",
    "cannot",
    "come",
    "could",
    "did",
    "do",
    "does",
    "doing",
    "don",
    "done",
    "down",
    "each",
    "even",
    "ever",
    "every",
    "everyone",
    "everything",
    "few",
    "for",
    "from",
    "get",
    "give",
    "go",
    "going",
    "good",
    "got",
    "had",
    "has",
    "have",
    "he",
    "hello",
    "her",
    "here",
    "hers",
    "herself",
    "hey",
    "hi",
    "him",
    "himself",
    "his",
    "how",
    "however",
    "i",
    "if",
    "in",
    "into",
    "is",
    "it",
    "its",
    "itself",
    "just",
    "keep",
    "know",
    "let",
    "like",
    "look",
    "made",
    "make",
    "many",
    "may",
    "maybe",
    "me",
    "might",
    "mine",
    "more",
    "most",
    "much",
    "must",
    "my",
    "myself",
    "never",
    "new",
    "no",
    "not",
    "nothing",
    "now",
    "of",
    "off",
    "oh",
    "ok",
    "okay",
    "on",
    "once",
    "one",
    "only",
    "onto",
    "or",
    "other",
    "our",
    "ours",
    "out",
    "over",
    "please",
    "really",
    "said",
    "say",
    "see",
    "she",
    "should",
    "since",
    "so",
    "some",
    "someone",
    "something",
    "sorry",
    "still",
    "such",
    "sure",
    "take",
    "than",
    "thank",
    "thanks",
    "that",
    "the",
    "their",
    "theirs",
    "them",
    "then",
    "there",
    "these",
    "they",
    "thing",
    "things",
    "this",
    "those",
    "though",
    "through",
    "thus",
    "to",
    "together",
    "too",
    "up",
    "upon",
    "us",
    "very",
    "want",
    "was",
    "way",
    "we",
    "well",
    "were",
    "what",
    "when",
    "where",
    "which",
    "while",
    "who",
    "whom",
    "whose",
    "why",
    "will",
    "with",
    "without",
    "would",
    "yeah",
    "yes",
    "yet",
    "you",
    "your",
    "yours",
    "yourself",
];

fn is_stopword(word: &str) -> bool {
    use std::sync::OnceLock;
    static SET: OnceLock<std::collections::HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| STOPWORDS.iter().copied().collect())
        .contains(word.to_lowercase().as_str())
}

/// A glossary violation: a translated unit whose source uses a glossary term
/// but whose translation lacks the mapped wording.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LintWarning {
    pub unit_id: i64,
    pub file: String,
    pub term: String,
    pub expected: String,
}

/// Check every translated unit against the glossary. Case-insensitive terms
/// match regardless of case; the expected translation is always required verbatim.
pub fn glossary_lint(conn: &Connection) -> Result<Vec<LintWarning>> {
    let glossary = glossary_list(conn)?;
    if glossary.is_empty() {
        return Ok(vec![]);
    }
    let mut stmt = conn.prepare(
        "SELECT id, file, source, translation FROM unit
          WHERE translation IS NOT NULL AND translation <> '' AND status <> 'Untranslated'",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
        ))
    })?;

    let mut warnings = Vec::new();
    for row in rows {
        let (id, file, source, translation) = row?;
        for g in &glossary {
            let present = if g.case_sensitive {
                source.contains(&g.term)
            } else {
                source.to_lowercase().contains(&g.term.to_lowercase())
            };
            if present && !translation.contains(&g.translation) {
                warnings.push(LintWarning {
                    unit_id: id,
                    file: file.clone(),
                    term: g.term.clone(),
                    expected: g.translation.clone(),
                });
            }
        }
    }
    Ok(warnings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Status, TransUnit, UnitKind};

    fn mem_db(units: &[TransUnit]) -> Connection {
        let mut conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        insert_units(&mut conn, units).unwrap();
        conn
    }

    #[test]
    fn translation_memory_rejects_added_translator_notes() {
        let mut conn = mem_db(&[unit(
            "index.html",
            "0:10",
            "Bye moron...",
            Status::Untranslated,
        )]);
        set_meta(&conn, "engine_id", "twine-sugarcube").unwrap();
        set_meta(&conn, "target_lang", "Thai").unwrap();
        let invalid = "ลาไปนะ... (หรือ อาจจะแปลว่าออกไปซะ)";
        tm_upsert(&conn, "Bye moron...", invalid).unwrap();
        assert!(tm_lookup(&conn, "Bye moron...").unwrap().is_none());
        conn.execute(
            "INSERT INTO tm(source, translation, hits) VALUES (?1, ?2, 0)",
            params!["Bye moron...", invalid],
        )
        .unwrap();
        assert_eq!(apply_tm(&mut conn).unwrap(), 0);
    }

    #[test]
    fn rescan_rekeys_translations_when_a_patch_moves_pointers() {
        let mut conn = mem_db(&[
            unit("index.html", "100:10", "Hello there", Status::Translated),
            unit("index.html", "200:5", "Bye", Status::Translated),
            unit("index.html", "300:6", "Gone", Status::Translated),
        ]);
        for (pointer, translation) in [
            ("100:10", "สวัสดี"),
            ("200:5", "ลาก่อน"),
            ("300:6", "จากไป"),
        ] {
            conn.execute(
                "UPDATE unit SET translation = ?2 WHERE pointer = ?1",
                params![pointer, translation],
            )
            .unwrap();
        }
        let mut fresh = vec![
            TransUnit::new("index.html", "150:10", UnitKind::Dialogue, "Hello there"),
            TransUnit::new("index.html", "250:5", UnitKind::Dialogue, "Bye"),
            TransUnit::new("index.html", "400:3", UnitKind::Dialogue, "New"),
        ];
        let ids = rekey_shifted_units(&conn, &mut fresh).unwrap();
        assert_eq!(fresh[0].translation.as_deref(), Some("สวัสดี"));
        assert_eq!(fresh[0].status, Status::Translated);
        assert_eq!(fresh[1].translation.as_deref(), Some("ลาก่อน"));
        assert_eq!(fresh[2].translation, None);
        assert_eq!(ids.len(), 2);
        delete_units(&mut conn, &ids).unwrap();
        let left: i64 = conn
            .query_row("SELECT COUNT(*) FROM unit", [], |row| row.get(0))
            .unwrap();
        // The source that vanished keeps its row: never delete work on a guess.
        assert_eq!(left, 1);
    }

    fn unit(file: &str, ptr: &str, source: &str, status: Status) -> TransUnit {
        let mut u = TransUnit::new(file, ptr, UnitKind::Dialogue, source);
        u.status = status;
        u
    }

    #[test]
    fn line_mismatch_filter_finds_only_overflowing_translations() {
        let mut rows = vec![
            unit("a.json", "0:5", "She pauses.", Status::Untranslated),
            unit("a.json", "10:5", "She pauses.", Status::Untranslated),
            unit("a.json", "20:9", "Two\nlines", Status::Untranslated),
            unit("a.json", "30:5", "She pauses.", Status::Untranslated),
        ];
        // One line in, one line out: fine.
        rows[0].translation = Some("เธอหยุดชะงัก".into());
        // The model echoed the neighbours: flagged.
        rows[1].translation = Some("เธอหยุดชะงัก\nเธอหยุดอีกครั้ง\nฉันไม่มีแฟน".into());
        // Two in, two out: fine.
        rows[2].translation = Some("สอง\nบรรทัด".into());
        // A stray trailing newline is not an extra line — otherwise a row that was
        // just trimmed by hand would stay in the filter for ever.
        rows[3].translation = Some("เธอหยุดชะงัก\n".into());
        let conn = mem_db(&rows);
        let count = |f: UnitFilter| count_units(&conn, &f).unwrap();
        assert_eq!(
            count(UnitFilter {
                line_mismatch: Some(true),
                ..Default::default()
            }),
            1
        );
        // Untranslated rows never match, whatever their source looks like.
        let blank = mem_db(&[unit("a.json", "0:5", "She pauses.", Status::Untranslated)]);
        blank
            .execute("UPDATE unit SET translation = NULL", [])
            .unwrap();
        assert_eq!(
            count_units(
                &blank,
                &UnitFilter {
                    line_mismatch: Some(true),
                    ..Default::default()
                }
            )
            .unwrap(),
            0
        );
    }

    #[test]
    fn trim_line_mismatch_keeps_the_source_line_count_and_status() {
        let mut rows = vec![
            unit("a.json", "0:5", "She pauses.", Status::Reviewed),
            unit("a.json", "10:5", "She pauses.", Status::Translated),
            unit("a.json", "20:5", "She pauses.", Status::Locked),
            unit("a.json", "30:9", "Two\nlines", Status::Reviewed),
            unit("a.json", "40:5", "She pauses.", Status::Reviewed),
        ];
        // CRLF overflow: cut to the first line, status stays Reviewed.
        rows[0].translation = Some("เธอหยุดชะงัก\r\nเธอหยุดอีกครั้ง".into());
        // Blank lines around the overflow don't change which line is first.
        rows[1].translation = Some("\nเธอหยุดชะงัก\nเธอหยุดอีกครั้ง\n".into());
        // Locked rows are part of the set too.
        rows[2].translation = Some("เธอหยุดชะงัก\nมากเกิน".into());
        // Multi-line source, but the translation still has one line too many.
        rows[3].translation = Some("สอง\nบรรทัด\nเกิน".into());
        // Already a single line: untouched.
        rows[4].translation = Some("เธอหยุดชะงัก".into());

        let mut conn = mem_db(&rows);
        assert_eq!(trim_line_mismatch(&mut conn).unwrap(), 4);
        let read = |id: i64, column: &str| {
            conn.query_row(
                &format!("SELECT {column} FROM unit WHERE id = ?1"),
                [id],
                |r| r.get::<_, String>(0),
            )
            .unwrap()
        };
        assert_eq!(read(1, "translation"), "เธอหยุดชะงัก");
        assert_eq!(read(2, "translation"), "เธอหยุดชะงัก");
        assert_eq!(read(3, "translation"), "เธอหยุดชะงัก");
        // A two-line source keeps both of its lines, dropping only the echo.
        assert_eq!(read(4, "translation"), "สอง\nบรรทัด");
        assert_eq!(read(5, "translation"), "เธอหยุดชะงัก");
        assert_eq!(read(1, "status"), "Reviewed");
        assert_eq!(read(2, "status"), "Translated");
        assert_eq!(read(3, "status"), "Locked");
        // Nothing is left in the QA set.
        assert_eq!(
            count_units(
                &conn,
                &UnitFilter {
                    line_mismatch: Some(true),
                    ..Default::default()
                }
            )
            .unwrap(),
            0
        );
    }

    #[test]
    fn no_context_filter_keeps_rows_outside_the_cast() {
        let row = |ptr: &str, kind: UnitKind, ctx: Option<&str>| {
            TransUnit::new("a.json", ptr, kind, "line").with_context(ctx.map(str::to_string))
        };
        let conn = mem_db(&[
            row("0:4", UnitKind::Dialogue, Some("Marcus (marcus)")),
            row("10:4", UnitKind::Dialogue, Some("narrator")),
            row("20:4", UnitKind::Dialogue, None),
            row("30:4", UnitKind::Dialogue, Some("")),
            row("40:4", UnitKind::Term, Some("screen text_manga4")),
        ]);
        let count = |f: UnitFilter| count_units(&conn, &f).unwrap();
        assert_eq!(count(UnitFilter::default()), 5);
        // The cast dropdown shows Marcus only: "narrator" is a group/system label.
        assert_eq!(
            count(UnitFilter {
                context: Some("Marcus (marcus)".into()),
                ..Default::default()
            }),
            1
        );
        // Everything the dropdown cannot reach: no speaker, empty speaker, the
        // system label, and the screen-text context.
        assert_eq!(
            count(UnitFilter {
                no_context: Some(true),
                ..Default::default()
            }),
            4
        );
    }

    #[test]
    fn non_character_speakers_are_filtered_but_named_people_remain() {
        for label in ["Both (twi)", "Everyone", "Phone", "???"] {
            assert!(
                is_non_character_speaker(label),
                "{label} should be excluded"
            );
        }
        assert!(!is_non_character_speaker("Jasmine (jas)"));
        assert!(!is_non_character_speaker("Businessman"));
    }

    #[test]
    fn rescan_refreshes_context_and_migrates_character_settings() {
        let mut original = unit("script.rpy", "0:2", "Hi", Status::Untranslated);
        original.context = Some("jas".into());
        let mut conn = mem_db(&[original]);
        character_set(&conn, "jas", "female").unwrap();
        character_set_note(&conn, "jas", "friendly lead").unwrap();

        let mut rescanned = unit("script.rpy", "0:2", "Hi", Status::Untranslated);
        rescanned.context = Some("Jasmine (jas)".into());
        assert_eq!(
            migrate_character_contexts(&mut conn, &[rescanned.clone()]).unwrap(),
            1
        );
        assert_eq!(merge_units(&mut conn, &[rescanned]).unwrap(), (0, 1));

        let characters = characters_list(&conn).unwrap();
        assert_eq!(characters.len(), 1);
        assert_eq!(characters[0].name, "Jasmine (jas)");
        assert_eq!(characters[0].gender, "female");
        assert_eq!(characters[0].note, "friendly lead");
        let context: String = conn
            .query_row("SELECT context FROM unit", [], |row| row.get(0))
            .unwrap();
        assert_eq!(context, "Jasmine (jas)");
    }

    #[test]
    fn rescan_reclassifies_units_and_clears_stale_extractor_context() {
        let mut original = TransUnit::new("table.json", "7:5", UnitKind::Term, "Maki runs.");
        original.context = Some("真希跑了。".into());
        let mut conn = mem_db(&[original]);

        let rescanned = TransUnit::new("table.json", "7:5", UnitKind::Dialogue, "Maki runs.");
        assert_eq!(merge_units(&mut conn, &[rescanned]).unwrap(), (0, 1));

        let (kind, context): (String, Option<String>) = conn
            .query_row("SELECT kind, context FROM unit", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!(kind, "Dialogue");
        assert_eq!(context, None);
    }

    #[test]
    fn repair_unclosed_mvmz_placeholders_only_repairs_matching_source_tokens() {
        let mut broken = unit(
            "ScenarioData.rcsv",
            "1:0",
            "Hello, {%}.",
            Status::Translated,
        );
        broken.translation = Some("สวัสดี {%".into());
        let mut missing = unit(
            "ScenarioData.rcsv",
            "2:0",
            "Hello, {%}.",
            Status::Translated,
        );
        missing.translation = Some("สวัสดี".into());
        let mut plain = unit("ScenarioData.rcsv", "3:0", "Hello.", Status::Translated);
        plain.translation = Some("สวัสดี {%".into());
        let conn = mem_db(&[broken, missing, plain]);

        assert_eq!(repair_unclosed_mvmz_placeholders(&conn).unwrap(), 1);
        let translations: Vec<Option<String>> = conn
            .prepare("SELECT translation FROM unit ORDER BY pointer")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            translations,
            vec![
                Some("สวัสดี {%}".into()),
                Some("สวัสดี".into()),
                Some("สวัสดี {%".into())
            ]
        );
    }

    #[test]
    fn count_units_matches_filters_and_list() {
        let units: Vec<_> = (0..250)
            .map(|i| {
                let status = if i % 5 == 0 {
                    Status::Failed
                } else {
                    Status::Untranslated
                };
                let file = if i < 100 { "A.json" } else { "B.json" };
                unit(file, &format!("/p/{i}"), &format!("line {i}"), status)
            })
            .collect();
        let conn = mem_db(&units);
        let big = |f: UnitFilter| UnitFilter {
            limit: Some(10_000),
            ..f
        };

        // Whole-table count.
        assert_eq!(count_units(&conn, &UnitFilter::default()).unwrap(), 250);
        // Status / file counts, and each agrees with list_units.
        for f in [
            UnitFilter {
                status: Some("Failed".into()),
                ..Default::default()
            },
            UnitFilter {
                file: Some("A.json".into()),
                ..Default::default()
            },
            UnitFilter {
                search: Some("line 1".into()),
                ..Default::default()
            },
        ] {
            let c = count_units(&conn, &f).unwrap();
            let n = list_units(&conn, &big(f)).unwrap().len() as i64;
            assert_eq!(c, n, "count_units must match list_units row count");
        }
        assert_eq!(
            count_units(
                &conn,
                &UnitFilter {
                    status: Some("Failed".into()),
                    ..Default::default()
                }
            )
            .unwrap(),
            50
        );
        assert_eq!(
            count_units(
                &conn,
                &UnitFilter {
                    file: Some("A.json".into()),
                    ..Default::default()
                }
            )
            .unwrap(),
            100
        );
    }

    #[test]
    fn search_fields_and_context_filter() {
        // Three units where "Alice" appears in a different column each time, so a
        // field-targeted search must be able to tell them apart.
        let mut in_source = unit(
            "A.json",
            "/p/1",
            "Alice draws her sword",
            Status::Untranslated,
        );
        in_source.context = Some("Narrator".into());

        let mut in_trans = unit("A.json", "/p/2", "he swings", Status::Draft);
        in_trans.context = Some("Bob".into());
        in_trans.translation = Some("Alice parries".into());

        let mut in_ctx = unit("A.json", "/p/3", "hello there", Status::Draft);
        in_ctx.context = Some("Alice".into());

        let conn = mem_db(&[in_source, in_trans, in_ctx]);
        let count = |f: UnitFilter| count_units(&conn, &f).unwrap();
        let fields = |v: &[&str]| Some(v.iter().map(|s| s.to_string()).collect::<Vec<_>>());

        // Default (no search_fields) = legacy source OR translation → the source hit
        // and the translation hit, but NOT the context-only hit.
        assert_eq!(
            count(UnitFilter {
                search: Some("Alice".into()),
                ..Default::default()
            }),
            2
        );
        // Empty search_fields behaves like the default too.
        assert_eq!(
            count(UnitFilter {
                search: Some("Alice".into()),
                search_fields: fields(&[]),
                ..Default::default()
            }),
            2
        );
        // Source only → excludes the translation-only hit.
        assert_eq!(
            count(UnitFilter {
                search: Some("Alice".into()),
                search_fields: fields(&["source"]),
                ..Default::default()
            }),
            1
        );
        // Translation only → just the translation hit.
        assert_eq!(
            count(UnitFilter {
                search: Some("Alice".into()),
                search_fields: fields(&["translation"]),
                ..Default::default()
            }),
            1
        );
        // Context only → just the speaker hit.
        assert_eq!(
            count(UnitFilter {
                search: Some("Alice".into()),
                search_fields: fields(&["context"]),
                ..Default::default()
            }),
            1
        );
        // All three columns → every unit mentioning "Alice".
        assert_eq!(
            count(UnitFilter {
                search: Some("Alice".into()),
                search_fields: fields(&["source", "translation", "context"]),
                ..Default::default()
            }),
            3
        );
        // An all-unknown field list falls back to the default rather than erroring.
        assert_eq!(
            count(UnitFilter {
                search: Some("Alice".into()),
                search_fields: fields(&["bogus"]),
                ..Default::default()
            }),
            2
        );

        // Exact character filter → only that speaker's lines, regardless of text.
        assert_eq!(
            count(UnitFilter {
                context: Some("Alice".into()),
                ..Default::default()
            }),
            1
        );
        assert_eq!(
            count(UnitFilter {
                context: Some("Bob".into()),
                ..Default::default()
            }),
            1
        );
        assert_eq!(
            count(UnitFilter {
                context: Some("Nobody".into()),
                ..Default::default()
            }),
            0
        );
        // Character filter AND a text query combine.
        assert_eq!(
            count(UnitFilter {
                context: Some("Bob".into()),
                search: Some("Alice".into()),
                ..Default::default()
            }),
            1
        );
        assert_eq!(
            count(UnitFilter {
                context: Some("Alice".into()),
                search: Some("zzz".into()),
                ..Default::default()
            }),
            0
        );

        // count_units must always agree with list_units row count.
        let f = UnitFilter {
            search: Some("Alice".into()),
            search_fields: fields(&["context"]),
            limit: Some(1000),
            ..Default::default()
        };
        assert_eq!(
            count_units(&conn, &f).unwrap(),
            list_units(&conn, &f).unwrap().len() as i64
        );
    }

    #[test]
    fn search_can_match_case_and_whole_words() {
        let units = [
            unit("A.json", "/p/1", "Alice meets ALICE", Status::Untranslated),
            unit(
                "A.json",
                "/p/2",
                "Malice is unrelated",
                Status::Untranslated,
            ),
            unit("A.json", "/p/3", "Alice's plan", Status::Untranslated),
            unit(
                "A.json",
                "/p/4",
                "Alicea is unrelated",
                Status::Untranslated,
            ),
            unit("A.json", "/p/5", "เขามาหาฉัน", Status::Untranslated),
        ];
        let conn = mem_db(&units);
        let count = |f: UnitFilter| count_units(&conn, &f).unwrap();

        assert_eq!(
            count(UnitFilter {
                search: Some("alice".into()),
                ..Default::default()
            }),
            4
        );
        assert_eq!(
            count(UnitFilter {
                search: Some("Alice".into()),
                match_case: Some(true),
                ..Default::default()
            }),
            3
        );
        assert_eq!(
            count(UnitFilter {
                search: Some("alice".into()),
                match_whole_word: Some(true),
                ..Default::default()
            }),
            2
        );
        assert_eq!(
            count(UnitFilter {
                search: Some("Alice".into()),
                match_case: Some(true),
                match_whole_word: Some(true),
                ..Default::default()
            }),
            2
        );
        assert_eq!(
            count(UnitFilter {
                search: Some("มา".into()),
                match_whole_word: Some(true),
                ..Default::default()
            }),
            1,
            "Thai queries need literal matching because Thai sentences omit spaces"
        );
    }

    #[test]
    fn list_units_windows_are_ordered_and_cover_everything() {
        let units: Vec<_> = (0..500)
            .map(|i| {
                unit(
                    "A.json",
                    &format!("/p/{i}"),
                    &format!("s{i}"),
                    Status::Untranslated,
                )
            })
            .collect();
        let conn = mem_db(&units);
        assert_eq!(count_units(&conn, &UnitFilter::default()).unwrap(), 500);

        // Reassemble the list from offset/limit windows.
        let mut seen: Vec<i64> = Vec::new();
        let mut off = 0i64;
        loop {
            let f = UnitFilter {
                limit: Some(120),
                offset: Some(off),
                ..Default::default()
            };
            let page = list_units(&conn, &f).unwrap();
            if page.is_empty() {
                break;
            }
            assert!(
                page.windows(2).all(|w| w[0].id < w[1].id),
                "page must be id-ordered"
            );
            seen.extend(page.iter().map(|u| u.id));
            off += 120;
        }
        // Every row exactly once, strictly increasing (no overlap, no gap).
        assert_eq!(seen.len(), 500);
        assert!(seen.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn glossary_add_bulk_never_duplicates() {
        let mut conn = mem_db(&[]);
        let set = [
            ("Stamina".to_string(), "พลังกาย".to_string()),
            ("EXP".to_string(), "ค่าประสบการณ์".to_string()),
        ];
        // First add takes both.
        assert_eq!(glossary_add_bulk(&mut conn, &set).unwrap(), 2);
        // Re-adding the same set (e.g. a double-clicked "Add selected") adds none.
        assert_eq!(glossary_add_bulk(&mut conn, &set).unwrap(), 0);
        // Case-insensitive vs existing, and intra-batch: "stamina" is a dup of the
        // stored "Stamina"; "HP" appears twice in one batch → inserted once.
        let batch = [
            ("stamina".to_string(), "x".to_string()),
            ("HP".to_string(), "พลังชีวิต".to_string()),
            ("HP".to_string(), "y".to_string()),
        ];
        assert_eq!(glossary_add_bulk(&mut conn, &batch).unwrap(), 1);
        assert_eq!(glossary_list(&conn).unwrap().len(), 3);
    }

    #[test]
    fn proper_nouns_names_and_stopword_trimming() {
        // A mid-sentence name is flagged mid=true; a sentence-initial one is not.
        let a = proper_nouns("I met Karen at the tower.");
        assert!(a.iter().any(|(t, mid)| t == "Karen" && *mid));
        let b = proper_nouns("Karen went home.");
        assert!(b.iter().any(|(t, mid)| t == "Karen" && !*mid));

        // A leading stopword ("The") is trimmed and never a term on its own.
        assert!(proper_nouns("The dog ran off.").is_empty());
        // Multi-word names group together; a trimmed leading stopword ⇒ mid.
        let c = proper_nouns("We saw Karen Yu today.");
        assert!(c.iter().any(|(t, mid)| t == "Karen Yu" && *mid));
        // Possessive is stripped.
        let d = proper_nouns("That is Karen's office.");
        assert!(d.iter().any(|(t, _)| t == "Karen"));
    }

    #[test]
    fn is_stopword_flags_common_words_case_insensitively() {
        assert!(is_stopword("The") && is_stopword("you") && is_stopword("AND"));
        assert!(!is_stopword("Karen") && !is_stopword("Corpo"));
    }

    #[test]
    fn mine_glossary_candidates_surfaces_names_not_stopwords() {
        // "Karen" recurs (count 3 ⇒ ≥ MIN_TERM_FREQ); the "The end." line yields none.
        let units = vec![
            unit(
                "A.json",
                "/1",
                "I met Karen at the tower.",
                Status::Untranslated,
            ),
            unit(
                "A.json",
                "/2",
                "Later, Karen smiled warmly.",
                Status::Untranslated,
            ),
            unit(
                "A.json",
                "/3",
                "Everyone trusted Karen deeply.",
                Status::Untranslated,
            ),
            unit("A.json", "/4", "The end.", Status::Untranslated),
        ];
        let conn = mem_db(&units);
        let got = mine_glossary_candidates(&conn, "rpgmaker-mvmz", 50).unwrap();
        let karen = got.iter().find(|c| c.term == "Karen").expect("Karen mined");
        assert_eq!(karen.count, 3);
        assert!(karen.mid >= 3, "all three occurrences are mid-sentence");
        // Common words never surface as candidates.
        assert!(!got.iter().any(|c| c.term.eq_ignore_ascii_case("the")));
        assert!(!got.iter().any(|c| c.term.eq_ignore_ascii_case("everyone")));
    }

    #[test]
    fn sugarcube_mining_ignores_old_passage_contexts() {
        let units: Vec<_> = (0..3)
            .map(|i| {
                TransUnit::new(
                    "index.html",
                    format!("/{i}"),
                    UnitKind::Dialogue,
                    "I met Pam today.",
                )
                .with_context(Some("ACTION_KNOCK".into()))
            })
            .collect();
        let conn = mem_db(&units);
        let candidates = mine_glossary_candidates(&conn, "twine-sugarcube", 50).unwrap();
        assert!(candidates.iter().any(|c| c.term == "Pam"));
        assert!(!candidates.iter().any(|c| c.term == "ACTION_KNOCK"));
    }

    #[test]
    fn mine_glossary_candidates_empty_for_capitalless_text() {
        // Japanese dialogue with no speaker column ⇒ the Latin scan finds nothing and
        // there are no speaker names ⇒ no candidates ⇒ caller uses AI fallback.
        let units = vec![
            unit("A.json", "/1", "カレンは笑った。", Status::Untranslated),
            unit("A.json", "/2", "カレンは強い。", Status::Untranslated),
            unit("A.json", "/3", "カレンは行く。", Status::Untranslated),
        ];
        let conn = mem_db(&units);
        assert!(mine_glossary_candidates(&conn, "rpgmaker-mvmz", 50)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn mine_glossary_candidates_surfaces_cjk_speaker_names() {
        // A Japanese game: dialogue bodies yield no Latin proper nouns, but the
        // speaker column carries the character names. Those must surface (the primary
        // glossary signal for CJK), while a control-code-only speaker (\N[1]) is
        // skipped rather than mined as a bogus term.
        let spk = |ptr: &str, src: &str, name: &str| {
            let mut u = TransUnit::new("A.json", ptr, UnitKind::Dialogue, src)
                .with_context(Some(name.to_string()));
            u.status = Status::Untranslated;
            u
        };
        let units = vec![
            spk("/1", "こんにちは。", "ハルカ"),
            spk("/2", "元気ですか。", "ハルカ"),
            spk("/3", "また明日。", "ハルカ"),
            spk("/4", "了解した。", "部長"),
            spk("/5", "よろしい。", "部長"),
            spk("/6", "帰りたまえ。", "部長"),
            spk("/7", "…………", "\\N[1]"),
            spk("/8", "…………。", "\\N[1]"),
            spk("/9", "……。", "\\N[1]"),
        ];
        let conn = mem_db(&units);
        let got = mine_glossary_candidates(&conn, "rpgmaker-mvmz", 50).unwrap();
        let haruka = got
            .iter()
            .find(|c| c.term == "ハルカ")
            .expect("speaker name mined");
        assert_eq!(haruka.count, 3);
        assert!(
            haruka.mid >= 3,
            "a named speaker ranks like a mid-sentence hit"
        );
        assert!(got.iter().any(|c| c.term == "部長"));
        // A speaker that is only an actor-ref code must not become a candidate.
        assert!(
            !got.iter()
                .any(|c| c.term.contains('\\') || c.term.contains("N[1]")),
            "control-code speaker leaked: {:?}",
            got.iter().map(|c| &c.term).collect::<Vec<_>>()
        );
    }

    #[test]
    fn sample_corpus_is_diverse_clean_and_budgeted() {
        let mut units = vec![
            unit("A.json", "/s1", "OK", Status::Untranslated), // <3 words → dropped
            unit("A.json", "/s2", "Back", Status::Untranslated), // dropped
            unit(
                "A.json",
                "/dup1",
                "The rain fell all night.",
                Status::Untranslated,
            ),
            unit(
                "A.json",
                "/dup2",
                "the rain fell all night.",
                Status::Untranslated,
            ), // case dup
            unit(
                "A.json",
                "/long",
                "This is a much longer narrative line describing the ruined city at dawn.",
                Status::Untranslated,
            ),
            // CJK has no spaces: the whole sentence is one whitespace-"word", so it
            // must survive on letter count, not word count.
            unit(
                "A.json",
                "/cjk",
                "拥有高透气性的亚麻制服装",
                Status::Untranslated,
            ),
        ];
        for i in 0..40 {
            units.push(unit(
                "A.json",
                &format!("/m{i}"),
                &format!("Spread narrative line number {i}."),
                Status::Untranslated,
            ));
        }
        let conn = mem_db(&units);

        let big = sample_corpus(&conn, "rpgmaker-mvmz", 100_000).unwrap();
        // Short UI labels dropped by letter count (works for CJK, which has no
        // spaces); substantial lines kept.
        assert!(big
            .iter()
            .all(|l| l.chars().filter(|c| c.is_alphabetic()).count() >= 6));
        assert!(!big.iter().any(|l| l == "OK" || l == "Back"));
        // A spaceless CJK sentence survives — the bug that produced "no sampled text".
        assert!(
            big.iter().any(|l| l.contains("拥有高透气性")),
            "CJK line must survive"
        );
        // Case-insensitive dedup: the rain line appears once.
        assert_eq!(
            big.iter()
                .filter(|l| l.to_lowercase() == "the rain fell all night.")
                .count(),
            1
        );
        // The longest line is present (longest bucket).
        assert!(big.iter().any(|l| l.contains("ruined city at dawn")));

        // A tight budget yields a strictly smaller sample, still valid.
        let small = sample_corpus(&conn, "rpgmaker-mvmz", 80).unwrap();
        assert!(small.len() < big.len() && !small.is_empty());
        let chars: usize = small.iter().map(|l| l.len() + 1).sum();
        assert!(chars <= 80 + 80, "budget roughly respected: {chars}");
    }
}
