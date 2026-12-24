use serde::{Deserialize, Deserializer, de::DeserializeOwned};
use serde_json::Value;

use celeste_core::ToolError;

pub fn decode<T: DeserializeOwned>(raw: &Value) -> Result<T, ToolError> {
    T::deserialize(raw).map_err(|err| ToolError::invalid(format!("{err} ({})", arrived(raw))))
}

fn arrived(raw: &Value) -> String {
    match raw.as_object() {
        Some(object) => {
            let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
            keys.sort_unstable();
            let keys = if keys.is_empty() {
                "none".to_string()
            } else {
                keys.join(", ")
            };
            format!(
                "{} bytes of arguments arrived with keys: {keys}",
                raw.to_string().len()
            )
        }
        None => "the arguments were not a JSON object".to_string(),
    }
}

pub fn lenient_opt_i64<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<i64>, D::Error> {
    let value = Option::<Value>::deserialize(deserializer)?;
    match value {
        None => Ok(None),
        Some(value) => integer(&value)
            .map(Some)
            .ok_or_else(|| serde::de::Error::custom(format!("expected an integer, got {value}"))),
    }
}

fn integer(value: &Value) -> Option<i64> {
    let whole = |float: f64| (float.fract() == 0.0).then_some(float as i64);
    match value {
        Value::Number(number) => number.as_i64().or_else(|| number.as_f64().and_then(whole)),
        Value::String(text) => text
            .trim()
            .parse::<i64>()
            .ok()
            .or_else(|| text.trim().parse::<f64>().ok().and_then(whole)),
        _ => None,
    }
}

pub fn lenient_opt_bool<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<bool>, D::Error> {
    let value = Option::<Value>::deserialize(deserializer)?;
    match value {
        None => Ok(None),
        Some(value) => boolean(&value).map(Some).ok_or_else(|| {
            serde::de::Error::custom(format!("expected true or false, got {value}"))
        }),
    }
}

fn boolean(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(value) => Some(*value),
        Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

pub fn lenient_opt_vec<'de, T: DeserializeOwned, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<T>>, D::Error> {
    let Some(value) = Option::<Value>::deserialize(deserializer)? else {
        return Ok(None);
    };
    let value = match value {
        Value::String(text) => {
            serde_json::from_str::<Value>(&text).map_err(serde::de::Error::custom)?
        }
        value => value,
    };
    serde_json::from_value(value)
        .map(Some)
        .map_err(serde::de::Error::custom)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[derive(Debug, Deserialize, PartialEq)]
    #[serde(deny_unknown_fields)]
    struct Args {
        path: String,
        #[serde(default, deserialize_with = "lenient_opt_i64")]
        offset: Option<i64>,
        #[serde(default, deserialize_with = "lenient_opt_bool")]
        replace_all: Option<bool>,
        #[serde(default, deserialize_with = "lenient_opt_vec")]
        edits: Option<Vec<String>>,
    }

    #[test]
    fn numbers_and_flags_may_arrive_as_text() {
        let args: Args = decode(&json!({
            "path": "a.rs",
            "offset": "50",
            "replace_all": "true",
            "edits": "[\"one\", \"two\"]",
        }))
        .unwrap();
        assert_eq!(
            args,
            Args {
                path: "a.rs".to_string(),
                offset: Some(50),
                replace_all: Some(true),
                edits: Some(vec!["one".to_string(), "two".to_string()]),
            }
        );

        let args: Args =
            decode(&json!({"path": "a.rs", "offset": 3.0, "replace_all": null})).unwrap();
        assert_eq!(args.offset, Some(3));
        assert_eq!(args.replace_all, None);
        assert_eq!(args.edits, None);

        let args: Args = decode(&json!({"path": "a.rs", "edits": null})).unwrap();
        assert_eq!(args.edits, None);
        assert!(decode::<Args>(&json!({"path": "a.rs", "edits": 5})).is_err());
    }

    #[test]
    fn a_missing_field_says_what_arrived_instead() {
        let error = decode::<Args>(&json!({"offset": 2, "edits": []})).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("missing field `path`"), "{message}");
        assert!(message.contains("keys: edits, offset"), "{message}");

        let error = decode::<Args>(&json!("a string")).unwrap_err();
        assert!(error.to_string().contains("not a JSON object"), "{error}");

        let error = decode::<Args>(&json!({"path": "a.rs", "offset": "many"})).unwrap_err();
        assert!(error.to_string().contains("expected an integer"), "{error}");
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use crate::Workspace;
    use celeste_core::{Tool, ToolContext, ToolError, ToolOutput};
    use serde_json::Value;

    pub struct Fixture<T> {
        _dir: tempfile::TempDir,
        workspace: Workspace,
        pub tool: T,
        pub ctx: ToolContext,
    }

    impl<T: Tool> Fixture<T> {
        pub fn new(make: fn(Workspace) -> T) -> Self {
            let dir = tempfile::tempdir_in(".").unwrap();
            let workspace = Workspace::new(dir.path()).unwrap();
            Self {
                _dir: dir,
                tool: make(workspace.clone()),
                workspace,
                ctx: ToolContext::default(),
            }
        }

        pub fn path(&self, path: &str) -> std::path::PathBuf {
            self.workspace.path().join(path)
        }

        pub fn write(&self, path: &str, text: &str) {
            self.workspace.write(path, text).unwrap();
        }

        pub fn read(&self, path: &str) -> String {
            self.workspace.read(path).unwrap()
        }

        pub async fn output(&self, args: Value) -> Result<ToolOutput, ToolError> {
            self.tool.execute(&args, &self.ctx).await
        }

        pub async fn run(&self, args: Value) -> Result<String, ToolError> {
            self.output(args).await.map(|out| out.text)
        }
    }
}
