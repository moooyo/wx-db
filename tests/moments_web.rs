use anyhow::Result;
use serde_json::{json, Value};
use wx_db::{db::ArchiveDb, web};

#[tokio::test]
async fn moment_notifications_count_only_and_cursor_pages() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let db = ArchiveDb::init(tmp.path(), "test")?;
    db.conn().execute_batch(
        "INSERT INTO moment_notifications (local_id, ts, updated_ms)
         VALUES (1, 100, 0), (2, 200, 0), (3, 200, 0);",
    )?;
    drop(db);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/api/moment-notifications", listener.local_addr()?);
    let router = web::build_router(tmp.path().to_path_buf())?;
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    let client = reqwest::Client::new();

    let count: Value = client
        .get(&url)
        .query(&[("limit", 0)])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(count["total"], 3);
    assert_eq!(count["items"], json!([]));
    assert!(count["next_cursor"].is_null());

    let first: Value = client
        .get(&url)
        .query(&[("limit", 1)])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(first["total"], 3);
    assert_eq!(first["items"].as_array().unwrap().len(), 1);
    assert_eq!(first["items"][0]["local_id"], 3);

    let cursor = first["next_cursor"].as_str().expect("next page cursor");
    let next: Value = client
        .get(&url)
        .query(&[("cursor", cursor), ("limit", "50")])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(next["total"], 3);
    assert_eq!(next["items"].as_array().unwrap().len(), 2);
    assert_eq!(next["items"][0]["local_id"], 2);
    assert_eq!(next["items"][1]["local_id"], 1);
    assert!(next["next_cursor"].is_null());
    Ok(())
}
