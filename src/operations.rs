//! What the server does with each IPP request (RFC 8011).

use crate::ipp::{Attribute, Group, Message, Value, group_tag};

#[allow(dead_code)]
pub mod operation {
    pub const GET_PRINTER_ATTRIBUTES: u16 = 0x000B;
}

#[allow(dead_code)]
pub mod status {
    pub const OK: u16 = 0x0000;
    pub const BAD_REQUEST: u16 = 0x0400;
    pub const CHARSET_NOT_SUPPORTED: u16 = 0x040D;
    pub const OPERATION_NOT_SUPPORTED: u16 = 0x0501;
    pub const VERSION_NOT_SUPPORTED: u16 = 0x0503;
}

/// The response to a request.
pub fn handle(request: &Message) -> Message {
    if let Err((code, reason)) = check(request) {
        return error(request.version, request.request_id, code, reason);
    }
    error(
        request.version,
        request.request_id,
        status::OPERATION_NOT_SUPPORTED,
        "operation not supported",
    )
}

/// A response with a failure status and a message saying why.
pub fn error(version: (u8, u8), request_id: i32, code: u16, reason: &str) -> Message {
    let mut response = response(version, request_id, code);
    response.groups[0]
        .attributes
        .push(attribute("status-message", Value::Text(reason.to_string())));
    response
}

/// A response holding only the two attributes every response starts with.
fn response(version: (u8, u8), request_id: i32, code: u16) -> Message {
    // A client speaking a version we don't know gets an answer in 2.0.
    let version = if matches!(version.0, 1 | 2) {
        version
    } else {
        (2, 0)
    };
    Message {
        version,
        code,
        request_id,
        groups: vec![Group {
            tag: group_tag::OPERATION,
            attributes: vec![
                attribute("attributes-charset", Value::Charset("utf-8".into())),
                attribute(
                    "attributes-natural-language",
                    Value::NaturalLanguage("en".into()),
                ),
            ],
        }],
    }
}

fn attribute(name: &str, value: Value) -> Attribute {
    Attribute {
        name: name.into(),
        values: vec![value],
    }
}

/// Checks what every request must have, whatever its operation.
fn check(request: &Message) -> Result<(), (u16, &'static str)> {
    let bad = |reason| Err((status::BAD_REQUEST, reason));

    if !matches!(request.version.0, 1 | 2) {
        return Err((status::VERSION_NOT_SUPPORTED, "IPP version not supported"));
    }
    if request.request_id <= 0 {
        return bad("request-id must be positive");
    }
    let Some(group) = request
        .groups
        .first()
        .filter(|group| group.tag == group_tag::OPERATION)
    else {
        return bad("no operation attributes");
    };

    let [charset, language, ..] = group.attributes.as_slice() else {
        return bad("charset and language are required");
    };
    let charset = match (charset.name.as_str(), charset.values.as_slice()) {
        ("attributes-charset", [Value::Charset(charset)]) => charset,
        _ => return bad("attributes-charset must come first"),
    };
    if language.name != "attributes-natural-language" {
        return bad("attributes-natural-language must come second");
    }
    if !charset.eq_ignore_ascii_case("utf-8") && !charset.eq_ignore_ascii_case("us-ascii") {
        return Err((status::CHARSET_NOT_SUPPORTED, "only utf-8 is supported"));
    }
    if group.get("printer-uri").is_none() && group.get("job-uri").is_none() {
        return bad("printer-uri is required");
    }
    Ok(())
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A well-formed request, with extra operation attributes.
    pub fn request(code: u16, extra: Vec<Attribute>) -> Message {
        let mut request = response((2, 0), 1, code);
        request.groups[0].attributes.push(attribute(
            "printer-uri",
            Value::Uri("ipp://pc/ipp/print".into()),
        ));
        request.groups[0].attributes.extend(extra);
        request
    }

    #[test]
    fn unknown_operation_is_not_supported() {
        let response = handle(&request(0x4FFF, Vec::new()));
        assert_eq!(response.code, status::OPERATION_NOT_SUPPORTED);
        assert_eq!(response.request_id, 1);
    }

    #[test]
    fn rejects_bad_requests() {
        type Change = fn(&mut Message);
        let cases: [(Change, u16); 7] = [
            (|r| r.version = (3, 0), status::VERSION_NOT_SUPPORTED),
            (|r| r.request_id = 0, status::BAD_REQUEST),
            (|r| r.groups.clear(), status::BAD_REQUEST),
            (|r| r.groups[0].tag = group_tag::JOB, status::BAD_REQUEST),
            (|r| r.groups[0].attributes.swap(0, 1), status::BAD_REQUEST),
            (|r| r.groups[0].attributes.truncate(2), status::BAD_REQUEST),
            (
                |r| r.groups[0].attributes[0].values = vec![Value::Charset("koi8-r".into())],
                status::CHARSET_NOT_SUPPORTED,
            ),
        ];
        for (index, (change, expected)) in cases.into_iter().enumerate() {
            let mut bad = request(operation::GET_PRINTER_ATTRIBUTES, Vec::new());
            change(&mut bad);
            assert_eq!(handle(&bad).code, expected, "case {index}");
        }
    }
}
