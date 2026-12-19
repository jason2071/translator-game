//! Packed Godot export (PCK v4): detect/extract a CSV catalog from inside the
//! pack, identity round-trip, and targeted cell injection that rewrites the pack.

use app_lib::engine::{self, ExtractOpts};
use app_lib::model::{Status, UnitKind};

fn md5(bytes: &[u8]) -> [u8; 16] {
    md5::compute(bytes).0
}

/// Build a minimal valid Godot 4.7 PCK v4 (unencrypted, relative file base).
fn build_test_pck(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let dir_offset = 0x40usize;
    let file_base = 0x1000usize;
    let mut dir = Vec::new();
    dir.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for (path, data) in entries {
        let pb = path.as_bytes();
        dir.extend_from_slice(&(pb.len() as u32).to_le_bytes());
        dir.extend_from_slice(pb);
        while dir.len() % 4 != 0 {
            dir.push(0);
        }
        dir.extend_from_slice(&0u64.to_le_bytes()); // patched below
        dir.extend_from_slice(&(data.len() as u64).to_le_bytes());
        dir.extend_from_slice(&md5(data));
        dir.extend_from_slice(&0u32.to_le_bytes());
    }
    let mut buf = vec![0u8; file_base];
    buf[0..4].copy_from_slice(b"GDPC");
    buf[4..8].copy_from_slice(&4u32.to_le_bytes());
    buf[8..12].copy_from_slice(&4u32.to_le_bytes());
    buf[12..16].copy_from_slice(&7u32.to_le_bytes());
    buf[16..20].copy_from_slice(&2u32.to_le_bytes());
    buf[20..24].copy_from_slice(&2u32.to_le_bytes());
    buf[24..32].copy_from_slice(&(file_base as u64).to_le_bytes());
    buf[32..40].copy_from_slice(&(dir_offset as u64).to_le_bytes());
    buf[dir_offset..dir_offset + dir.len()].copy_from_slice(&dir);
    let mut dpos = dir_offset + 4;
    for (path, data) in entries {
        let plen = path.len();
        dpos += 4 + ((plen + 3) & !3);
        while buf.len() % 4 != 0 {
            buf.push(0);
        }
        let stored = (buf.len() - file_base) as u64;
        buf[dpos..dpos + 8].copy_from_slice(&stored.to_le_bytes());
        dpos += 8 + 8 + 16 + 4;
        buf.extend_from_slice(data);
    }
    buf
}

const CSV: &str = "keys,en,ja\r\n아오이,Aoi,アオイ\r\n하마다,Hamada,ハマダ\r\n유이,Yui,ユイ\r\n새 게임,New Game,はじめから\r\n이어하기,Continue,つづきから\r\n메모,\"First line\r\nSecond line, with comma\",メモ\r\n인사,\"Hello there, how are you today?\",こんにちは\r\n작별,\"I am fine, thank you very much!\",元気です\r\n메신저1,\"Hi there, dialogue line one?\",メッセージ1\r\n메신저2,\"Hello back, how are you today?\",メッセージ2\r\n스몰1,\"How are you doing today?\",스몰1\r\n스몰2,\"I am doing very well today, thanks.\",스몰2\r\n스크립트1,\"A message from the owner character here.\",スクリプト1\r\n답장1,\"This is the player reply line right here.\",返信1\r\n";
const NAMES: &str = r#"{"names":{"h1":"아오이","h2":"유이","mc":"하마다"}}"#;
const DLG: &str = "@bg title\r\nh1: 새 게임\r\nmc: 이어하기\r\nh1: 인사\r\nmc: 작별\r\n{name}: 새 게임\r\n: Narration not in CSV\r\n";
const H2: &str = r#"{
  "id": "h2",
  "convo": {"hello": [[["mc", "메신저1"], ["h2", "메신저2"]]]},
  "smalltalk": [{"player": "스몰1", "reply": ["스몰2"]}],
  "scripted": [{"lines": ["스크립트1"], "replies": [{"text": "답장1"}]}]
}"#;

fn packed_game() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let pck = build_test_pck(&[
        ("project.binary", b"ECFG"),
        ("i18n/translations.csv", CSV.as_bytes()),
        ("data/names.json", NAMES.as_bytes()),
        ("data/quest/test.dlg", DLG.as_bytes()),
        ("data/messenger/h2.json", H2.as_bytes()),
        ("scripts/main.gdc", b"GDSC"),
    ]);
    std::fs::write(d.path().join("game.pck"), pck).unwrap();
    d
}

#[test]
fn detects_packed_godot_and_extracts_csv_entries() {
    let d = packed_game();
    let root = d.path();
    let eng = engine::detect(root).expect("packed Godot should detect");
    assert_eq!(eng.id(), "godot");
    let desc = eng.describe(root).unwrap();
    assert_eq!(desc.engine_id, "godot");
    assert!(desc.engine_name.contains("Packed"));
    assert_eq!(desc.file_count, 1);
    assert!(!desc.warnings.is_empty());

    let units = eng.extract(root, &ExtractOpts::default()).unwrap();
    let texts: Vec<&str> = units.iter().map(|u| u.source.as_str()).collect();
    assert_eq!(texts.len(), 14);
    assert!(texts.contains(&"New Game"));
    assert!(texts.contains(&"Continue"));
    assert!(texts.contains(&"First line\r\nSecond line, with comma"));
    assert!(texts.contains(&"Hello there, how are you today?"));
    assert!(texts.contains(&"Aoi") && texts.contains(&"Hamada") && texts.contains(&"Yui"));
    // Key column and non-English locales are left alone.
    assert!(!texts.iter().any(|t| *t == "NEW_GAME"));
    assert!(!texts.contains(&"はじめから"));
    assert!(!texts.contains(&"メモ"));

    for unit in &units {
        assert_eq!(unit.file, "game.pck");
        assert!(unit.pointer.starts_with("pck:i18n/translations.csv|"));
    }
    let new_game = units.iter().find(|u| u.source == "New Game").unwrap();
    assert_eq!(new_game.kind, UnitKind::Dialogue);
    assert_eq!(new_game.context.as_deref(), Some("Aoi"));
    let cont = units.iter().find(|u| u.source == "Continue").unwrap();
    assert_eq!(cont.kind, UnitKind::Dialogue);
    assert_eq!(cont.context.as_deref(), Some("Hamada"));
    let dialog_a = units
        .iter()
        .find(|u| u.source == "Hello there, how are you today?")
        .unwrap();
    assert_eq!(dialog_a.context.as_deref(), Some("Aoi"));
    let dialog_b = units
        .iter()
        .find(|u| u.source == "I am fine, thank you very much!")
        .unwrap();
    assert_eq!(dialog_b.context.as_deref(), Some("Hamada"));
    let memo = units
        .iter()
        .find(|u| u.source.starts_with("First line"))
        .unwrap();
    assert_eq!(memo.context, None);

    // Messenger JSON: explicit pair, file owner, player/reply, replies[].text.
    let cases = [
        ("Hi there, dialogue line one?", "Hamada"),
        ("Hello back, how are you today?", "Yui"),
        ("How are you doing today?", "Hamada"),
        ("I am doing very well today, thanks.", "Yui"),
        ("A message from the owner character here.", "Yui"),
        ("This is the player reply line right here.", "Hamada"),
    ];
    for (source, speaker) in cases {
        let unit = units.iter().find(|u| u.source == source).unwrap();
        assert_eq!(unit.context.as_deref(), Some(speaker), "{source}");
        assert_eq!(unit.kind, UnitKind::Dialogue, "{source}");
    }
}

#[test]
fn characters_come_from_packed_dlg_speakers() {
    let d = packed_game();
    let (mut proj, fresh) = app_lib::project::open_or_create(d.path(), "English", "Thai").unwrap();
    assert!(fresh);
    let speakers = app_lib::project::db::distinct_speakers(&proj.conn).unwrap();
    assert_eq!(
        speakers,
        vec!["Aoi".to_string(), "Hamada".to_string(), "Yui".to_string()]
    );

    // Existing projects created before speaker extraction have NULL Dialogue
    // contexts; rescan must backfill them without tripping on the NULL.
    proj.conn
        .execute("UPDATE unit SET context = NULL WHERE kind = 'Dialogue'", [])
        .unwrap();
    assert!(app_lib::project::db::distinct_speakers(&proj.conn)
        .unwrap()
        .is_empty());
    let (added, filled, removed) = app_lib::project::rescan(&mut proj).unwrap();
    assert_eq!((added, removed), (0, 0));
    assert_eq!(filled, 10);
    assert_eq!(
        app_lib::project::db::distinct_speakers(&proj.conn).unwrap(),
        speakers
    );
}

#[test]
fn roundtrip_identity_for_packed_pck() {
    let d = packed_game();
    let root = d.path();
    let eng = engine::detect(root).unwrap();
    let mut units = eng.extract(root, &ExtractOpts::default()).unwrap();
    for u in &mut units {
        u.translation = Some(u.source.clone());
        u.status = Status::Draft;
    }

    // In-place identity must leave the pack byte-for-byte unchanged.
    let before = std::fs::read(root.join("game.pck")).unwrap();
    eng.inject(root, &units, root).unwrap();
    assert_eq!(std::fs::read(root.join("game.pck")).unwrap(), before);

    // Separate staging output must also reproduce the original bytes.
    let out = tempfile::tempdir().unwrap();
    eng.inject(root, &units, out.path()).unwrap();
    assert_eq!(std::fs::read(out.path().join("game.pck")).unwrap(), before);
}

#[test]
fn inject_replaces_only_target_cell_in_packed_pck() {
    let d = packed_game();
    let root = d.path();
    let eng = engine::detect(root).unwrap();
    let units = eng.extract(root, &ExtractOpts::default()).unwrap();
    let before = std::fs::read(root.join("game.pck")).unwrap();

    let mut u = units
        .iter()
        .find(|u| u.source == "New Game")
        .unwrap()
        .clone();
    u.translation = Some(
        "\u{e40}\u{e23}\u{e34}\u{e48}\u{e21}\u{e40}\u{e01}\u{e21}\u{e43}\u{e2b}\u{e21}\u{e48}"
            .to_string(),
    ); // เริ่มเกมใหม่
    u.status = Status::Translated;
    eng.inject(root, std::slice::from_ref(&u), root).unwrap();

    let after = std::fs::read(root.join("game.pck")).unwrap();
    assert!(after.len() > before.len());
    assert!(String::from_utf8_lossy(&after[before.len()..]).contains(
        "\u{e40}\u{e23}\u{e34}\u{e48}\u{e21}\u{e40}\u{e01}\u{e21}\u{e43}\u{e2b}\u{e21}\u{e48}"
    ));

    // Re-extract the rewritten pack: the target cell is Thai, everything else intact.
    let units2 = eng.extract(root, &ExtractOpts::default()).unwrap();
    let texts: Vec<&str> = units2.iter().map(|u| u.source.as_str()).collect();
    assert!(texts.contains(
        &"\u{e40}\u{e23}\u{e34}\u{e48}\u{e21}\u{e40}\u{e01}\u{e21}\u{e43}\u{e2b}\u{e21}\u{e48}"
    ));
    assert!(texts.contains(&"Continue"));
    assert!(!texts.contains(&"New Game"));
    assert!(texts.contains(&"First line\r\nSecond line, with comma"));
}
