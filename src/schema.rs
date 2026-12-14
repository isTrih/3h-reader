use crate::{ApiError, AppState, CacheKey};
use std::collections::HashMap;

const TEXT: i32 = 1;
const NUMBER: i32 = 2;
const SINGLE_SELECT: i32 = 3;
const DATETIME: i32 = 5;

fn accepts_single_select(name: &str) -> bool {
    matches!(name, "项目" | "已查询" | "已确认")
}
pub const STATUS: &[(&str, i32)] = &[
    ("期次", TEXT),
    ("项目", TEXT),
    ("UID", TEXT),
    ("已查询", TEXT),
    ("已确认", TEXT),
];
pub const LOG: &[(&str, i32)] = &[
    ("时间", DATETIME),
    ("期次", TEXT),
    ("IP地址", TEXT),
    ("查询KEY", TEXT),
    ("项目", TEXT),
];

pub fn is_status(fields: &HashMap<String, i32>) -> bool {
    STATUS.iter().all(|(name, _)| fields.contains_key(*name))
}

// 调用方已校验白名单和输入，并持有子表锁。只使用服务端定义的固定列。
pub async fn ensure(
    state: &AppState,
    key: &CacheKey,
    required: &[(&str, i32)],
) -> Result<(), ApiError> {
    let (app, table) = (&key.app_token, &key.table_id);
    let fields = state
        .reader
        .list_fields(app, table)
        .await
        .map_err(ApiError::Upstream)?;
    let compatible = |name: &str, expected: i32, actual: i32| {
        expected == actual
            || (expected == DATETIME && actual == NUMBER)
            || (accepts_single_select(name) && actual == SINGLE_SELECT)
    };
    // 先检查全部同名列，类型冲突时不修改原表。
    for &(name, kind) in required {
        if let Some(&actual) = fields.get(name)
            && !compatible(name, kind, actual)
        {
            let expected = if kind == DATETIME {
                "日期或数字"
            } else if accepts_single_select(name) {
                "文本或单选"
            } else {
                "文本"
            };
            return Err(ApiError::BadRequest(format!(
                "字段「{name}」应为{expected}列，当前飞书类型为 {actual}"
            )));
        }
    }
    let mut changed = false;
    for &(name, kind) in required {
        if fields.contains_key(name) {
            continue;
        }
        if let Err(err) = state.reader.create_field(app, table, name, kind).await {
            // 其他实例可能已抢先建列，重新核对后才可继续。
            let current = state
                .reader
                .list_fields(app, table)
                .await
                .map_err(ApiError::Upstream)?;
            if !current
                .get(name)
                .is_some_and(|&actual| compatible(name, kind, actual))
            {
                return Err(ApiError::Upstream(err));
            }
        }
        if !changed {
            state
                .cache
                .invalidate_tables(app, std::slice::from_ref(table))
                .await;
            changed = true;
        }
    }
    Ok(())
}
