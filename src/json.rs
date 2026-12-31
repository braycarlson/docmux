use crate::bytes::{Sink, range_from_u32, range_from_usize, u32_from_usize, utf8_encode};
use crate::error::{Error, Result};
use crate::xml::BytePush;
use core::ops::Range;

const BYTE_ORDER_MARK: &[u8] = b"\xEF\xBB\xBF";
const EXPONENT_MAGNITUDE_MAX: i64 = 1 << 20;
const NESTING_DEPTH_MAX: u32 = 256;

fn malformed(source: &[u8], offset: usize) -> Error {
    assert!(offset <= source.len());

    Error::JSONMalformed { offset: u32_from_usize(offset) }
}

fn whitespace_skip(source: &[u8], position: usize) -> usize {
    assert!(position <= source.len());

    let rest = &source[position..];
    let skipped = rest.iter().position(|byte| !byte.is_ascii_whitespace()).unwrap_or(rest.len());
    let end = position + skipped;

    assert!(end <= source.len());

    end
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Expect {
    Key,
    Separator,
    Value,
}

struct StringMatch<'a> {
    equal: bool,
    expected: &'a [u8],
    position: usize,
}

impl BytePush for StringMatch<'_> {
    fn byte_push(&mut self, byte: u8) -> Result<()> {
        assert!(self.position < usize::MAX);

        let matches = self.expected.get(self.position) == Some(&byte);
        self.equal = self.equal && matches;
        self.position += 1;

        Ok(())
    }
}

const fn json_whitespace(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r')
}

fn json_whitespace_skip(source: &[u8], position: usize) -> usize {
    assert!(position <= source.len());

    let rest = &source[position..];
    let skipped = rest.iter().position(|&byte| !json_whitespace(byte)).unwrap_or(rest.len());
    let end = position + skipped;

    assert!(end <= source.len());

    end
}

pub(crate) fn validate(source: &[u8]) -> Result<u32> {
    let root = if source.starts_with(BYTE_ORDER_MARK) { BYTE_ORDER_MARK.len() } else { 0 };
    let mut objects = [false; NESTING_DEPTH_MAX as usize];
    let mut depth: u32 = 0;
    let mut expect = Expect::Value;
    let mut position = root;

    for _ in 0..=source.len() {
        position = json_whitespace_skip(source, position);
        let root_closed = expect == Expect::Separator && depth == 0;

        if root_closed {
            if position != source.len() {
                return Err(malformed(source, position));
            }

            return Ok(u32_from_usize(root));
        }

        let Some(&byte) = source.get(position) else {
            return Err(malformed(source, position));
        };

        match expect {
            Expect::Key => {
                if byte != b'"' {
                    return Err(malformed(source, position));
                }

                position = json_whitespace_skip(source, string_validate(source, position)?);

                if source.get(position) != Some(&b':') {
                    return Err(malformed(source, position));
                }

                position += 1;
                expect = Expect::Value;
            }
            Expect::Separator => {
                let object = objects[(depth - 1) as usize];

                match (byte, object) {
                    (b',', true) => expect = Expect::Key,
                    (b',', false) => expect = Expect::Value,
                    (b'}', true) | (b']', false) => depth -= 1,
                    _ => return Err(malformed(source, position)),
                }

                position += 1;
            }
            Expect::Value => {
                position = value_validate(source, position, &mut objects, &mut depth, &mut expect)?;
            }
        }
    }

    Err(malformed(source, position))
}

fn value_validate(
    source: &[u8],
    start: usize,
    objects: &mut [bool; NESTING_DEPTH_MAX as usize],
    depth: &mut u32,
    expect: &mut Expect,
) -> Result<usize> {
    assert!(start < source.len());
    assert!(*depth <= NESTING_DEPTH_MAX);

    let byte = source[start];

    if !matches!(byte, b'{' | b'[') {
        let end = match byte {
            b'"' => string_validate(source, start)?,
            b'-' | b'0'..=b'9' => number_validate(source, start)?,
            b't' | b'f' | b'n' => literal_validate(source, start)?,
            _ => return Err(malformed(source, start)),
        };

        *expect = Expect::Separator;

        assert!(end <= source.len());

        return Ok(end);
    }

    if *depth == NESTING_DEPTH_MAX {
        return Err(malformed(source, start));
    }

    let object = byte == b'{';
    let inner = json_whitespace_skip(source, start + 1);
    let close = if object { b'}' } else { b']' };

    if source.get(inner) == Some(&close) {
        *expect = Expect::Separator;

        assert!(inner < source.len());

        return Ok(inner + 1);
    }

    objects[*depth as usize] = object;
    *depth += 1;
    *expect = if object { Expect::Key } else { Expect::Value };

    Ok(inner)
}

fn literal_validate(source: &[u8], start: usize) -> Result<usize> {
    assert!(start < source.len());

    let literal: &[u8] = match source[start] {
        b't' => b"true",
        b'f' => b"false",
        b'n' => b"null",
        _ => unreachable!("byte {start} does not open a literal"),
    };

    if !source[start..].starts_with(literal) {
        return Err(malformed(source, start));
    }

    let end = start + literal.len();

    assert!(end <= source.len());

    Ok(end)
}

fn digits_skip(source: &[u8], position: usize) -> usize {
    assert!(position <= source.len());

    let rest = &source[position..];
    let end = position + rest.iter().position(|byte| !byte.is_ascii_digit()).unwrap_or(rest.len());

    assert!(end <= source.len());

    end
}

fn number_validate(source: &[u8], start: usize) -> Result<usize> {
    assert!(start < source.len());

    let mut position = start + usize::from(source[start] == b'-');

    match source.get(position) {
        Some(b'0') => position += 1,
        Some(b'1'..=b'9') => position = digits_skip(source, position),
        _ => return Err(malformed(source, position)),
    }

    if source.get(position) == Some(&b'.') {
        let digits = position + 1;
        position = digits_skip(source, digits);

        if position == digits {
            return Err(malformed(source, position));
        }
    }

    if matches!(source.get(position), Some(b'e' | b'E')) {
        position += 1;
        position += usize::from(matches!(source.get(position), Some(b'+' | b'-')));

        let digits = position;
        position = digits_skip(source, digits);

        if position == digits {
            return Err(malformed(source, position));
        }
    }

    assert!(position > start);

    Ok(position)
}

fn string_validate(source: &[u8], start: usize) -> Result<usize> {
    assert!(start < source.len());
    assert!(source[start] == b'"');

    let mut position = start + 1;

    for _ in 0..source.len() {
        let Some(&byte) = source.get(position) else {
            return Err(malformed(source, start));
        };

        match byte {
            b'"' => {
                assert!(position < source.len());

                return Ok(position + 1);
            }
            0x00..=0x1F => return Err(malformed(source, position)),
            b'\\' => {
                let length = escape_decode(&source[position..]).map_or(0, |(_, length)| length);

                if length == 0 {
                    return Err(malformed(source, position));
                }

                position += length as usize;
            }
            _ => position += 1,
        }
    }

    Err(malformed(source, start))
}

pub(crate) fn value_end(source: &[u8], start: usize) -> Result<usize> {
    assert!(start <= source.len());

    let value_start = whitespace_skip(source, start);

    if value_start >= source.len() {
        return Err(malformed(source, value_start));
    }

    let end = match source[value_start] {
        b'"' => string_end(source, value_start)?,
        b'{' | b'[' => container_end(source, value_start)?,
        _ => scalar_end(source, value_start)?,
    };

    assert!(end > value_start);
    assert!(end <= source.len());

    Ok(end)
}

fn value_end_validated(source: &[u8], start: usize) -> usize {
    assert!(start < source.len());

    let Ok(end) = value_end(source, start) else {
        unreachable!("validated JSON holds a whole value at byte {start}");
    };

    assert!(end <= source.len());

    end
}

fn scalar_end(source: &[u8], start: usize) -> Result<usize> {
    assert!(start < source.len());

    let rest = &source[start..];

    let length = rest
        .iter()
        .position(|&byte| {
            byte == b',' || byte == b'}' || byte == b']' || byte.is_ascii_whitespace()
        })
        .unwrap_or(rest.len());

    if length == 0 {
        return Err(malformed(source, start));
    }

    let end = start + length;

    assert!(end <= source.len());

    Ok(end)
}

fn string_end(source: &[u8], start: usize) -> Result<usize> {
    assert!(start < source.len());
    assert!(source[start] == b'"');

    let mut escaped = false;

    for (index, &byte) in source.iter().enumerate().skip(start + 1) {
        if escaped {
            escaped = false;

            continue;
        }

        if byte == b'"' {
            assert!(index < source.len());

            return Ok(index + 1);
        }

        escaped = byte == b'\\';
    }

    Err(malformed(source, start))
}

fn container_end(source: &[u8], start: usize) -> Result<usize> {
    assert!(start < source.len());
    assert!(source[start] == b'{' || source[start] == b'[');

    let mut depth: u32 = 0;
    let mut position = start;

    for _ in 0..source.len() {
        if position >= source.len() {
            break;
        }

        match source[position] {
            b'"' => {
                position = string_end(source, position)?;

                continue;
            }
            b'{' | b'[' => {
                depth += 1;

                if depth > NESTING_DEPTH_MAX {
                    return Err(malformed(source, position));
                }
            }
            b'}' | b']' => {
                depth -= 1;

                if depth == 0 {
                    assert!(position < source.len());

                    return Ok(position + 1);
                }
            }
            _ => {}
        }

        position += 1;
    }

    Err(malformed(source, start))
}

pub(crate) fn object_expect(source: &[u8], value: &Range<u32>) -> Result<()> {
    assert!(value.end as usize <= source.len());

    let position = whitespace_skip(source, value.start as usize);

    if position >= value.end as usize {
        return Err(malformed(source, position));
    }

    if source[position] != b'{' {
        return Err(malformed(source, position));
    }

    Ok(())
}

#[derive(Clone, Debug)]
pub(crate) struct Object<'a> {
    pub(crate) range: Range<u32>,
    pub(crate) source: &'a [u8],
}

impl Object<'_> {
    pub(crate) fn field(&self, key: &[u8]) -> Option<Range<u32>> {
        assert!(self.range.end as usize <= self.source.len());
        assert_ne!(key, []);

        let source = self.source;
        let end = self.range.end as usize;
        let open = whitespace_skip(source, self.range.start as usize);

        assert!(open < end);
        assert!(source[open] == b'{');

        let mut position = open + 1;

        for _ in 0..self.range.len() {
            position = whitespace_skip(source, position);

            assert!(position < end);

            if source[position] == b'}' {
                return None;
            }

            if source[position] == b',' {
                position += 1;

                continue;
            }

            assert!(source[position] == b'"');

            let name = position..value_end_validated(source, position);
            let colon = whitespace_skip(source, name.end);

            assert!(source[colon] == b':');

            let value_start = whitespace_skip(source, colon + 1);
            let value_end = value_end_validated(source, value_start);

            assert!(value_end < end);

            let Ok(matched) = self.string_equals(range_from_usize(&name), key) else {
                unreachable!("validated JSON holds a string key at byte {}", name.start);
            };

            if matched {
                return Some(range_from_usize(&(value_start..value_end)));
            }

            position = value_end;
        }

        unreachable!("validated JSON closes the object opened at byte {}", self.range.start)
    }

    fn string_equals(&self, string: Range<u32>, expected: &[u8]) -> Result<bool> {
        assert!(string.end as usize <= self.source.len());

        let body = string_raw(self.source, string.clone())?;

        if !body.contains(&b'\\') {
            return Ok(body == expected);
        }

        let mut matcher = StringMatch { equal: true, expected, position: 0 };

        string_decode(self.source, string, &mut matcher)?;

        Ok(matcher.equal && matcher.position == expected.len())
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ArrayItems {
    done: bool,
    end: u32,
    position: u32,
    remaining: u32,
}

impl ArrayItems {
    pub(crate) const EMPTY: Self = Self { done: true, end: 0, position: 0, remaining: 0 };

    pub(crate) fn new(source: &[u8], array: &Range<u32>) -> Self {
        assert!(array.end as usize <= source.len());

        let position = whitespace_skip(source, array.start as usize);

        assert!(position < array.end as usize);
        assert!(source[position] == b'[');

        Self {
            done: false,
            end: array.end,
            position: u32_from_usize(position + 1),
            remaining: u32_from_usize(array.len()),
        }
    }

    pub(crate) fn next(&mut self, source: &[u8]) -> Option<Range<u32>> {
        assert!(self.end as usize <= source.len());

        if self.done {
            return None;
        }

        for _ in 0..self.remaining.max(1) {
            let start = whitespace_skip(source, self.position as usize);
            self.position = u32_from_usize(start);

            assert!(self.position < self.end);

            match source[start] {
                b']' => {
                    self.done = true;

                    return None;
                }
                b',' => self.position += 1,
                _ => {
                    let end = value_end_validated(source, start);

                    assert!(end > start);
                    assert!(end < self.end as usize);

                    self.position = u32_from_usize(end);

                    return Some(range_from_usize(&(start..end)));
                }
            }
        }

        unreachable!("validated JSON closes the array before byte {}", self.position)
    }
}

pub(crate) fn string_decode<P: BytePush>(
    source: &[u8],
    range: Range<u32>,
    out: &mut P,
) -> Result<()> {
    assert!(range.end as usize <= source.len());

    let body = string_raw(source, range.clone())?;
    let mut index = 0usize;

    assert!(body.len() + 2 == range.len());

    for _ in 0..body.len() {
        if index >= body.len() {
            break;
        }

        let byte = body[index];

        if byte != b'\\' {
            out.byte_push(byte)?;
            index += 1;

            continue;
        }

        let offset = range.start as usize + 1 + index;

        let (code_point, length) =
            escape_decode(&body[index..]).ok_or_else(|| malformed(source, offset))?;

        let mut encoded = [0u8; 4];
        let encoded_length = utf8_encode(code_point, &mut encoded);

        assert!(encoded_length >= 1);

        for &encoded_byte in &encoded[..encoded_length] {
            out.byte_push(encoded_byte)?;
        }

        index += length as usize;
    }

    assert!(index == body.len());

    Ok(())
}

fn escape_decode(rest: &[u8]) -> Option<(u32, u32)> {
    assert_ne!(rest, []);
    assert!(rest[0] == b'\\');

    let code = *rest.get(1)?;

    let code_point = match code {
        b'"' => u32::from(b'"'),
        b'\\' => u32::from(b'\\'),
        b'/' => u32::from(b'/'),
        b'b' => 0x08,
        b'f' => 0x0c,
        b'n' => u32::from(b'\n'),
        b'r' => u32::from(b'\r'),
        b't' => u32::from(b'\t'),
        b'u' => return unicode_escape_decode(rest),
        _ => return None,
    };

    Some((code_point, 2))
}

fn hex4(bytes: &[u8]) -> Option<u32> {
    if bytes.len() < 4 {
        return None;
    }

    let mut value: u32 = 0;

    for &byte in &bytes[..4] {
        value = value * 16 + char::from(byte).to_digit(16)?;
    }

    assert!(value <= 0xFFFF);

    Some(value)
}

fn unicode_escape_decode(rest: &[u8]) -> Option<(u32, u32)> {
    assert!(rest.len() >= 2);
    assert!(rest[1] == b'u');

    let high = hex4(&rest[2..])?;

    if (0xD800..0xDC00).contains(&high) {
        if rest.len() < 12 {
            return Some((u32::from(char::REPLACEMENT_CHARACTER), 6));
        }

        if rest.get(6..8) != Some(&b"\\u"[..]) {
            return Some((u32::from(char::REPLACEMENT_CHARACTER), 6));
        }

        let low = hex4(&rest[8..])?;

        if (0xDC00..0xE000).contains(&low) {
            let code_point = 0x10000 + ((high - 0xD800) << 10u32) + (low - 0xDC00);

            return Some((code_point, 12));
        }

        return Some((u32::from(char::REPLACEMENT_CHARACTER), 6));
    }

    Some((high, 6))
}

pub(crate) fn string_raw(source: &[u8], range: Range<u32>) -> Result<&[u8]> {
    assert!(range.end as usize <= source.len());

    let raw = &source[range_from_u32(&range)];
    let quoted = raw.len() >= 2 && raw[0] == b'"' && raw[raw.len() - 1] == b'"';

    if !quoted {
        return Err(Error::JSONMalformed { offset: range.start });
    }

    Ok(&raw[1..raw.len() - 1])
}

pub(crate) fn number_u32(source: &[u8], range: Range<u32>) -> Option<u32> {
    assert!(range.end as usize <= source.len());

    let raw = &source[range_from_u32(&range)];
    let quoted = raw.len() >= 2 && raw[0] == b'"' && raw[raw.len() - 1] == b'"';
    let text = if quoted { &raw[1..raw.len() - 1] } else { raw };
    let (negative, unsigned) = text.strip_prefix(b"-").map_or((false, text), |rest| (true, rest));
    let integer_length = digits_skip(unsigned, 0);

    if integer_length == 0 {
        return None;
    }

    let (fraction, exponent) = number_tail_parse(&unsigned[integer_length..])?;

    if negative {
        return Some(0);
    }

    let digits_before_point = i64::try_from(integer_length).unwrap_or(i64::MAX) + exponent;
    let integer = &unsigned[..integer_length];
    let mut value: u64 = 0;
    let mut digit_count: i64 = 0;

    for &digit in integer.iter().chain(fraction) {
        if digit_count >= digits_before_point {
            break;
        }

        value = value * 10 + u64::from(digit - b'0');
        digit_count += 1;

        if value > u64::from(u32::MAX) {
            return Some(u32::MAX);
        }
    }

    let padding = (digits_before_point - digit_count).clamp(0, 11);

    for _ in 0..padding {
        value = (value * 10).min(u64::from(u32::MAX) + 1);
    }

    Some(u32::try_from(value).unwrap_or(u32::MAX))
}

fn number_tail_parse(tail: &[u8]) -> Option<(&[u8], i64)> {
    let mut rest = tail;
    let mut fraction: &[u8] = &[];

    if let Some(after) = rest.strip_prefix(b".") {
        let length = digits_skip(after, 0);

        if length == 0 {
            return None;
        }

        fraction = &after[..length];
        rest = &after[length..];
    }

    let Some((&(b'e' | b'E'), after)) = rest.split_first() else {
        return rest.is_empty().then_some((fraction, 0));
    };

    let (sign, digits) = match after.split_first() {
        Some((b'-', digits)) => (-1, digits),
        Some((b'+', digits)) => (1, digits),
        _ => (1, after),
    };

    if digits.is_empty() {
        return None;
    }

    if !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }

    let mut magnitude: i64 = 0;

    for &digit in digits {
        magnitude = (magnitude * 10 + i64::from(digit - b'0')).min(EXPONENT_MAGNITUDE_MAX);
    }

    Some((fraction, sign * magnitude))
}

pub(crate) fn string_write(sink: &mut Sink<'_>, bytes: &[u8]) -> Result<()> {
    sink.write_byte(b'"')?;
    string_body_write(sink, bytes)?;

    sink.write_byte(b'"')
}

pub(crate) fn string_body_write(sink: &mut Sink<'_>, bytes: &[u8]) -> Result<()> {
    const HEX: &[u8; 16] = b"0123456789abcdef";

    for &byte in bytes {
        match byte {
            b'"' => sink.write(b"\\\"")?,
            b'\\' => sink.write(b"\\\\")?,
            b'\n' => sink.write(b"\\n")?,
            b'\r' => sink.write(b"\\r")?,
            b'\t' => sink.write(b"\\t")?,
            _ => {
                if byte < 0x20 {
                    sink.write(b"\\u00")?;
                    sink.write_byte(HEX[usize::from(byte >> 4u8)])?;
                    sink.write_byte(HEX[usize::from(byte & 0x0f)])?;
                } else {
                    sink.write_byte(byte)?;
                }
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        ArrayItems,
        Object,
        number_u32,
        object_expect,
        string_decode,
        string_raw,
        string_write,
        validate,
        value_end,
    };
    use crate::bytes::{Sink, range_from_u32, u32_from_usize};
    use crate::error::Error;
    use core::str;

    #[test]
    fn finds_fields_in_any_order() {
        let source = br#"{"content":[{"a":1},{"b":[1,2]}],"type":"doc","n":42,"ok":true}"#;
        let object = 0..u32_from_usize(source.len());
        let kind = Object { range: object.clone(), source }.field(b"type").unwrap();

        assert_eq!(string_raw(source, kind).unwrap(), b"doc");

        let number = Object { range: object.clone(), source }.field(b"n").unwrap();

        assert_eq!(number_u32(source, number), Some(42));
        assert_eq!(Object { range: object.clone(), source }.field(b"missing"), None);

        let content = Object { range: object, source }.field(b"content").unwrap();
        let mut items = ArrayItems::new(source, &content);
        let first = items.next(source).unwrap();

        assert_eq!(&source[range_from_u32(&first)], b"{\"a\":1}");

        let second = items.next(source).unwrap();
        let third = items.next(source);

        assert_eq!(&source[range_from_u32(&second)], b"{\"b\":[1,2]}");
        assert_eq!(third, None);
    }

    #[test]
    fn decodes_and_encodes_strings() {
        let source = "\"a\\\"b\\\\c\\n\u{e9}\u{1f600}\\ud83d\\ude00\\ud83d\"".as_bytes();
        let mut decoded = [0u8; 32];
        let mut decoded_sink = Sink::new(&mut decoded);

        string_decode(source, 0..u32_from_usize(source.len()), &mut decoded_sink).unwrap();
        assert_eq!(decoded_sink.written(), "a\"b\\c\n\u{e9}\u{1f600}\u{1f600}\u{fffd}".as_bytes());

        let mut encoded = [0u8; 32];
        let mut encoded_sink = Sink::new(&mut encoded);

        string_write(&mut encoded_sink, b"x\"\n\x01").unwrap();
        assert_eq!(encoded_sink.written(), br#""x\"\n\u0001""#);
    }

    #[test]
    fn rejects_unterminated() {
        assert_eq!(value_end(b"[1,2", 0), Err(Error::JSONMalformed { offset: 0 }));
        assert_eq!(value_end(b"\"abc", 0), Err(Error::JSONMalformed { offset: 0 }));

        assert_eq!(object_expect(b"[1]", &(0..3)), Err(Error::JSONMalformed { offset: 0 }));
    }

    fn number_of(text: &[u8]) -> Option<u32> {
        number_u32(text, 0..u32_from_usize(text.len()))
    }

    #[test]
    fn numbers_floor_and_clamp() {
        assert_eq!(number_of(b"2"), Some(2));
        assert_eq!(number_of(b"2.0"), Some(2));
        assert_eq!(number_of(b"2.9"), Some(2));
        assert_eq!(number_of(b"\"7\""), Some(7));
        assert_eq!(number_of(b"-3"), Some(0));
        assert_eq!(number_of(b"1e2"), Some(100));
        assert_eq!(number_of(b"1.5E+1"), Some(15));
        assert_eq!(number_of(b"150e-1"), Some(15));
        assert_eq!(number_of(b"0.5"), Some(0));
        assert_eq!(number_of(b"4294967295"), Some(u32::MAX));
        assert_eq!(number_of(b"4294967296"), Some(u32::MAX));
        assert_eq!(number_of(b"12345678901"), Some(u32::MAX));
        assert_eq!(number_of(b"1e999999999"), Some(u32::MAX));
        assert_eq!(number_of(b"1e-999999999"), Some(0));
        assert_eq!(number_of(b"null"), None);
        assert_eq!(number_of(b"\"x\""), None);
        assert_eq!(number_of(b"1."), None);
        assert_eq!(number_of(b"1e"), None);
        assert_eq!(number_of(b"-"), None);
    }

    #[test]
    fn numbers_match_a_reference_on_integers() {
        let mut text = [0u8; 24];

        for value in (0u64..20_000).chain([u64::from(u32::MAX) - 1, u64::from(u32::MAX) + 7]) {
            let mut sink = Sink::new(&mut text);
            let narrow = u32::try_from(value.min(u64::from(u32::MAX))).unwrap();

            sink.write_u32(narrow).unwrap();
            let length = sink.length() as usize;

            assert_eq!(number_of(&text[..length]), Some(narrow));
        }
    }

    #[test]
    fn keys_compare_through_escapes() {
        let source = br#"{"t\u0079pe":"d\u006fc"}"#;
        let object = Object { range: 0..u32_from_usize(source.len()), source };
        let kind = object.field(b"type").unwrap();

        assert!(object.string_equals(kind.clone(), b"doc").unwrap());
        assert!(!object.string_equals(kind.clone(), b"do").unwrap());
        assert!(!object.string_equals(kind, b"docs").unwrap());
    }

    #[test]
    fn validation_accepts_exactly_rfc_8259() {
        let accepted: [&[u8]; 9] = [
            b"{}",
            b" [ ] ",
            b"\xEF\xBB\xBF{\"a\":1}",
            b"{\"a\":[1,-2.5e+3,true,false,null,\"\\u00e9\\n\"]}",
            b"0",
            b"\"x\"",
            b"[[[]]]",
            b"{\"a\":{\"b\":{}}}",
            b"-0.0E-0",
        ];

        let rejected: [&[u8]; 18] = [
            b"",
            b"{",
            b"{}}",
            b"{} x",
            b"[1,]",
            b"[,1]",
            b"{\"a\" 1}",
            b"{\"a\":1,}",
            b"{1:2}",
            b"[01]",
            b"[1.]",
            b"[.5]",
            b"[tru]",
            b"[\"\t\"]",
            b"[\"\\x\"]",
            b"[\"\\u12\"]",
            b"[1 2]",
            b"\x0C[]",
        ];

        for source in accepted {
            assert!(validate(source).is_ok(), "{:?}", str::from_utf8(source));
        }

        for source in rejected {
            assert!(validate(source).is_err(), "{:?}", str::from_utf8(source));
        }

        assert_eq!(validate(b"\xEF\xBB\xBF[]"), Ok(3));
    }

    #[test]
    fn validation_bounds_nesting() {
        let mut deep = [b'['; 600];

        deep[300..].fill(b']');

        assert_eq!(validate(&deep), Err(Error::JSONMalformed { offset: 256 }));
        assert_eq!(validate(&deep[44..556]), Ok(0));
    }
}
