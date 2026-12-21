use chrono::{TimeZone, Utc};
use goodboydosebot::db::Db;

#[tokio::test]
async fn snapshot_is_a_whole_database_and_old_ones_are_pruned() {
    let dir = std::env::temp_dir().join(format!("gbd-snap-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let src = dir.join("live.db");
    std::fs::create_dir_all(&dir).unwrap();
    let db = Db::open(&format!("sqlite:{}", src.display()))
        .await
        .unwrap();
    db.upsert_user(1, 10, Some("a"), "Ann").await.unwrap();

    let out = dir.join("backup");
    for day in 1..=4 {
        let now = Utc.with_ymd_and_hms(2026, 1, day, 3, 0, 0).unwrap();
        db.snapshot(&out, 2, now).await.unwrap();
    }
    let mut names: Vec<_> = std::fs::read_dir(&out)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(
        names,
        ["goodboydosebot-20260103.db", "goodboydosebot-20260104.db"]
    );

    // The copy opens and holds the data.
    let copy = Db::open(&format!("sqlite:{}", out.join(&names[1]).display()))
        .await
        .unwrap();
    assert!(copy.user(1).await.unwrap().is_some());
    let _ = std::fs::remove_dir_all(&dir);
}
