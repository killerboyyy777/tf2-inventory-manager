//! Minimal Valve KeyValues (VDF) parser.
//!
//! `items_game.txt` is a 8–30 MB KeyValues file with escaped quotes and duplicate
//! keys, so this is deliberately tolerant: later duplicates simply overwrite,
//! escapes are handled, and unknown constructs are skipped rather than fatal.

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Str(String),
    Obj(Obj),
}

pub type Obj = Vec<(String, Value)>;

impl Value {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_obj(&self) -> Option<&Obj> {
        match self {
            Value::Obj(o) => Some(o),
            _ => None,
        }
    }
}

/// Look up a key in an object (last wins, matching KeyValues behaviour).
pub fn get<'a>(obj: &'a Obj, key: &str) -> Option<&'a Value> {
    obj.iter().rev().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v)
}

/// All values for a key, in document order. TF2 uses repeated `prefab` keys.
pub fn get_all<'a>(obj: &'a Obj, key: &str) -> Vec<&'a Value> {
    obj.iter().filter(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v).collect()
}

pub fn get_str<'a>(obj: &'a Obj, key: &str) -> Option<&'a str> {
    get(obj, key).and_then(|v| v.as_str())
}

pub fn get_obj<'a>(obj: &'a Obj, key: &str) -> Option<&'a Obj> {
    get(obj, key).and_then(|v| v.as_obj())
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(text: &'a str) -> Self {
        Parser { bytes: text.as_bytes(), pos: 0 }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\t' | b'\r' | b'\n' => self.pos += 1,
                b'/' if self.bytes.get(self.pos + 1) == Some(&b'/') => {
                    while self.pos < self.bytes.len() && self.bytes[self.pos] != b'\n' {
                        self.pos += 1;
                    }
                }
                _ => break,
            }
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.bytes.get(self.pos).copied()
    }

    fn token(&mut self) -> Option<String> {
        self.skip_ws();
        if self.pos >= self.bytes.len() {
            return None;
        }
        if self.bytes[self.pos] == b'"' {
            self.pos += 1;
            // Collect raw bytes, then decode as UTF-8. Pushing each byte as a `char`
            // turned every non-ASCII sequence into mojibake.
            let mut out: Vec<u8> = Vec::new();
            while self.pos < self.bytes.len() {
                let b = self.bytes[self.pos];
                if b == b'\\' {
                    self.pos += 1;
                    if let Some(&next) = self.bytes.get(self.pos) {
                        out.push(match next {
                            b'n' => b'\n',
                            b't' => b'\t',
                            other => other,
                        });
                        self.pos += 1;
                    }
                } else if b == b'"' {
                    self.pos += 1;
                    break;
                } else {
                    out.push(b);
                    self.pos += 1;
                }
            }
            Some(String::from_utf8_lossy(&out).into_owned())
        } else {
            let start = self.pos;
            while self.pos < self.bytes.len() {
                match self.bytes[self.pos] {
                    b' ' | b'\t' | b'\r' | b'\n' | b'{' | b'}' => break,
                    _ => self.pos += 1,
                }
            }
            if start == self.pos {
                None
            } else {
                Some(String::from_utf8_lossy(&self.bytes[start..self.pos]).into_owned())
            }
        }
    }

    fn object(&mut self, depth: usize) -> Obj {
        let mut obj = Obj::new();
        if depth > 64 {
            return obj;
        }
        loop {
            match self.peek() {
                None => break,
                Some(b'}') => {
                    self.pos += 1;
                    break;
                }
                Some(b'{') => {
                    // stray brace
                    self.pos += 1;
                    let _ = self.object(depth + 1);
                }
                Some(_) => {
                    let Some(key) = self.token() else { break };
                    match self.peek() {
                        Some(b'{') => {
                            self.pos += 1;
                            let child = self.object(depth + 1);
                            obj.push((key, Value::Obj(child)));
                        }
                        Some(b'}') | None => {
                            obj.push((key, Value::Str(String::new())));
                        }
                        _ => {
                            let value = self.token().unwrap_or_default();
                            obj.push((key, Value::Str(value)));
                        }
                    }
                }
            }
        }
        obj
    }
}

/// Parse a KeyValues document. Returns the root object.
pub fn parse(text: &str) -> Obj {
    let mut p = Parser::new(text);
    // optional top-level key, e.g. "items_game" { ... }
    let obj = match p.peek() {
        Some(b'{') => {
            p.pos += 1;
            p.object(0)
        }
        _ => {
            match p.token() {
                Some(_key) => match p.peek() {
                    Some(b'{') => {
                        p.pos += 1;
                        p.object(0)
                    }
                    _ => Obj::new(),
                },
                None => Obj::new(),
            }
        }
    };
    obj
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nested_objects_and_escapes() {
        let text = r#"
        "root"
        {
            "a" "1"
            "b" { "c" "hello \"world\"" }
            "b" { "c" "second wins" }
        }
        "#;
        let root = parse(text);
        assert_eq!(get_str(&root, "a"), Some("1"));
        let b = get_obj(&root, "b").unwrap();
        assert_eq!(get_str(b, "c"), Some("second wins"));
    }

    #[test]
    fn handles_unquoted_tokens_and_comments() {
        let text = "x\n{\n// comment\n  key 42\n}\n";
        let root = parse(text);
        assert_eq!(get_str(&root, "key"), Some("42"));
    }
}
