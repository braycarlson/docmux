use crate::bytes::{DECIMAL_DIGIT_COUNT_MAX, Sink, decimal_format_u32, decimal_parse_u32};
use crate::error::Result;
use crate::json::string_body_write;
use crate::xml::BytePush;

pub(super) const MEDIA_KINDS: [&[u8]; 2] = [b"image", b"link"];
pub(super) const MEDIA_LAYOUT_DEFAULT: &[u8] = b"center";

pub(super) const MEDIA_LAYOUTS: [&[u8]; 6] =
    [b"align-end", b"align-start", b"full-width", b"wide", b"wrap-left", b"wrap-right"];

pub(super) const MEDIA_WIDTH_TYPES: [&[u8]; 2] = [b"percentage", b"pixel"];
pub(super) const BORDER_SIZE_MAX: u32 = 3;
const FIELD_COUNT: u32 = 10;
const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";
const PERCENTAGE_MAX: u32 = 100;
const QUERY_BYTES_MAX: usize = 200;
const REFERENCE_SCHEME: &[u8] = b"adf-media:";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct BorderColor {
    pub(super) digit_count: u8,
    pub(super) value: u32,
}

impl BorderColor {
    pub(super) fn parse(hex: &[u8]) -> Option<Self> {
        if !matches!(hex.len(), 6 | 8) {
            return None;
        }

        let mut value = 0u32;

        for &byte in hex {
            let digit =
                HEX_DIGITS.iter().position(|&candidate| candidate == byte.to_ascii_lowercase())?;

            value = (value << 4_u32) | u32::try_from(digit).ok()?;
        }

        assert!(hex.iter().all(u8::is_ascii_hexdigit));
        assert!(hex.len() == 8 || value <= 0x00FF_FFFF);

        Some(Self { digit_count: u8::try_from(hex.len()).ok()?, value })
    }

    pub(super) fn write(self, target: &mut impl BytePush) -> Result<()> {
        assert!(self.digit_count == 6 || self.digit_count == 8);
        assert!(self.digit_count == 8 || self.value <= 0x00FF_FFFF);

        for index in (0..u32::from(self.digit_count)).rev() {
            let nibble = (self.value >> (index * 4)) & 0xF;

            target.byte_push(HEX_DIGITS[nibble as usize])?;
        }

        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Border {
    pub(super) color: BorderColor,
    pub(super) size: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FieldValue {
    Absent,
    Color(BorderColor),
    Flag,
    Number(u32),
    Word(&'static [u8]),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MediaShape {
    Group,
    Inline,
    Single,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct MediaAttributes {
    pub(super) border: Option<Border>,
    pub(super) height: Option<u32>,
    pub(super) kind: Option<&'static [u8]>,
    pub(super) layout: Option<&'static [u8]>,
    pub(super) shape: MediaShape,
    pub(super) single_width: Option<u32>,
    pub(super) single_width_type: Option<&'static [u8]>,
    pub(super) width: Option<u32>,
}

impl MediaAttributes {
    pub(super) const SINGLE: Self = Self {
        border: None,
        height: None,
        kind: None,
        layout: None,
        shape: MediaShape::Single,
        single_width: None,
        single_width_type: None,
        width: None,
    };

    pub(super) const fn has_layout(&self) -> bool {
        self.layout.is_some() || self.single_width.is_some() || self.single_width_type.is_some()
    }

    pub(super) fn single_width_valid(&self) -> bool {
        assert!(self.single_width_type.is_none_or(|kind| MEDIA_WIDTH_TYPES.contains(&kind)));

        let pixel = self.single_width_type == Some(b"pixel".as_slice());

        if pixel {
            return self.single_width.is_some();
        }

        self.single_width.is_none_or(|width| width <= PERCENTAGE_MAX)
    }

    fn encode(&self, sink: &mut Sink<'_>) -> Result<()> {
        assert!(self.border.is_none_or(|border| (1..=BORDER_SIZE_MAX).contains(&border.size)));
        assert!(self.kind.is_none_or(|kind| MEDIA_KINDS.contains(&kind)));
        assert!(self.layout.is_none_or(|layout| MEDIA_LAYOUTS.contains(&layout)));
        assert!(self.single_width_type.is_none_or(|kind| MEDIA_WIDTH_TYPES.contains(&kind)));

        let (border_color, border_size) =
            self.border.map_or((FieldValue::Absent, FieldValue::Absent), |border| {
                (FieldValue::Color(border.color), FieldValue::Number(border.size))
            });

        let (group, inline) = match self.shape {
            MediaShape::Group => (FieldValue::Flag, FieldValue::Absent),
            MediaShape::Inline => (FieldValue::Absent, FieldValue::Flag),
            MediaShape::Single => (FieldValue::Absent, FieldValue::Absent),
        };

        let fields: [(&[u8], FieldValue); FIELD_COUNT as usize] = [
            (b"border-color", border_color),
            (b"border-size", border_size),
            (b"group", group),
            (b"height", self.height.map_or(FieldValue::Absent, FieldValue::Number)),
            (b"inline", inline),
            (b"layout", self.layout.map_or(FieldValue::Absent, FieldValue::Word)),
            (b"single-width", self.single_width.map_or(FieldValue::Absent, FieldValue::Number)),
            (
                b"single-width-type",
                self.single_width_type.map_or(FieldValue::Absent, FieldValue::Word),
            ),
            (b"type", self.kind.map_or(FieldValue::Absent, FieldValue::Word)),
            (b"width", self.width.map_or(FieldValue::Absent, FieldValue::Number)),
        ];

        let before = sink.length();
        let mut separator: &[u8] = b"?";

        for (key, value) in fields {
            if value == FieldValue::Absent {
                continue;
            }

            sink.write(separator)?;
            sink.write(key)?;
            separator = b"&";

            match value {
                FieldValue::Color(color) => {
                    sink.write(b"=")?;
                    color.write(sink)?;
                }
                FieldValue::Number(number) => {
                    let mut digits = [0u8; DECIMAL_DIGIT_COUNT_MAX as usize];
                    let length = decimal_format_u32(number, &mut digits);

                    sink.write(b"=")?;
                    sink.write(&digits[..length])?;
                }
                FieldValue::Word(word) => {
                    sink.write(b"=")?;
                    sink.write(word)?;
                }
                FieldValue::Absent | FieldValue::Flag => {}
            }
        }

        assert!((sink.length() == before) == (*self == Self::SINGLE));
        assert!(sink.written()[before as usize..].first().is_none_or(|&byte| byte == b'?'));

        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct MediaReference<'a> {
    pub(super) attributes: MediaAttributes,
    pub(super) collection: &'a [u8],
    pub(super) id: &'a [u8],
}

pub(super) struct PercentEncoder<'p, P: BytePush> {
    pub(super) target: &'p mut P,
}

impl<P: BytePush> BytePush for PercentEncoder<'_, P> {
    fn byte_push(&mut self, byte: u8) -> Result<()> {
        let escape: Option<&[u8; 2]> = match byte {
            b'%' => Some(b"25"),
            b'/' => Some(b"2F"),
            b'?' => Some(b"3F"),
            _ => None,
        };

        let Some(hex) = escape else {
            return self.target.byte_push(byte);
        };

        assert!(escape_decode(&[b'%', hex[0], hex[1]]) == Some(byte));

        self.target.byte_push(b'%')?;
        self.target.byte_push(hex[0])?;

        self.target.byte_push(hex[1])
    }
}

pub(super) fn attributes_write(
    attributes: &MediaAttributes,
    target: &mut impl BytePush,
) -> Result<()> {
    assert!(attributes.single_width_valid());

    let mut buffer = [0u8; QUERY_BYTES_MAX];
    let mut sink = Sink::new(&mut buffer);

    attributes.encode(&mut sink)?;

    assert!(attributes_parse(sink.written()) == Some(*attributes));

    slice_push(sink.written(), target)
}

pub(super) fn slice_push(bytes: &[u8], target: &mut impl BytePush) -> Result<()> {
    assert!(bytes.len() <= QUERY_BYTES_MAX);

    for &byte in bytes {
        target.byte_push(byte)?;
    }

    Ok(())
}

pub(super) fn choice(value: &[u8], choices: &[&'static [u8]]) -> Option<&'static [u8]> {
    assert_ne!(choices.len(), 0);
    assert!(!choices.contains(&MEDIA_LAYOUT_DEFAULT));

    choices.iter().copied().find(|&candidate| candidate == value)
}

pub(super) fn component_string_write(sink: &mut Sink<'_>, component: &[u8]) -> Result<()> {
    assert!(component_canonical(component));

    let mut index = 0usize;

    sink.write_byte(b'"')?;

    for _ in 0..component.len() {
        if index >= component.len() {
            break;
        }

        let decoded = escape_decode(&component[index..]);
        let step = if decoded.is_some() { 3 } else { 1 };

        string_body_write(sink, &[decoded.unwrap_or(component[index])])?;
        index += step;
    }

    assert!(index == component.len());

    sink.write_byte(b'"')
}

pub(super) const fn reference_scheme() -> &'static [u8] {
    REFERENCE_SCHEME
}

pub(super) fn reference_parse(url: &[u8]) -> Option<MediaReference<'_>> {
    let rest = url.strip_prefix(REFERENCE_SCHEME)?;
    let query_start = rest.iter().position(|&byte| byte == b'?');
    let base = &rest[..query_start.unwrap_or(rest.len())];
    let slash = base.iter().position(|&byte| byte == b'/');

    let (collection, id) =
        slash.map_or((&base[..0], base), |slash| (&base[..slash], &base[slash + 1..]));

    if slash == Some(0) {
        return None;
    }

    if id.is_empty() {
        return None;
    }

    if !component_canonical(collection) {
        return None;
    }

    if !component_canonical(id) {
        return None;
    }

    let query = &rest[base.len()..];
    let attributes = attributes_parse(query)?;

    assert!(collection.len() + id.len() <= base.len());

    Some(MediaReference { attributes, collection, id })
}

fn attributes_parse(query: &[u8]) -> Option<MediaAttributes> {
    assert!(query.first().is_none_or(|&byte| byte == b'?'));

    let mut attributes = MediaAttributes::SINGLE;
    let mut border_color = None;
    let mut border_size = None;
    let body = query.strip_prefix(b"?").unwrap_or(query);

    if body.is_empty() {
        return query.is_empty().then_some(attributes);
    }

    for token in body.split(|&byte| byte == b'&').take(FIELD_COUNT as usize + 1) {
        let equals = token.iter().position(|&byte| byte == b'=');
        let key = &token[..equals.unwrap_or(token.len())];
        let value = equals.map(|equals| &token[equals + 1..]);

        match (key, value) {
            (b"border-color", Some(value)) => border_color = Some(BorderColor::parse(value)?),
            (b"border-size", Some(value)) => border_size = Some(decimal_parse_u32(value)?),
            (b"group", None) => attributes.shape = MediaShape::Group,
            (b"inline", None) => attributes.shape = MediaShape::Inline,
            (b"height", Some(value)) => attributes.height = Some(decimal_parse_u32(value)?),
            (b"layout", Some(value)) => attributes.layout = Some(choice(value, &MEDIA_LAYOUTS)?),
            (b"single-width", Some(value)) => {
                attributes.single_width = Some(decimal_parse_u32(value)?);
            }
            (b"single-width-type", Some(value)) => {
                attributes.single_width_type = Some(choice(value, &MEDIA_WIDTH_TYPES)?);
            }
            (b"type", Some(value)) => attributes.kind = Some(choice(value, &MEDIA_KINDS)?),
            (b"width", Some(value)) => attributes.width = Some(decimal_parse_u32(value)?),
            _ => return None,
        }
    }

    attributes.border = match (border_color, border_size) {
        (None, None) => None,
        (Some(color), Some(size)) if (1..=BORDER_SIZE_MAX).contains(&size) => {
            Some(Border { color, size })
        }
        _ => return None,
    };

    let mut buffer = [0u8; QUERY_BYTES_MAX];
    let mut sink = Sink::new(&mut buffer);

    attributes.encode(&mut sink).ok()?;

    let canonical = sink.written() == query;

    assert!(!canonical || query.len() <= QUERY_BYTES_MAX);

    canonical.then_some(attributes)
}

fn component_canonical(component: &[u8]) -> bool {
    component.iter().enumerate().all(|(index, &byte)| match byte {
        b'%' => escape_decode(&component[index..]).is_some(),
        b'/' | b'?' => false,
        _ => true,
    })
}

fn escape_decode(bytes: &[u8]) -> Option<u8> {
    assert_ne!(bytes, []);

    match bytes.get(..3)? {
        b"%25" => Some(b'%'),
        b"%2F" => Some(b'/'),
        b"%3F" => Some(b'?'),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Border,
        BorderColor,
        MediaAttributes,
        MediaShape,
        attributes_write,
        reference_parse,
        reference_scheme,
    };
    use crate::bytes::Sink;

    #[test]
    fn references_round_trip_their_attributes() {
        let color = BorderColor { digit_count: 8, value: 0x12AB_34CD };

        let attributes = MediaAttributes {
            border: Some(Border { color, size: 2 }),
            height: Some(480),
            kind: Some(b"link"),
            layout: Some(b"wrap-left"),
            shape: MediaShape::Group,
            single_width: Some(50),
            single_width_type: Some(b"percentage"),
            width: Some(640),
        };

        let mut buffer = [0u8; 256];
        let mut sink = Sink::new(&mut buffer);

        sink.write(reference_scheme()).unwrap();
        sink.write(b"c%2Fd/e%3Ff").unwrap();
        attributes_write(&attributes, &mut sink).unwrap();

        let reference = reference_parse(sink.written()).unwrap();

        assert_eq!(reference.attributes, attributes);
        assert_eq!(reference.collection, b"c%2Fd");
        assert_eq!(reference.id, b"e%3Ff");
        assert_eq!(BorderColor::parse(b"12AB34CD"), Some(color));
        assert!(reference_parse(b"adf-media:/e").is_none());
        assert!(reference_parse(b"adf-media:c/").is_none());
        assert!(reference_parse(b"adf-media:e%2f").is_none());
        assert!(reference_parse(b"adf-media:e?border-size=2").is_none());
        assert!(reference_parse(b"adf-media:e?inline&group").is_none());
        assert!(reference_parse(b"adf-media:e?layout=center").is_none());
        assert!(reference_parse(b"adf-media:e?width=2&height=1").is_none());
    }
}
