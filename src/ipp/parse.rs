//! Decoding of IPP messages. The input comes from the network, so every length
//! is checked and bad input gives an error, never a panic.

use anyhow::{Context, Result, bail, ensure};

use super::{Attribute, Group, MAX_COLLECTION_DEPTH, Message, Value, group_tag, value_tag};

/// Splits `data` into the message and the document data that follows it.
pub fn parse(data: &[u8]) -> Result<(Message, &[u8])> {
    let mut reader = Reader(data);
    let version = (reader.u8()?, reader.u8()?);
    let code = reader.u16()?;
    let request_id = reader.i32()?;

    let mut groups: Vec<Group> = Vec::new();
    loop {
        let tag = reader.u8().context("no end-of-attributes tag")?;
        match tag {
            group_tag::END => break,
            0x00 => bail!("reserved delimiter tag 0"),
            0x01..=0x0F => groups.push(Group {
                tag,
                attributes: Vec::new(),
            }),
            _ => {
                let group = groups
                    .last_mut()
                    .context("attribute before the first group")?;
                let name = reader.field()?;
                if name.is_empty() {
                    // A further value of the previous attribute.
                    let attribute = group
                        .attributes
                        .last_mut()
                        .context("extra value with no attribute before it")?;
                    attribute.values.push(reader.value(tag, 0)?);
                } else {
                    let name = utf8(name)?;
                    let values = vec![reader.value(tag, 0)?];
                    group.attributes.push(Attribute { name, values });
                }
            }
        }
    }

    let message = Message {
        version,
        code,
        request_id,
        groups,
    };
    Ok((message, reader.0))
}

/// The bytes not read yet.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        let (head, tail) = self
            .0
            .split_at_checked(len)
            .context("message is cut short")?;
        self.0 = tail;
        Ok(head)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_be_bytes(self.take(2)?.try_into()?))
    }

    fn i32(&mut self) -> Result<i32> {
        Ok(i32::from_be_bytes(self.take(4)?.try_into()?))
    }

    /// A two-byte length followed by that many bytes.
    fn field(&mut self) -> Result<&'a [u8]> {
        let len = self.u16()?;
        self.take(len.into())
    }

    /// Reads the value after a tag and name. `depth` counts the collections
    /// this value is inside.
    fn value(&mut self, tag: u8, depth: usize) -> Result<Value> {
        let data = self.field()?;
        match tag {
            value_tag::BEGIN_COLLECTION => self.collection(depth + 1),
            value_tag::END_COLLECTION | value_tag::MEMBER_ATTR_NAME => {
                bail!("collection tag {tag:#04x} outside a collection")
            }
            _ => simple_value(tag, data),
        }
    }

    /// Reads the members of a collection, up to and including its end tag.
    fn collection(&mut self, depth: usize) -> Result<Value> {
        ensure!(
            depth <= MAX_COLLECTION_DEPTH,
            "collections nested too deeply"
        );
        let mut members: Vec<Attribute> = Vec::new();
        loop {
            let tag = self.u8()?;
            ensure!(tag > 0x0F, "collection not closed");
            ensure!(self.field()?.is_empty(), "named value inside a collection");

            let member_done = members.last().is_none_or(|m| !m.values.is_empty());
            match tag {
                value_tag::END_COLLECTION => {
                    ensure!(member_done, "collection member with no value");
                    self.field()?;
                    return Ok(Value::Collection(members));
                }
                value_tag::MEMBER_ATTR_NAME => {
                    ensure!(member_done, "collection member with no value");
                    let name = utf8(self.field()?)?;
                    ensure!(!name.is_empty(), "empty collection member name");
                    members.push(Attribute {
                        name,
                        values: Vec::new(),
                    });
                }
                _ => {
                    let value = self.value(tag, depth)?;
                    members
                        .last_mut()
                        .context("collection value before a member name")?
                        .values
                        .push(value);
                }
            }
        }
    }
}

fn simple_value(tag: u8, data: &[u8]) -> Result<Value> {
    Ok(match tag {
        0x10..=0x1F => Value::OutOfBand(tag),
        value_tag::INTEGER => Value::Integer(i32::from_be_bytes(fixed(data)?)),
        value_tag::ENUM => Value::Enum(i32::from_be_bytes(fixed(data)?)),
        value_tag::BOOLEAN => Value::Boolean(fixed::<1>(data)?[0] != 0),
        value_tag::DATE_TIME => Value::DateTime(fixed(data)?),
        value_tag::RESOLUTION => {
            let bytes: [u8; 9] = fixed(data)?;
            let mut reader = Reader(&bytes);
            Value::Resolution {
                cross_feed: reader.i32()?,
                feed: reader.i32()?,
                units: reader.u8()?,
            }
        }
        value_tag::RANGE_OF_INTEGER => {
            let bytes: [u8; 8] = fixed(data)?;
            let mut reader = Reader(&bytes);
            Value::Range {
                lower: reader.i32()?,
                upper: reader.i32()?,
            }
        }
        value_tag::TEXT_WITH_LANGUAGE => {
            let (language, text) = with_language(data)?;
            Value::TextWithLanguage { language, text }
        }
        value_tag::NAME_WITH_LANGUAGE => {
            let (language, name) = with_language(data)?;
            Value::NameWithLanguage { language, name }
        }
        value_tag::OCTET_STRING => Value::OctetString(data.to_vec()),
        value_tag::TEXT => Value::Text(utf8(data)?),
        value_tag::NAME => Value::Name(utf8(data)?),
        value_tag::KEYWORD => Value::Keyword(utf8(data)?),
        value_tag::URI => Value::Uri(utf8(data)?),
        value_tag::URI_SCHEME => Value::UriScheme(utf8(data)?),
        value_tag::CHARSET => Value::Charset(utf8(data)?),
        value_tag::NATURAL_LANGUAGE => Value::NaturalLanguage(utf8(data)?),
        value_tag::MIME_MEDIA_TYPE => Value::MimeMediaType(utf8(data)?),
        _ => Value::Other {
            tag,
            data: data.to_vec(),
        },
    })
}

/// The data of a type that has a fixed size.
fn fixed<const N: usize>(data: &[u8]) -> Result<[u8; N]> {
    data.try_into()
        .with_context(|| format!("value is {} bytes, expected {N}", data.len()))
}

/// Splits a `textWithLanguage` or `nameWithLanguage` value.
fn with_language(data: &[u8]) -> Result<(String, String)> {
    let mut reader = Reader(data);
    let language = utf8(reader.field()?)?;
    let text = utf8(reader.field()?)?;
    ensure!(reader.0.is_empty(), "extra bytes after a value");
    Ok((language, text))
}

fn utf8(data: &[u8]) -> Result<String> {
    String::from_utf8(data.to_vec()).context("string is not UTF-8")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Version 2.0, Print-Job, request id 1.
    const HEADER: &[u8] = &[2, 0, 0, 2, 0, 0, 0, 1];

    /// One tag, name and value as they appear on the wire.
    fn attr(tag: u8, name: &str, value: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        out.extend((name.len() as u16).to_be_bytes());
        out.extend(name.as_bytes());
        out.extend((value.len() as u16).to_be_bytes());
        out.extend(value);
        out
    }

    /// A message with one operation group holding `body`.
    fn message(body: &[Vec<u8>]) -> Vec<u8> {
        [HEADER, &[1], &body.concat(), &[3]].concat()
    }

    fn values(data: &[u8]) -> Vec<Value> {
        let (message, _) = parse(data).unwrap();
        message.groups[0].attributes[0].values.clone()
    }

    #[test]
    fn reads_header_attributes_and_document() {
        let mut data = message(&[
            attr(0x47, "attributes-charset", b"utf-8"),
            attr(0x21, "copies", &[0, 0, 0, 2]),
        ]);
        data.extend(b"%PDF-1.7");

        let (message, document) = parse(&data).unwrap();
        assert_eq!(message.version, (2, 0));
        assert_eq!(message.code, 2);
        assert_eq!(message.request_id, 1);
        assert_eq!(document, b"%PDF-1.7");

        let group = message.group(group_tag::OPERATION).unwrap();
        assert_eq!(
            group.get("attributes-charset").unwrap().values,
            [Value::Charset("utf-8".into())]
        );
        assert_eq!(group.get("copies").unwrap().values, [Value::Integer(2)]);
    }

    #[test]
    fn reads_multiple_values() {
        let data = message(&[
            attr(0x44, "requested-attributes", b"copies-supported"),
            attr(0x44, "", b"sides-supported"),
        ]);
        assert_eq!(
            values(&data),
            [
                Value::Keyword("copies-supported".into()),
                Value::Keyword("sides-supported".into()),
            ]
        );
    }

    #[test]
    fn reads_nested_collections() {
        let data = message(&[
            attr(0x34, "media-col", b""),
            attr(0x4A, "", b"media-size"),
            attr(0x34, "", b""),
            attr(0x4A, "", b"x-dimension"),
            attr(0x21, "", &21000_i32.to_be_bytes()),
            attr(0x37, "", b""),
            attr(0x4A, "", b"media-type"),
            attr(0x44, "", b"stationery"),
            attr(0x37, "", b""),
        ]);
        let member = |name: &str, value| Attribute {
            name: name.into(),
            values: vec![value],
        };
        let size = Value::Collection(vec![member("x-dimension", Value::Integer(21000))]);
        assert_eq!(
            values(&data),
            [Value::Collection(vec![
                member("media-size", size),
                member("media-type", Value::Keyword("stationery".into())),
            ])]
        );
    }

    #[test]
    fn every_truncation_is_an_error() {
        let data = message(&[
            attr(0x34, "media-col", b""),
            attr(0x4A, "", b"media-color"),
            attr(0x44, "", b"white"),
            attr(0x37, "", b""),
        ]);
        for len in 0..data.len() {
            assert!(parse(&data[..len]).is_err(), "accepted {len} bytes");
        }
    }

    #[test]
    fn rejects_malformed_attributes() {
        let cases = [
            vec![attr(0x44, "", b"no attribute before this")],
            vec![attr(0x21, "copies", &[0, 2])],
            vec![attr(0x22, "color", b"")],
            vec![attr(0x41, "job-name", &[0xFF])],
            vec![attr(0x37, "end-without-begin", b"")],
            vec![attr(0x34, "never-closed", b"")],
            vec![
                attr(0x34, "value-without-member", b""),
                attr(0x21, "", &[0; 4]),
                attr(0x37, "", b""),
            ],
            vec![
                attr(0x34, "member-without-value", b""),
                attr(0x4A, "", b"media-type"),
                attr(0x37, "", b""),
            ],
        ];
        for body in cases {
            assert!(parse(&message(&body)).is_err(), "accepted: {body:?}");
        }

        let attribute_outside_group = [HEADER, &attr(0x44, "a", b"b"), &[3]].concat();
        assert!(parse(&attribute_outside_group).is_err());
    }

    #[test]
    fn limits_collection_depth() {
        let nested = |levels: usize| {
            let mut body = vec![attr(0x34, "deep", b"")];
            for _ in 1..levels {
                body.push(attr(0x4A, "", b"m"));
                body.push(attr(0x34, "", b""));
            }
            body.extend((0..levels).map(|_| attr(0x37, "", b"")));
            message(&body)
        };
        assert!(parse(&nested(MAX_COLLECTION_DEPTH)).is_ok());
        assert!(parse(&nested(MAX_COLLECTION_DEPTH + 1)).is_err());
    }
}
