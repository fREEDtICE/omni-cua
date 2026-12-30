//! Incremental top-level JSON object framing and strict prefix validation for
//! delegated Playbook output. Each fragment is scanned once; completed objects
//! keep their raw source text for duplicate-field, syntax, size, and
//! sensitive-output validation.

const MAX_OBJECT: usize = 16384;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Obj {
    First,
    Key,
    Colon,
    Value,
    CommaEnd,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Arr {
    First,
    Value,
    CommaEnd,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Frame {
    Object(Obj),
    Array(Arr),
}

enum StringState {
    Normal,
    Escape,
    Unicode { left: u8, value: u16, low: bool },
    HighSlash,
    HighU,
}

enum NumberState {
    Minus,
    Zero,
    Integer,
    Dot,
    Fraction,
    Exponent,
    ExponentSign,
    ExponentDigits,
}

enum Token {
    None,
    String(StringState),
    Literal {
        expected: &'static [u8],
        next: usize,
    },
    Number(NumberState),
}

pub(super) struct Frames {
    raw: String,
    stack: Vec<Frame>,
    token: Token,
}

impl Default for Frames {
    fn default() -> Self {
        Self {
            raw: String::new(),
            stack: Vec::new(),
            token: Token::None,
        }
    }
}

impl Frames {
    /// Consume input until one top-level object closes or the input ends.
    /// Clearly invalid JSON prefixes fail immediately. The remainder stays in
    /// `input` so callers stop at `look`/`end` without inspecting the tail.
    pub(super) fn step(&mut self, input: &mut &str) -> Result<Option<String>, &'static str> {
        let bytes = input.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if self.stack.is_empty() {
                if is_json_space(bytes[i]) {
                    i += 1;
                    continue;
                }
                if bytes[i] != b'{' {
                    return Err("invalid JSON framing");
                }
            }
            let start = i;
            if self.stack.is_empty() {
                self.raw.clear();
                self.stack.push(Frame::Object(Obj::First));
                self.token = Token::None;
                i += 1;
            }
            let mut complete = false;
            while i < bytes.len() {
                if self.raw.len() + (i - start) >= MAX_OBJECT {
                    return Err("oversized command");
                }
                if self.consume(bytes[i])? {
                    i += 1;
                    if self.stack.is_empty() {
                        complete = true;
                        break;
                    }
                }
            }
            self.raw.push_str(&input[start..i]);
            if self.raw.len() > MAX_OBJECT {
                return Err("oversized command");
            }
            if complete {
                let raw = std::mem::take(&mut self.raw);
                self.token = Token::None;
                *input = &input[i..];
                return Ok(Some(raw));
            }
        }
        *input = "";
        Ok(None)
    }

    pub(super) fn pending(&self) -> &str {
        &self.raw
    }

    fn consume(&mut self, b: u8) -> Result<bool, &'static str> {
        let token = std::mem::replace(&mut self.token, Token::None);
        match token {
            Token::None => self.structure_byte(b),
            token => {
                let (consumed, next) = token_byte(token, b)?;
                self.token = next;
                Ok(consumed)
            }
        }
    }

    fn structure_byte(&mut self, b: u8) -> Result<bool, &'static str> {
        let frame = self.stack.last().copied().ok_or("invalid JSON framing")?;
        match frame {
            Frame::Object(state) => match state {
                Obj::First | Obj::Key => {
                    if is_json_space(b) {
                        return Ok(true);
                    }
                    if state == Obj::First && b == b'}' {
                        self.stack.pop();
                        return Ok(true);
                    }
                    if b == b'"' {
                        self.set_object(Obj::Colon);
                        self.token = Token::String(StringState::Normal);
                        return Ok(true);
                    }
                    Err("invalid JSON object key")
                }
                Obj::Colon => {
                    if is_json_space(b) {
                        return Ok(true);
                    }
                    if b == b':' {
                        self.set_object(Obj::Value);
                        return Ok(true);
                    }
                    Err("invalid JSON object colon")
                }
                Obj::Value => {
                    if is_json_space(b) {
                        return Ok(true);
                    }
                    self.set_object(Obj::CommaEnd);
                    self.start_value(b)
                }
                Obj::CommaEnd => {
                    if is_json_space(b) {
                        return Ok(true);
                    }
                    if b == b',' {
                        self.set_object(Obj::Key);
                        return Ok(true);
                    }
                    if b == b'}' {
                        self.stack.pop();
                        return Ok(true);
                    }
                    Err("invalid JSON object delimiter")
                }
            },
            Frame::Array(state) => match state {
                Arr::First => {
                    if is_json_space(b) {
                        return Ok(true);
                    }
                    if b == b']' {
                        self.stack.pop();
                        return Ok(true);
                    }
                    self.set_array(Arr::CommaEnd);
                    self.start_value(b)
                }
                Arr::Value => {
                    if is_json_space(b) {
                        return Ok(true);
                    }
                    self.set_array(Arr::CommaEnd);
                    self.start_value(b)
                }
                Arr::CommaEnd => {
                    if is_json_space(b) {
                        return Ok(true);
                    }
                    if b == b',' {
                        self.set_array(Arr::Value);
                        return Ok(true);
                    }
                    if b == b']' {
                        self.stack.pop();
                        return Ok(true);
                    }
                    Err("invalid JSON array delimiter")
                }
            },
        }
    }

    fn set_object(&mut self, state: Obj) {
        if let Some(Frame::Object(current)) = self.stack.last_mut() {
            *current = state;
        }
    }

    fn set_array(&mut self, state: Arr) {
        if let Some(Frame::Array(current)) = self.stack.last_mut() {
            *current = state;
        }
    }

    fn start_value(&mut self, b: u8) -> Result<bool, &'static str> {
        match b {
            b'{' => self.stack.push(Frame::Object(Obj::First)),
            b'[' => self.stack.push(Frame::Array(Arr::First)),
            b'"' => self.token = Token::String(StringState::Normal),
            b't' => {
                self.token = Token::Literal {
                    expected: b"rue",
                    next: 0,
                }
            }
            b'f' => {
                self.token = Token::Literal {
                    expected: b"alse",
                    next: 0,
                }
            }
            b'n' => {
                self.token = Token::Literal {
                    expected: b"ull",
                    next: 0,
                }
            }
            b'-' => self.token = Token::Number(NumberState::Minus),
            b'0' => self.token = Token::Number(NumberState::Zero),
            b'1'..=b'9' => self.token = Token::Number(NumberState::Integer),
            _ => return Err("invalid JSON token"),
        }
        Ok(true)
    }
}

fn token_byte(token: Token, b: u8) -> Result<(bool, Token), &'static str> {
    match token {
        Token::None => Err("invalid JSON token"),
        Token::String(state) => string_byte(state, b),
        Token::Literal { expected, next } => {
            if expected.get(next) != Some(&b) {
                return Err("invalid JSON literal");
            }
            let next = next + 1;
            if next == expected.len() {
                Ok((true, Token::None))
            } else {
                Ok((true, Token::Literal { expected, next }))
            }
        }
        Token::Number(state) => {
            let (consumed, next) = number_byte(state, b)?;
            let token = match next {
                Some(state) => Token::Number(state),
                None => Token::None,
            };
            Ok((consumed, token))
        }
    }
}

fn string_byte(state: StringState, b: u8) -> Result<(bool, Token), &'static str> {
    let (done, state) = match state {
        StringState::Normal => {
            if b == b'"' {
                (true, StringState::Normal)
            } else if b == b'\\' {
                (false, StringState::Escape)
            } else if b < 0x20 {
                return Err("invalid JSON string control");
            } else {
                (false, StringState::Normal)
            }
        }
        StringState::Escape => match b {
            b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => (false, StringState::Normal),
            b'u' => (
                false,
                StringState::Unicode {
                    left: 4,
                    value: 0,
                    low: false,
                },
            ),
            _ => return Err("invalid JSON escape"),
        },
        StringState::Unicode { left, value, low } => {
            let Some(digit) = hex_value(b) else {
                return Err("invalid JSON escape");
            };
            let value = (value << 4) | digit;
            let left = left - 1;
            if left == 0 {
                if low {
                    if !(0xDC00..=0xDFFF).contains(&value) {
                        return Err("invalid JSON escape");
                    }
                    (false, StringState::Normal)
                } else if (0xD800..=0xDBFF).contains(&value) {
                    (false, StringState::HighSlash)
                } else if (0xDC00..=0xDFFF).contains(&value) {
                    return Err("invalid JSON escape");
                } else {
                    (false, StringState::Normal)
                }
            } else {
                (false, StringState::Unicode { left, value, low })
            }
        }
        StringState::HighSlash => {
            if b != b'\\' {
                return Err("invalid JSON escape");
            }
            (false, StringState::HighU)
        }
        StringState::HighU => {
            if b != b'u' {
                return Err("invalid JSON escape");
            }
            (
                false,
                StringState::Unicode {
                    left: 4,
                    value: 0,
                    low: true,
                },
            )
        }
    };
    let token = if done {
        Token::None
    } else {
        Token::String(state)
    };
    Ok((true, token))
}

fn number_byte(state: NumberState, b: u8) -> Result<(bool, Option<NumberState>), &'static str> {
    let terminator = is_json_space(b) || matches!(b, b',' | b'}' | b']');
    let next = match state {
        NumberState::Minus => match b {
            b'0' => NumberState::Zero,
            b'1'..=b'9' => NumberState::Integer,
            _ => return Err("invalid JSON number"),
        },
        NumberState::Zero => match b {
            b'.' => NumberState::Dot,
            b'e' | b'E' => NumberState::Exponent,
            _ if terminator => return Ok((false, None)),
            _ => return Err("invalid JSON number"),
        },
        NumberState::Integer => match b {
            b'0'..=b'9' => NumberState::Integer,
            b'.' => NumberState::Dot,
            b'e' | b'E' => NumberState::Exponent,
            _ if terminator => return Ok((false, None)),
            _ => return Err("invalid JSON number"),
        },
        NumberState::Dot => match b {
            b'0'..=b'9' => NumberState::Fraction,
            _ => return Err("invalid JSON number"),
        },
        NumberState::Fraction => match b {
            b'0'..=b'9' => NumberState::Fraction,
            b'e' | b'E' => NumberState::Exponent,
            _ if terminator => return Ok((false, None)),
            _ => return Err("invalid JSON number"),
        },
        NumberState::Exponent => match b {
            b'+' | b'-' => NumberState::ExponentSign,
            b'0'..=b'9' => NumberState::ExponentDigits,
            _ => return Err("invalid JSON number"),
        },
        NumberState::ExponentSign => match b {
            b'0'..=b'9' => NumberState::ExponentDigits,
            _ => return Err("invalid JSON number"),
        },
        NumberState::ExponentDigits => match b {
            b'0'..=b'9' => NumberState::ExponentDigits,
            _ if terminator => return Ok((false, None)),
            _ => return Err("invalid JSON number"),
        },
    };
    Ok((true, Some(next)))
}

fn hex_value(b: u8) -> Option<u16> {
    match b {
        b'0'..=b'9' => Some(u16::from(b - b'0')),
        b'a'..=b'f' => Some(u16::from(b - b'a') + 10),
        b'A'..=b'F' => Some(u16::from(b - b'A') + 10),
        _ => None,
    }
}

pub(super) fn json_space_only(text: &str) -> bool {
    text.bytes().all(is_json_space)
}

fn is_json_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_cross_piece_object_preserves_raw_and_tail() {
        let raw = r#"{"op":"vision.type","text":"brace } \" slash \\ \u4e2d \uD83D\uDE00","n":[0,-1,2.5,3e+2,true,false,null],"o":{"k":[]}}"#;
        let mut frames = Frames::default();
        let mut got = String::new();
        for ch in raw.chars() {
            let piece = ch.to_string();
            let mut rest = piece.as_str();
            if let Some(value) = frames.step(&mut rest).unwrap() {
                assert!(rest.is_empty());
                got.push_str(&value);
            }
        }
        assert_eq!(got, raw);
        assert!(frames.pending().is_empty());
        let input = format!(" \t\r\n{raw} \n");
        let mut rest = input.as_str();
        assert_eq!(frames.step(&mut rest).unwrap().unwrap(), raw);
        assert!(frames.step(&mut rest).unwrap().is_none());
        assert!(rest.is_empty());
    }

    #[test]
    fn invalid_prefixes_fail_before_the_object_closes() {
        for bad in [
            "{\"text\":\"a\n",
            r#"{"text":"a\x"#,
            r#"{"text":"\u12G"#,
            r#"{"text":"\uD800x"#,
            r#"{"text":"\uDC00"#,
            r#"{"a":[1}"#,
            r#"{"a":]"#,
            r#"{"a":]"#,
            r#"{"a":tx"#,
            r#"{"a":01"#,
            r#"{"a":1.}"#,
            r#"{"a":truee"#,
            r#"{"a":1,}"#,
            r#"{"a" 1}"#,
        ] {
            let mut frames = Frames::default();
            let mut input = bad;
            assert!(frames.step(&mut input).is_err(), "{bad}");
        }
    }

    #[test]
    fn unfinished_valid_prefix_waits_and_tail_is_json_space_only() {
        let mut frames = Frames::default();
        let mut input = r#"{"a":"\"#;
        assert!(frames.step(&mut input).unwrap().is_none());
        assert!(json_space_only(" \t\r\n"));
        assert!(!json_space_only(" {\"op\":\"look\"}"));
    }
}
