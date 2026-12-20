//! Saved servers (`servers` flag): the servers the TUI stays connected to besides the one it runs on, in TUI storage.
//! The record and its rules are desktop's (`opencode-servers/src/registry.rs`, `opencode-kit/src/servers/key.rs`).

use serde_json::{Value, json};

use crate::storage::{Error, Storage};

/// The TUI storage key of the list: `{ "list": [record, ...] }`.
const KEY: &str = "servers";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Saved {
    /// Normalized, see [`normalize`].
    pub url: String,
    pub password: Option<String>,
}

/// `normalizeServerUrl`: trimmed, `http://` when it names no scheme (http/https compared case-insensitively and
/// written lower case), without trailing `/`. None when empty.
pub fn normalize(url: &str) -> Option<String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = match trimmed.split_once("://") {
        Some((scheme, rest)) if scheme.eq_ignore_ascii_case("https") => format!("https://{rest}"),
        Some((scheme, rest)) if scheme.eq_ignore_ascii_case("http") => format!("http://{rest}"),
        _ => format!("http://{trimmed}"),
    };
    Some(normalized.trim_end_matches('/').to_owned())
}

/// A normalized URL as a label shows it: without its scheme.
pub fn address(url: &str) -> &str {
    url.strip_prefix("https://").or_else(|| url.strip_prefix("http://")).unwrap_or(url)
}

/// The saved servers in order. A record that does not parse is skipped.
pub fn list(storage: &Storage) -> Vec<Saved> {
    let Ok(value) = storage.load(KEY, &json!({ "list": [] })) else { return Vec::new() };
    let Some(records) = value["list"].as_array() else { return Vec::new() };
    records.iter().filter_map(parse).collect()
}

/// Adds `url` with `password` at the end of the list, or, when it is saved already, sets the saved password when it
/// differs. Every other record and field in the file stays as it is.
pub fn remember(storage: &Storage, url: &str, password: Option<&str>) -> Result<(), Error> {
    let Some(url) = normalize(url) else { return Ok(()) };
    storage.update(KEY, &json!({ "list": [] }), |value| {
        if !value.is_object() {
            *value = json!({});
        }
        let mut records = match value["list"].take() {
            Value::Array(records) => records,
            _ => Vec::new(),
        };
        match records.iter().position(|record| parse(record).is_some_and(|saved| saved.url == url)) {
            None => records.push(saved_json(&url, password)),
            Some(index) => {
                let stored = parse(&records[index]).and_then(|saved| saved.password);
                if let Some(password) = password.filter(|&password| stored.as_deref() != Some(password)) {
                    records[index]["http"]["password"] = json!(password);
                }
            }
        }
        value["list"] = Value::Array(records);
    })?;
    Ok(())
}

/// One record as `list` reads it: `{ http: { url, password? } }`, the shape desktop writes.
fn parse(record: &Value) -> Option<Saved> {
    let http = record.get("http")?;
    Some(Saved { url: normalize(http["url"].as_str()?)?, password: http["password"].as_str().map(str::to_owned) })
}

/// The record `remember` writes, shaped as desktop's `saved_http_json`.
fn saved_json(url: &str, password: Option<&str>) -> Value {
    let mut http = json!({ "url": url });
    if let Some(password) = password {
        http["password"] = json!(password);
    }
    json!({ "type": "http", "http": http })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn normalize_trims_defaults_the_scheme_and_drops_trailing_slashes() {
        assert_eq!(normalize("  Example.com:4096/ ").as_deref(), Some("http://Example.com:4096"));
        assert_eq!(normalize("HTTPS://h/").as_deref(), Some("https://h"));
        assert_eq!(normalize("http://h//").as_deref(), Some("http://h"));
        assert_eq!(normalize(""), None);
    }

    #[test]
    fn list_reads_nested_records_and_skips_one_that_does_not_parse() {
        let state = opencode_util::temp::tempdir().unwrap();
        let storage = Storage::new(state.path(), "test").unwrap();
        fs::write(
            storage.file(KEY).unwrap(),
            r#"{"list":[{"type":"http","http":{"url":"h1:1"}},{"type":"http","http":{"url":"h2:1","password":"p"}},{"type":"http","http":{"url":"https://H3:2/","password":""}},{"type":"http","http":{"url":""}}]}"#,
        )
        .unwrap();
        assert_eq!(
            list(&storage),
            [
                Saved { url: "http://h1:1".into(), password: None },
                Saved { url: "http://h2:1".into(), password: Some("p".into()) },
                Saved { url: "https://H3:2".into(), password: Some(String::new()) },
            ]
        );
    }

    #[test]
    fn remember_adds_once_and_only_changes_the_password() {
        let state = opencode_util::temp::tempdir().unwrap();
        let storage = Storage::new(state.path(), "test").unwrap();
        remember(&storage, "h:1", Some("pw")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(storage.file(KEY).unwrap()).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let added = storage.load(KEY, &json!({})).unwrap();
        assert_eq!(added, json!({ "list": [{ "type": "http", "http": { "url": "http://h:1", "password": "pw" } }] }));

        remember(&storage, "h:1/", Some("pw")).unwrap();
        assert_eq!(storage.load(KEY, &json!({})).unwrap(), added);

        fs::write(
            storage.file(KEY).unwrap(),
            r#"{"list":[{"type":"http","label":"x","http":{"url":"http://h:1","username":"u","password":"old"}},"http://h2:2"],"other":1}"#,
        )
        .unwrap();
        remember(&storage, "h:1/", Some("new")).unwrap();
        assert_eq!(
            storage.load(KEY, &json!({})).unwrap(),
            json!({
                "list": [
                    { "type": "http", "label": "x", "http": { "url": "http://h:1", "username": "u", "password": "new" } },
                    "http://h2:2"
                ],
                "other": 1
            })
        );
    }
}
