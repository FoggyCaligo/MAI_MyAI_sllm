//! Literal .env data parsing compatible with python-dotenv quoting and variable
//! expansion. In particular, JSON's internal quotes and bare `$name` survive.
//! Invalid input fails with a line number, never the credential-containing text.
use std::collections::BTreeMap;
type Values = BTreeMap<String, String>;
struct Parser<'a> {
    source: &'a str,
    offset: usize,
}
impl Parser<'_> {
    fn peek(&self) -> Option<char> {
        self.source[self.offset..].chars().next()
    }
    fn take(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.offset += ch.len_utf8();
        Some(ch)
    }
    fn horizontal(&mut self) {
        while self
            .peek()
            .is_some_and(|c| c.is_whitespace() && c != '\r' && c != '\n')
        {
            self.take();
        }
    }
    fn line_end(&mut self) {
        while self.peek().is_some_and(|c| c != '\r' && c != '\n') {
            self.take();
        }
    }
    fn error(&self) -> String {
        format!(
            "invalid .env syntax at line {} (values omitted)",
            1 + self.source[..self.offset]
                .bytes()
                .filter(|c| *c == b'\n')
                .count()
        )
    }
    fn quoted(&mut self, quote: char) -> Result<String, String> {
        let mut value = String::new();
        loop {
            match self.take() {
                None => return Err(self.error()),
                Some(c) if c == quote => return Ok(value),
                Some('\\') => {
                    let next = self.take().ok_or_else(|| self.error())?;
                    let decoded = match next {
                        '\\' => Some('\\'),
                        '\'' => Some('\''),
                        '"' if quote == '"' => Some('"'),
                        'a' if quote == '"' => Some('\u{7}'),
                        'b' if quote == '"' => Some('\u{8}'),
                        'f' if quote == '"' => Some('\u{c}'),
                        'n' if quote == '"' => Some('\n'),
                        'r' if quote == '"' => Some('\r'),
                        't' if quote == '"' => Some('\t'),
                        'v' if quote == '"' => Some('\u{b}'),
                        _ => None,
                    };
                    if let Some(c) = decoded {
                        value.push(c)
                    } else {
                        value.push('\\');
                        value.push(next)
                    }
                }
                Some(c) => value.push(c),
            }
        }
    }
}
fn expand(value: &str, environment: &Values, defined: &Values) -> String {
    let mut output = String::new();
    let mut remaining = value;
    while let Some(start) = remaining.find("${") {
        output.push_str(&remaining[..start]);
        let tail = &remaining[start + 2..];
        let Some(end) = tail.find('}') else {
            output.push_str(&remaining[start..]);
            return output;
        };
        let expression = &tail[..end];
        let (name, default) = expression.split_once(":-").unwrap_or((expression, ""));
        if name.contains([':', '}']) {
            output.push_str(&remaining[start..start + 2 + end + 1]);
        } else {
            output.push_str(
                environment
                    .get(name)
                    .or_else(|| defined.get(name))
                    .map(String::as_str)
                    .unwrap_or(default),
            );
        }
        remaining = &tail[end + 1..];
    }
    output.push_str(remaining);
    output
}
pub fn parse(source: &str, environment: &Values, previous: &Values) -> Result<Values, String> {
    if source.len() > 1024 * 1024 || source.contains('\0') {
        return Err("invalid .env size or NUL (values omitted)".into());
    }
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    // Match text-mode file reading on both original platforms.
    let source = source.replace("\r\n", "\n").replace('\r', "\n");
    let mut parser = Parser {
        source: &source,
        offset: 0,
    };
    let mut defined = previous.clone();
    let mut result = Values::new();
    loop {
        while parser.peek().is_some_and(char::is_whitespace) {
            parser.take();
        }
        if parser.peek().is_none() {
            break;
        }
        if parser.peek() == Some('#') {
            parser.line_end();
            continue;
        }
        if parser.source[parser.offset..]
            .strip_prefix("export")
            .is_some_and(|tail| {
                tail.chars()
                    .next()
                    .is_some_and(|c| c.is_whitespace() && c != '\n')
            })
        {
            parser.offset += 6;
            parser.horizontal();
        }
        let key = if parser.peek() == Some('\'') {
            parser.take();
            let start = parser.offset;
            while parser.peek().is_some_and(|c| c != '\'') {
                parser.take();
            }
            if parser.take().is_none() {
                return Err(parser.error());
            }
            parser.source[start..parser.offset - 1].to_string()
        } else {
            let start = parser.offset;
            while parser
                .peek()
                .is_some_and(|c| c != '=' && c != '#' && !c.is_whitespace())
            {
                parser.take();
            }
            parser.source[start..parser.offset].to_string()
        };
        if key.is_empty() {
            return Err(parser.error());
        }
        parser.horizontal();
        let value = if parser.peek() == Some('=') {
            parser.take();
            parser.horizontal();
            match parser.peek() {
                Some(q @ ('\'' | '"')) => {
                    parser.take();
                    parser.quoted(q)?
                }
                _ => {
                    let start = parser.offset;
                    parser.line_end();
                    let raw = &parser.source[start..parser.offset];
                    let mut end = raw.len();
                    let mut whitespace = false;
                    for (i, c) in raw.char_indices() {
                        if c == '#' && whitespace {
                            end = i;
                            break;
                        }
                        whitespace = c.is_whitespace();
                    }
                    raw[..end].trim_end().to_string()
                }
            }
        } else {
            if parser.peek() == Some('#') {
                parser.line_end();
            }
            if parser.peek().is_some_and(|c| c != '\n') {
                return Err(parser.error());
            }
            continue;
        };
        parser.horizontal();
        if parser.peek() == Some('#') {
            parser.line_end();
        }
        if parser.peek().is_some_and(|c| c != '\n') {
            return Err(parser.error());
        }
        let value = expand(&value, environment, &defined);
        defined.insert(key.clone(), value.clone());
        result.insert(key, value);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn matches_python_dotenv_golden_values() {
        let cases: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/dotenv-contract.json")).unwrap();
        for case in cases.as_array().unwrap() {
            let environment = serde_json::from_value(case["environment"].clone()).unwrap();
            let previous = serde_json::from_value(case["previous"].clone()).unwrap();
            assert_eq!(
                serde_json::to_value(
                    parse(case["source"].as_str().unwrap(), &environment, &previous).unwrap()
                )
                .unwrap(),
                case["expected"],
                "case {}",
                case["id"]
            );
        }
    }
    #[test]
    fn malformed_credentials_fail_without_echoing_them() {
        for source in [
            "OWNER_USERS='never-log-secret",
            "KEY=\"secret\" extra",
            "=secret",
            "KEY=secret\0",
        ] {
            let e = parse(source, &Values::new(), &Values::new()).unwrap_err();
            assert!(!e.contains("secret"));
        }
    }
    #[test]
    fn root_env_can_use_previous_file_values_with_process_precedence() {
        let environment = Values::from([("A".into(), "process".into())]);
        let previous = Values::from([("A".into(), "previous".into()), ("B".into(), "old".into())]);
        let values = parse(
            "B=new\nC=${A}/${B}/${MISSING:-default}/$A\n",
            &environment,
            &previous,
        )
        .unwrap();
        assert_eq!(values["C"], "process/new/default/$A");
        assert!(!values.contains_key("A"));
    }
}
