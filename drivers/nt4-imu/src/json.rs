//! The NT4 control messages a subscriber reads: a JSON array of `{"method": ..., "params":
//! {...}}`. This reader takes each message's method and its params' `name`, `id` and `type`, and
//! skips the rest. A string is kept as its raw bytes between the quotes; [`same`] compares one
//! with a plain name, escapes decoded (a server may write `/` as `\/`, and one does). Nothing is
//! allocated but by [`unescape`].

/// One control message, as far as a subscriber needs it.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Message<'a> {
    pub method: &'a [u8],
    pub name: Option<&'a [u8]>,
    pub id: Option<i64>,
    pub ty: Option<&'a [u8]>,
}

/// The characters of a raw JSON string, escapes decoded; `None` for an escape that is not valid
/// or a `\u` surrogate (never in a topic name or type).
fn decoded(raw: &[u8]) -> impl Iterator<Item = Option<char>> + '_ {
    let mut chars = core::str::from_utf8(raw).ok().map(str::chars);
    let mut broken = chars.is_none();
    core::iter::from_fn(move || {
        if broken {
            broken = false;
            return Some(None);
        }
        let chars = chars.as_mut()?;
        let c = chars.next()?;
        if c != '\\' {
            return Some(Some(c));
        }
        Some(match chars.next() {
            Some('"') => Some('"'),
            Some('\\') => Some('\\'),
            Some('/') => Some('/'),
            Some('b') => Some('\u{8}'),
            Some('f') => Some('\u{c}'),
            Some('n') => Some('\n'),
            Some('r') => Some('\r'),
            Some('t') => Some('\t'),
            Some('u') => {
                let hex: String = chars.by_ref().take(4).collect();
                u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32)
            }
            _ => None,
        })
    })
}

/// Whether the raw JSON string `raw` says `plain`.
pub fn same(raw: &[u8], plain: &str) -> bool {
    let mut want = plain.chars();
    for c in decoded(raw) {
        if c.is_none() || c != want.next() {
            return false;
        }
    }
    want.next().is_none()
}

/// The raw JSON string `raw`, escapes decoded.
pub fn unescape(raw: &[u8]) -> Option<String> {
    decoded(raw).collect()
}

/// The text is not JSON this reader can walk.
#[derive(Debug, PartialEq, Eq)]
pub struct Bad;

/// Calls `each` with every message of `text`, in order.
pub fn messages<'a>(text: &'a [u8], mut each: impl FnMut(Message<'a>)) -> Result<(), Bad> {
    let mut p = Parser { s: text, at: 0 };
    p.expect(b'[')?;
    if p.peek()? == b']' {
        return Ok(());
    }
    loop {
        each(p.message()?);
        match p.next()? {
            b',' => {}
            b']' => return Ok(()),
            _ => return Err(Bad),
        }
    }
}

struct Parser<'a> {
    s: &'a [u8],
    at: usize,
}

impl<'a> Parser<'a> {
    fn peek(&mut self) -> Result<u8, Bad> {
        while let Some(&b) = self.s.get(self.at) {
            if !b.is_ascii_whitespace() {
                return Ok(b);
            }
            self.at += 1;
        }
        Err(Bad)
    }

    fn next(&mut self) -> Result<u8, Bad> {
        let b = self.peek()?;
        self.at += 1;
        Ok(b)
    }

    fn expect(&mut self, want: u8) -> Result<(), Bad> {
        if self.next()? == want {
            Ok(())
        } else {
            Err(Bad)
        }
    }

    /// A string's raw bytes, between its quotes.
    fn string(&mut self) -> Result<&'a [u8], Bad> {
        self.expect(b'"')?;
        let start = self.at;
        loop {
            match *self.s.get(self.at).ok_or(Bad)? {
                b'"' => {
                    self.at += 1;
                    return Ok(&self.s[start..self.at - 1]);
                }
                b'\\' => self.at += 2,
                _ => self.at += 1,
            }
        }
    }

    /// A number: its value when it is a whole number that fits in an i64.
    fn number(&mut self) -> Result<Option<i64>, Bad> {
        self.peek()?;
        let start = self.at;
        while self
            .s
            .get(self.at)
            .is_some_and(|b| b.is_ascii_digit() || matches!(b, b'-' | b'+' | b'.' | b'e' | b'E'))
        {
            self.at += 1;
        }
        let text = core::str::from_utf8(&self.s[start..self.at]).map_err(|_| Bad)?;
        if text.is_empty() {
            return Err(Bad);
        }
        Ok(text.parse::<i64>().ok())
    }

    fn skip(&mut self) -> Result<(), Bad> {
        match self.peek()? {
            b'"' => self.string().map(|_| ()),
            b'{' => self.object(|p, _| p.skip()),
            b'[' => {
                self.at += 1;
                if self.peek()? == b']' {
                    self.at += 1;
                    return Ok(());
                }
                loop {
                    self.skip()?;
                    match self.next()? {
                        b',' => {}
                        b']' => return Ok(()),
                        _ => return Err(Bad),
                    }
                }
            }
            b't' | b'f' | b'n' => {
                while self.s.get(self.at).is_some_and(u8::is_ascii_alphabetic) {
                    self.at += 1;
                }
                Ok(())
            }
            _ => self.number().map(|_| ()),
        }
    }

    /// Walks an object, calling `field` with each key; `field` reads or skips its value.
    fn object(
        &mut self,
        mut field: impl FnMut(&mut Self, &'a [u8]) -> Result<(), Bad>,
    ) -> Result<(), Bad> {
        self.expect(b'{')?;
        if self.peek()? == b'}' {
            self.at += 1;
            return Ok(());
        }
        loop {
            let key = self.string()?;
            self.expect(b':')?;
            field(self, key)?;
            match self.next()? {
                b',' => {}
                b'}' => return Ok(()),
                _ => return Err(Bad),
            }
        }
    }

    fn message(&mut self) -> Result<Message<'a>, Bad> {
        let mut m = Message::default();
        self.object(|p, key| match key {
            b"method" => {
                m.method = p.string()?;
                Ok(())
            }
            b"params" if p.peek()? == b'{' => p.object(|p, key| match key {
                b"name" if p.peek()? == b'"' => {
                    m.name = Some(p.string()?);
                    Ok(())
                }
                b"type" if p.peek()? == b'"' => {
                    m.ty = Some(p.string()?);
                    Ok(())
                }
                b"id" if p.peek()? != b'"' => {
                    m.id = p.number()?;
                    Ok(())
                }
                _ => p.skip(),
            }),
            _ => p.skip(),
        })?;
        Ok(m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn announces_and_unannounces_are_read() {
        let text = br#"[{"method":"announce","params":{"name":"/imu/data","id":7,"type":"struct:IMUData","pubuid":3,"properties":{"retained":true,"list":[1,2.5,null,"x"]}}},
            {"method": "unannounce", "params": {"name": "/a\"b", "id": -4}}, {"method":"properties","params":{}}]"#;
        let mut got = Vec::new();
        messages(text, |m| got.push(m)).unwrap();
        assert_eq!(got.len(), 3);
        assert_eq!(got[0].method, b"announce");
        assert_eq!(got[0].name, Some(&b"/imu/data"[..]));
        assert_eq!(got[0].id, Some(7));
        assert_eq!(got[0].ty, Some(&b"struct:IMUData"[..]));
        assert_eq!(got[1].method, b"unannounce");
        assert_eq!(got[1].name, Some(&br#"/a\"b"#[..]));
        assert_eq!(got[1].id, Some(-4));
        assert_eq!(
            got[2],
            Message {
                method: b"properties",
                ..Message::default()
            }
        );
        messages(b" [ ] ", |_| panic!("no message")).unwrap();
    }

    #[test]
    fn escaped_names_compare_as_their_text() {
        assert!(same(br"\/imu\/data", "/imu/data"));
        assert!(same(b"/imu/data", "/imu/data"));
        assert!(same(br"\u002fimu", "/imu"));
        assert!(same(br#"a\"b"#, "a\"b"));
        assert!(!same(br"\/imu\/dat", "/imu/data"));
        assert!(!same(br"\/imu\/data2", "/imu/data"));
        assert!(!same(br"\x", "x"), "not an escape");
        assert_eq!(unescape(br"struct:\/A").as_deref(), Some("struct:/A"));
        assert_eq!(unescape(br"\ud800"), None);
    }

    #[test]
    fn broken_text_is_refused() {
        assert_eq!(messages(b"{}", |_| {}), Err(Bad));
        assert_eq!(messages(br#"[{"method":"announce""#, |_| {}), Err(Bad));
        assert_eq!(
            messages(br#"[{"method":"a"} {"method":"b"}]"#, |_| {}),
            Err(Bad)
        );
    }
}
