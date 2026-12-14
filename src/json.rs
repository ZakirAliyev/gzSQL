//! JSON documents. They are stored as text in one normal form (no spaces, keys
//! in order, numbers always written the same way), so that equal documents are
//! equal texts.

use std::collections::BTreeMap;
use std::fmt::Write;

/// Deeper nesting is refused, since each level uses call stack.
const MAX_DEPTH: usize = 200;

pub enum Json {
    Null,
    Bool(bool),
    /// In normal form.
    Number(String),
    Text(String),
    List(Vec<Json>),
    Object(BTreeMap<String, Json>),
}

impl Json {
    pub fn parse(text: &str) -> Option<Json> {
        let mut parser = Parser { text, depth: 0 };
        let json = parser.value()?;
        parser.skip_spaces();
        parser.text.is_empty().then_some(json)
    }

    pub fn field(mut self, name: &str) -> Option<Json> {
        match &mut self {
            Json::Object(fields) => fields.remove(name),
            _ => None,
        }
    }

    /// Counts from 0, and from the end with -1.
    pub fn item(self, position: i64) -> Option<Json> {
        let Json::List(mut items) = self else {
            return None;
        };
        let from_end = if position < 0 { items.len() as i64 } else { 0 };
        let i = usize::try_from(position.checked_add(from_end)?).ok()?;
        (i < items.len()).then(|| items.swap_remove(i))
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Json::Null => "null",
            Json::Bool(_) => "boolean",
            Json::Number(_) => "number",
            Json::Text(_) => "string",
            Json::List(_) => "array",
            Json::Object(_) => "object",
        }
    }

    /// A text without its quotes, anything else as JSON. `None` for null.
    pub fn into_text(self) -> Option<String> {
        match self {
            Json::Null => None,
            Json::Text(text) => Some(text),
            other => Some(other.to_text()),
        }
    }

    /// The normal form.
    pub fn to_text(&self) -> String {
        let mut out = String::new();
        self.write(&mut out);
        out
    }

    fn write(&self, out: &mut String) {
        match self {
            Json::Null => out.push_str("null"),
            Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Json::Number(n) => out.push_str(n),
            Json::Text(s) => write_text(s, out),
            Json::List(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    item.write(out);
                }
                out.push(']');
            }
            Json::Object(fields) => {
                out.push('{');
                for (i, (name, value)) in fields.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_text(name, out);
                    out.push(':');
                    value.write(out);
                }
                out.push('}');
            }
        }
    }
}

fn write_text(text: &str, out: &mut String) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c < ' ' => {
                let _ = write!(out, "\\u{:04x}", u32::from(c)); // a String never fails
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

struct Parser<'a> {
    text: &'a str,
    depth: usize,
}

impl Parser<'_> {
    fn skip_spaces(&mut self) {
        self.text = self.text.trim_start_matches([' ', '\t', '\n', '\r']);
    }

    /// Moves past `token` and the spaces before it.
    fn eat(&mut self, token: &str) -> bool {
        self.skip_spaces();
        let rest = self.text.strip_prefix(token);
        self.text = rest.unwrap_or(self.text);
        rest.is_some()
    }

    fn value(&mut self) -> Option<Json> {
        for (word, value) in [
            ("null", Json::Null),
            ("true", Json::Bool(true)),
            ("false", Json::Bool(false)),
        ] {
            if self.eat(word) {
                return Some(value);
            }
        }
        if self.eat("\"") {
            return self.string().map(Json::Text);
        }
        let is_list = self.eat("[");
        if !is_list && !self.eat("{") {
            return self.number().map(Json::Number);
        }
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return None;
        }
        let value = if is_list {
            Json::List(self.items()?)
        } else {
            Json::Object(self.fields()?)
        };
        self.depth -= 1;
        Some(value)
    }

    fn items(&mut self) -> Option<Vec<Json>> {
        let mut items = Vec::new();
        if self.eat("]") {
            return Some(items);
        }
        loop {
            items.push(self.value()?);
            if self.eat("]") {
                return Some(items);
            }
            self.eat(",").then_some(())?;
        }
    }

    /// If a name comes twice, the last one counts.
    fn fields(&mut self) -> Option<BTreeMap<String, Json>> {
        let mut fields = BTreeMap::new();
        if self.eat("}") {
            return Some(fields);
        }
        loop {
            self.eat("\"").then_some(())?;
            let name = self.string()?;
            self.eat(":").then_some(())?;
            fields.insert(name, self.value()?);
            if self.eat("}") {
                return Some(fields);
            }
            self.eat(",").then_some(())?;
        }
    }

    /// Reads the rest of a string, after its first quote.
    fn string(&mut self) -> Option<String> {
        let mut out = String::new();
        let mut chars = self.text.chars();
        loop {
            match chars.next()? {
                '"' => break,
                '\\' => out.push(match chars.next()? {
                    c @ ('"' | '\\' | '/') => c,
                    'b' => '\u{8}',
                    'f' => '\u{c}',
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    'u' => {
                        let mut code = hex4(&mut chars)?;
                        // Characters above 65535 are written as two halves.
                        if (0xD800..0xDC00).contains(&code) {
                            let (slash, u) = (chars.next()?, chars.next()?);
                            let low = hex4(&mut chars)?.checked_sub(0xDC00)?;
                            (slash == '\\' && u == 'u' && low < 0x400).then_some(())?;
                            code = 0x10000 + ((code - 0xD800) << 10) + low;
                        }
                        char::from_u32(code)?
                    }
                    _ => return None,
                }),
                c if c < ' ' => return None,
                c => out.push(c),
            }
        }
        self.text = chars.as_str();
        Some(out)
    }

    fn number(&mut self) -> Option<String> {
        self.skip_spaces();
        let is_part = |c: char| c.is_ascii_digit() || "+-.eE".contains(c);
        let end = self.text.find(|c| !is_part(c)).unwrap_or(self.text.len());
        let (text, rest) = self.text.split_at(end);
        self.text = rest;

        let negative = text.starts_with('-');
        let number = text.strip_prefix('-').unwrap_or(text);
        let (number, exponent) = match number.split_once(['e', 'E']) {
            Some((number, exponent)) => (number, exponent.parse::<i32>().ok()?),
            None => (number, 0),
        };
        let (whole, fraction) = match number.split_once('.') {
            Some((_, "")) => return None,
            Some(parts) => parts,
            None => (number, ""),
        };
        let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
        let zero_first = whole.len() > 1 && whole.starts_with('0');
        if whole.is_empty() || zero_first || !digits(whole) || !digits(fraction) {
            return None;
        }
        normal_number(negative, whole, fraction, exponent)
    }
}

fn hex4(chars: &mut std::str::Chars) -> Option<u32> {
    (0..4).try_fold(0, |sum, _| Some(sum * 16 + chars.next()?.to_digit(16)?))
}

/// 1.50, 15e-1 and 1.5 all become 1.5.
fn normal_number(negative: bool, whole: &str, fraction: &str, exponent: i32) -> Option<String> {
    let all = format!("{whole}{fraction}");
    let digits = all.trim_start_matches('0');
    // Where the point is, counted from the first digit that is not 0.
    let skipped = all.len() - digits.len();
    let point = i32::try_from(whole.len()).ok()? - i32::try_from(skipped).ok()?;
    let point = point.checked_add(exponent)?;
    let digits = digits.trim_end_matches('0');
    if digits.is_empty() {
        return Some("0".into());
    }
    let sign = if negative { "-" } else { "" };
    let length = digits.len();
    Some(match usize::try_from(point) {
        // Very large and very small numbers keep an exponent.
        Ok(point) if point > 40 => scientific(sign, digits, point as i64),
        Ok(0) => format!("{sign}0.{digits}"),
        Ok(point) if point >= length => format!("{sign}{digits:0<point$}"),
        Ok(point) => format!("{sign}{}.{}", &digits[..point], &digits[point..]),
        Err(_) if point < -20 => scientific(sign, digits, point.into()),
        Err(_) => {
            let zeros = "0".repeat(point.unsigned_abs() as usize);
            format!("{sign}0.{zeros}{digits}")
        }
    })
}

fn scientific(sign: &str, digits: &str, point: i64) -> String {
    let (first, rest) = digits.split_at(1);
    let dot = if rest.is_empty() { "" } else { "." };
    format!("{sign}{first}{dot}{rest}e{}", point - 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn normal(text: &str) -> String {
        Json::parse(text).map_or("bad".into(), |json| json.to_text())
    }

    #[test]
    fn brings_documents_into_one_form() {
        for (text, wanted) in [
            (
                " { \"b\" : [ 1 , true, null ] , \"a\" : { } } ",
                r#"{"a":{},"b":[1,true,null]}"#,
            ),
            (r#"{"a":1,"a":2}"#, r#"{"a":2}"#),
            ("[]", "[]"),
            (
                r#""\u0259\/\n\ud83d\ude00\u0001\"""#,
                "\"ə/\\n😀\\u0001\\\"\"",
            ),
            (
                "[1.50, 15e-1, -0, 0.0, 1E+3, 100]",
                "[1.5,1.5,0,0,1000,100]",
            ),
            (
                "[0.001, 1e-3, 1e50, 1e-30, 12e60]",
                "[0.001,0.001,1e50,1e-30,1.2e61]",
            ),
            (
                "123456789012345678901234567890.5",
                "123456789012345678901234567890.5",
            ),
        ] {
            assert_eq!(normal(text), wanted, "{text}");
            assert_eq!(normal(wanted), wanted);
        }
        for text in [
            "",
            "{",
            "[1,]",
            "[1 2]",
            "{a:1}",
            "{\"a\"}",
            "01",
            "1.",
            ".5",
            "+1",
            "-",
            "1e",
            "tru",
            "\"a",
            "\"\\x\"",
            "\"\n\"",
            "\"\\ud800\"",
            "\"\\ud800\\u0041\"",
            "1 1",
            "1-1",
            "'a'",
            "NaN",
            "{\"a\":1,}",
            "\"\\u00e\"",
            "1e99999999999",
        ] {
            assert_eq!(normal(text), "bad", "{text}");
        }
        let deep = |n: usize| "[".repeat(n) + &"]".repeat(n);
        assert_eq!(normal(&deep(200)), deep(200));
        assert_eq!(normal(&deep(100_000)), "bad");
    }

    #[test]
    fn finds_parts() {
        let json = |text: &str| Json::parse(text).unwrap();
        let name = json(r#"{"user": {"name": "Aysel"}}"#);
        let name = name.field("user").and_then(|user| user.field("name"));
        assert_eq!(name.and_then(Json::into_text).unwrap(), "Aysel");
        let item = |i| json("[10, 20, 30]").item(i).map(|j| j.to_text());
        assert_eq!(item(0).as_deref(), Some("10"));
        assert_eq!(item(-1).as_deref(), Some("30"));
        assert_eq!((item(3), item(-4), item(i64::MIN)), (None, None, None));
        assert!(json("[1]").field("a").is_none());
        assert!(json("{}").item(0).is_none());
        assert!(json("null").into_text().is_none());
    }
}
