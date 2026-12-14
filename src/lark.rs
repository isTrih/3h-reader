use std::sync::Arc;

use async_trait::async_trait;
use open_lark::Client;

#[async_trait]
pub trait BitableReader: Send + Sync {
    async fn internet_readable(&self, app_token: &str) -> Result<bool, String>;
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

#[async_trait]
impl BitableReader for OpenLarkReader {
    async fn internet_readable(&self, app_token: &str) -> Result<bool, String> {
        use open_lark::docs::ccm::drive::v1::permission::public::GetPublicPermissionRequest;
        let permission = GetPublicPermissionRequest::new(
            self.client.docs.config().clone(),
            app_token,
            "bitable",
        )
        .execute()
        .await
        .map_err(|err| err.to_string())?
        .permission_public;
        classify_link(
            permission.external_access,
            permission.link_share_entity.as_deref(),
        )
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

fn classify_link(external: Option<bool>, link: Option<&str>) -> Result<bool, String> {
    match link {
        Some("anyone_readable" | "anyone_editable") if external == Some(true) => Ok(true),
        Some("closed" | "tenant_readable" | "tenant_editable") => Ok(false),
        _ => Err("无法确定飞书文档的互联网访问权限".into()),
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
    fn requires_explicit_public_access() {
        for link in ["anyone_readable", "anyone_editable"] {
            assert!(classify_link(Some(true), Some(link)).unwrap());
            assert!(classify_link(Some(false), Some(link)).is_err());
            assert!(classify_link(None, Some(link)).is_err());
        }
        for link in ["tenant_readable", "tenant_editable", "closed"] {
            assert!(!classify_link(Some(true), Some(link)).unwrap());
        }
        assert!(classify_link(Some(true), None).is_err());
        assert!(classify_link(Some(true), Some("unknown")).is_err());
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
