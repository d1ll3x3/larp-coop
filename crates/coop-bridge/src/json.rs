//! A tiny JSON writer (no serde): objects built field by field.

use std::fmt::Write;

#[derive(Default)]
pub struct Obj {
    out: String,
}

pub fn escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(o, "\\u{:04x}", c as u32);
            }
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

/// A finite number, or `null`.
pub fn num(v: f64) -> String {
    if v.is_finite() { format!("{}", (v * 1000.0).round() / 1000.0) } else { "null".into() }
}

pub fn vec3(v: [f32; 3]) -> String {
    format!("[{},{},{}]", num(f64::from(v[0])), num(f64::from(v[1])), num(f64::from(v[2])))
}

impl Obj {
    pub fn new() -> Obj {
        Obj::default()
    }

    /// A field with an already-JSON value.
    pub fn raw(mut self, key: &str, value: impl AsRef<str>) -> Obj {
        if !self.out.is_empty() {
            self.out.push(',');
        }
        let _ = write!(self.out, "{}:{}", escape(key), value.as_ref());
        self
    }

    pub fn str(self, key: &str, value: &str) -> Obj {
        let v = escape(value);
        self.raw(key, v)
    }

    pub fn int(self, key: &str, value: impl Into<i128>) -> Obj {
        let v = value.into().to_string();
        self.raw(key, v)
    }

    pub fn float(self, key: &str, value: f64) -> Obj {
        self.raw(key, num(value))
    }

    pub fn bool(self, key: &str, value: bool) -> Obj {
        self.raw(key, if value { "true" } else { "false" })
    }

    pub fn finish(self) -> String {
        format!("{{{}}}", self.out)
    }
}

pub fn array(items: impl IntoIterator<Item = String>) -> String {
    format!("[{}]", items.into_iter().collect::<Vec<_>>().join(","))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn objects_are_valid_json() {
        let o = Obj::new()
            .str("name", "a\"b\\c\n")
            .int("n", -3)
            .float("x", 1.23456)
            .float("nan", f64::NAN)
            .bool("ok", true)
            .raw("v", vec3([1.0, 2.5, -3.0]))
            .raw("list", array(vec!["1".to_string(), "2".to_string()]))
            .finish();
        assert_eq!(
            o,
            r#"{"name":"a\"b\\c\n","n":-3,"x":1.235,"nan":null,"ok":true,"v":[1,2.5,-3],"list":[1,2]}"#
        );
    }
}
