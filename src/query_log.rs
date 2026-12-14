use super::*;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    net::IpAddr,
    time::{SystemTime, UNIX_EPOCH},
};

const DAY_MS: u64 = 86_400_000;
const MAX_CACHED_LOGS: usize = 65_536;

// Only hashes are kept in memory. Feishu is the durable source after restart/eviction.
pub(super) type RecentLogs = tokio::sync::Mutex<HashMap<[u8; 32], u64>>;

fn now_ms() -> Result<u64, ApiError> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| ApiError::internal("服务器时间无效"))?
        .as_millis() as u64)
}

fn recent(timestamp: u64, now: u64) -> bool {
    now.saturating_sub(timestamp) < DAY_MS
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    #[serde(rename = "期次")]
    period: String,
    #[serde(rename = "项目")]
    project: String,
    #[serde(rename = "查询KEY")]
    key: String,
}

#[handler]
pub async fn handle(
    req: &mut Request,
    depot: &mut Depot,
    res: &mut Response,
) -> Result<StatusCode, ApiError> {
    res.add_header("Cache-Control", "no-store", true).ok();
    let state = depot
        .get_typed::<Arc<AppState>>()
        .map_err(|_| ApiError::internal("服务状态不可用"))?;
    let table = table_key(req)?;
    if !state.public_write_app_tokens.contains(&table.app_token) {
        return Err(ApiError::Forbidden);
    }
    let input: Entry = req
        .parse_json()
        .await
        .map_err(|_| ApiError::BadRequest("日志参数无效".into()))?;
    let project = input.project.trim();
    let key = input.key.trim();
    let period = input.period.as_str();
    if !period
        .parse::<u64>()
        .is_ok_and(|id| id > 0 && id.to_string() == period)
        || [project, key]
            .iter()
            .any(|s| s.is_empty() || s.len() > 160 || s.chars().any(char::is_control))
    {
        return Err(ApiError::BadRequest("期次、项目或查询标识无效".into()));
    }
    let ip = source(req, &state.trusted_proxy_ips)?.to_string();
    let identity = [
        ("期次", period),
        ("项目", project),
        ("查询KEY", key),
        ("IP地址", ip.as_str()),
    ];
    let (app, id) = (&table.app_token, &table.table_id);
    let digest: [u8; 32] = Sha256::digest(json!([app, id, identity]).to_string()).into();
    // Serialize check + create with other writes to this table. Never extend a hit's timestamp.
    let lock = state.cache.key_lock(&table).await;
    let _guard = lock.lock().await;
    let now = now_ms()?;
    if state
        .recent_logs
        .lock()
        .await
        .get(&digest)
        .is_some_and(|&ts| recent(ts, now))
    {
        return Ok(StatusCode::NO_CONTENT);
    }
    schema::ensure(state, &table, schema::LOG).await?;
    let latest = state
        .reader
        .latest_log_time(app, id, &identity)
        .await
        .map_err(ApiError::Upstream)?;
    let now = now_ms()?;
    let recorded = if let Some(ts) = latest.filter(|&ts| recent(ts, now)) {
        ts
    } else {
        let mut fields = json!({"期次":period,"项目":project,"查询KEY":key,"IP地址":ip});
        fields["时间"] = json!(now);
        state
            .reader
            .create_record(app, id, fields)
            .await
            .map_err(ApiError::Upstream)?;
        state
            .cache
            .invalidate_tables(app, std::slice::from_ref(id))
            .await;
        now
    };
    let mut cache = state.recent_logs.lock().await;
    if cache.len() >= MAX_CACHED_LOGS {
        cache.clear();
    }
    cache.insert(digest, recorded);
    Ok(StatusCode::NO_CONTENT)
}

// Only the immediate trusted proxy can assert the address.
// Never select a client-controlled entry from an X-Forwarded-For chain.
fn source(req: &Request, trusted: &HashSet<IpAddr>) -> Result<IpAddr, ApiError> {
    let peer = req
        .remote_addr()
        .ip()
        .ok_or_else(|| ApiError::internal("缺少连接来源地址"))?
        .to_canonical();
    if !trusted.contains(&peer) {
        return Ok(peer);
    }
    let mut addresses = req.headers().get_all("x-real-ip").iter();
    let ip = addresses
        .next()
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<IpAddr>().ok())
        .filter(|_| addresses.next().is_none())
        .ok_or_else(|| ApiError::internal("可信代理需要提供唯一有效的 X-Real-IP"))?;
    Ok(ip.to_canonical())
}

#[cfg(test)]
mod tests {
    use super::*;
    use salvo::test::TestClient;
    use std::sync::Mutex;

    const URL: &str = "http://localhost/public/bitable/base/query-log?table=tblLog";

    #[derive(Default)]
    struct Logger(
        Mutex<Vec<serde_json::Value>>,
        std::sync::atomic::AtomicUsize,
        std::sync::atomic::AtomicBool,
    );
    #[async_trait::async_trait]
    impl BitableReader for Logger {
        async fn list_fields(
            &self,
            _: &str,
            _: &str,
        ) -> Result<std::collections::HashMap<String, i32>, String> {
            Ok(schema::LOG
                .iter()
                .map(|&(name, kind)| (name.to_owned(), kind))
                .chain([("额外附件".to_owned(), 17)])
                .collect())
        }
        async fn latest_log_time(
            &self,
            _: &str,
            _: &str,
            identity: &[(&str, &str)],
        ) -> Result<Option<u64>, String> {
            self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(self
                .0
                .lock()
                .unwrap()
                .iter()
                .filter(|row| identity.iter().all(|&(k, v)| row[k] == v))
                .filter_map(|row| row["时间"].as_u64())
                .max())
        }
        async fn create_record(
            &self,
            app: &str,
            table: &str,
            fields: serde_json::Value,
        ) -> Result<String, String> {
            assert_eq!((app, table), ("base", "tblLog"));
            if self.2.swap(false, std::sync::atomic::Ordering::SeqCst) {
                return Err("temporary failure".into());
            }
            self.0.lock().unwrap().push(fields);
            Ok("record".into())
        }
        async fn read_all(&self, _: &str, _: &str) -> Result<serde_json::Value, String> {
            panic!("logging should not read records")
        }
    }

    fn service(logger: Arc<Logger>) -> Service {
        let state = AppState::new(
            "read".into(),
            "plain".into(),
            "secret",
            Arc::new(BitableCache::default()),
            logger,
        )
        .with_public_write_app_tokens(HashSet::from(["base".into()]))
        .with_trusted_proxy_ips(HashSet::from(["10.0.0.5".parse().unwrap()]));
        Service::new(create_router(Arc::new(state)))
    }

    fn request(period: &str, project: &str, key: &str, ip: &str) -> Request {
        let mut req = TestClient::post(URL)
            .json(&json!({"期次":period,"项目":project,"查询KEY":key}))
            .build();
        *req.remote_addr_mut() = std::net::SocketAddr::new(ip.parse().unwrap(), 443).into();
        req
    }

    #[test]
    fn window_expires_at_exactly_twenty_four_hours() {
        assert!(recent(500, 500 + DAY_MS - 1));
        assert!(!recent(500, 500 + DAY_MS));
        assert!(!recent(500, 501 + DAY_MS));
    }

    #[tokio::test]
    async fn deduplicates_concurrent_submissions_and_keeps_all_four_dimensions() {
        let logger = Arc::new(Logger::default());
        let app = service(logger.clone());
        let submit = || app.handle(request("67", "SAMO", "00123", "192.0.2.1"));
        let (first, second, third) = tokio::join!(submit(), submit(), submit());
        for response in [first, second, third] {
            assert_eq!(response.status_code, Some(StatusCode::NO_CONTENT));
        }
        assert_eq!(logger.0.lock().unwrap().len(), 1);
        assert_eq!(logger.1.load(std::sync::atomic::Ordering::SeqCst), 1);
        for (period, project, key, ip) in [
            ("68", "SAMO", "00123", "192.0.2.1"),
            ("67", "Pgame", "00123", "192.0.2.1"),
            ("67", "SAMO", "123", "192.0.2.1"),
            ("67", "SAMO", "00123", "192.0.2.2"),
            ("67", "SAMO", " 00123 ", "::ffff:192.0.2.1"),
        ] {
            assert_eq!(
                app.handle(request(period, project, key, ip))
                    .await
                    .status_code,
                Some(StatusCode::NO_CONTENT)
            );
        }
        assert_eq!(logger.0.lock().unwrap().len(), 5);
    }

    #[tokio::test]
    async fn restart_uses_existing_timestamp_and_ignores_legacy_periodless_rows() {
        let logger = Arc::new(Logger::default());
        let old =
            json!({"时间":now_ms().unwrap(),"项目":"SAMO","查询KEY":"00123","IP地址":"192.0.2.1"});
        logger.0.lock().unwrap().push(old.clone());
        let req = || request("67", "SAMO", "00123", "192.0.2.1");
        for _ in 0..2 {
            let app = service(logger.clone());
            assert_eq!(
                app.handle(req()).await.status_code,
                Some(StatusCode::NO_CONTENT)
            );
        }
        {
            let mut rows = logger.0.lock().unwrap();
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0], old);
            rows[1]["时间"] = json!(now_ms().unwrap() - DAY_MS);
        }
        let app = service(logger.clone());
        assert_eq!(
            app.handle(req()).await.status_code,
            Some(StatusCode::NO_CONTENT)
        );
        assert_eq!(logger.0.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn a_failed_insert_does_not_suppress_retry_and_missing_period_is_rejected() {
        let logger = Arc::new(Logger::default());
        let app = service(logger.clone());
        for period in ["", "0", "067", "67.1", "-2"] {
            assert_eq!(
                app.handle(request(period, "ROK", "k", "192.0.2.1"))
                    .await
                    .status_code,
                Some(StatusCode::BAD_REQUEST)
            );
        }
        assert_eq!(
            TestClient::post(URL)
                .json(&json!({"项目":"ROK","查询KEY":"k"}))
                .send(&app)
                .await
                .status_code,
            Some(StatusCode::BAD_REQUEST)
        );
        logger.2.store(true, std::sync::atomic::Ordering::SeqCst);
        let req = || request("68", "ROK", "k", "192.0.2.1");
        assert_eq!(
            app.handle(req()).await.status_code,
            Some(StatusCode::BAD_GATEWAY)
        );
        assert_eq!(
            app.handle(req()).await.status_code,
            Some(StatusCode::NO_CONTENT)
        );
        assert_eq!(logger.0.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn direct_and_proxied_logs_preserve_key_and_ignore_untrusted_headers() {
        let logger = Arc::new(Logger::default());
        let app = service(logger.clone());
        for (peer, project) in [
            ("192.0.2.1:80", "ROK"),
            ("10.0.0.5:80", "SAMO"),
            ("[::ffff:192.0.2.2]:80", "Pgame"),
        ] {
            let mut req = TestClient::post(URL)
                .add_header("X-Real-IP", "2001:db8::1", true)
                .add_header("X-Forwarded-For", "198.51.100.7", true)
                .add_header("X-Geo-Country", "China", true)
                .add_header("X-Geo-Region", "Shanghai", true)
                .add_header("X-Geo-City", "Shanghai", true)
                .json(&json!({"期次":"67","项目":project,"查询KEY":"00123"}))
                .build();
            *req.remote_addr_mut() = peer.parse::<std::net::SocketAddr>().unwrap().into();
            assert_eq!(
                app.handle(req).await.status_code,
                Some(StatusCode::NO_CONTENT)
            );
        }
        let rows = logger.0.lock().unwrap();
        assert_eq!(rows.len(), 3);
        for (row, (ip, project)) in rows.iter().zip([
            ("192.0.2.1", "ROK"),
            ("2001:db8::1", "SAMO"),
            ("192.0.2.2", "Pgame"),
        ]) {
            assert_eq!(row["期次"], "67");
            assert_eq!(row["IP地址"], ip);
            assert!(row.get("IP归属地").is_none());
            assert_eq!(row["项目"], project);
            assert_eq!(row["查询KEY"], "00123");
            assert!(row["时间"].as_u64().unwrap() > 1_000_000_000_000);
        }
    }

    #[tokio::test]
    async fn refuses_unknown_bases_forged_fields_and_invalid_proxy_headers() {
        let logger = Arc::new(Logger::default());
        let app = service(logger.clone());
        let body = json!({"期次":"67","项目":"example","查询KEY":"key","IP地址":"198.51.100.8"});
        for (url, status) in [
            (URL.to_string(), StatusCode::BAD_REQUEST),
            (URL.replace("/base/", "/other/"), StatusCode::FORBIDDEN),
            (URL.replace("/query-log", ""), StatusCode::FORBIDDEN),
        ] {
            assert_eq!(
                TestClient::post(url)
                    .json(&body)
                    .send(&app)
                    .await
                    .status_code,
                Some(status)
            );
        }
        for ip in ["", "198.51.100.8, 192.0.2.2"] {
            let mut req = TestClient::post(URL)
                .add_header("X-Real-IP", ip, true)
                .json(&json!({"期次":"67","项目":"example","查询KEY":"key"}))
                .build();
            *req.remote_addr_mut() = "10.0.0.5:80"
                .parse::<std::net::SocketAddr>()
                .unwrap()
                .into();
            assert_eq!(
                app.handle(req).await.status_code,
                Some(StatusCode::INTERNAL_SERVER_ERROR)
            );
        }
        assert!(logger.0.lock().unwrap().is_empty());
    }
}
