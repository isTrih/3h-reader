use super::*;
use std::time::{Duration, Instant};

#[derive(Clone, Default)]
pub struct Row {
    pub id: String,
    pub daily_queries: u64,
    pub data_queries: u64,
    pub bonus_queries: u64,
    pub data_confirmed: bool,
    pub bonus_confirmed: bool,
    pub modified: Option<i64>,
}

#[derive(serde::Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Action {
    QueryDaily,
    QueryData,
    QueryBonus,
    Status,
    ConfirmData,
    ConfirmBonus,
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
    if !input
        .period
        .parse::<u64>()
        .is_ok_and(|id| id > 0 && id.to_string() == input.period)
        || [&input.project, &input.uid, &input.period]
            .iter()
            .any(|v| v.is_empty() || v.len() > 160 || v.trim() != v.as_str())
    {
        return Err(ApiError::BadRequest("项目、期次或 UID 无效".into()));
    }
    let app = &key.app_token;
    // The browser chooses the destination. Check the live Feishu schema before any
    // record access; a status-only cache hit never performs a remote read or write.
    let cache_key = (
        key.clone(),
        input.project.clone(),
        input.period.clone(),
        input.uid.clone(),
    );
    if input.action == Action::Status
        && let Some((time, row)) = state.cache.status_rows.lock().await.get(&cache_key)
        && time.elapsed() < Duration::from_secs(30)
    {
        return Ok(status_response(row));
    }
    let lock = state.cache.key_lock(&key).await;
    let _guard = lock.lock().await;
    schema::ensure(state, &key, schema::STATUS).await?;
    state.ensure_subscription(&key).await;
    let barrier = state.cache.read_transaction().await;
    // All mutations read the latest counters under the table lock. Only status can use the cache.
    let current = state
        .reader
        .find_status(app, table, &input.project, &input.period, &input.uid)
        .await
        .map_err(ApiError::Upstream)?;
    drop(barrier);
    let create = current.is_none();
    let mut row = current.unwrap_or_default();
    let patch = match input.action {
        Action::QueryDaily => {
            row.daily_queries += 1;
            Some(json!({"日常查询":row.daily_queries}))
        }
        Action::QueryData => {
            row.data_queries += 1;
            Some(json!({"数据已查询":row.data_queries}))
        }
        Action::QueryBonus => {
            row.bonus_queries += 1;
            Some(json!({"奖金已查询":row.bonus_queries}))
        }
        Action::Status if create => return Err(ApiError::BadRequest("请先查询本期数据".into())),
        Action::ConfirmData if row.data_queries == 0 => {
            return Err(ApiError::BadRequest("请先查询本期数据".into()));
        }
        Action::ConfirmBonus if row.bonus_queries == 0 => {
            return Err(ApiError::BadRequest("请先查询本期奖金".into()));
        }
        Action::ConfirmData if !row.data_confirmed => {
            row.data_confirmed = true;
            Some(json!({"数据确认":"是"}))
        }
        Action::ConfirmBonus if !row.bonus_confirmed => {
            row.bonus_confirmed = true;
            Some(json!({"奖金确认":"是"}))
        }
        _ => None,
    };
    if let Some(mut fields) = patch {
        if create {
            fields["期次"] = json!(input.period);
            fields["项目"] = json!(input.project);
            fields["UID"] = json!(input.uid);
            row.id = state
                .reader
                .create_record(app, table, fields)
                .await
                .map_err(ApiError::Upstream)?;
        } else {
            state
                .reader
                .update_status(app, table, &row.id, fields)
                .await
                .map_err(ApiError::Upstream)?;
        }
        row.modified = None;
        state
            .cache
            .invalidate_tables(app, std::slice::from_ref(&key.table_id))
            .await;
    }
    let mut cache = state.cache.status_rows.lock().await;
    cache.retain(|_, (time, _)| time.elapsed() < Duration::from_secs(30));
    cache.insert(cache_key, (Instant::now(), row.clone()));
    Ok(status_response(&row))
}

fn status_response(row: &Row) -> Json<DataResponse> {
    Json(DataResponse {
        data: json!({"daily_queries":row.daily_queries,"data_queries":row.data_queries,"bonus_queries":row.bonus_queries,"data_confirmed":row.data_confirmed,"bonus_confirmed":row.bonus_confirmed,"modified":row.modified}),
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
        confirmations: std::sync::Mutex<std::collections::HashMap<String, Row>>,
    }
    #[async_trait]
    impl BitableReader for Fake {
        async fn list_fields(
            &self,
            _: &str,
            table: &str,
        ) -> Result<std::collections::HashMap<String, i32>, String> {
            let mut fields: std::collections::HashMap<_, _> = schema::STATUS
                .iter()
                .map(|&(name, kind)| (name.to_owned(), kind))
                .collect();
            if matches!(table, "tblSecond" | "tblLog") {
                fields.insert("UID".into(), 2);
            }
            if table == "tblFirst" {
                fields.insert("数据确认".into(), 3);
                fields.insert("奖金确认".into(), 3);
                fields.insert("备注".into(), 1);
                fields.insert("计算结果".into(), 20);
            }
            Ok(fields)
        }
        async fn read_all(&self, _: &str, _: &str) -> Result<serde_json::Value, String> {
            panic!("no full scans")
        }
        async fn find_status(
            &self,
            app: &str,
            table: &str,
            project: &str,
            period: &str,
            uid: &str,
        ) -> Result<Option<Row>, String> {
            assert!(matches!(
                (app, table),
                ("base", "tblFirst") | ("second", "tblAlternative")
            ));
            assert_eq!((period, uid), ("67", "00123"));
            self.reads.fetch_add(1, Ordering::SeqCst);
            Ok(self.confirmations.lock().unwrap().get(project).cloned())
        }
        async fn create_record(
            &self,
            _: &str,
            table: &str,
            fields: serde_json::Value,
        ) -> Result<String, String> {
            assert_eq!(table, "tblFirst");
            let project = fields["项目"].as_str().unwrap();
            assert_eq!(fields["期次"], "67");
            assert_eq!(fields["UID"], "00123");
            assert_eq!(fields.as_object().unwrap().len(), 4);
            self.creates.fetch_add(1, Ordering::SeqCst);
            let mut row = Row {
                id: project.into(),
                ..Default::default()
            };
            apply_patch(&mut row, &fields);
            assert!(
                self.confirmations
                    .lock()
                    .unwrap()
                    .insert(project.into(), row)
                    .is_none()
            );
            Ok(project.into())
        }
        async fn update_status(
            &self,
            _: &str,
            table: &str,
            id: &str,
            fields: serde_json::Value,
        ) -> Result<(), String> {
            assert_eq!(table, "tblFirst");
            let mut confirmed = self.confirmations.lock().unwrap();
            assert_eq!(fields.as_object().unwrap().len(), 1);
            apply_patch(confirmed.get_mut(id).unwrap(), &fields);
            self.updates.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    fn apply_patch(row: &mut Row, fields: &serde_json::Value) {
        if let Some(n) = fields["日常查询"].as_u64() {
            row.daily_queries = n;
        } else if let Some(n) = fields["数据已查询"].as_u64() {
            row.data_queries = n;
        } else if let Some(n) = fields["奖金已查询"].as_u64() {
            row.bonus_queries = n;
        } else if fields["数据确认"] == "是" {
            row.data_confirmed = true;
        } else if fields["奖金确认"] == "是" {
            row.bonus_confirmed = true;
        } else {
            panic!("unexpected patch {fields}");
        }
    }

    #[tokio::test]
    async fn queries_count_and_confirmations_are_idempotent_and_scoped() {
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
        let url = "http://localhost/public/bitable/base/status?table=tblFirst";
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
            post("query_bonus", " ").send(&service).await.status_code,
            Some(StatusCode::BAD_REQUEST)
        );
        assert_eq!(
            post("confirm_bonus", "SAMO")
                .send(&service)
                .await
                .status_code,
            Some(StatusCode::BAD_REQUEST)
        );
        for (action, count, confirmed) in [
            ("query_bonus", 1, false),
            ("query_bonus", 2, false),
            ("status", 2, false),
            ("confirm_bonus", 2, true),
            ("confirm_bonus", 2, true),
            ("query_bonus", 3, true),
        ] {
            let mut res = post(action, "SAMO").send(&service).await;
            let data = res.take_json::<serde_json::Value>().await.unwrap();
            assert_eq!(data["data"]["bonus_queries"], count);
            assert_eq!(data["data"]["bonus_confirmed"], confirmed);
            assert_eq!(data["data"]["data_confirmed"], false);
        }
        assert_eq!(fake.creates.load(Ordering::SeqCst), 1);
        assert_eq!(fake.updates.load(Ordering::SeqCst), 3);
        assert_eq!(fake.reads.load(Ordering::SeqCst), 6);
        cache.invalidate_tables("base", &["tblFirst".into()]).await;
        post("status", "SAMO").send(&service).await;
        let other = TestClient::post(url.replace("tblFirst", "tblSecond"))
            .json(&json!({"action":"status","项目":"SAMO","期次":"67","UID":"00123"}))
            .send(&service)
            .await;
        assert_eq!(other.status_code, Some(StatusCode::BAD_REQUEST));
        assert_eq!(fake.reads.load(Ordering::SeqCst), 7);
        cache.invalidate_tables("base", &["tblSecond".into()]).await;
        post("status", "SAMO").send(&service).await;
        assert_eq!(fake.reads.load(Ordering::SeqCst), 7);
        let alternate =
            TestClient::post("http://localhost/public/bitable/second/status?table=tblAlternative")
                .json(&json!({"action":"status","项目":"SAMO","期次":"67","UID":"00123"}))
                .send(&service)
                .await;
        assert_eq!(alternate.status_code, Some(StatusCode::OK));
        assert_eq!(fake.reads.load(Ordering::SeqCst), 8);
        for action in ["query_bonus", "confirm_data", "confirm_bonus"] {
            let other = TestClient::post(url.replace("tblFirst", "tblLog"))
                .json(&json!({"action":action,"项目":"SAMO","期次":"67","UID":"00123"}))
                .send(&service)
                .await;
            assert_eq!(other.status_code, Some(StatusCode::BAD_REQUEST));
        }
        assert_eq!(fake.reads.load(Ordering::SeqCst), 8);
        assert_eq!(fake.updates.load(Ordering::SeqCst), 3);
        // Same Base, table, period and UID. A project must never inherit another row.
        for project in ["ROK", "Pgame", "其他项目"] {
            assert_eq!(
                post("status", project).send(&service).await.status_code,
                Some(StatusCode::BAD_REQUEST)
            );
            for (action, name, expected) in [
                ("query_bonus", project, false),
                ("status", "SAMO", true),
                ("status", project, false),
                ("confirm_bonus", project, true),
                ("status", project, true),
            ] {
                let mut res = post(action, name).send(&service).await;
                let data = res.take_json::<serde_json::Value>().await.unwrap();
                assert_eq!(
                    data["data"]["bonus_confirmed"], expected,
                    "{name} {action}: {data}"
                );
            }
        }
        assert_eq!(fake.creates.load(Ordering::SeqCst), 4);
        assert_eq!(fake.updates.load(Ordering::SeqCst), 6);
        for (action, data_ok, bonus_ok) in [
            ("query_data", false, false),
            ("confirm_data", true, false),
            ("confirm_data", true, false),
            ("status", true, false),
            ("query_bonus", true, false),
            ("confirm_bonus", true, true),
            ("status", true, true),
        ] {
            let mut res = post(action, "both").send(&service).await;
            let body = res.take_json::<serde_json::Value>().await.unwrap();
            assert_eq!(body["data"]["data_confirmed"], data_ok);
            assert_eq!(body["data"]["bonus_confirmed"], bonus_ok);
        }
        assert_eq!(fake.creates.load(Ordering::SeqCst), 5);
        assert_eq!(fake.updates.load(Ordering::SeqCst), 9);
        let (a, b) = tokio::join!(
            post("query_daily", "daily").send(&service),
            post("query_daily", "daily").send(&service)
        );
        for response in [a, b] {
            assert_eq!(response.status_code, Some(StatusCode::OK));
        }
        for action in ["confirm_data", "confirm_bonus"] {
            assert_eq!(
                post(action, "daily").send(&service).await.status_code,
                Some(StatusCode::BAD_REQUEST)
            );
        }
        for action in ["query_data", "query_data", "confirm_data", "status"] {
            post(action, "daily").send(&service).await;
        }
        let mut status = post("status", "daily").send(&service).await;
        let json = status.take_json::<serde_json::Value>().await.unwrap();
        assert_eq!(json["data"]["daily_queries"], 2);
        assert_eq!(json["data"]["data_queries"], 2);
        assert_eq!(json["data"]["bonus_queries"], 0);
        assert_eq!(json["data"]["data_confirmed"], true);
        assert_eq!(json["data"]["bonus_confirmed"], false);
        assert_eq!(
            post("confirm", "both").send(&service).await.status_code,
            Some(StatusCode::BAD_REQUEST)
        );
        for field in [
            "已确认",
            "数据确认",
            "奖金确认",
            "数据已查询",
            "奖金已查询",
            "日常查询",
        ] {
            let forged = TestClient::post("http://localhost/public/bitable/base?table=tblFirst")
                .json(&json!({(field):"是"}))
                .send(&service)
                .await;
            assert_eq!(forged.status_code, Some(StatusCode::FORBIDDEN));
        }
    }
}
