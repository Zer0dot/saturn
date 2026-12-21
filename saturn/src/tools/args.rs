//! Accessors for a tool call's JSON arguments. Error text matches the wording
//! the tools already show the model.

use super::ToolError;
use serde_json::Value;

pub trait Args {
    /// A string argument; `Missing '<key>'` when absent or not a string.
    fn req_str(&self, key: &str) -> Result<&str, ToolError>;
    /// A non-empty string argument; `Missing or empty '<key>'` otherwise.
    fn nonempty_str(&self, key: &str) -> Result<&str, ToolError>;
    fn opt_str(&self, key: &str) -> Option<&str>;
    fn opt_bool(&self, key: &str) -> Option<bool>;
    fn bool_or(&self, key: &str, default: bool) -> bool;
    fn opt_i64(&self, key: &str) -> Option<i64>;
    fn opt_u64(&self, key: &str) -> Option<u64>;
    /// The string entries of an array argument; non-strings are skipped.
    fn str_list(&self, key: &str) -> Vec<String>;
}

impl Args for Value {
    fn req_str(&self, key: &str) -> Result<&str, ToolError> {
        self.opt_str(key)
            .ok_or_else(|| ToolError(format!("Missing '{key}'")))
    }

    fn nonempty_str(&self, key: &str) -> Result<&str, ToolError> {
        match self.opt_str(key) {
            Some(value) if !value.is_empty() => Ok(value),
            _ => Err(ToolError(format!("Missing or empty '{key}'"))),
        }
    }

    fn opt_str(&self, key: &str) -> Option<&str> {
        self.get(key).and_then(Value::as_str)
    }

    fn opt_bool(&self, key: &str) -> Option<bool> {
        self.get(key).and_then(Value::as_bool)
    }

    fn bool_or(&self, key: &str, default: bool) -> bool {
        self.opt_bool(key).unwrap_or(default)
    }

    fn opt_i64(&self, key: &str) -> Option<i64> {
        self.get(key).and_then(Value::as_i64)
    }

    fn opt_u64(&self, key: &str) -> Option<u64> {
        self.get(key).and_then(Value::as_u64)
    }

    fn str_list(&self, key: &str) -> Vec<String> {
        let Some(items) = self.get(key).and_then(Value::as_array) else {
            return Vec::new();
        };
        items
            .iter()
            .filter_map(|item| item.as_str().map(String::from))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::{Args, ToolError};
    use serde_json::json;

    #[test]
    fn required_strings_use_the_existing_wording() {
        let args = json!({"path": "", "name": "x", "n": 3});
        assert_eq!(args.req_str("path"), Ok(""));
        assert_eq!(
            args.req_str("missing"),
            Err(ToolError("Missing 'missing'".into()))
        );
        assert_eq!(args.req_str("n"), Err(ToolError("Missing 'n'".into())));
        assert_eq!(args.nonempty_str("name"), Ok("x"));
        for key in ["path", "missing", "n"] {
            let expected = ToolError(format!("Missing or empty '{key}'"));
            assert_eq!(args.nonempty_str(key), Err(expected));
        }
    }

    #[test]
    fn optional_reads_ignore_absent_and_mistyped_values() {
        let args = json!({"s": "v", "b": true, "i": -2, "u": 7, "list": ["a", 1, "b"], "x": "1"});
        assert_eq!(args.opt_str("s"), Some("v"));
        assert_eq!(args.opt_str("b"), None);
        assert_eq!(args.opt_bool("b"), Some(true));
        assert_eq!(args.opt_bool("x"), None);
        assert!(args.bool_or("b", false));
        assert!(args.bool_or("missing", true));
        assert!(!args.bool_or("x", false));
        assert_eq!(args.opt_i64("i"), Some(-2));
        assert_eq!(args.opt_u64("i"), None);
        assert_eq!(args.opt_u64("u"), Some(7));
        assert_eq!(args.opt_u64("x"), None);
        assert_eq!(args.str_list("list"), ["a", "b"]);
        assert!(args.str_list("s").is_empty());
        assert!(args.str_list("missing").is_empty());
        assert_eq!(json!("not an object").opt_str("s"), None);
    }
}
