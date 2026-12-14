use std::sync::Arc;

use async_trait::async_trait;
use open_lark::Client;

#[async_trait]
pub trait BitableReader: Send + Sync {
    async fn is_status_table(&self, _app: &str, _table: &str) -> Result<bool, String> {
        Err("无法校验确认表结构".into())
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

// A dedicated confirmation table has exactly five editable text fields.
// Automatically maintained fields such as the primary serial number are allowed.
fn status_schema<'a>(fields: impl Iterator<Item = (&'a str, i32)>) -> bool {
    let mut required = std::collections::HashSet::from(["期次", "项目", "UID", "已查询", "已确认"]);
    for (name, kind) in fields {
        match kind {
            1 if required.remove(name) => {}
            1001..=1005 => {}
            _ => return false,
        }
    }
    required.is_empty()
}

// OpenLark 0.20 的 Field 强制要求 is_hidden，飞书列出字段时可能省略它。
#[derive(Debug, serde::Deserialize)]
struct StatusFieldPage {
    has_more: bool,
    items: Vec<StatusField>,
}

#[derive(Debug, serde::Deserialize)]
struct StatusField {
    field_name: String,
    #[serde(rename = "type")]
    field_type: i32,
}

impl open_lark::prelude::ApiResponseTrait for StatusFieldPage {}

impl StatusFieldPage {
    fn matches_schema(&self) -> bool {
        !self.has_more
            && status_schema(
                self.items
                    .iter()
                    .map(|field| (field.field_name.as_str(), field.field_type)),
            )
    }
}

#[async_trait]
impl BitableReader for OpenLarkReader {
    async fn is_status_table(&self, app: &str, table: &str) -> Result<bool, String> {
        use open_lark::{docs::common::BitableApiV1, prelude::Transport};
        let request = BitableApiV1::FieldList(app.into(), table.into())
            .to_request::<StatusFieldPage>()
            .query("page_size", "100");
        Transport::<StatusFieldPage>::request_typed(
            request,
            self.client.docs.config(),
            None,
            "校验确认表字段",
        )
        .await
        .map(|page| page.matches_schema())
        .map_err(|e| e.to_string())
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
            queried: fields["已查询"] == "是",
            confirmed: fields["已确认"] == "是",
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

    async fn ensure_bitable_subscription(&self, app_token: &str) -> Result<(), String> {
        use open_lark::docs::ccm::drive::v1::file::{GetSubscribeRequest, SubscribeFileRequest};

        let config = self.client.docs.config().clone();
        match GetSubscribeRequest::new(config.clone(), app_token, "bitable")
            .execute()
            .await
        {
            Ok(status) if status.is_subscribe => {}
            Ok(_) => {
                SubscribeFileRequest::new(config, app_token, "bitable")
                    .execute()
                    .await
                    .map_err(|error| error.to_string())?;
            }
            Err(error) if error.to_string().contains("1069605") => {
                SubscribeFileRequest::new(config, app_token, "bitable")
                    .execute()
                    .await
                    .map_err(|error| error.to_string())?;
            }
            Err(error) => return Err(error.to_string()),
        }
        Ok(())
    }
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
    fn status_fields_tolerate_omitted_visibility_but_require_complete_schema() {
        use serde_json::json;
        let mut data = json!({"has_more":false,"items":[
            {"field_name":"期次","type":1,"field_id":"fld1","is_primary":true},
            {"field_name":"项目","type":1,"is_hidden":false},
            {"field_name":"UID","type":1,"is_hidden":null},
            {"field_name":"已查询","type":1},
            {"field_name":"已确认","type":1}
        ]});
        let parse = |value| serde_json::from_value::<StatusFieldPage>(value);
        assert!(parse(data.clone()).unwrap().matches_schema());
        data["has_more"] = json!(true);
        assert!(!parse(data.clone()).unwrap().matches_schema());
        data["has_more"] = json!(false);
        data["items"][0]["type"] = json!(2);
        assert!(!parse(data.clone()).unwrap().matches_schema());
        for invalid in [json!({"type":1}), json!({"field_name":"期次"})] {
            data["items"][0] = invalid;
            assert!(parse(data.clone()).is_err());
        }
    }

    #[test]
    fn dedicated_status_table_only() {
        let fields = [
            ("编号", 1005),
            ("期次", 1),
            ("项目", 1),
            ("UID", 1),
            ("已查询", 1),
            ("已确认", 1),
        ];
        assert!(status_schema(fields.into_iter()));
        assert!(status_schema(
            fields.into_iter().chain([("修改时间", 1002)])
        ));
        assert!(!status_schema(fields.into_iter().take(5)));
        assert!(!status_schema(fields.into_iter().chain([("金额", 2)])));
        assert!(!status_schema(
            [("项目", 1), ("IP地址", 1), ("查询KEY", 1)].into_iter()
        ));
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
