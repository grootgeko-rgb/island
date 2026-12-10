use std::fmt::Write;

#[derive(Debug, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Value>),
    Obj(Vec<(String, Value)>),
}

impl Value {
    pub fn get(&self, key: &str) -> Option<&Self> {
        let Self::Obj(fields) = self else { return None };
        fields
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value)
    }

    pub fn encode(&self) -> String {
        let mut out = String::new();
        self.write(&mut out);
        out
    }

    fn write(&self, out: &mut String) {
        match self {
            Self::Null => out.push_str("null"),
            Self::Bool(value) => out.push_str(if *value { "true" } else { "false" }),
            Self::Num(value) => out.push_str(&number(*value)),
            Self::Str(value) => quote(value, out),
            Self::Arr(values) => {
                out.push('[');
                for (index, value) in values.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    value.write(out);
                }
                out.push(']');
            }
            Self::Obj(fields) => {
                out.push('{');
                for (index, (key, value)) in fields.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    quote(key, out);
                    out.push(':');
                    value.write(out);
                }
                out.push('}');
            }
        }
    }
}

fn number(value: f64) -> String {
    if !value.is_finite() {
        return "null".into();
    }
    let formatted = format!("{value:.3}");
    match formatted.trim_end_matches('0').trim_end_matches('.') {
        "-0" => "0".into(),
        number => number.into(),
    }
}

fn quote(value: &str, out: &mut String) {
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            ch if ch < ' ' => {
                let _ = write!(out, "\\u{:04x}", ch as u32);
            }
            ch => out.push(ch),
        }
    }
    out.push('"');
}

pub fn parse(input: &str) -> Result<Value, String> {
    let mut parser = Parser(input);
    let value = parser.value(0).ok_or("invalid JSON value")?;
    if !parser.rest().is_empty() {
        return Err("trailing JSON input".into());
    }
    Ok(value)
}

struct Parser<'a>(&'a str);

impl<'a> Parser<'a> {
    fn rest(&mut self) -> &'a str {
        self.0 = self.0.trim_start_matches([' ', '\r', '\n', '\t']);
        self.0
    }

    fn take(&mut self, token: &str) -> bool {
        if let Some(rest) = self.rest().strip_prefix(token) {
            self.0 = rest;
            true
        } else {
            false
        }
    }

    fn ch(&mut self) -> Option<char> {
        let ch = self.0.chars().next()?;
        self.0 = &self.0[ch.len_utf8()..];
        Some(ch)
    }

    fn hex(&mut self) -> Option<u16> {
        let digits = self.0.get(..4)?;
        if !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        self.0 = &self.0[4..];
        u16::from_str_radix(digits, 16).ok()
    }

    fn string(&mut self) -> Option<String> {
        let mut out = String::new();
        loop {
            out.push(match self.ch()? {
                '"' => return Some(out),
                '\\' => match self.ch()? {
                    ch @ ('"' | '\\' | '/') => ch,
                    'n' => '\n',
                    't' => '\t',
                    'r' => '\r',
                    'b' => '\x08',
                    'f' => '\x0c',
                    'u' => {
                        let high = self.hex()?;
                        if (0xd800..=0xdbff).contains(&high) {
                            self.0 = self.0.strip_prefix("\\u")?;
                            let low = self.hex()?;
                            if !(0xdc00..=0xdfff).contains(&low) {
                                return None;
                            }
                            char::from_u32(
                                0x10000 + ((u32::from(high) - 0xd800) << 10) + u32::from(low)
                                    - 0xdc00,
                            )?
                        } else {
                            char::from_u32(u32::from(high))?
                        }
                    }
                    _ => return None,
                },
                ch if ch >= ' ' => ch,
                _ => return None,
            });
        }
    }

    fn digits(&mut self) -> bool {
        let count = self.0.bytes().take_while(u8::is_ascii_digit).count();
        self.0 = &self.0[count..];
        count > 0
    }

    fn numeric(&mut self) -> Option<Value> {
        let input = self.0;
        self.0 = self.0.strip_prefix('-').unwrap_or(self.0);
        if let Some(rest) = self.0.strip_prefix('0') {
            self.0 = rest;
        } else if !self.digits() {
            return None;
        }
        if let Some(rest) = self.0.strip_prefix('.') {
            self.0 = rest;
            if !self.digits() {
                return None;
            }
        }
        if let Some(rest) = self.0.strip_prefix(['e', 'E']) {
            self.0 = rest.strip_prefix(['+', '-']).unwrap_or(rest);
            if !self.digits() {
                return None;
            }
        }
        let value: f64 = input[..input.len() - self.0.len()].parse().ok()?;
        value.is_finite().then_some(Value::Num(value))
    }

    fn list<T>(
        &mut self,
        end: &str,
        mut item: impl FnMut(&mut Self) -> Option<T>,
    ) -> Option<Vec<T>> {
        let mut items = Vec::new();
        if self.take(end) {
            return Some(items);
        }
        loop {
            items.push(item(self)?);
            if self.take(end) {
                return Some(items);
            }
            if !self.take(",") {
                return None;
            }
        }
    }

    fn value(&mut self, depth: usize) -> Option<Value> {
        if depth > 128 {
            return None;
        }
        match self.rest().as_bytes().first()? {
            b'"' => {
                self.ch();
                self.string().map(Value::Str)
            }
            b'[' => {
                self.ch();
                self.list("]", |p| p.value(depth + 1)).map(Value::Arr)
            }
            b'{' => {
                self.ch();
                self.list("}", |p| {
                    if !p.take("\"") {
                        return None;
                    }
                    let key = p.string()?;
                    if !p.take(":") {
                        return None;
                    }
                    Some((key, p.value(depth + 1)?))
                })
                .map(Value::Obj)
            }
            b't' if self.take("true") => Some(Value::Bool(true)),
            b'f' if self.take("false") => Some(Value::Bool(false)),
            b'n' if self.take("null") => Some(Value::Null),
            b'-' | b'0'..=b'9' => self.numeric(),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_preserves_key_order() {
        let input = r#"{"z":true,"a":null,"b":17}"#;
        assert_eq!(parse(input).unwrap().encode(), input);
    }

    #[test]
    fn escaped_strings_round_trip() {
        let value = Value::Str("é😀\"\\\n\t\r".into());
        assert_eq!(parse(&value.encode()).unwrap(), value);
        assert_eq!(parse(r#""\uD83D\uDE00""#).unwrap(), Value::Str("😀".into()));
    }

    #[test]
    fn nesting_is_preserved() {
        let input = r#"[{"a":[[],{},false]},2]"#;
        assert_eq!(parse(input).unwrap().encode(), input);
    }

    #[test]
    fn numbers_have_stable_precision() {
        for (value, output) in [
            (10.0, "10"),
            (1.23456, "1.235"),
            (1.23, "1.23"),
            (-0.0001, "0"),
            (f64::NAN, "null"),
            (f64::INFINITY, "null"),
        ] {
            assert_eq!(number(value), output);
        }
    }

    #[test]
    fn malformed_input_is_rejected() {
        for input in [
            "[1,]",
            r#"{"a":}"#,
            r#""\u😀""#,
            r#""\ud800""#,
            "01",
            "1.",
            "1e",
            "1e999",
            "false null",
            "",
        ] {
            assert!(parse(input).is_err(), "{input:?}");
        }
        assert!(parse(&"[".repeat(1_000)).is_err());
    }
}
