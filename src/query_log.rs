use super::*;
use std::{
    net::IpAddr,
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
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
    insert_record(req, depot, WriteScope::QueryLog).await?;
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

pub(super) async fn fields(
    req: &mut Request,
    trusted: &HashSet<IpAddr>,
) -> Result<serde_json::Value, ApiError> {
    let input: Entry = req
        .parse_json()
        .await
        .map_err(|_| ApiError::BadRequest("日志参数无效".into()))?;
    let project = input.project.trim();
    let key = input.key.trim();
    if [project, key]
        .iter()
        .any(|s| s.is_empty() || s.len() > 160 || s.chars().any(char::is_control))
    {
        return Err(ApiError::BadRequest("项目或查询标识无效".into()));
    }
    let ip = source(req, trusted)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| ApiError::internal("服务器时间无效"))?
        .as_millis() as u64;
    Ok(json!({"时间":now, "IP地址":ip, "查询KEY":key, "项目":project}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use salvo::test::TestClient;
    use std::sync::Mutex;

    const URL: &str = "http://localhost/public/bitable/base/query-log?table=tblLog";

    #[derive(Default)]
    struct Logger(Mutex<Vec<serde_json::Value>>);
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
                .collect())
        }
        async fn create_record(
            &self,
            app: &str,
            table: &str,
            fields: serde_json::Value,
        ) -> Result<String, String> {
            assert_eq!((app, table), ("base", "tblLog"));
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
                .json(&json!({"项目":project,"查询KEY":"00123"}))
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
        let body = json!({"项目":"example","查询KEY":"key","IP地址":"198.51.100.8"});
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
                .json(&json!({"项目":"example","查询KEY":"key"}))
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
