use std::{path::Path, time::Duration};

use datalith_core::{
    ContentRequest, Datalith, DatalithService, Media, PATH_DB_FILE, ServiceConfig, ServiceError,
    Task, TaskStatus, UploadOptions, Uuid, chrono::Utc,
};
use sha2::{Digest, Sha256};
use sqlx::{SqlitePool, sqlite::SqliteConnectOptions};
use tempfile::TempDir;
use tokio::{fs, io::AsyncReadExt};

const CONTENT: &[u8] = b"A durable task keeps this upload across restarts.";

async fn wait_task(service: &DatalithService, id: Uuid) -> Task {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let task = service.get_task(id).await.unwrap().unwrap();
            if task.status.is_terminal() {
                assert_eq!(TaskStatus::Succeeded, task.status, "{:?}", task.error);
                return task;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn file_uploads_and_imports_survive_removing_the_source_path() {
    let directory = TempDir::new().unwrap();
    let source_path = directory.path().join("source.txt");
    fs::write(&source_path, CONTENT).await.unwrap();
    let environment = directory.path().join("store");
    let service =
        DatalithService::new(Datalith::new(&environment).await.unwrap(), ServiceConfig::default())
            .await
            .unwrap();
    let options = UploadOptions {
        file_name: Some("source.txt".into()),
        ..UploadOptions::default()
    };
    let task = service
        .submit_upload_file(&source_path, options.clone(), Some("file-upload".into()))
        .await
        .unwrap();
    fs::remove_file(source_path).await.unwrap();
    let media: Media =
        serde_json::from_value(wait_task(&service, task.id).await.result.unwrap()).unwrap();
    let repeated =
        service.submit_upload(CONTENT, options, Some("file-upload".into())).await.unwrap();
    assert_eq!(task.id, repeated.id);
    let export = service.submit_export(Default::default(), None).await.unwrap();
    wait_task(&service, export.id).await;
    let mut archive = service.open_artifact(export.id).await.unwrap();
    let mut bytes = Vec::new();
    archive.file.read_to_end(&mut bytes).await.unwrap();
    drop(archive);
    service.close().await.unwrap();
    drop(service);

    let service =
        DatalithService::new(Datalith::new(&environment).await.unwrap(), ServiceConfig::default())
            .await
            .unwrap();
    let mut content =
        service.open_content(media.id, ContentRequest::default(), false).await.unwrap();
    let mut actual = Vec::new();
    content.file.read_to_end(&mut actual).await.unwrap();
    assert_eq!(CONTENT, actual);
    drop(content);

    let import_path = directory.path().join("archive.tar");
    fs::write(&import_path, bytes).await.unwrap();
    let target_directory = TempDir::new().unwrap();
    let target = DatalithService::new(
        Datalith::new(target_directory.path()).await.unwrap(),
        ServiceConfig::default(),
    )
    .await
    .unwrap();
    let task = target.submit_import_file(&import_path, None).await.unwrap();
    fs::remove_file(import_path).await.unwrap();
    assert_eq!(1, wait_task(&target, task.id).await.result.unwrap()["imported"]);
    let mut content =
        target.open_content(media.id, ContentRequest::default(), false).await.unwrap();
    actual.clear();
    content.file.read_to_end(&mut actual).await.unwrap();
    assert_eq!(CONTENT, actual);
    drop(content);
    service.close().await.unwrap();
    target.close().await.unwrap();
}

async fn store_pending_task(
    directory: &Path,
    pool: &SqlitePool,
    status: TaskStatus,
    key: &str,
) -> Uuid {
    let id = Uuid::new_v4();
    let path = directory.join("datalith.tasks").join(id.to_string());
    fs::create_dir_all(&path).await.unwrap();
    let source = directory.join(format!("{id}.source"));
    fs::write(&source, CONTENT).await.unwrap();
    fs::hard_link(&source, path.join("input")).await.unwrap();
    fs::remove_file(source).await.unwrap();
    let options = UploadOptions::default();
    let hash = hex::encode(Sha256::digest(CONTENT));
    let work = format!(
        "{{\"Upload\":{{\"options\":{},\"hash\":\"{hash}\"}}}}",
        serde_json::to_string(&options).unwrap()
    );
    let now = Utc::now();
    let task = Task {
        id,
        kind: "resource".into(),
        status,
        stage: "storing".into(),
        completed_units: 0,
        total_units: Some(1),
        attempt: u32::from(status != TaskStatus::Queued),
        created_at: now,
        updated_at: now,
        result: None,
        error: None,
    };
    let state = match status {
        TaskStatus::Queued => "queued",
        TaskStatus::Running => "running",
        TaskStatus::Cancelling => "cancelling",
        _ => unreachable!(),
    };
    sqlx::query(
        "INSERT INTO \
         tasks(id,status,created_at,updated_at,metadata,work,idempotency_key,fingerprint) \
         VALUES(?,?,?,?,?,?,?,?)",
    )
    .bind(id)
    .bind(state)
    .bind(now.timestamp_millis())
    .bind(now.timestamp_millis())
    .bind(serde_json::to_string(&task).unwrap())
    .bind(&work)
    .bind(key)
    .bind(hex::encode(Sha256::digest(work.as_bytes())))
    .execute(pool)
    .await
    .unwrap();
    id
}

#[tokio::test]
async fn restart_recovers_work_without_duplicate_results() {
    let directory = TempDir::new().unwrap();
    Datalith::new(directory.path()).await.unwrap().close().await;
    let pool = SqlitePool::connect_with(
        SqliteConnectOptions::new().filename(directory.path().join(PATH_DB_FILE)),
    )
    .await
    .unwrap();
    let queued =
        store_pending_task(directory.path(), &pool, TaskStatus::Queued, "queued-upload").await;
    let running =
        store_pending_task(directory.path(), &pool, TaskStatus::Running, "running-upload").await;
    let cancelling =
        store_pending_task(directory.path(), &pool, TaskStatus::Cancelling, "cancelled-upload")
            .await;
    pool.close().await;

    let service = DatalithService::new(
        Datalith::new(directory.path()).await.unwrap(),
        ServiceConfig::default(),
    )
    .await
    .unwrap();
    let queued_result = wait_task(&service, queued).await;
    let running_result = wait_task(&service, running).await;
    assert_eq!(1, queued_result.attempt);
    assert_eq!(2, running_result.attempt);
    assert_eq!(TaskStatus::Cancelled, service.get_task(cancelling).await.unwrap().unwrap().status);
    assert_eq!(TaskStatus::Queued, service.retry_task(cancelling).await.unwrap().status);
    assert_eq!(2, wait_task(&service, cancelling).await.attempt);

    let media: Media = serde_json::from_value(running_result.result.unwrap()).unwrap();
    let file_id = media.original.unwrap().id;
    let page = service.list_media(1, 100).await.unwrap();
    assert_eq!("3", page.total);
    assert!(page.items.iter().all(|item| item.original.as_ref().unwrap().id == file_id));
    service.close().await.unwrap();
    drop(service);

    let pool = SqlitePool::connect_with(
        SqliteConnectOptions::new().filename(directory.path().join(PATH_DB_FILE)),
    )
    .await
    .unwrap();
    let work: String = sqlx::query_scalar("SELECT work FROM tasks WHERE id=?")
        .bind(running)
        .fetch_one(&pool)
        .await
        .unwrap();
    let frozen: serde_json::Value = serde_json::from_str(&work).unwrap();
    assert_eq!(12_000_000, frozen["Upload"]["recipe"]["video_bitrate"]);
    assert_eq!(2, frozen["Upload"]["recipe"]["version"]);
    pool.close().await;

    let mut config = ServiceConfig::default();
    config.av.bitrate = 24_000_000;
    let service =
        DatalithService::new(Datalith::new(directory.path()).await.unwrap(), config).await.unwrap();
    let repeated = service
        .submit_upload(CONTENT, UploadOptions::default(), Some("running-upload".into()))
        .await
        .unwrap();
    assert_eq!(running, repeated.id);
    assert_eq!(TaskStatus::Succeeded, repeated.status);
    assert_eq!(2, repeated.attempt);
    assert_eq!("3", service.list_media(1, 100).await.unwrap().total);
    let pool = SqlitePool::connect_with(
        SqliteConnectOptions::new().filename(directory.path().join(PATH_DB_FILE)),
    )
    .await
    .unwrap();
    let work: String = sqlx::query_scalar("SELECT work FROM tasks WHERE id=?")
        .bind(running)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(frozen, serde_json::from_str::<serde_json::Value>(&work).unwrap());
    pool.close().await;
    let different = service
        .submit_upload(
            &b"different content"[..],
            UploadOptions::default(),
            Some("running-upload".into()),
        )
        .await;
    assert!(matches!(different, Err(ServiceError::Conflict(_))));
    let mut content =
        service.open_content(media.id, ContentRequest::default(), false).await.unwrap();
    let mut bytes = Vec::new();
    content.file.read_to_end(&mut bytes).await.unwrap();
    assert_eq!(CONTENT, bytes);
    drop(content);
    service.close().await.unwrap();
}

#[cfg(feature = "image-convert")]
#[tokio::test]
async fn process_retries_keep_the_original_task_after_source_deletion() {
    use datalith_core::ProcessOptions;

    let directory = TempDir::new().unwrap();
    let service = DatalithService::new(
        Datalith::new(directory.path()).await.unwrap(),
        ServiceConfig::default(),
    )
    .await
    .unwrap();
    let task = service
        .submit_upload(include_bytes!("data/image.png").as_slice(), UploadOptions::default(), None)
        .await
        .unwrap();
    let source: Media =
        serde_json::from_value(wait_task(&service, task.id).await.result.unwrap()).unwrap();
    let task = service
        .submit_process(source.id, ProcessOptions::default(), Some("process".into()))
        .await
        .unwrap();
    wait_task(&service, task.id).await;
    service.delete_media(source.id).await.unwrap();
    let repeated = service
        .submit_process(source.id, ProcessOptions::default(), Some("process".into()))
        .await
        .unwrap();
    assert_eq!(task.id, repeated.id);
    assert_eq!(TaskStatus::Succeeded, repeated.status);
    let mut changed = ProcessOptions::default();
    changed.image.save_original = false;
    assert!(matches!(
        service.submit_process(source.id, changed, Some("process".into())).await,
        Err(ServiceError::Conflict(_))
    ));
    service.close().await.unwrap();
}

#[tokio::test]
async fn repeated_crashes_fail_a_task_until_it_is_retried() {
    let directory = TempDir::new().unwrap();
    Datalith::new(directory.path()).await.unwrap().close().await;
    let pool = SqlitePool::connect_with(
        SqliteConnectOptions::new().filename(directory.path().join(PATH_DB_FILE)),
    )
    .await
    .unwrap();
    let id =
        store_pending_task(directory.path(), &pool, TaskStatus::Running, "crashing-upload").await;
    // Two earlier starts already found this task running.
    sqlx::query("UPDATE tasks SET crash_count=2 WHERE id=?").bind(id).execute(&pool).await.unwrap();
    pool.close().await;

    let service = DatalithService::new(
        Datalith::new(directory.path()).await.unwrap(),
        ServiceConfig::default(),
    )
    .await
    .unwrap();
    let task = service.get_task(id).await.unwrap().unwrap();
    assert_eq!(TaskStatus::Failed, task.status);
    assert_eq!("repeated_interruption", task.error.unwrap().code);
    assert_eq!(1, task.attempt);
    let input = directory.path().join("datalith.tasks").join(id.to_string()).join("input");
    assert!(fs::try_exists(input).await.unwrap());

    assert_eq!(TaskStatus::Queued, service.retry_task(id).await.unwrap().status);
    assert_eq!(2, wait_task(&service, id).await.attempt);
    service.close().await.unwrap();
    drop(service);

    let pool = SqlitePool::connect_with(
        SqliteConnectOptions::new().filename(directory.path().join(PATH_DB_FILE)),
    )
    .await
    .unwrap();
    let crash_count: i64 = sqlx::query_scalar("SELECT crash_count FROM tasks WHERE id=?")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(0, crash_count);
    pool.close().await;
}

#[tokio::test]
async fn unreadable_tasks_fail_without_blocking_the_queue() {
    let directory = TempDir::new().unwrap();
    Datalith::new(directory.path()).await.unwrap().close().await;
    let pool = SqlitePool::connect_with(
        SqliteConnectOptions::new().filename(directory.path().join(PATH_DB_FILE)),
    )
    .await
    .unwrap();
    let unknown = store_pending_task(directory.path(), &pool, TaskStatus::Queued, "unknown").await;
    let damaged = store_pending_task(directory.path(), &pool, TaskStatus::Running, "damaged").await;
    let queued = store_pending_task(directory.path(), &pool, TaskStatus::Queued, "queued").await;
    sqlx::query("UPDATE tasks SET work='{\"Unknown\":{}}', created_at=0 WHERE id=?")
        .bind(unknown)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE tasks SET metadata='{' WHERE id=?")
        .bind(damaged)
        .execute(&pool)
        .await
        .unwrap();

    let service = DatalithService::new(
        Datalith::new(directory.path()).await.unwrap(),
        ServiceConfig::default(),
    )
    .await
    .unwrap();
    wait_task(&service, queued).await;
    let task = service.get_task(unknown).await.unwrap().unwrap();
    assert_eq!(TaskStatus::Failed, task.status);
    assert_eq!("unreadable_task", task.error.unwrap().code);
    let status: String = sqlx::query_scalar("SELECT status FROM tasks WHERE id=?")
        .bind(damaged)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!("failed", status);
    pool.close().await;
    service.close().await.unwrap();
}

#[tokio::test]
async fn a_service_without_workers_runs_only_the_requested_task() {
    let directory = TempDir::new().unwrap();
    let service = DatalithService::new_without_workers(
        Datalith::new(directory.path()).await.unwrap(),
        ServiceConfig::default(),
    )
    .await
    .unwrap();
    let upload = service.submit_upload(CONTENT, UploadOptions::default(), None).await.unwrap();
    let export = service.submit_export(Default::default(), None).await.unwrap();
    let exported = service.run_task(export.id).await.unwrap();
    assert_eq!(TaskStatus::Succeeded, exported.status, "{:?}", exported.error);
    // The upload is still queued, so the archive has no media.
    assert_eq!(0, exported.result.unwrap()["media_count"]);
    drop(service.open_artifact(export.id).await.unwrap());
    assert_eq!(TaskStatus::Queued, service.get_task(upload.id).await.unwrap().unwrap().status);
    service.close().await.unwrap();
    drop(service);

    let service = DatalithService::new(
        Datalith::new(directory.path()).await.unwrap(),
        ServiceConfig::default(),
    )
    .await
    .unwrap();
    wait_task(&service, upload.id).await;
    service.close().await.unwrap();
}
