use std::fs;

use app_lib::{
    engine::{self, protect, twine::OUTPUT, ExtractOpts},
    model::{Status, TransUnit, UnitKind},
    project,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use tempfile::{tempdir, TempDir};

const BODY: &str = r#"
<style>span { color: red; }</style>
<script type="text/twine-javascript">var message = "Never edit JS";</script>
<script type="text/twine-javascript">var greet = '\x3cspan data-i18n-key=\x27mc.look\x27\x3e\x47\x6f\x6f\x64\x20\x6d\x6f\x72\x6e\x69\x6e\x67\x3c/span\x3e';</script>
<script type="text/twine-javascript">var save = '\x47\x61\x6d\x65\x20\x73\x61\x76\x65\x64';</script>
<tw-passagedata pid="1" name="Start" tags="">
&lt;&lt;set $player.name to "Keep the name"&gt;&gt;
&lt;&lt;script&gt;&gt;Engine.play("Keep the code");&lt;&lt;/script&gt;&gt;
/% Keep the comment %/
&lt;div title="Keep the attribute"&gt;Hello, $player.name &amp;amp; friends!&lt;/div&gt;
&lt;&lt;npcLine "&lt;span data-i18n-key='scene.hello'&gt;She said \"hello\".&lt;/span&gt;"&gt;&gt;
&lt;&lt;npcLine "Emily" "How are you?"&gt;&gt;
&lt;&lt;ci "Open the door" "hall"&gt;&gt;&lt;&lt;goto "Hall"&gt;&gt;&lt;&lt;/ci&gt;&gt;
&lt;&lt;quest "&lt;span data-i18n-key='quest.clean'&gt;Help her clean&lt;/span&gt;" "&lt;span data-i18n-key='quest.clean.hint'&gt;living room, evening&lt;/span&gt;"&gt;&gt;
&lt;&lt;quest "wait"&gt;&gt;
&lt;&lt;quest $quest.title "kitchen"&gt;&gt;
&lt;&lt;quest "Continue" "" "bonus"&gt;&gt;
&lt;&lt;set _qtitle = "&lt;span data-i18n-key='quest.night'&gt;Check the night&lt;/span&gt;" + _marker&gt;&gt;
&lt;&lt;quest _qtitle "" "bonus"&gt;&gt;
&lt;&lt;set _stale = "Stale text"&gt;&gt;
&lt;&lt;set _stale = $computed&gt;&gt;
&lt;&lt;quest _stale&gt;&gt;
&lt;&lt;set _label = "&lt;span data-i18n-key='action.talk'&gt;Talk to her&lt;/span&gt;"&gt;&gt;
&lt;&lt;ci _label&gt;&gt;
&lt;&lt;notification "&lt;span data-i18n-key='note.sword'&gt;Sword power up&lt;/span&gt;"&gt;&gt;
&lt;&lt;warningText "Careful now"&gt;&gt;
&lt;&lt;infoText "New item available"&gt;&gt;
&lt;&lt;collapsiblePanel "How do I save?"&gt;&gt;
&lt;&lt;set _menu = "&lt;span data-i18n-key='menu.kiss'&gt;Kiss her&lt;/span&gt;"&gt;&gt;
&lt;&lt;run _options.push({title: _menu})&gt;&gt;
&lt;&lt;set _style = "plain-css"&gt;&gt;
&lt;&lt;set _shop = { name: "&lt;span data-i18n-key='item.soap'&gt;Emergency soap&lt;/span&gt;", desc: "&lt;span data-i18n-key='item.soap.desc'&gt;Clean up fast&lt;/span&gt;" }&gt;&gt;
&lt;&lt;run _options.push(' &lt;&lt;npcLine "&lt;span data-i18n-key=\'chat.mad\'&gt;Stay away&lt;/span&gt;"&gt;&gt; ')&gt;&gt;
&lt;&lt;collapsiblePanel2 "Hints"&gt;&gt;
&lt;&lt;collapsiblePanel3 "Hint"&gt;&gt;
&lt;&lt;script&gt;&gt;Dialog.setup("&lt;span data-i18n-key='ui.notebook'&gt;Notebook&lt;/span&gt;");&lt;&lt;/script&gt;&gt;
&lt;&lt;run setup.translateKey("ui.gamesaved", "Game saved")&gt;&gt;
&lt;&lt;mcci "Yes, please..."&gt;&gt;
[[Take the stairs-&gt;Hall][$step to 1]] [[Hall]]
</tw-passagedata>
<tw-passagedata pid="2" name="Hall" tags="widget">Keep the widget unchanged</tw-passagedata>
<tw-passagedata pid="3" name="Logo" tags="Twine.image">data:image/png;base64,AAAA</tw-passagedata>"#;

fn fixture(packed: bool) -> (TempDir, String) {
    let dir = tempdir().unwrap();
    let payload = if packed {
        STANDARD.encode(lz_str::compress_to_uint8_array(BODY))
    } else {
        BODY.to_owned()
    };
    let html = format!(
        "\u{feff}<!doctype html>\r\n<tw-storydata format=\"SugarCube\" startnode=\"1\">{payload}</tw-storydata>\r\n"
    );
    fs::write(dir.path().join("index.html"), &html).unwrap();
    (dir, html)
}

fn translation(units: &[TransUnit], source: &str, text: &str) -> TransUnit {
    let mut unit = units
        .iter()
        .find(|unit| unit.source == source)
        .unwrap()
        .clone();
    unit.translation = Some(text.to_owned());
    unit.status = Status::Draft;
    unit
}

fn story_output(html: &str, packed: bool) -> String {
    let payload = html
        .split_once("startnode=\"1\">")
        .unwrap()
        .1
        .split_once("</tw-storydata>")
        .unwrap()
        .0;
    if packed {
        let bytes = STANDARD.decode(payload).unwrap();
        String::from_utf16(&lz_str::decompress_from_uint8_array(&bytes).unwrap()).unwrap()
    } else {
        payload.to_owned()
    }
}

#[test]
fn roundtrip_identity() {
    for packed in [false, true] {
        let (dir, original) = fixture(packed);
        let eng = engine::detect(dir.path()).unwrap();
        assert_eq!(eng.id(), "twine-sugarcube");
        let mut units = eng.extract(dir.path(), &ExtractOpts::default()).unwrap();
        assert_eq!(units.len(), 27);
        for unit in &mut units {
            unit.translation = Some(unit.source.clone());
            unit.status = Status::Draft;
        }
        let output = tempdir().unwrap();
        eng.inject(dir.path(), &units, output.path()).unwrap();
        assert_eq!(
            fs::read(output.path().join("index.html")).unwrap(),
            original.as_bytes()
        );
    }
}

#[test]
fn extracts_and_exports_literals_without_changing_game_syntax() {
    for packed in [false, true] {
        let (dir, original) = fixture(packed);
        let eng = engine::detect(dir.path()).unwrap();
        let units = eng.extract(dir.path(), &ExtractOpts::default()).unwrap();
        assert_eq!(
            units
                .iter()
                .find(|unit| unit.source == "How are you?")
                .unwrap()
                .context
                .as_deref(),
            Some("Emily")
        );
        assert_eq!(
            units
                .iter()
                .find(|unit| unit.source == "Yes, please...")
                .unwrap()
                .context
                .as_deref(),
            Some("MC")
        );
        assert!(units
            .iter()
            .filter(|unit| unit.source != "How are you?" && unit.source != "Yes, please...")
            .all(|unit| unit.context.is_none()));
        assert!(units.iter().all(|unit| unit.group.is_none()));
        assert_eq!(
            units
                .iter()
                .map(|unit| (unit.source.as_str(), unit.kind))
                .collect::<Vec<_>>(),
            [
                ("Good morning", UnitKind::Choice),
                ("Game saved", UnitKind::Dialogue),
                ("Hello, $player.name & friends!", UnitKind::Dialogue),
                ("She said \"hello\".", UnitKind::Dialogue),
                ("How are you?", UnitKind::Dialogue),
                ("Open the door", UnitKind::Choice),
                ("Help her clean", UnitKind::Choice),
                ("living room, evening", UnitKind::Choice),
                ("kitchen", UnitKind::Choice),
                ("Continue", UnitKind::Choice),
                ("Check the night", UnitKind::Choice),
                ("Talk to her", UnitKind::Choice),
                ("Sword power up", UnitKind::Message),
                ("Careful now", UnitKind::Message),
                ("New item available", UnitKind::Message),
                ("How do I save?", UnitKind::Title),
                ("Kiss her", UnitKind::Dialogue),
                ("Emergency soap", UnitKind::Dialogue),
                ("Clean up fast", UnitKind::Dialogue),
                ("Stay away", UnitKind::Dialogue),
                ("Hints", UnitKind::Title),
                ("Hint", UnitKind::Title),
                ("Notebook", UnitKind::Dialogue),
                ("Game saved", UnitKind::Message),
                ("Yes, please...", UnitKind::Choice),
                ("Take the stairs", UnitKind::Choice),
                ("Hall", UnitKind::Choice),
            ]
        );
        let masked = protect::mask_for(
            "twine-sugarcube",
            "Hello, $player.name and _players[0].name.",
        );
        assert_eq!(masked.tokens, ["$player.name", "_players[0].name"]);
        let changes = [
            translation(
                &units,
                "Hello, $player.name & friends!",
                "สวัสดี $player.name & เพื่อน",
            ),
            translation(&units, "She said \"hello\".", "เธอพูดว่า \"สวัสดี\""),
            translation(&units, "Open the door", "เปิดประตู"),
            translation(&units, "Take the stairs", "ขึ้นบันได"),
            translation(&units, "Hall", "โถง"),
            translation(&units, "Good morning", "อรุณสวัสดิ์"),
            translation(&units, "Game saved", "บันทึกแล้ว"),
        ];
        assert_eq!(
            engine::twine::export(dir.path(), &changes).unwrap(),
            Some(7)
        );
        let thai = "อรุณสวัสดิ์"
            .chars()
            .map(|ch| format!("\\u{:04x}", ch as u32))
            .collect::<String>();
        let saved = "บันทึกแล้ว"
            .chars()
            .map(|ch| format!("\\u{:04x}", ch as u32))
            .collect::<String>();
        let output = fs::read_to_string(dir.path().join(OUTPUT)).unwrap();
        assert!(output.ends_with("uninstall the translation. -->"));
        assert_eq!(
            fs::read_to_string(dir.path().join("index.html")).unwrap(),
            original
        );
        assert_eq!(
            story_output(&output, packed),
            BODY.replace(
                "Hello, $player.name &amp;amp; friends!",
                "สวัสดี $player.name &amp;amp; เพื่อน"
            )
            .replace(r#"She said \"hello\"."#, r#"เธอพูดว่า \"สวัสดี\""#)
            .replace("Open the door", "เปิดประตู")
            .replace("Take the stairs", "ขึ้นบันได")
            .replace("[[Hall]]", "[[โถง|Hall]]")
            .replace(
                r"\x47\x6f\x6f\x64\x20\x6d\x6f\x72\x6e\x69\x6e\x67",
                &thai,
            )
            .replace(r"\x47\x61\x6d\x65\x20\x73\x61\x76\x65\x64", &saved)
        );
    }
}

#[test]
fn project_export_checks_pointers_and_leaves_original_in_place() {
    let (dir, original) = fixture(false);
    let (mut project, _) = project::open_or_create(dir.path(), "English", "Thai").unwrap();
    let units = project::db::all_units(&project.conn).unwrap();
    let mut invalid = translation(&units, "Hello, $player.name & friends!", "สวัสดี");
    let err = engine::twine::export(dir.path(), &[invalid.clone()]).unwrap_err();
    assert!(format!("{err:#}").contains("variables changed"));
    invalid.translation = Some("สวัสดี $player.name".into());
    invalid.pointer = "0:99".into();
    assert!(engine::twine::export(dir.path(), &[invalid]).is_err());
    assert!(!dir.path().join(OUTPUT).exists());

    let id = units
        .iter()
        .find(|unit| unit.source == "Open the door")
        .unwrap()
        .id;
    project::db::update_unit(&project.conn, id, Some("เปิดประตู"), Status::Draft.as_str()).unwrap();
    fs::write(dir.path().join(OUTPUT), "Existing user file").unwrap();
    assert!(project::export(&mut project, true, false).is_err());
    assert_eq!(
        fs::read_to_string(dir.path().join(OUTPUT)).unwrap(),
        "Existing user file"
    );
    fs::remove_file(dir.path().join(OUTPUT)).unwrap();
    let result = project::export(&mut project, true, false).unwrap();
    assert_eq!(result.files_written, 1);
    assert_eq!(result.units_applied, 1);
    assert!(fs::read_to_string(dir.path().join(OUTPUT))
        .unwrap()
        .contains("เปิดประตู"));
    assert_eq!(
        fs::read_to_string(dir.path().join("index.html")).unwrap(),
        original
    );
}

#[test]
fn rescan_repairs_old_passage_context_and_preserves_translations() {
    let (dir, _) = fixture(false);
    let (mut project, _) = project::open_or_create(dir.path(), "English", "Thai").unwrap();
    project
        .conn
        .execute(
            "DELETE FROM meta WHERE key = 'twine_speaker_context_v1'",
            [],
        )
        .unwrap();
    project
        .conn
        .execute("UPDATE unit SET context = 'Start'", [])
        .unwrap();
    project.conn.execute(
        "INSERT INTO unit(file, pointer, kind, context, source, translation, status) VALUES ('index.html', '999999:10', 'Dialogue', 'OLD_PASSAGE', 'Old line', 'คำแปลเดิม', 'Draft')",
        [],
    ).unwrap();
    project::rescan(&mut project).unwrap();
    let units = project::db::all_units(&project.conn).unwrap();
    let old = units.iter().find(|u| u.source == "Old line").unwrap();
    assert_eq!(old.translation.as_deref(), Some("คำแปลเดิม"));
    assert!(old.context.is_none());
    assert_eq!(
        units
            .iter()
            .find(|u| u.source == "How are you?")
            .unwrap()
            .context
            .as_deref(),
        Some("Emily")
    );
    project::rescan(&mut project).unwrap();
    assert_eq!(
        project::db::distinct_speakers(&project.conn).unwrap(),
        vec!["Emily"]
    );
}
