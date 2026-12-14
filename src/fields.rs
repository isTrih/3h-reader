use crate::error::ApiError;
use serde_json::{Map, Value};

type Fields = Map<String, Value>;

pub fn expand(fields: Fields) -> Result<Value, ApiError> {
    if fields.is_empty() {
        return Err(ApiError::BadRequest("请提供非空记录".into()));
    }
    let mut result = Fields::new();
    append("", fields, &mut result)?;
    Ok(Value::Object(result))
}

fn append(prefix: &str, fields: Fields, result: &mut Fields) -> Result<(), ApiError> {
    for (name, value) in fields {
        if name.trim().is_empty() || name.contains(['<', '>']) {
            return Err(ApiError::BadRequest("字段名不能为空或包含尖括号".into()));
        }
        // 只在顶层兼容序列化的字典，子字段中的 JSON 文本保持原样。
        let value = match &value {
            Value::String(s) if prefix.is_empty() && s.trim_start().starts_with('{') => {
                serde_json::from_str::<Fields>(s)
                    .map(Value::Object)
                    .unwrap_or(value)
            }
            _ => value,
        };
        match value {
            Value::Object(children) => {
                let path = format!("{prefix}<{name}>");
                if children.is_empty() {
                    result.insert(path, Value::String("{}".into()));
                } else {
                    append(&path, children, result)?;
                }
            }
            other => {
                let cell = match other {
                    Value::String(_) | Value::Number(_) => other,
                    _ => Value::String(other.to_string()),
                };
                result.insert(format!("{prefix}{name}"), cell);
            }
        }
    }
    Ok(())
}

// 只合并没有歧义的分组，保留历史表中同名普通列和展开列。
pub fn restore(fields: Fields) -> Value {
    let mut result = Fields::new();
    let mut groups = std::collections::BTreeMap::<&str, Fields>::new();
    for (name, value) in &fields {
        if let Some((parent, child)) = name.strip_prefix('<').and_then(|s| s.split_once('>'))
            && !parent.is_empty()
            && !parent.contains('<')
            && !fields.contains_key(parent)
            && (child.is_empty() && value == "{}"
                || !child.is_empty() && !fields.contains_key(&format!("<{parent}>")))
            && name.matches('<').count() <= 128
        {
            let children = groups.entry(parent).or_default();
            if !child.is_empty() {
                children.insert(child.to_owned(), value.clone());
            }
        } else {
            result.insert(name.clone(), value.clone());
        }
    }
    for (parent, children) in groups {
        result.insert(parent.to_owned(), restore(children));
    }
    Value::Object(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn roundtrip() {
        let input =
            json!({"dict":r#"{"a":"x","子":{"数":2}}"#,"空":{},"列表":[1,2],"布尔":true,"无":null});
        let flat = expand(input.as_object().unwrap().clone()).unwrap();
        assert_eq!(
            flat,
            json!({"<dict>a":"x","<dict><子>数":2,"<空>":"{}","列表":"[1,2]","布尔":"true","无":"null"})
        );
        assert_eq!(
            restore(flat.as_object().unwrap().clone()),
            json!({"dict":{"a":"x","子":{"数":2}},"空":{},"列表":"[1,2]","布尔":"true","无":"null"})
        );
    }

    #[test]
    fn preserves_conflicts_and_rejects_reserved_names() {
        let input = json!({"dict":"old","<dict>a":"new"});
        assert_eq!(restore(input.as_object().unwrap().clone()), input);
        assert!(expand(input.as_object().unwrap().clone()).is_err());
    }
}
