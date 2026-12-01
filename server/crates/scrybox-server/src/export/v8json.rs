//! V8 (`JSON.parse`) failure-text twin and its character-level scanner —
//! the standalone-mode half of the import reply parity.

/// V8 (Node 22) `JSON.parse` `SyntaxError` message for `src`, or None when
/// it parses. Mirrors V8's `JsonParser` error sites (positions/columns are
/// UTF-16 code units; `\r\n`, `\n` and lone `\r` each end a line).
pub(super) fn v8_json_parse_error(src: &str) -> Option<String> {
    let u: Vec<u16> = src.encode_utf16().collect();
    let mut p = JsonP { u: &u, i: 0 };
    let r = (|| -> Result<(), JErr> {
        p.value()?;
        p.ws();
        if p.i < u.len() {
            return Err(JErr::At(
                "Unexpected non-whitespace character after JSON",
                p.i,
            ));
        }
        Ok(())
    })();
    match r {
        Ok(()) => None,
        Err(JErr::Eos) => Some("Unexpected end of JSON input".into()),
        Err(JErr::At(msg, pos)) => {
            let (mut line, mut col_start, mut k) = (1usize, 0usize, 0usize);
            while k < pos.min(u.len()) {
                if u[k] == 0x0a || (u[k] == 0x0d && u.get(k + 1) != Some(&0x0a)) {
                    line += 1;
                    col_start = k + 1;
                }
                k += 1;
            }
            Some(format!(
                "{msg} at position {pos} (line {line} column {})",
                pos - col_start + 1
            ))
        }
        Err(JErr::Token(pos)) if matches!(u.get(pos), Some(c) if *c == 0x2d || (0x30..=0x39).contains(c) || *c == 0x22) =>
        {
            // V8 classifies the offending char's token: NUMBER / STRING.
            let what = if u[pos] == 0x22 { "string" } else { "number" };
            let (mut line, mut col_start) = (1usize, 0usize);
            for k in 0..pos {
                if u[k] == 0x0a || (u[k] == 0x0d && u.get(k + 1) != Some(&0x0a)) {
                    line += 1;
                    col_start = k + 1;
                }
            }
            Some(format!(
                "Unexpected {what} in JSON at position {pos} (line {line} column {})",
                pos - col_start + 1
            ))
        }
        Err(JErr::Token(pos)) => {
            let s = |a: usize, b: usize| String::from_utf16_lossy(&u[a..b.min(u.len())]);
            let tok = s(pos, pos + 1);
            let ctx = if u.len() <= 20 {
                format!("\"{}\"", s(0, u.len()))
            } else if pos < 10 {
                format!("\"{}\"...", s(0, pos + 10))
            } else if pos >= u.len() - 10 {
                format!("...\"{}\"", s(pos - 10, u.len()))
            } else {
                format!("...\"{}\"...", s(pos - 10, pos + 10))
            };
            Some(format!("Unexpected token '{tok}', {ctx} is not valid JSON"))
        }
    }
}

enum JErr {
    Eos,
    At(&'static str, usize),
    Token(usize),
}

struct JsonP<'a> {
    u: &'a [u16],
    i: usize,
}

impl JsonP<'_> {
    fn ws(&mut self) {
        while let Some(&c) = self.u.get(self.i) {
            if c == 0x20 || c == 0x09 || c == 0x0a || c == 0x0d {
                self.i += 1;
            } else {
                break;
            }
        }
    }
    fn peek(&self) -> Option<u16> {
        self.u.get(self.i).copied()
    }
    fn digits(&mut self) -> usize {
        let s = self.i;
        while matches!(self.peek(), Some(c) if (0x30..=0x39).contains(&c)) {
            self.i += 1;
        }
        self.i - s
    }
    fn value(&mut self) -> Result<(), JErr> {
        self.ws();
        let Some(c) = self.peek() else {
            return Err(JErr::Eos);
        };
        match c {
            0x22 => self.string(),
            0x7b => self.object(),
            0x5b => self.array(),
            0x2d | 0x30..=0x39 => self.number(),
            0x74 | 0x66 | 0x6e => self.literal(),
            _ => Err(JErr::Token(self.i)),
        }
    }
    /// `{ ... }` — property-name / colon / comma discipline per V8.
    fn object(&mut self) -> Result<(), JErr> {
        self.i += 1;
        self.ws();
        if self.peek() == Some(0x7d) {
            self.i += 1;
            return Ok(());
        }
        let mut first = true;
        loop {
            if self.peek() != Some(0x22) {
                return Err(JErr::At(
                    if first {
                        "Expected property name or '}' in JSON"
                    } else {
                        "Expected double-quoted property name in JSON"
                    },
                    self.i,
                ));
            }
            first = false;
            self.string()?;
            self.ws();
            if self.peek() != Some(0x3a) {
                return Err(JErr::At("Expected ':' after property name in JSON", self.i));
            }
            self.i += 1;
            self.value()?;
            self.ws();
            match self.peek() {
                Some(0x2c) => {
                    self.i += 1;
                    self.ws();
                }
                Some(0x7d) => {
                    self.i += 1;
                    return Ok(());
                }
                _ => {
                    return Err(JErr::At(
                        "Expected ',' or '}' after property value in JSON",
                        self.i,
                    ))
                }
            }
        }
    }
    /// `[ ... ]` — element / comma discipline per V8.
    fn array(&mut self) -> Result<(), JErr> {
        self.i += 1;
        self.ws();
        if self.peek() == Some(0x5d) {
            self.i += 1;
            return Ok(());
        }
        loop {
            self.value()?;
            self.ws();
            match self.peek() {
                Some(0x2c) => self.i += 1,
                Some(0x5d) => {
                    self.i += 1;
                    return Ok(());
                }
                _ => {
                    return Err(JErr::At(
                        "Expected ',' or ']' after array element in JSON",
                        self.i,
                    ))
                }
            }
        }
    }
    /// `StrDecimalLiteral` per V8: sign, leading-zero rule, fraction, exponent.
    fn number(&mut self) -> Result<(), JErr> {
        if self.peek() == Some(0x2d) {
            self.i += 1;
            if !matches!(self.peek(), Some(d) if (0x30..=0x39).contains(&d)) {
                return Err(JErr::At("No number after minus sign in JSON", self.i));
            }
        }
        if self.peek() == Some(0x30) {
            self.i += 1;
            if matches!(self.peek(), Some(d) if (0x30..=0x39).contains(&d)) {
                return Err(JErr::At("Unexpected number in JSON", self.i));
            }
        } else {
            self.digits();
        }
        if self.peek() == Some(0x2e) {
            self.i += 1;
            if self.digits() == 0 {
                return Err(JErr::At("Unterminated fractional number in JSON", self.i));
            }
        }
        if matches!(self.peek(), Some(0x65 | 0x45)) {
            self.i += 1;
            if matches!(self.peek(), Some(0x2b | 0x2d)) {
                self.i += 1;
            }
            if self.digits() == 0 {
                return Err(JErr::At(
                    "Exponent part is missing a number in JSON",
                    self.i,
                ));
            }
        }
        Ok(())
    }
    /// true / false / null, char by char (V8 reports the first mismatch).
    fn literal(&mut self) -> Result<(), JErr> {
        let lit: &[u8] = match self.peek() {
            Some(0x74) => b"true",
            Some(0x66) => b"false",
            _ => b"null",
        };
        for &b in lit {
            match self.peek() {
                None => return Err(JErr::Eos),
                Some(x) if x == u16::from(b) => self.i += 1,
                Some(_) => return Err(JErr::Token(self.i)),
            }
        }
        Ok(())
    }
    fn string(&mut self) -> Result<(), JErr> {
        self.i += 1;
        loop {
            let Some(c) = self.peek() else {
                return Err(JErr::At("Unterminated string in JSON", self.i));
            };
            match c {
                0x22 => {
                    self.i += 1;
                    return Ok(());
                }
                0x5c => self.escape()?,
                c if c < 0x20 => {
                    return Err(JErr::At(
                        "Bad control character in string literal in JSON",
                        self.i,
                    ))
                }
                _ => self.i += 1,
            }
        }
    }
    /// `\x` after a opened string: known escapes or a 4-hex-digit \\u.
    fn escape(&mut self) -> Result<(), JErr> {
        self.i += 1;
        let Some(e) = self.peek() else {
            return Err(JErr::Eos);
        };
        match e {
            0x22 | 0x5c | 0x2f | 0x62 | 0x66 | 0x6e | 0x72 | 0x74 => self.i += 1,
            0x75 => {
                self.i += 1;
                for _ in 0..4 {
                    match self.peek() {
                        Some(h) if u8::try_from(h).is_ok_and(|b| b.is_ascii_hexdigit()) => {
                            self.i += 1;
                        }
                        _ => return Err(JErr::At("Bad Unicode escape in JSON", self.i)),
                    }
                }
            }
            _ => return Err(JErr::At("Bad escaped character in JSON", self.i)),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Standalone `JSON.parse` text twin, checked against real Node 22 output
    /// (`tests/fixtures/v8_json_parse_errors.json`: curated + 400 fuzz rows).
    #[test]
    fn v8_json_parse_error_matches_node22() {
        let rows: Vec<(String, Option<String>)> = serde_json::from_str(include_str!(
            "../../tests/fixtures/v8_json_parse_errors.json"
        ))
        .unwrap();
        let mut bad = Vec::new();
        for (src, want) in &rows {
            let got = v8_json_parse_error(src);
            if &got != want {
                bad.push(format!("{src:?}\n   node: {want:?}\n   rust: {got:?}"));
            }
        }
        assert!(
            bad.is_empty(),
            "{} of {} mismatch:\n{}",
            bad.len(),
            rows.len(),
            bad.join("\n")
        );
    }
}
