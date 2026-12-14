//! Encoding of IPP messages.

use anyhow::{Context, Result, ensure};

use super::{Attribute, MAX_COLLECTION_DEPTH, Message, Value, group_tag, value_tag};

/// Turns a message into bytes, ending with the end-of-attributes tag. Document
/// data, if any, goes straight after.
///
/// Fails if the message cannot be written, such as when a string is longer than
/// the format's 65535-byte limit.
pub fn encode(message: &Message) -> Result<Vec<u8>> {
    let mut out = vec![message.version.0, message.version.1];
    out.extend(message.code.to_be_bytes());
    out.extend(message.request_id.to_be_bytes());

    for group in &message.groups {
        ensure!(
            matches!(group.tag, 0x01..=0x0F) && group.tag != group_tag::END,
            "{:#04x} is not a group tag",
            group.tag
        );
        out.push(group.tag);
        for attribute in &group.attributes {
            write_attribute(&mut out, attribute)?;
        }
    }

    out.push(group_tag::END);
    Ok(out)
}

fn write_attribute(out: &mut Vec<u8>, attribute: &Attribute) -> Result<()> {
    ensure!(!attribute.name.is_empty(), "attribute with no name");
    ensure!(
        !attribute.values.is_empty(),
        "attribute {} has no value",
        attribute.name
    );
    // Only the first value carries the name.
    let mut name = attribute.name.as_bytes();
    for value in &attribute.values {
        write_value(out, name, value, 0)
            .with_context(|| format!("cannot encode attribute {}", attribute.name))?;
        name = b"";
    }
    Ok(())
}

/// Writes one tag, name and value. `depth` counts the collections the value is
/// inside.
fn write_value(out: &mut Vec<u8>, name: &[u8], value: &Value, depth: usize) -> Result<()> {
    let tag = tag_of(value)?;
    out.push(tag);
    write_field(out, name)?;

    match value {
        Value::OutOfBand(_) => write_field(out, b""),
        Value::Integer(number) | Value::Enum(number) => write_field(out, &number.to_be_bytes()),
        Value::Boolean(flag) => write_field(out, &[u8::from(*flag)]),
        Value::DateTime(bytes) => write_field(out, bytes),
        Value::Resolution {
            cross_feed,
            feed,
            units,
        } => {
            let data = [
                &cross_feed.to_be_bytes()[..],
                &feed.to_be_bytes(),
                &[*units],
            ];
            write_field(out, &data.concat())
        }
        Value::Range { lower, upper } => {
            write_field(out, &[lower.to_be_bytes(), upper.to_be_bytes()].concat())
        }
        Value::TextWithLanguage { language, text } => write_with_language(out, language, text),
        Value::NameWithLanguage { language, name } => write_with_language(out, language, name),
        Value::OctetString(data) | Value::Other { data, .. } => write_field(out, data),
        Value::Text(text)
        | Value::Name(text)
        | Value::Keyword(text)
        | Value::Uri(text)
        | Value::UriScheme(text)
        | Value::Charset(text)
        | Value::NaturalLanguage(text)
        | Value::MimeMediaType(text) => write_field(out, text.as_bytes()),
        Value::Collection(members) => write_collection(out, members, depth + 1),
    }
}

/// Writes what follows the name of a `begCollection`.
fn write_collection(out: &mut Vec<u8>, members: &[Attribute], depth: usize) -> Result<()> {
    ensure!(
        depth <= MAX_COLLECTION_DEPTH,
        "collections nested too deeply"
    );
    write_field(out, b"")?;
    for member in members {
        ensure!(!member.name.is_empty(), "collection member with no name");
        ensure!(!member.values.is_empty(), "collection member with no value");
        out.push(value_tag::MEMBER_ATTR_NAME);
        write_field(out, b"")?;
        write_field(out, member.name.as_bytes())?;
        for value in &member.values {
            write_value(out, b"", value, depth)?;
        }
    }
    out.push(value_tag::END_COLLECTION);
    write_field(out, b"")?;
    write_field(out, b"")
}

fn tag_of(value: &Value) -> Result<u8> {
    Ok(match value {
        Value::OutOfBand(tag) => {
            ensure!(
                matches!(tag, 0x10..=0x1F),
                "{tag:#04x} is not an out-of-band tag"
            );
            *tag
        }
        Value::Other { tag, .. } => {
            let reserved = matches!(
                *tag,
                0x00..=0x0F
                    | value_tag::BEGIN_COLLECTION
                    | value_tag::END_COLLECTION
                    | value_tag::MEMBER_ATTR_NAME
            );
            ensure!(!reserved, "{tag:#04x} cannot be used for a value");
            *tag
        }
        Value::Integer(_) => value_tag::INTEGER,
        Value::Boolean(_) => value_tag::BOOLEAN,
        Value::Enum(_) => value_tag::ENUM,
        Value::OctetString(_) => value_tag::OCTET_STRING,
        Value::DateTime(_) => value_tag::DATE_TIME,
        Value::Resolution { .. } => value_tag::RESOLUTION,
        Value::Range { .. } => value_tag::RANGE_OF_INTEGER,
        Value::Collection(_) => value_tag::BEGIN_COLLECTION,
        Value::TextWithLanguage { .. } => value_tag::TEXT_WITH_LANGUAGE,
        Value::NameWithLanguage { .. } => value_tag::NAME_WITH_LANGUAGE,
        Value::Text(_) => value_tag::TEXT,
        Value::Name(_) => value_tag::NAME,
        Value::Keyword(_) => value_tag::KEYWORD,
        Value::Uri(_) => value_tag::URI,
        Value::UriScheme(_) => value_tag::URI_SCHEME,
        Value::Charset(_) => value_tag::CHARSET,
        Value::NaturalLanguage(_) => value_tag::NATURAL_LANGUAGE,
        Value::MimeMediaType(_) => value_tag::MIME_MEDIA_TYPE,
    })
}

/// A two-byte length followed by the bytes.
fn write_field(out: &mut Vec<u8>, data: &[u8]) -> Result<()> {
    let len = u16::try_from(data.len()).context("field is longer than 65535 bytes")?;
    out.extend(len.to_be_bytes());
    out.extend(data);
    Ok(())
}

/// The value of a `textWithLanguage` or `nameWithLanguage`: two fields inside one.
fn write_with_language(out: &mut Vec<u8>, language: &str, text: &str) -> Result<()> {
    let mut data = Vec::new();
    write_field(&mut data, language.as_bytes())?;
    write_field(&mut data, text.as_bytes())?;
    write_field(out, &data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipp::{Group, parse};

    fn attribute(name: &str, values: Vec<Value>) -> Attribute {
        Attribute {
            name: name.into(),
            values,
        }
    }

    /// A successful response with one printer group.
    fn message(attributes: Vec<Attribute>) -> Message {
        Message {
            version: (2, 0),
            code: 0,
            request_id: 7,
            groups: vec![Group {
                tag: group_tag::PRINTER,
                attributes,
            }],
        }
    }

    #[test]
    fn writes_the_wire_format() {
        let bytes = encode(&message(vec![attribute(
            "ab",
            vec![Value::Integer(1), Value::Integer(2)],
        )]))
        .unwrap();
        #[rustfmt::skip]
        let expected = [
            2, 0, 0, 0, 0, 0, 0, 7,                  // version, status, request id
            0x04,                                    // printer group
            0x21, 0, 2, b'a', b'b', 0, 4, 0, 0, 0, 1,
            0x21, 0, 0, 0, 4, 0, 0, 0, 2,            // further value, no name
            0x03,
        ];
        assert_eq!(bytes, expected);
    }

    #[test]
    fn every_value_type_survives_a_round_trip() {
        let collection = Value::Collection(vec![attribute(
            "media-size",
            vec![Value::Collection(vec![attribute(
                "x-dimension",
                vec![Value::Integer(21000), Value::Integer(21590)],
            )])],
        )]);
        let values = vec![
            Value::OutOfBand(value_tag::NO_VALUE),
            Value::Integer(-1),
            Value::Boolean(true),
            Value::Boolean(false),
            Value::Enum(3),
            Value::OctetString(vec![0, 255]),
            Value::DateTime([7, 234, 12, 13, 16, 0, 0, 0, b'+', 0, 0]),
            Value::Resolution {
                cross_feed: 300,
                feed: 600,
                units: 3,
            },
            Value::Range {
                lower: 1,
                upper: 99,
            },
            collection,
            Value::Collection(Vec::new()),
            Value::TextWithLanguage {
                language: "fr".into(),
                text: "Imprimé".into(),
            },
            Value::NameWithLanguage {
                language: "en".into(),
                name: "job".into(),
            },
            Value::Text("text".into()),
            Value::Name(String::new()),
            Value::Keyword("one-sided".into()),
            Value::Uri("ipp://pc/ipp/print".into()),
            Value::UriScheme("ipp".into()),
            Value::Charset("utf-8".into()),
            Value::NaturalLanguage("en".into()),
            Value::MimeMediaType("application/pdf".into()),
            Value::Other {
                tag: 0x39,
                data: vec![1, 2],
            },
        ];
        let attributes = values
            .into_iter()
            .enumerate()
            .map(|(i, value)| attribute(&format!("a{i}"), vec![value]))
            .collect();
        let original = message(attributes);

        let bytes = encode(&original).unwrap();
        let (decoded, document) = parse(&bytes).unwrap();
        assert_eq!(decoded, original);
        assert!(document.is_empty());
    }

    #[test]
    fn rejects_what_cannot_be_written() {
        let cases = [
            attribute("", vec![Value::Integer(1)]),
            attribute("empty", Vec::new()),
            attribute("long", vec![Value::Text("x".repeat(65536))]),
            attribute("band", vec![Value::OutOfBand(0x21)]),
            attribute(
                "other",
                vec![Value::Other {
                    tag: value_tag::END_COLLECTION,
                    data: Vec::new(),
                }],
            ),
            attribute(
                "member",
                vec![Value::Collection(vec![attribute("m", Vec::new())])],
            ),
        ];
        for case in cases {
            let name = case.name.clone();
            assert!(encode(&message(vec![case])).is_err(), "accepted: {name}");
        }

        let mut bad_group = message(Vec::new());
        bad_group.groups[0].tag = group_tag::END;
        assert!(encode(&bad_group).is_err());
    }
}
