//! Reads Valve's `KeyValues` text format, which Steam keeps its records in.

use anyhow::{bail, ensure, Context, Result};

const MAX_DEPTH: usize = 32;

#[derive(Debug, PartialEq, Eq)]
pub enum Value {
    Text(String),
    Object(Object),
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Object(Vec<(String, Value)>);

impl Object {
    /// Steam does not keep the case of its keys consistent.
    fn get(&self, key: &str) -> Option<&Value> {
        self.0.iter().find(|(name, _)| name.eq_ignore_ascii_case(key)).map(|(_, value)| value)
    }

    pub fn text(&self, key: &str) -> Option<&str> {
        match self.get(key)? {
            Value::Text(text) => Some(text),
            Value::Object(_) => None,
        }
    }

    pub fn object(&self, key: &str) -> Option<&Object> {
        match self.get(key)? {
            Value::Object(object) => Some(object),
            Value::Text(_) => None,
        }
    }

    pub fn values(&self) -> impl Iterator<Item = &Value> {
        self.0.iter().map(|(_, value)| value)
    }
}

pub fn parse(text: &str) -> Result<Object> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    Parser { rest: text }.object(0)
}

#[derive(Debug, PartialEq, Eq)]
enum Token {
    Text(String),
    Open,
    Close,
    End,
}

struct Parser<'a> {
    rest: &'a str,
}

impl Parser<'_> {
    fn object(&mut self, depth: usize) -> Result<Object> {
        ensure!(depth <= MAX_DEPTH, "nested too deeply");
        let mut entries = Vec::new();
        loop {
            let key = match self.next_token()? {
                Token::Text(key) => key,
                Token::Close if depth > 0 => break,
                Token::End if depth == 0 => break,
                token => bail!("expected a key, found {token:?}"),
            };
            let value = match self.next_token()? {
                Token::Text(text) => Value::Text(text),
                Token::Open => Value::Object(self.object(depth + 1)?),
                token => bail!("expected a value for {key}, found {token:?}"),
            };
            entries.push((key, value));
        }
        Ok(Object(entries))
    }

    fn next_token(&mut self) -> Result<Token> {
        loop {
            self.rest = self.rest.trim_start();
            if self.rest.starts_with("//") {
                self.rest = self.rest.split_once('\n').map_or("", |(_, rest)| rest);
            } else if self.rest.starts_with('[') {
                // A platform condition such as [$WIN32].
                self.rest = self.rest.split_once(']').map_or("", |(_, rest)| rest);
            } else {
                break;
            }
        }
        let Some(first) = self.rest.chars().next() else {
            return Ok(Token::End);
        };
        if first == '"' {
            return self.quoted_text();
        }
        let length = match first {
            '{' | '}' => 1,
            _ => {
                self.rest.find(|c: char| c.is_whitespace() || "{}\"[".contains(c)).unwrap_or(self.rest.len())
            }
        };
        let (token, rest) = self.rest.split_at(length);
        self.rest = rest;
        Ok(match token {
            "{" => Token::Open,
            "}" => Token::Close,
            text => Token::Text(text.to_string()),
        })
    }

    fn quoted_text(&mut self) -> Result<Token> {
        let mut text = String::new();
        let mut chars = self.rest.char_indices().skip(1);
        loop {
            match chars.next().context("a quoted text does not end")? {
                (end, '"') => {
                    self.rest = &self.rest[end + 1..];
                    return Ok(Token::Text(text));
                }
                (_, '\\') => match chars.next().context("a quoted text does not end")?.1 {
                    'n' => text.push('\n'),
                    't' => text.push('\t'),
                    escaped => text.push(escaped),
                },
                (_, c) => text.push(c),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_steams_library_list() {
        let document = parse(
            r#"
"libraryfolders"
{
    // a comment
    "0"
    {
        "path"     "C:\\Program Files (x86)\\Steam"
        "label"    ""
        "apps"     { "730" "35000000000" }
    }
    "1"    { "path" "D:\\Bücher \"x\"" }
}
"#,
        )
        .unwrap();
        let folders = document.object("LibraryFolders").unwrap();
        assert_eq!(folders.values().count(), 2);
        let first = folders.object("0").unwrap();
        assert_eq!(first.text("path"), Some(r"C:\Program Files (x86)\Steam"));
        assert_eq!(first.text("label"), Some(""));
        assert!(first.object("apps").unwrap().text("730").is_some());
        assert_eq!(folders.object("1").unwrap().text("path"), Some(r#"D:\Bücher "x""#));
    }

    #[test]
    fn accepts_bare_words_conditions_and_a_byte_order_mark() {
        let document = parse("\u{feff}root { key value [$WIN32] other \"x\" } // end").unwrap();
        let root = document.object("root").unwrap();
        assert_eq!((root.text("key"), root.text("other")), (Some("value"), Some("x")));
    }

    #[test]
    fn refuses_damaged_text() {
        let too_deep = "a {".repeat(MAX_DEPTH + 2);
        for text in ["a { b c", "a }", "a", "{", "\"a", "a \"b\\", &too_deep] {
            assert!(parse(text).is_err(), "{text}");
        }
    }
}
