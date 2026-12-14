use super::*;
use std::time::{Duration, Instant};

#[derive(Clone)]
pub struct Row {
    pub id: String,
    pub queried: bool,
    pub confirmed: bool,
    pub modified: Option<i64>,
}

#[derive(serde::Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Action {
    Query,
    Status,
    Confirm,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    action: Action,
    #[serde(rename = "期次")]
    period: String,
    #[serde(rename = "项目")]
    project: String,
    #[serde(rename = "UID")]
    uid: String,
}

#[handler]
pub async fn handle(
    req: &mut Request,
    depot: &mut Depot,
    res: &mut Response,
) -> Result<Json<DataResponse>, ApiError> {
    res.add_header("Cache-Control", "no-store", true).ok();
    let state = depot
        .get_typed::<Arc<AppState>>()
        .map_err(|_| ApiError::internal("服务状态不可用"))?;
    let key = table_key(req)?;
    if !state.public_write_app_tokens.contains(&key.app_token) {
        return Err(ApiError::Forbidden);
    }
    let table = key.table_id.as_str();
    let input: Input = req
        .parse_json()
        .await
        .map_err(|_| ApiError::BadRequest("参数无效".into()))?;
    if input.project != "SAMO"
        || !input
            .period
            .parse::<u64>()
            .is_ok_and(|id| id > 0 && id.to_string() == input.period)
        || [&input.uid, &input.period]
            .iter()
            .any(|v| v.is_empty() || v.len() > 160 || v.trim() != v.as_str())
    {
        return Err(ApiError::BadRequest("项目、期次或 UID 无效".into()));
    }
    let app = &key.app_token;
    // The browser chooses the destination. Check the live Feishu schema before any
    // record access; a status-only cache hit never performs a remote read or write.
    let cache_key = (key.clone(), input.period.clone(), input.uid.clone());
    if input.action == Action::Status
        && let Some((time, row)) = state.cache.samo.lock().await.get(&cache_key)
        && time.elapsed() < Duration::from_secs(30)
    {
        return Ok(status_response(row));
    }
    if !state
        .reader
        .is_status_table(app, table)
        .await
        .map_err(ApiError::Upstream)?
    {
        return Err(ApiError::Forbidden);
    }
    if state
        .cache
        .ensure_subscription(app, table, || state.reader.ensure_bitable_subscription(app))
        .await
        .is_err()
    {
        tracing::warn!("SAMO 事件订阅失败，使用短时缓存");
    }
    let lock = state.cache.key_lock(&key).await;
    let _guard = lock.lock().await;
    let barrier = state.cache.read_transaction().await;
    let cached = state.cache.samo.lock().await.get(&cache_key).cloned();
    let mut row = match cached {
        Some((time, row))
            if input.action != Action::Confirm && time.elapsed() < Duration::from_secs(30) =>
        {
            Some(row)
        }
        _ => {
            let row = state
                .reader
                .find_samo(app, table, &input.period, &input.uid)
                .await
                .map_err(ApiError::Upstream)?;
            let mut cache = state.cache.samo.lock().await;
            cache.retain(|_, (time, _)| time.elapsed() < Duration::from_secs(30));
            if let Some(value) = &row {
                cache.insert(cache_key.clone(), (Instant::now(), value.clone()));
            } else {
                cache.remove(&cache_key);
            }
            row
        }
    };
    drop(barrier);
    let mut changed = false;
    if input.action == Action::Query && row.is_none() {
        let fields = json!({"期次":input.period,"项目":"SAMO","UID":input.uid,"已查询":"是"});
        let id = state
            .reader
            .create_record(app, table, fields)
            .await
            .map_err(ApiError::Upstream)?;
        row = Some(Row {
            id,
            queried: true,
            confirmed: false,
            modified: None,
        });
        changed = true;
    }
    let mut row = row.ok_or_else(|| ApiError::BadRequest("请先查询本期数据".into()))?;
    let patch = match input.action {
        Action::Query if !row.queried => {
            row.queried = true;
            Some(json!({"已查询":"是"}))
        }
        Action::Confirm if !row.queried => {
            return Err(ApiError::BadRequest("请先查询本期数据".into()));
        }
        Action::Confirm if !row.confirmed => {
            row.confirmed = true;
            Some(json!({"已确认":"是"}))
        }
        _ => None,
    };
    if let Some(fields) = patch {
        state
            .reader
            .update_samo(app, table, &row.id, fields)
            .await
            .map_err(ApiError::Upstream)?;
        row.modified = None;
        changed = true;
    }
    if changed {
        state
            .cache
            .invalidate_tables(app, std::slice::from_ref(&key.table_id))
            .await;
        state
            .cache
            .samo
            .lock()
            .await
            .insert(cache_key, (Instant::now(), row.clone()));
    }
    Ok(status_response(&row))
}

fn status_response(row: &Row) -> Json<DataResponse> {
    Json(DataResponse {
        data: json!({"queried":row.queried,"confirmed":row.confirmed,"modified":row.modified}),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use salvo::test::{ResponseExt, TestClient};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct Fake {
        creates: AtomicUsize,
        updates: AtomicUsize,
        reads: AtomicUsize,
    }
    #[async_trait]
    impl BitableReader for Fake {
        async fn is_status_table(&self, app: &str, table: &str) -> Result<bool, String> {
            Ok(matches!(
                (app, table),
                ("base", "tblFirst") | ("second", "tblAlternative")
            ))
        }
        async fn read_all(&self, _: &str, _: &str) -> Result<serde_json::Value, String> {
            panic!("no full scans")
        }
        async fn find_samo(
            &self,
            app: &str,
            table: &str,
            period: &str,
            uid: &str,
        ) -> Result<Option<Row>, String> {
            assert!(matches!(
                (app, table),
                ("base", "tblFirst") | ("second", "tblAlternative")
            ));
            assert_eq!((period, uid), ("67", "00123"));
            self.reads.fetch_add(1, Ordering::SeqCst);
            Ok((self.creates.load(Ordering::SeqCst) > 0).then(|| Row {
                id: "rec1".into(),
                queried: true,
                confirmed: self.updates.load(Ordering::SeqCst) > 0,
                modified: Some(123),
            }))
        }
        async fn create_record(
            &self,
            _: &str,
            table: &str,
            fields: serde_json::Value,
        ) -> Result<String, String> {
            assert_eq!(table, "tblFirst");
            assert_eq!(
                fields,
                json!({"UID":"00123","期次":"67","项目":"SAMO","已查询":"是"})
            );
            self.creates.fetch_add(1, Ordering::SeqCst);
            Ok("rec1".into())
        }
        async fn update_samo(
            &self,
            _: &str,
            table: &str,
            id: &str,
            fields: serde_json::Value,
        ) -> Result<(), String> {
            assert_eq!(table, "tblFirst");
            assert_eq!(id, "rec1");
            assert_eq!(fields, json!({"已确认":"是"}));
            self.updates.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test]
    async fn query_and_confirm_are_idempotent_and_scoped() {
        let fake = Arc::new(Fake::default());
        let cache = Arc::new(BitableCache::default());
        let state = AppState::new(
            "read".into(),
            "plain".into(),
            "secret",
            cache.clone(),
            fake.clone(),
        )
        .with_public_write_app_tokens(HashSet::from(["base".into(), "second".into()]));
        let service = Service::new(create_router(Arc::new(state)));
        let url = "http://localhost/public/bitable/base/samo/status?table=tblFirst";
        let post = |action: &str, project: &str| {
            TestClient::post(url)
                .json(&json!({"action":action,"项目":project,"期次":"67","UID":"00123"}))
        };
        assert_eq!(
            TestClient::post(url.replace("/base/", "/unknown/"))
                .send(&service)
                .await
                .status_code,
            Some(StatusCode::FORBIDDEN)
        );
        assert_eq!(
            post("query", "ROK").send(&service).await.status_code,
            Some(StatusCode::BAD_REQUEST)
        );
        assert_eq!(
            post("confirm", "SAMO").send(&service).await.status_code,
            Some(StatusCode::BAD_REQUEST)
        );
        for action in ["query", "query", "status", "confirm", "confirm", "query"] {
            let mut res = post(action, "SAMO").send(&service).await;
            let data = res.take_json::<serde_json::Value>().await.unwrap();
            assert_eq!(data["data"]["queried"], true, "{data}");
            assert_eq!(
                data["data"]["confirmed"],
                fake.updates.load(Ordering::SeqCst) > 0
            );
        }
        assert_eq!(fake.creates.load(Ordering::SeqCst), 1);
        assert_eq!(fake.updates.load(Ordering::SeqCst), 1);
        assert_eq!(fake.reads.load(Ordering::SeqCst), 4);
        cache.invalidate_tables("base", &["tblFirst".into()]).await;
        post("status", "SAMO").send(&service).await;
        assert_eq!(fake.reads.load(Ordering::SeqCst), 5);
        let other = TestClient::post(url.replace("tblFirst", "tblSecond"))
            .json(&json!({"action":"status","项目":"SAMO","期次":"67","UID":"00123"}))
            .send(&service)
            .await;
        assert_eq!(other.status_code, Some(StatusCode::FORBIDDEN));
        assert_eq!(fake.reads.load(Ordering::SeqCst), 5);
        cache.invalidate_tables("base", &["tblSecond".into()]).await;
        post("status", "SAMO").send(&service).await;
        assert_eq!(fake.reads.load(Ordering::SeqCst), 5);
        let alternate = TestClient::post(
            "http://localhost/public/bitable/second/samo/status?table=tblAlternative",
        )
        .json(&json!({"action":"status","项目":"SAMO","期次":"67","UID":"00123"}))
        .send(&service)
        .await;
        assert_eq!(alternate.status_code, Some(StatusCode::OK));
        assert_eq!(fake.reads.load(Ordering::SeqCst), 6);
        for action in ["query", "confirm"] {
            let other = TestClient::post(url.replace("tblFirst", "tblLog"))
                .json(&json!({"action":action,"项目":"SAMO","期次":"67","UID":"00123"}))
                .send(&service)
                .await;
            assert_eq!(other.status_code, Some(StatusCode::FORBIDDEN));
        }
        assert_eq!(fake.reads.load(Ordering::SeqCst), 6);
        assert_eq!(fake.updates.load(Ordering::SeqCst), 1);
        let forged = TestClient::post("http://localhost/public/bitable/base?table=tblFirst")
            .json(&json!({"已确认":"是"}))
            .send(&service)
            .await;
        assert_eq!(forged.status_code, Some(StatusCode::FORBIDDEN));
    }
}
