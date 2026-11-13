//! Frontmatter properties for native front ends (`ffi.rs`): what the Svelte
//! UI does with the `yaml` package in `src/lib/utils/metadata.ts`, here with
//! serde_yaml. The Tauri build doesn't call these.
#![cfg_attr(not(feature = "ffi"), allow(dead_code))]

use serde_json::{json, Value};

/// Reads a verbatim `---` block into `{tags, fields: [[key, value]…], parseError}`,
/// like `parseFrontmatter` in `src/lib/utils/metadata.ts`: tags normalized
/// (trimmed, `#` dropped, deduped), other keys in file order.
pub fn parse(block: &str) -> Value {
    let inner: String = {
        let mut lines: Vec<&str> = block.lines().collect();
        if lines.first().is_some_and(|l| l.trim_end() == "---") {
            lines.remove(0);
        }
        if lines.last().is_some_and(|l| l.trim_end() == "---") {
            lines.pop();
        }
        lines.join("\n")
    };
    let failed = || json!({ "tags": [], "fields": [], "parseError": true });
    let parsed: serde_yaml::Value = match serde_yaml::from_str(&inner) {
        Ok(v) => v,
        Err(_) => return failed(),
    };
    let map = match parsed {
        serde_yaml::Value::Null => return json!({ "tags": [], "fields": [], "parseError": false }),
        serde_yaml::Value::Mapping(m) => m,
        _ => return failed(),
    };
    let mut tags: Vec<String> = Vec::new();
    let mut fields: Vec<Value> = Vec::new();
    for (k, v) in map {
        let key = match &k {
            serde_yaml::Value::String(s) => s.clone(),
            other => serde_yaml::to_string(other).unwrap_or_default().trim().to_string(),
        };
        if key == "tags" {
            let raw: Vec<String> = match &v {
                serde_yaml::Value::Sequence(items) => items
                    .iter()
                    .map(|t| match t {
                        serde_yaml::Value::String(s) => s.clone(),
                        other => serde_yaml::to_string(other).unwrap_or_default().trim().to_string(),
                    })
                    .collect(),
                serde_yaml::Value::String(s) => {
                    s.split(|c: char| c == ',' || c.is_whitespace()).map(str::to_string).collect()
                }
                serde_yaml::Value::Null => vec![],
                other => vec![serde_yaml::to_string(other).unwrap_or_default().trim().to_string()],
            };
            for t in raw {
                let t = t.trim().trim_start_matches('#').to_string();
                if !t.is_empty() && !tags.contains(&t) {
                    tags.push(t);
                }
            }
        } else {
            let value = serde_json::to_value(&v).unwrap_or(Value::Null);
            fields.push(json!([key, value]));
        }
    }
    json!({ "tags": tags, "fields": fields, "parseError": false })
}

/// Writes tags (as a flow list, first) and fields back into a full `---`
/// block, like `serializeFrontmatter`; `None` when there is nothing to write.
pub fn serialize(tags: Vec<String>, fields: Vec<(String, Value)>) -> Result<Option<String>, String> {
    if tags.is_empty() && fields.is_empty() {
        return Ok(None);
    }
    let scalar = |v: &serde_yaml::Value| serde_yaml::to_string(v).map(|s| s.trim_end().to_string());
    let mut out = String::from("---\n");
    if !tags.is_empty() {
        let items: Result<Vec<String>, _> =
            tags.iter().map(|t| scalar(&serde_yaml::Value::String(t.clone()))).collect();
        out += &format!("tags: [{}]\n", items.map_err(|e| e.to_string())?.join(", "));
    }
    if !fields.is_empty() {
        let mut map = serde_yaml::Mapping::new();
        for (k, v) in fields {
            let v: serde_yaml::Value = serde_json::from_value::<serde_yaml::Value>(v).map_err(|e| e.to_string())?;
            map.insert(serde_yaml::Value::String(k), v);
        }
        out += &serde_yaml::to_string(&map).map_err(|e| e.to_string())?;
    }
    out += "---\n";
    Ok(Some(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frontmatter_round_trip() {
        let parsed = parse("---\ntags: [a, \"#b\", a]\ntitle: Hi\ncount: 3\n---\n");
        assert_eq!(parsed["tags"], json!(["a", "b"]));
        assert_eq!(parsed["fields"], json!([["title", "Hi"], ["count", 3]]));
        let fields = vec![("title".to_string(), json!("Hi")), ("count".to_string(), json!(3))];
        let block = serialize(vec!["a".into(), "b c".into()], fields).unwrap().unwrap();
        assert_eq!(block, "---\ntags: [a, b c]\ntitle: Hi\ncount: 3\n---\n");
        assert_eq!(parse("---\n: [\n---\n")["parseError"], json!(true));
        assert_eq!(serialize(vec![], vec![]).unwrap(), None);
    }
}
