---
title: "Ren'Py — translated strftime template crashes the Save/Load screen"
tags:
  - type/case
  - engine/renpy
created: 2026-12-09
status: fixed-in-0.19.25 — extraction skips date/time format templates, regression test in `renpy.rs`
---

# Ren'Py — translated strftime template crashes the Save/Load screen

**Game:** Glass Skin 0.1.0 (Ren'Py 8.5.3.26051504, Windows 11). Our export
wrote `game/tl/thai/` from the project DB; the user then right-clicked to open
the Save screen.

**User-visible failure** — right-click / Save screen raised
`UnicodeEncodeError` and the screen died:

```
While running game code:
  File "game/screens.rpy", line 609, in execute
    screen save():
  ...
  File "game/screens.rpy", line 667, in execute
    text FileTime(slot, format=_("{#file_time}%A, %B %d %Y, %H:%M"), empty=_("empty slot")):
  File "game/screens.rpy", line 667, in <module>
    text FileTime(slot, format=_("{#file_time}%A, %B %d %Y, %H:%M"), empty=_("empty slot")):
  ...
  File "renpy/common/00action_file.rpy", line 277, in FileTime
    return _strftime(format, time.localtime(mtime))
  File "renpy/common/00action_file.rpy", line 103, in _strftime
    rv.append(time.strftime(i, t))

UnicodeEncodeError: 'locale' codec can't encode character '\u0e27' in position 15: encoding error
```

## Root cause

1. `game/screens.rpy:667` passes a **strftime format template** through
   `_()`:

   ```renpy
   text FileTime(slot, format=_("{#file_time}%A, %B %d %Y, %H:%M"), empty=_("empty slot")):
   ```

   Extractor saw it as ordinary UI text (`UnitKind::Term`), so the translation
   run sent the whole template to the model.
2. The project stored and exported this translation (also into `tm`):

   ```renpy
   old "{#file_time}%A, %B %d %Y, %H:%M"
   new "{#file_time}%, วันที่ %d เดือน %B ปี %Y, เวลา %H:%M"
   ```

   The model dropped `%A` and added Thai literals (`วันที่`, `เดือน`, `ปี`,
   `เวลา`).
3. `FileTime` hands the translated string to `time.strftime()`. The Thai
   literals are emitted into the formatted result. On Windows Ren'Py's C
   locale codec cannot encode `\u0e27` (`ว`) → the Save/Load screen crashes.
4. The bug **recurs on re-export** because both the `unit` row and the `tm`
   row keep the Thai format. `escape_percent_like` only keeps `%` single; it
   cannot remove prose the model added around the conversion codes.

**Trigger:** any Ren'Py `_()` string that is a `strftime`/date-time template
(`{#file_time}`, `%A`, `%B`, `%d`, `%Y`, …) translated into non-ASCII text.
Pure prose with a literal percent (`50% off`) is safe.

## Game-side fix (applied 2026-12-09)

Use an ASCII numeric format — no locale-dependent weekday/month names and no
Thai literals:

```renpy
# game/tl/thai/screens.rpy
old "{#file_time}%A, %B %d %Y, %H:%M"
new "{#file_time}%d/%m/%Y %H:%M"
```

Also update the project so the next export does not restore the broken value:

```sql
UPDATE unit SET translation = '{#file_time}%d/%m/%Y %H:%M'
 WHERE source = '{#file_time}%A, %B %d %Y, %H:%M';
UPDATE tm SET translation = '{#file_time}%d/%m/%Y %H:%M'
 WHERE source = '{#file_time}%A, %B %d %Y, %H:%M';
```

Ren'Py must recompile the edited `.rpy`; move the stale compiled file aside:

```bat
move "<game>\game\tl\thai\screens.rpyc" "<game>\game\tl\thai\screens.rpyc.rpgtl-bak"
```

Backups made before editing:
`screens.rpy.rpgtl-bak`, `project.db.rpgtl-bak`, `screens.rpyc.rpgtl-bak`.

Verify by restarting the game and opening right-click → Save; the slot time
now renders as digits (`09/12/2026 16:58`) and no traceback is written.

## Repo fix (fixed in 0.19.25)

`src-tauri/src/engine/renpy.rs` now drops date/time templates before they
reach the DB or export:

- `is_format_template(source)` returns true for `{#file_time}` and for strings
  with two or more strftime conversion codes and little natural-language text
  (e.g. `%m/%d/%Y`, `Date: %m/%d/%Y`). It deliberately leaves `50% off` and
  `Level %d` alone.
- `without_format_templates(units)` filters the result of each `extract()` path
  (base scripts, `tl/` source, and common-UI harvest).
- Regression test: `skips_date_time_format_templates_but_keeps_percent_prose`
  in `renpy.rs`; `cargo test --lib` → 289 passed.

The game repair above is still required for existing projects because their
`unit`/`tm` rows already hold the broken translation. A rescan alone does not
rewrite a translated row.

## Rule

**Never translate a `strftime`/date-time format template.** Keep the source
format, or replace it with an ASCII numeric format (`%d/%m/%Y %H:%M`). When a
Ren'Py game crashes on Save/Load with `UnicodeEncodeError` / `'locale' codec`
after our export, inspect `game/tl/<lang>/screens.rpy` (and the project `unit`
+ `tm` tables) for translated `%A`/`%B`/`%d` templates, restore a numeric
format, update the DB/TM, and move the stale `.rpyc` so Ren'Py recompiles.
Extraction must keep skipping these templates so the same class of crash
cannot ship again.
