use std::sync::Arc;

use async_trait::async_trait;
use open_lark::Client;

#[async_trait]
pub trait BitableReader: Send + Sync {
    async fn list_fields(
        &self,
        _app: &str,
        _table: &str,
    ) -> Result<std::collections::HashMap<String, i32>, String> {
        Err("无法列出表字段".into())
    }
    async fn create_field(
        &self,
        _app: &str,
        _table: &str,
        _name: &str,
        _kind: i32,
    ) -> Result<(), String> {
        Err("无法创建表字段".into())
    }
    async fn latest_log_time(
        &self,
        _app: &str,
        _table: &str,
        _identity: &[(&str, &str)],
    ) -> Result<Option<u64>, String> {
        Err("日志查重未启用".into())
    }
    async fn find_status(
        &self,
        _app: &str,
        _table: &str,
        _project: &str,
        _period: &str,
        _uid: &str,
    ) -> Result<Option<crate::status::Row>, String> {
        Err("查询未启用".into())
    }
    async fn update_status(
        &self,
        _app: &str,
        _table: &str,
        _record: &str,
        _fields: serde_json::Value,
    ) -> Result<(), String> {
        Err("更新未启用".into())
    }
    async fn create_record(
        &self,
        app_token: &str,
        table_id: &str,
        fields: serde_json::Value,
    ) -> Result<String, String>;
    async fn read_all(&self, app_token: &str, table_id: &str) -> Result<serde_json::Value, String>;

    async fn resolve_app_token(&self, token: &str) -> Result<String, String> {
        Ok(token.to_owned())
    }

    async fn ensure_bitable_subscription(&self, _app_token: &str) -> Result<(), String> {
        Ok(())
    }
}

pub struct OpenLarkReader {
    client: Arc<Client>,
}

impl OpenLarkReader {
    pub fn new(client: Arc<Client>) -> Self {
        Self { client }
    }
}

// 飞书可能省略 is_hidden 等展示属性，列表和新增接口都只解析必要的数据。
#[derive(Debug, serde::Deserialize)]
struct FieldPage {
    has_more: bool,
    page_token: Option<String>,
    items: Vec<Field>,
}

#[derive(Debug, serde::Deserialize)]
struct Field {
    field_name: String,
    #[serde(rename = "type")]
    field_type: i32,
}

#[derive(Debug, serde::Deserialize)]
struct CreatedField {
    field: Field,
}

impl open_lark::prelude::ApiResponseTrait for FieldPage {}
impl open_lark::prelude::ApiResponseTrait for CreatedField {}

#[async_trait]
impl BitableReader for OpenLarkReader {
    async fn list_fields(
        &self,
        app: &str,
        table: &str,
    ) -> Result<std::collections::HashMap<String, i32>, String> {
        use open_lark::{docs::common::BitableApiV1, prelude::Transport};
        let mut fields = std::collections::HashMap::new();
        let mut seen = std::collections::HashSet::new();
        let mut cursor: Option<String> = None;
        loop {
            let mut request = BitableApiV1::FieldList(app.into(), table.into())
                .to_request::<FieldPage>()
                .query("page_size", "100");
            if let Some(token) = cursor {
                request = request.query("page_token", token);
            }
            let page = Transport::<FieldPage>::request_typed(
                request,
                self.client.docs.config(),
                None,
                "列出字段",
            )
            .await
            .map_err(|e| e.to_string())?;
            fields.extend(page.items.into_iter().map(|f| (f.field_name, f.field_type)));
            if !page.has_more {
                return Ok(fields);
            }
            let next = page
                .page_token
                .filter(|s| !s.is_empty() && seen.insert(s.clone()))
                .ok_or("飞书字段列表分页标记缺失或重复")?;
            cursor = Some(next);
        }
    }

    async fn create_field(
        &self,
        app: &str,
        table: &str,
        name: &str,
        kind: i32,
    ) -> Result<(), String> {
        use open_lark::{docs::common::BitableApiV1, prelude::Transport};
        let body = serde_json::json!({"field_name":name,"type":kind});
        let request = BitableApiV1::FieldCreate(app.into(), table.into())
            .to_request::<CreatedField>()
            .body(body.to_string().into_bytes());
        let created = Transport::<CreatedField>::request_typed(
            request,
            self.client.docs.config(),
            None,
            "新增字段",
        )
        .await
        .map_err(|e| format!("创建字段 {name} 失败: {e}"))?
        .field;
        if created.field_name != name || created.field_type != kind {
            return Err(format!("飞书创建的字段与预期不符: {name}"));
        }
        Ok(())
    }
    async fn latest_log_time(
        &self,
        app: &str,
        table: &str,
        identity: &[(&str, &str)],
    ) -> Result<Option<u64>, String> {
        use open_lark::docs::base::bitable::v1::app::table::record::{
            FilterCondition, FilterInfo, SearchRecordRequest, SortCondition,
        };
        let filter = FilterInfo {
            conjunction: Some("and".into()),
            conditions: Some(
                identity
                    .iter()
                    .map(|&(name, value)| FilterCondition {
                        field_name: name.into(),
                        operator: "is".into(),
                        value: Some(vec![value.into()]),
                    })
                    .collect(),
            ),
        };
        let page = SearchRecordRequest::new(self.client.docs.config().clone())
            .app_token(app.into())
            .table_id(table.into())
            .field_names(
                crate::schema::LOG
                    .iter()
                    .map(|(name, _)| (*name).to_owned())
                    .collect(),
            )
            .filter(filter)
            .sort(vec![SortCondition {
                field_name: Some("时间".into()),
                desc: Some(true),
            }])
            .page_size(1)
            .execute()
            .await
            .map_err(|error| error.to_string())?;
        let Some(record) = page.items.first() else {
            return Ok(None);
        };
        let fields = flatten_field_value(&record.fields);
        if !identity
            .iter()
            .all(|&(name, value)| fields[name].as_str() == Some(value))
        {
            return Err("查询日志匹配字段不一致".into());
        }
        let time = &fields["时间"];
        let timestamp = time
            .as_u64()
            .or_else(|| time.as_str()?.parse().ok())
            .or_else(|| {
                time.as_f64()
                    .filter(|n| *n >= 0.0 && n.fract() == 0.0)
                    .map(|n| n as u64)
            })
            .ok_or("查询日志缺少有效时间戳")?;
        Ok(Some(timestamp))
    }

    async fn find_status(
        &self,
        app: &str,
        table: &str,
        project: &str,
        period: &str,
        uid: &str,
    ) -> Result<Option<crate::status::Row>, String> {
        use open_lark::docs::base::bitable::v1::app::table::record::{
            FilterCondition, FilterInfo, SearchRecordRequest,
        };
        let identity = [("期次", period), ("项目", project), ("UID", uid)];
        let filter = FilterInfo {
            conjunction: Some("and".into()),
            conditions: Some(
                identity
                    .iter()
                    .map(|(name, value)| FilterCondition {
                        field_name: name.to_string(),
                        operator: "is".into(),
                        value: Some(vec![value.to_string()]),
                    })
                    .collect(),
            ),
        };
        let mut page = SearchRecordRequest::new(self.client.docs.config().clone())
            .app_token(app.into())
            .table_id(table.into())
            .filter(filter)
            .field_names(
                crate::schema::STATUS
                    .iter()
                    .map(|(name, _)| (*name).to_owned())
                    .collect(),
            )
            .automatic_fields(true)
            .page_size(2)
            .execute()
            .await
            .map_err(|e| e.to_string())?;
        if page.has_more || page.items.len() > 1 {
            return Err("确认表匹配到重复记录".into());
        }
        let Some(record) = page.items.pop() else {
            return Ok(None);
        };
        let fields = flatten_field_value(&record.fields);
        if identity
            .iter()
            .any(|(name, value)| fields[*name].as_str() != Some(*value))
        {
            return Err("确认表记录标识不一致".into());
        }
        Ok(Some(crate::status::Row {
            id: record.record_id,
            daily_queries: query_count(&fields["日常查询"])?,
            data_queries: query_count(&fields["数据已查询"])?,
            bonus_queries: query_count(&fields["奖金已查询"])?,
            data_confirmed: fields["数据确认"] == "是",
            bonus_confirmed: fields["奖金确认"] == "是",
            modified: record.last_modified_time,
        }))
    }

    async fn update_status(
        &self,
        app: &str,
        table: &str,
        record: &str,
        fields: serde_json::Value,
    ) -> Result<(), String> {
        use open_lark::docs::base::bitable::v1::app::table::record::UpdateRecordRequest;
        UpdateRecordRequest::new(self.client.docs.config().clone())
            .app_token(app.into())
            .table_id(table.into())
            .record_id(record.into())
            .fields(fields)
            .execute()
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    async fn create_record(
        &self,
        app_token: &str,
        table_id: &str,
        fields: serde_json::Value,
    ) -> Result<String, String> {
        use open_lark::docs::base::bitable::v1::app::table::record::CreateRecordRequest;
        CreateRecordRequest::new(self.client.docs.config().clone())
            .app_token(app_token.to_owned())
            .table_id(table_id.to_owned())
            .fields(fields)
            .execute()
            .await
            .map(|response| response.record.record_id)
            .map_err(|error| error.to_string())
    }

    async fn read_all(&self, app_token: &str, table_id: &str) -> Result<serde_json::Value, String> {
        let records = self
            .client
            .docs
            .search_bitable_records_all(app_token, table_id)
            .await
            .map_err(|error| error.to_string())?;
        serde_json::to_value(records)
            .map(flatten_records)
            .map_err(|error| error.to_string())
    }

    async fn resolve_app_token(&self, token: &str) -> Result<String, String> {
        use open_lark::docs::base::bitable::v1::app::GetAppRequest;
        let response = GetAppRequest::new(self.client.docs.config().clone())
            .app_token(token)
            .execute()
            .await
            .map_err(|error| format!("解析多维表格标识失败: {error}"))?;
        if response.app.app_token.is_empty() {
            return Err("多维表格详情缺少 app_token".into());
        }
        Ok(response.app.app_token)
    }

    async fn ensure_bitable_subscription(&self, app_token: &str) -> Result<(), String> {
        use open_lark::docs::ccm::drive::v1::file::{GetSubscribeRequest, SubscribeFileRequest};

        let config = self.client.docs.config().clone();
        match GetSubscribeRequest::new(config.clone(), app_token, "bitable")
            .execute()
            .await
        {
            Ok(status) if status.is_subscribe => return Ok(()),
            Ok(_) => {}
            Err(error) if error.to_string().contains("1069605") => {}
            Err(error) => return Err(format!("查询订阅状态失败: {error}")),
        }
        SubscribeFileRequest::new(config, app_token, "bitable")
            .execute()
            .await
            .map_err(|error| format!("创建订阅失败: {error}"))?;
        tracing::info!("已创建飞书多维表格事件订阅");
        Ok(())
    }
}

fn query_count(value: &serde_json::Value) -> Result<u64, String> {
    if value.is_null() || value.as_str() == Some("") {
        return Ok(0);
    }
    value
        .as_f64()
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|n| *n >= 0.0 && *n < 9_007_199_254_740_991.0 && n.fract() == 0.0)
        .map(|n| n as u64)
        .ok_or_else(|| "查询次数必须是非负整数".to_owned())
}

fn flatten_records(records: serde_json::Value) -> serde_json::Value {
    let serde_json::Value::Array(records) = records else {
        return records;
    };
    serde_json::Value::Array(
        records
            .into_iter()
            .map(|record| {
                let serde_json::Value::Object(record) = record else {
                    return record;
                };
                let Some(serde_json::Value::Object(fields)) = record.get("fields") else {
                    return serde_json::Value::Object(record);
                };
                crate::fields::restore(
                    fields
                        .iter()
                        .map(|(name, value)| (name.clone(), flatten_field_value(value)))
                        .collect(),
                )
            })
            .collect(),
    )
}

fn flatten_field_value(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Array(values)
            if values.iter().all(|item| {
                item.as_object()
                    .is_some_and(|object| object.contains_key("text"))
            }) =>
        {
            let values: Vec<_> = values
                .iter()
                .filter_map(|item| item.get("text").cloned())
                .collect();
            if values.len() == 1 {
                values.into_iter().next().unwrap()
            } else {
                serde_json::Value::Array(values)
            }
        }
        serde_json::Value::Array(values) => {
            serde_json::Value::Array(values.iter().map(flatten_field_value).collect())
        }
        serde_json::Value::Object(object) if object.contains_key("text") => object
            .get("text")
            .cloned()
            .unwrap_or(serde_json::Value::Null),
        serde_json::Value::Object(object) => serde_json::Value::Object(
            object
                .iter()
                .map(|(key, value)| (key.clone(), flatten_field_value(value)))
                .collect(),
        ),
        _ => value.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_accept_blank_and_integer_cells_and_reject_corrupt_values() {
        use serde_json::json;
        for (v, expected) in [(json!(null), 0), (json!(3.0), 3), (json!("12"), 12)] {
            assert_eq!(query_count(&v).unwrap(), expected);
        }
        for v in [json!(-1), json!(1.2), json!("是")] {
            assert!(query_count(&v).is_err());
        }
    }

    #[test]
    fn field_responses_tolerate_missing_visibility() {
        use serde_json::json;
        let field = json!({"field_name":"UID","type":1});
        let page: FieldPage =
            serde_json::from_value(json!({"has_more":false,"items":[field]})).unwrap();
        assert_eq!(page.items[0].field_name, "UID");
        let created: CreatedField = serde_json::from_value(json!({"field":field})).unwrap();
        assert_eq!(created.field.field_type, 1);
        for invalid in [json!({"type":1}), json!({"field_name":"UID"})] {
            assert!(serde_json::from_value::<Field>(invalid).is_err());
        }
    }

    #[test]
    fn restores_nested_fields_after_unwrapping_feishu_text() {
        let input = serde_json::json!([{"fields": {
            "<dict>a": [{"text":"x","type":"text"}],
            "<dict><统计>点赞": 12
        }}]);
        assert_eq!(
            flatten_records(input),
            serde_json::json!([{"dict":{"a":"x","统计":{"点赞":12}}}])
        );
    }

    #[test]
    fn flattens_fields_and_text_wrappers() {
        let input = serde_json::json!([{"fields": {
            "视频ID": [{"text": "767", "type": "text"}],
            "标签": [{"text": "a", "type": "text"}, {"text": "b", "type": "text"}]
        }}]);
        assert_eq!(
            flatten_records(input),
            serde_json::json!([{"视频ID":"767", "标签":["a", "b"]}])
        );
    }
}
