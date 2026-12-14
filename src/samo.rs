use super::*;
use std::time::{Duration, Instant};

pub const TABLE: &str = "tblchJk8nj6q486L";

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
    // Never take a base, table, record ID or patch from the browser.
    let apps = &state.public_write_app_tokens;
    let selected = std::env::var("SAMO_APP_TOKEN")
        .ok()
        .filter(|v| !v.is_empty());
    let app = match selected.as_ref() {
        Some(value) if apps.contains(value) => value,
        None if apps.len() == 1 => apps.iter().next().unwrap(),
        _ => return Err(ApiError::Forbidden),
    };
    let key = CacheKey::new(app, TABLE);
    if req.query::<String>("table").is_some() {
        return Err(ApiError::Forbidden);
    }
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
    if state
        .cache
        .ensure_subscription(app, TABLE, || state.reader.ensure_bitable_subscription(app))
        .await
        .is_err()
    {
        tracing::warn!("SAMO 事件订阅失败，使用短时缓存");
    }
    let lock = state.cache.key_lock(&key).await;
    let _guard = lock.lock().await;
    let cache_key = (app.clone(), input.period.clone(), input.uid.clone());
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
                .find_samo(app, &input.period, &input.uid)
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
            .create_record(app, TABLE, fields)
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
            .update_samo(app, &row.id, fields)
            .await
            .map_err(ApiError::Upstream)?;
        row.modified = None;
        changed = true;
    }
    if changed {
        state
            .cache
            .invalidate_tables(app, &[TABLE.to_owned()])
            .await;
        state
            .cache
            .samo
            .lock()
            .await
            .insert(cache_key, (Instant::now(), row.clone()));
    }
    Ok(Json(DataResponse {
        data: json!({"queried":row.queried,"confirmed":row.confirmed,"modified":row.modified}),
    }))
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
        async fn read_all(&self, _: &str, _: &str) -> Result<serde_json::Value, String> {
            panic!("no full scans")
        }
        async fn find_samo(
            &self,
            app: &str,
            period: &str,
            uid: &str,
        ) -> Result<Option<Row>, String> {
            assert_eq!((app, period, uid), ("base", "67", "00123"));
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
            assert_eq!(table, TABLE);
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
            id: &str,
            fields: serde_json::Value,
        ) -> Result<(), String> {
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
        .with_public_write_app_tokens(HashSet::from(["base".into()]));
        let service = Service::new(create_router(Arc::new(state)));
        let url = "http://localhost/public/samo/status";
        let post = |action: &str, project: &str| {
            TestClient::post(url)
                .json(&json!({"action":action,"项目":project,"期次":"67","UID":"00123"}))
        };
        assert_eq!(
            TestClient::post(format!("{url}?table=other"))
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
        cache.invalidate_tables("base", &[TABLE.into()]).await;
        post("status", "SAMO").send(&service).await;
        assert_eq!(fake.reads.load(Ordering::SeqCst), 5);
    }
}
