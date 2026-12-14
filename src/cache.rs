use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use tokio::sync::{Mutex, RwLock, RwLockReadGuard};
use tokio::time::{Duration, Instant};

type RetryGate = Arc<Mutex<Option<Instant>>>;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct CacheKey {
    pub app_token: String,
    pub table_id: String,
}

impl CacheKey {
    pub fn new(app_token: impl Into<String>, table_id: impl Into<String>) -> Self {
        Self {
            app_token: app_token.into(),
            table_id: table_id.into(),
        }
    }
}

type StatusRows =
    HashMap<(CacheKey, String, String, String), (std::time::Instant, crate::status::Row)>;

#[derive(Default)]
pub struct BitableCache {
    pub(crate) status_rows: Mutex<StatusRows>,
    values: RwLock<HashMap<CacheKey, Arc<serde_json::Value>>>,
    key_locks: Mutex<HashMap<CacheKey, Arc<Mutex<()>>>>,
    subscriptions: RwLock<HashMap<String, HashSet<String>>>,
    subscription_locks: Mutex<HashMap<String, RetryGate>>,
    aliases: RwLock<HashMap<String, String>>,
    invalidation_barrier: RwLock<()>,
}

impl BitableCache {
    pub async fn get(&self, key: &CacheKey) -> Option<Arc<serde_json::Value>> {
        self.values.read().await.get(key).cloned()
    }

    pub async fn insert(&self, key: CacheKey, value: serde_json::Value) -> Arc<serde_json::Value> {
        let value = Arc::new(value);
        self.values.write().await.insert(key, value.clone());
        value
    }

    pub async fn key_lock(&self, key: &CacheKey) -> Arc<Mutex<()>> {
        let mut locks = self.key_locks.lock().await;
        locks
            .entry(key.clone())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    async fn gate(&self, token: &str) -> RetryGate {
        self.subscription_locks
            .lock()
            .await
            .entry(token.to_owned())
            .or_default()
            .clone()
    }

    pub(crate) async fn resolve_token<F, Fut>(
        &self,
        token: &str,
        resolve: F,
    ) -> Result<String, String>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<String, String>>,
    {
        if let Some(real) = self.aliases.read().await.get(token) {
            return Ok(real.clone());
        }
        let gate = self.gate(token).await;
        let mut retry = gate.lock().await;
        if let Some(real) = self.aliases.read().await.get(token) {
            return Ok(real.clone());
        }
        let real = attempt(&mut retry, resolve).await?;
        let mut aliases = self.aliases.write().await;
        aliases.insert(token.to_owned(), real.clone());
        aliases.insert(real.clone(), real.clone());
        Ok(real)
    }

    pub(crate) async fn related_tokens(&self, token: &str) -> HashSet<String> {
        let aliases = self.aliases.read().await;
        let real = aliases.get(token).map_or(token, String::as_str);
        let mut tokens = HashSet::from([real.to_owned()]);
        tokens.extend(
            aliases
                .iter()
                .filter(|(_, value)| *value == real)
                .map(|(key, _)| key.clone()),
        );
        tokens
    }

    pub async fn ensure_subscription<F, Fut>(
        &self,
        app_token: &str,
        table_id: &str,
        subscribe: F,
    ) -> Result<(), String>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<(), String>>,
    {
        if self
            .subscriptions
            .read()
            .await
            .get(app_token)
            .is_some_and(|tables| tables.contains(table_id))
        {
            return Ok(());
        }

        let gate = self.gate(app_token).await;
        let mut retry = gate.lock().await;
        if !self.subscriptions.read().await.contains_key(app_token) {
            attempt(&mut retry, subscribe).await?;
        }

        self.subscriptions
            .write()
            .await
            .entry(app_token.to_owned())
            .or_default()
            .insert(table_id.to_owned());
        Ok(())
    }

    #[cfg(test)]
    pub(crate) async fn subscription_tables(&self, app_token: &str) -> HashSet<String> {
        self.subscriptions
            .read()
            .await
            .get(app_token)
            .cloned()
            .unwrap_or_default()
    }

    /// 首次装载与缓存写入期间持有读屏障，保证失效操作不会被旧请求越过。
    pub async fn read_transaction(&self) -> RwLockReadGuard<'_, ()> {
        self.invalidation_barrier.read().await
    }

    pub async fn invalidate_tables(&self, app_token: &str, table_ids: &[String]) -> usize {
        let _barrier = self.invalidation_barrier.write().await;
        let tokens = self.related_tokens(app_token).await;
        self.status_rows.lock().await.retain(|(key, _, _, _), _| {
            !tokens.contains(&key.app_token) || !table_ids.contains(&key.table_id)
        });
        let mut values = self.values.write().await;
        let before = values.len();
        values.retain(|key, _| {
            !tokens.contains(&key.app_token) || !table_ids.contains(&key.table_id)
        });
        before - values.len()
    }

    pub async fn invalidate_bitable(&self, app_token: &str) -> usize {
        let _barrier = self.invalidation_barrier.write().await;
        let tokens = self.related_tokens(app_token).await;
        self.status_rows
            .lock()
            .await
            .retain(|(key, _, _, _), _| !tokens.contains(&key.app_token));
        let mut values = self.values.write().await;
        let before = values.len();
        values.retain(|key, _| !tokens.contains(&key.app_token));
        before - values.len()
    }

    pub async fn invalidate_all(&self) -> usize {
        let _barrier = self.invalidation_barrier.write().await;
        self.status_rows.lock().await.clear();
        let mut values = self.values.write().await;
        let count = values.len();
        values.clear();
        count
    }

    #[cfg(test)]
    pub(crate) async fn len(&self) -> usize {
        self.values.read().await.len()
    }

    #[cfg(test)]
    pub(crate) async fn is_empty(&self) -> bool {
        self.values.read().await.is_empty()
    }
}

async fn attempt<T, Fut: std::future::Future<Output = Result<T, String>>>(
    retry: &mut Option<Instant>,
    run: impl FnOnce() -> Fut,
) -> Result<T, String> {
    if retry.is_some_and(|time| time > Instant::now()) {
        return Err("订阅重试冷却中".into());
    }
    let result = run().await;
    *retry = result
        .is_err()
        .then(|| Instant::now() + Duration::from_secs(60));
    result
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[tokio::test]
    async fn invalidates_only_the_changed_table() {
        let cache = BitableCache::default();
        cache
            .insert(CacheKey::new("app-a", "table-1"), json!([1]))
            .await;
        cache
            .insert(CacheKey::new("app-a", "table-2"), json!([2]))
            .await;
        cache
            .insert(CacheKey::new("app-b", "table-1"), json!([3]))
            .await;

        let removed = cache
            .invalidate_tables("app-a", &["table-1".to_owned()])
            .await;

        assert_eq!(removed, 1);
        assert_eq!(cache.len().await, 2);
        assert!(
            cache
                .get(&CacheKey::new("app-a", "table-1"))
                .await
                .is_none()
        );
        assert!(
            cache
                .get(&CacheKey::new("app-a", "table-2"))
                .await
                .is_some()
        );
    }

    #[tokio::test]
    async fn invalidation_waits_for_an_in_flight_cache_commit() {
        let cache = Arc::new(BitableCache::default());
        let transaction = cache.read_transaction().await;
        cache
            .insert(CacheKey::new("app-a", "table-1"), json!(["stale"]))
            .await;

        let invalidator = {
            let cache = cache.clone();
            tokio::spawn(async move { cache.invalidate_all().await })
        };
        tokio::task::yield_now().await;
        assert!(!invalidator.is_finished());

        drop(transaction);
        assert_eq!(invalidator.await.expect("invalidation task"), 1);
        assert!(cache.is_empty().await);
    }

    #[tokio::test]
    async fn subscribes_each_bitable_once_and_tracks_tables() {
        let cache = BitableCache::default();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        for table in ["table-1", "table-2", "table-1"] {
            let calls = calls.clone();
            cache
                .ensure_subscription("base-1", table, move || async move {
                    calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(())
                })
                .await
                .expect("subscription");
        }
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(cache.subscription_tables("base-1").await.len(), 2);
    }

    #[tokio::test]
    async fn failed_subscription_retries_after_cooldown() {
        let cache = BitableCache::default();
        let result = cache
            .ensure_subscription("base-1", "table-1", || async {
                Err("API错误 1069604 response: document not found".to_owned())
            })
            .await;
        assert!(result.is_err());
        assert!(cache.subscription_tables("base-1").await.is_empty());
        assert!(
            cache
                .ensure_subscription("base-1", "table-1", || async {
                    panic!("冷却期间不应访问飞书")
                })
                .await
                .is_err()
        );
        *cache.gate("base-1").await.lock().await = Some(Instant::now());
        cache
            .ensure_subscription("base-1", "table-1", || async { Ok(()) })
            .await
            .unwrap();
        assert!(
            cache
                .subscription_tables("base-1")
                .await
                .contains("table-1")
        );
    }

    #[tokio::test]
    async fn aliases_share_document_invalidation() {
        let cache = BitableCache::default();
        for token in ["wiki", "other-wiki", "base"] {
            cache
                .resolve_token(token, || async { Ok("base".into()) })
                .await
                .unwrap();
            cache.insert(CacheKey::new(token, "table"), json!([])).await;
        }
        cache
            .insert(CacheKey::new("unrelated", "table"), json!([]))
            .await;
        assert_eq!(cache.invalidate_bitable("wiki").await, 3);
        assert_eq!(cache.len().await, 1);
    }
}
