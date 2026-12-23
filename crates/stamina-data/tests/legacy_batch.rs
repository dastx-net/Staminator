use stamina_data::{
    legacy_content::{self, Encoding},
    legacy_lessons::{self, Language, Selection, SkipReason},
    storage::Database,
};
use std::{
    fs,
    time::{SystemTime, UNIX_EPOCH},
};

#[test]
fn preview_can_be_saved_once_without_changing_the_source() {
    let root = std::env::temp_dir().join(format!(
        "stamina-integration-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(root.join("Data")).unwrap();
    let layouts = b"[LAYOUTS]\r\n00000409=en,en,English,abc\r\n";
    let lesson = b"[#] First\r\nabc\r\n[#] Empty\r\n\r\n";
    fs::write(root.join("Layouts.ini"), layouts).unwrap();
    fs::write(root.join("Data/lessons.en"), lesson).unwrap();
    let preview = legacy_content::inspect(&root, Encoding::Utf8).unwrap();
    let prepared = legacy_lessons::prepare(
        &[Selection {
            file: &preview.files[0],
            language: Language::English,
        }],
        |_, index| format!("legacy.en.{index}"),
    )
    .unwrap();
    assert_eq!(prepared.lessons.len(), 1);
    assert_eq!(prepared.skipped[0].reason, SkipReason::EmptyText);
    let document = &prepared.lessons[0];
    assert_eq!(document.title, "First");
    assert_eq!(document.text, "abc");
    assert_eq!(document.language, "en");
    assert!(document.description.as_ref().unwrap().contains("00000409"));
    let mut db = Database::open(root.join("destination.sqlite")).unwrap();
    assert_eq!(
        db.import_stamina_batch("fixture", 0, &[], &prepared.lessons)
            .unwrap(),
        Some(1)
    );
    assert_eq!(
        db.import_stamina_batch("fixture", 0, &[], &prepared.lessons)
            .unwrap(),
        None
    );
    assert_eq!(
        db.lesson(&document.id).unwrap(),
        Some((document.clone(), false))
    );
    assert_eq!(fs::read(root.join("Layouts.ini")).unwrap(), layouts);
    assert_eq!(fs::read(root.join("Data/lessons.en")).unwrap(), lesson);
    drop(db);
    fs::remove_dir_all(root).unwrap();
}
