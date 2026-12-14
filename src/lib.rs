pub mod cache;
pub mod config;
pub mod crypto;
pub mod error;
pub mod events;
mod fields;
pub mod lark;
mod query_log;
mod schema;
mod status;

use std::{collections::HashSet, sync::Arc};

use salvo::{catch_panic::CatchPanic, cors::Cors, http::Method, prelude::*};
use serde::Serialize;
use serde_json::json;
use subtle::ConstantTimeEq;

use cache::{BitableCache, CacheKey};
use crypto::Encryptor;
use error::ApiError;
use lark::BitableReader;

pub struct AppState {
    trusted_proxy_ips: HashSet<std::net::IpAddr>,
    public_write_app_tokens: HashSet<String>,
    write_token: Option<String>,
    pub auth_token: String,
    pub noencrypt_auth_token: String,
    pub encryptor: Encryptor,
    pub cache: Arc<BitableCache>,
    pub reader: Arc<dyn BitableReader>,
}

impl AppState {
    async fn ensure_subscription(&self, key: &CacheKey) -> bool {
        let result = async {
            let real = self
                .cache
                .resolve_token(&key.app_token, || {
                    self.reader.resolve_app_token(&key.app_token)
                })
                .await?;
            self.cache
                .ensure_subscription(&real, &key.table_id, || {
                    self.reader.ensure_bitable_subscription(&real)
                })
                .await
        }
        .await;
        if let Err(error) = result {
            tracing::warn!(table_id = %key.table_id, %error, "飞书事件订阅未就绪，继续读取，冷却后按需重试");
            return false;
        }
        true
    }

    pub fn with_trusted_proxy_ips(mut self, ips: HashSet<std::net::IpAddr>) -> Self {
        self.trusted_proxy_ips = ips;
        self
    }

    pub fn with_public_write_app_tokens(mut self, tokens: HashSet<String>) -> Self {
        self.public_write_app_tokens = tokens;
        self
    }

    pub fn with_write_token(mut self, token: Option<String>) -> Self {
        self.write_token = token;
        self
    }

    pub fn new(
        auth_token: String,
        noencrypt_auth_token: String,
        encrypt_token: &str,
        cache: Arc<BitableCache>,
        reader: Arc<dyn BitableReader>,
    ) -> Self {
        Self {
            trusted_proxy_ips: HashSet::new(),
            write_token: None,
            public_write_app_tokens: HashSet::new(),
            auth_token,
            noencrypt_auth_token,
            encryptor: Encryptor::new(encrypt_token),
            cache,
            reader,
        }
    }
}

const RESPONSE_MODE_KEY: &str = "response_mode";

#[derive(Clone, Copy)]
enum ResponseMode {
    Encrypted,
    Plaintext,
}

#[derive(Serialize)]
struct DataResponse {
    data: serde_json::Value,
}

#[handler]
async fn require_auth(
    req: &mut Request,
    depot: &mut Depot,
    res: &mut Response,
    ctrl: &mut FlowCtrl,
) {
    // 浏览器的 CORS 预检不携带业务认证信息。
    if req.method() == Method::OPTIONS {
        return;
    }

    let Ok(state) = depot.get_typed::<Arc<AppState>>() else {
        render_error(res, StatusCode::INTERNAL_SERVER_ERROR, "服务状态不可用");
        ctrl.skip_rest();
        return;
    };

    let supplied = req
        .header::<String>("authorization")
        .and_then(|value| {
            value
                .strip_prefix("Bearer ")
                .or_else(|| value.strip_prefix("bearer "))
                .map(str::to_owned)
                .or(Some(value))
        })
        .or_else(|| req.header::<String>("auth"));

    if req.method() == Method::POST {
        if !state
            .write_token
            .as_deref()
            .zip(supplied.as_deref())
            .is_some_and(|(expected, actual)| {
                constant_time_equal(expected.as_bytes(), actual.as_bytes())
            })
        {
            render_error(res, StatusCode::UNAUTHORIZED, "Unauthorized");
            ctrl.skip_rest();
        }
        return;
    }

    let mode = supplied.as_deref().and_then(|value| {
        let encrypted = constant_time_equal(value.as_bytes(), state.auth_token.as_bytes());
        let plaintext =
            constant_time_equal(value.as_bytes(), state.noencrypt_auth_token.as_bytes());
        if encrypted {
            Some(ResponseMode::Encrypted)
        } else if plaintext {
            Some(ResponseMode::Plaintext)
        } else {
            None
        }
    });

    match mode {
        Some(mode) => {
            depot.insert(RESPONSE_MODE_KEY, mode);
        }
        None => {
            render_error(res, StatusCode::UNAUTHORIZED, "Unauthorized");
            ctrl.skip_rest();
        }
    }
}

fn constant_time_equal(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len() && bool::from(left.ct_eq(right))
}

fn render_error(res: &mut Response, status: StatusCode, message: &str) {
    res.status_code(status);
    res.render(Json(json!({"error": message, "code": status.as_u16()})));
}

#[handler]
async fn health() -> Json<serde_json::Value> {
    Json(json!({"status": "ok"}))
}

#[handler]
async fn preflight() -> StatusCode {
    StatusCode::OK
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn table_key(req: &Request) -> Result<CacheKey, ApiError> {
    let app_token = req
        .param::<String>("app_token")
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| ApiError::BadRequest("缺少 bitable token".to_owned()))?;
    let table_id = req
        .query::<String>("table")
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| ApiError::BadRequest("缺少查询参数 table".to_owned()))?;
    for id in [&app_token, &table_id] {
        if !valid_id(id) {
            return Err(ApiError::BadRequest("表格或数据表标识无效".into()));
        }
    }
    Ok(CacheKey::new(app_token, table_id))
}

#[handler]
async fn write_bitable(
    req: &mut Request,
    depot: &mut Depot,
) -> Result<Json<DataResponse>, ApiError> {
    insert_record(req, depot, WriteScope::Authenticated).await
}

#[handler]
async fn write_public_bitable(
    req: &mut Request,
    depot: &mut Depot,
) -> Result<Json<DataResponse>, ApiError> {
    insert_record(req, depot, WriteScope::Public).await
}

#[derive(PartialEq)]
enum WriteScope {
    QueryLog,
    Authenticated,
    Public,
}

async fn insert_record(
    req: &mut Request,
    depot: &Depot,
    scope: WriteScope,
) -> Result<Json<DataResponse>, ApiError> {
    let key = table_key(req)?;
    let state = depot
        .get_typed::<Arc<AppState>>()
        .map_err(|_| ApiError::internal("服务状态不可用"))?;
    if scope != WriteScope::Authenticated && !state.public_write_app_tokens.contains(&key.app_token)
    {
        return Err(ApiError::Forbidden);
    }
    let fields = if scope == WriteScope::QueryLog {
        query_log::fields(req, &state.trusted_proxy_ips).await?
    } else {
        fields::expand(
            req.parse_json()
                .await
                .map_err(|_| ApiError::BadRequest("请提交 JSON 对象".into()))?,
        )?
    };
    // Only the connection-aware route may supply a public query log's source IP.
    if scope == WriteScope::Public
        && fields.get("查询KEY").is_some()
        && (fields.get("IP地址").is_some() || fields.get("IP归属地").is_some())
    {
        return Err(ApiError::Forbidden);
    }
    let lock = state.cache.key_lock(&key).await;
    let _guard = lock.lock().await;
    if scope == WriteScope::QueryLog {
        schema::ensure(state, &key, schema::LOG).await?;
    }
    // Anonymous inserts must not bypass the scoped confirmation transition.
    if scope == WriteScope::Public
        && (fields.get("已确认").is_some()
            || fields.get("已查询").is_some()
            || (fields.get("项目").is_some()
                && fields.get("UID").is_some()
                && fields.get("期次").is_some()))
        && schema::is_status(
            &state
                .reader
                .list_fields(&key.app_token, &key.table_id)
                .await
                .map_err(ApiError::Upstream)?,
        )
    {
        return Err(ApiError::Forbidden);
    }
    let record_id = state
        .reader
        .create_record(&key.app_token, &key.table_id, fields)
        .await
        .map_err(ApiError::Upstream)?;
    state
        .cache
        .invalidate_tables(&key.app_token, &[key.table_id])
        .await;
    Ok(Json(DataResponse {
        data: json!({"record_id": record_id}),
    }))
}

#[handler]
async fn read_bitable(
    req: &mut Request,
    depot: &mut Depot,
) -> Result<Json<DataResponse>, ApiError> {
    let key = table_key(req)?;
    let state = depot
        .get_typed::<Arc<AppState>>()
        .map_err(|_| ApiError::internal("服务状态不可用"))?;

    let subscribed = state.ensure_subscription(&key).await;

    let records = if let Some(value) = state.cache.get(&key).await {
        value
    } else {
        let key_lock = state.cache.key_lock(&key).await;
        let _guard = key_lock.lock().await;
        let _transaction = state.cache.read_transaction().await;
        if let Some(value) = state.cache.get(&key).await {
            value
        } else {
            let value = state
                .reader
                .read_all(&key.app_token, &key.table_id)
                .await
                .map_err(ApiError::Upstream)?;
            if subscribed {
                state.cache.insert(key, value).await
            } else {
                Arc::new(value)
            }
        }
    };

    let mode = depot
        .get::<ResponseMode>(RESPONSE_MODE_KEY)
        .copied()
        .map_err(|_| ApiError::internal("认证状态不可用"))?;
    let data = match mode {
        ResponseMode::Encrypted => {
            serde_json::Value::String(state.encryptor.encrypt_json(records.as_ref())?)
        }
        ResponseMode::Plaintext => records.as_ref().clone(),
    };
    Ok(Json(DataResponse { data }))
}

pub fn create_router(state: Arc<AppState>) -> Router {
    // 任意域名、方法和请求头均可跨域；认证仍由受保护路由的中间件执行。
    let cors = Cors::permissive().into_handler();

    Router::new()
        .hoop(CatchPanic::new())
        .hoop(cors)
        .hoop(affix_state::inject(state))
        .push(Router::with_path("health").get(health))
        .push(
            Router::with_path("public/bitable/{app_token}/query-log")
                .options(preflight)
                .post(query_log::handle),
        )
        .push(
            Router::with_path("public/bitable/{app_token}/status")
                .options(preflight)
                .post(status::handle),
        )
        .push(
            Router::with_path("public/bitable/{app_token}")
                .options(preflight)
                .post(write_public_bitable),
        )
        .push(
            Router::with_path("bitable/{app_token}")
                .hoop(require_auth)
                .options(preflight)
                .post(write_bitable)
                .get(read_bitable),
        )
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use salvo::test::{ResponseExt, TestClient};

    use super::*;

    struct FakeReader {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl BitableReader for FakeReader {
        async fn create_record(
            &self,
            app: &str,
            table: &str,
            fields: serde_json::Value,
        ) -> Result<String, String> {
            assert_eq!(app, "base-1");
            assert!(matches!(table, "tbl-1" | "tbl-2"));
            assert_eq!(fields, json!({"<dict>a":"x","数字":12}));
            Ok("rec1".into())
        }

        async fn read_all(
            &self,
            app_token: &str,
            table_id: &str,
        ) -> Result<serde_json::Value, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(json!([{"app_token": app_token, "table_id": table_id}]))
        }
    }

    fn test_service() -> Service {
        Service::new(create_router(test_state()))
    }

    fn test_state() -> Arc<AppState> {
        state_for(HashSet::new())
    }

    fn state_for(tokens: HashSet<String>) -> Arc<AppState> {
        let reader = Arc::new(FakeReader {
            calls: AtomicUsize::new(0),
        });
        Arc::new(
            AppState::new(
                "0123456789abcdef".to_owned(),
                "fedcba9876543210".to_owned(),
                "encrypt-secret",
                Arc::new(BitableCache::default()),
                reader,
            )
            .with_write_token(Some("write-test-token".into()))
            .with_public_write_app_tokens(tokens),
        )
    }

    #[tokio::test]
    async fn anonymous_write_allows_only_listed_apps_across_tables() {
        let body = json!({"dict":{"a":"x"},"数字":12});
        let public_url = "http://localhost/public/bitable/base-1?table=tbl-1";
        let private_url = "http://localhost/bitable/base-1?table=tbl-1";
        let state = state_for(HashSet::from(["base-1".into()]));
        let key = CacheKey::new("base-1", "tbl-1");
        state.cache.insert(key.clone(), json!([])).await;
        let service = Service::new(create_router(state.clone()));
        for url in [
            "http://localhost/public/bitable/base-10?table=tbl-2",
            "http://localhost/public/bitable/base-2?table=tbl-1",
        ] {
            assert_eq!(
                TestClient::post(url)
                    .json(&body)
                    .send(&service)
                    .await
                    .status_code,
                Some(StatusCode::FORBIDDEN)
            );
        }
        assert_eq!(
            TestClient::post("http://localhost/public/bitable/base-1?table=tbl-2")
                .json(&body)
                .send(&service)
                .await
                .status_code,
            Some(StatusCode::OK)
        );
        assert!(state.cache.get(&key).await.is_some());
        assert_eq!(
            TestClient::post(public_url)
                .json(&body)
                .send(&service)
                .await
                .status_code,
            Some(StatusCode::OK)
        );
        assert!(state.cache.get(&key).await.is_none());
        assert_eq!(
            TestClient::post(public_url)
                .json(&body)
                .send(&test_service())
                .await
                .status_code,
            Some(StatusCode::FORBIDDEN)
        );
        assert_eq!(
            TestClient::post(private_url)
                .json(&body)
                .send(&test_service())
                .await
                .status_code,
            Some(StatusCode::UNAUTHORIZED)
        );
    }

    #[tokio::test]
    async fn write_checks_token_and_invalidates_cached_table() {
        let state = test_state();
        let key = CacheKey::new("base-1", "tbl-1");
        state.cache.insert(key.clone(), json!([])).await;
        let service = Service::new(create_router(state.clone()));
        let url = "http://localhost/bitable/base-1?table=tbl-1";
        let body = json!({"dict":{"a":"x"},"数字":12});
        for token in ["0123456789abcdef", "fedcba9876543210"] {
            let response = TestClient::post(url)
                .bearer_auth(token)
                .json(&body)
                .send(&service)
                .await;
            assert_eq!(response.status_code, Some(StatusCode::UNAUTHORIZED));
        }
        let bad = TestClient::post(url)
            .bearer_auth("write-test-token")
            .json(&json!({}))
            .send(&service)
            .await;
        assert_eq!(bad.status_code, Some(StatusCode::BAD_REQUEST));
        assert!(state.cache.get(&key).await.is_some());
        let mut response = TestClient::post(url)
            .bearer_auth("write-test-token")
            .json(&body)
            .send(&service)
            .await;
        assert_eq!(
            response.take_json::<serde_json::Value>().await.unwrap(),
            json!({"data":{"record_id":"rec1"}})
        );
        assert!(state.cache.get(&key).await.is_none());
    }

    #[tokio::test]
    async fn rejects_missing_auth_header() {
        let response = TestClient::get("http://localhost/bitable/base-1?table=tbl-1")
            .send(&test_service())
            .await;
        assert_eq!(response.status_code, Some(StatusCode::UNAUTHORIZED));
    }

    #[tokio::test]
    async fn accepts_bearer_token_and_returns_encrypted_data() {
        let mut response = TestClient::get("http://localhost/bitable/base-1?table=tbl-1")
            .bearer_auth("0123456789abcdef")
            .send(&test_service())
            .await;
        assert_eq!(response.status_code, Some(StatusCode::OK));
        let body = response
            .take_json::<serde_json::Value>()
            .await
            .expect("json response");
        assert!(body["data"].as_str().is_some_and(|value| !value.is_empty()));
    }

    #[tokio::test]
    async fn accepts_noencrypt_token_and_returns_plaintext_data() {
        let mut response = TestClient::get("http://localhost/bitable/base-1?table=tbl-1")
            .bearer_auth("fedcba9876543210")
            .send(&test_service())
            .await;
        assert_eq!(response.status_code, Some(StatusCode::OK));
        let body = response
            .take_json::<serde_json::Value>()
            .await
            .expect("json response");
        assert_eq!(
            body["data"],
            json!([{"app_token": "base-1", "table_id": "tbl-1"}])
        );
    }

    #[tokio::test]
    async fn accepts_noencrypt_token_from_auth_header() {
        let mut response = TestClient::get("http://localhost/bitable/base-1?table=tbl-1")
            .add_header("auth", "fedcba9876543210", true)
            .send(&test_service())
            .await;
        assert_eq!(response.status_code, Some(StatusCode::OK));
        let body = response
            .take_json::<serde_json::Value>()
            .await
            .expect("json response");
        assert!(body["data"].is_array());
    }

    #[tokio::test]
    async fn requires_table_query_parameter() {
        let response = TestClient::get("http://localhost/bitable/base-1")
            .add_header("auth", "0123456789abcdef", true)
            .send(&test_service())
            .await;
        assert_eq!(response.status_code, Some(StatusCode::BAD_REQUEST));
    }

    #[tokio::test]
    async fn allows_cross_origin_preflight() {
        let response = TestClient::options("http://localhost/bitable/base-1?table=tbl-1")
            .add_header("origin", "https://any.example", true)
            .add_header("access-control-request-method", "GET", true)
            .send(&test_service())
            .await;
        assert_eq!(response.status_code, Some(StatusCode::NO_CONTENT));
        assert_eq!(
            response
                .headers()
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some("*")
        );
    }
}
