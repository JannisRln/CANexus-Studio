//! A2L display text only. No path expansion, binding, address or access facts.

pub const MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_ENTRIES: usize = 100_000;
const MAX_DEPTH: usize = 64;
const MAX_NAME: usize = 512;
const MAX_DESCRIPTION: usize = 4096;

/// Extract identifier and long identifier pairs in source order. Retain
/// duplicates across modules. Validate block balance and supported headers,
/// leaving all other ASAP2 fields opaque. UTF-8 inputs are read as such;
/// anything else is read as ISO 8859-1 (Latin-1), the usual encoding of A2L
/// files written by ECU toolchains.
pub fn descriptions(bytes: &[u8]) -> Result<Vec<(String, String)>, String> {
    if bytes.len() > MAX_BYTES {
        return Err("A2L exceeds 16 MiB".into());
    }
    let text: std::borrow::Cow<'_, str> = match std::str::from_utf8(bytes) {
        Ok(text) => text.into(),
        Err(_) => bytes
            .iter()
            .map(|&byte| char::from(byte))
            .collect::<String>()
            .into(),
    };
    if text.contains('\0') {
        return Err("NUL in A2L".into());
    }
    let mut lexer = Lexer(text.trim_start_matches('\u{feff}'));
    let mut blocks = Vec::new();
    let mut result = Vec::new();
    while let Some(token) = lexer.next()? {
        match token {
            "/begin" => {
                if blocks.len() >= MAX_DEPTH {
                    return Err("A2L block nesting limit exceeded".into());
                }
                let kind = lexer.name()?;
                blocks.push(kind);
                if matches!(kind, "MEASUREMENT" | "CHARACTERISTIC" | "AXIS_PTS") {
                    if result.len() >= MAX_ENTRIES {
                        return Err("A2L entry limit exceeded".into());
                    }
                    let name = lexer.name()?;
                    let quoted = lexer
                        .next()?
                        .filter(|s| s.starts_with('"'))
                        .ok_or("Missing quoted A2L description")?;
                    let raw = &quoted[1..quoted.len() - 1];
                    if raw.len() > MAX_DESCRIPTION {
                        return Err("A2L description limit exceeded".into());
                    }
                    let mut description = String::new();
                    let mut chars = raw.chars().peekable();
                    while let Some(c) = chars.next() {
                        match c {
                            '"' if chars.next_if_eq(&'"').is_some() => description.push('"'),
                            '\\' if matches!(chars.peek(), Some('"' | '\\')) => {
                                description.push(chars.next().unwrap_or_default())
                            }
                            _ => description.push(c),
                        }
                    }
                    result.push((name.into(), description));
                }
            }
            "/end" => {
                let kind = lexer.name()?;
                if blocks.pop() != Some(kind) {
                    return Err("Unmatched A2L /end".into());
                }
            }
            "/include" => return Err("A2L includes are unsupported".into()),
            _ => {}
        }
    }
    if !blocks.is_empty() {
        return Err("Unclosed A2L block".into());
    }
    Ok(result)
}

struct Lexer<'a>(&'a str);
impl<'a> Lexer<'a> {
    fn name(&mut self) -> Result<&'a str, String> {
        self.next()?
            .filter(|word| !word.starts_with(['/', '"']) && word.len() <= MAX_NAME)
            .ok_or_else(|| "Invalid or missing A2L identifier".into())
    }

    fn next(&mut self) -> Result<Option<&'a str>, String> {
        loop {
            self.0 = self.0.trim_start();
            if let Some(comment) = self.0.strip_prefix("/*") {
                self.0 = comment.split_once("*/").ok_or("Unclosed A2L comment")?.1;
            } else if let Some(comment) = self.0.strip_prefix("//") {
                self.0 = comment
                    .split_once(['\r', '\n'])
                    .map_or("", |(_, rest)| rest);
            } else {
                break;
            }
        }
        let bytes = self.0.as_bytes();
        let Some(&first) = bytes.first() else {
            return Ok(None);
        };
        let mut i = 0;
        if first == b'"' {
            i += 1;
            loop {
                match bytes.get(i) {
                    None => return Err("Unclosed A2L string".into()),
                    Some(b'\\') => i += 2,
                    Some(b'"') if bytes.get(i + 1) == Some(&b'"') => i += 2,
                    Some(b'"') => {
                        i += 1;
                        break;
                    }
                    _ => i += 1,
                }
            }
        } else {
            while let Some(b) = bytes.get(i) {
                if b.is_ascii_whitespace()
                    || *b == b'"'
                    || (*b == b'/' && matches!(bytes.get(i + 1), Some(b'/' | b'*')))
                {
                    break;
                }
                i += 1;
            }
        }
        let (token, rest) = self.0.split_at(i);
        self.0 = rest;
        Ok(Some(token))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn comments_and_quoted_directives_are_inert() {
        let text = r#"/begin MODULE X "/end MODULE"
        /* /begin MEASUREMENT fake "no" */
        // /include "ignored"
        /begin MEASUREMENT/*comment*/ Engine.rpm "Drehzahl ""Soll"" // Δ" UWORD
        /end MEASUREMENT
        /begin AXIS_PTS axis "K" /end AXIS_PTS
        /begin CHARACTERISTIC power "power \"max\"" /end CHARACTERISTIC
        /end MODULE"#;
        assert_eq!(
            descriptions(text.as_bytes()).unwrap(),
            vec![
                ("Engine.rpm".into(), "Drehzahl \"Soll\" // Δ".into()),
                ("axis".into(), "K".into()),
                ("power".into(), "power \"max\"".into())
            ]
        );
    }

    #[test]
    fn malformed_and_external_inputs_return_no_partial_catalog() {
        for text in [
            "/*",
            "/begin MODULE",
            "/begin X /end Y",
            "/begin MEASUREMENT rpm missing /end MEASUREMENT",
            "/begin AXIS_PTS rpm \"unterminated",
            "/include \"other.a2l\"",
            "/end X",
            "/begin",
        ] {
            assert!(descriptions(text.as_bytes()).is_err(), "{text}");
        }
    }

    #[test]
    fn latin1_files_are_decoded_byte_for_byte() {
        let text = b"/begin MEASUREMENT rpm \"Drehzahl f\xfcr Motor\" /end MEASUREMENT";
        assert_eq!(
            descriptions(text).unwrap(),
            vec![("rpm".into(), "Drehzahl f\u{fc}r Motor".into())]
        );
    }

    #[test]
    fn bounds_checked_before_return() {
        assert!(descriptions(&vec![0; MAX_BYTES + 1]).is_err());
        let deep = "/begin X ".repeat(MAX_DEPTH + 1) + &"/end X ".repeat(MAX_DEPTH + 1);
        assert!(descriptions(deep.as_bytes()).is_err());
        let long = format!(
            "/begin MEASUREMENT x \"{}\" /end MEASUREMENT",
            "a".repeat(MAX_DESCRIPTION + 1)
        );
        assert!(descriptions(long.as_bytes()).is_err());
    }
}
