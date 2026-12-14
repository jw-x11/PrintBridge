//! What the server does with each IPP request (RFC 8011).

use crate::ipp::{Attribute, Group, Message, Value, group_tag};
use crate::printer::{DOCUMENT_FORMATS, Printer};

pub mod operation {
    pub const GET_PRINTER_ATTRIBUTES: u16 = 0x000B;
}

pub mod status {
    pub const OK: u16 = 0x0000;
    pub const BAD_REQUEST: u16 = 0x0400;
    pub const DOCUMENT_FORMAT_NOT_SUPPORTED: u16 = 0x040A;
    pub const CHARSET_NOT_SUPPORTED: u16 = 0x040D;
    pub const OPERATION_NOT_SUPPORTED: u16 = 0x0501;
    pub const VERSION_NOT_SUPPORTED: u16 = 0x0503;
}

/// The response to a request sent to the printer at `uri`.
pub fn handle(request: &Message, printer: &Printer, uri: &str) -> Message {
    let result = check(request).and_then(|()| match request.code {
        operation::GET_PRINTER_ATTRIBUTES => get_printer_attributes(request, printer, uri),
        _ => Err((status::OPERATION_NOT_SUPPORTED, "operation not supported")),
    });
    result.unwrap_or_else(|(code, reason)| error(request.version, request.request_id, code, reason))
}

/// Why a request failed: the status code and a message for the client.
type Failure = (u16, &'static str);

fn get_printer_attributes(
    request: &Message,
    printer: &Printer,
    uri: &str,
) -> Result<Message, Failure> {
    // `check` has made sure the operation group is there.
    let operation = request.group(group_tag::OPERATION);
    let values = |name| {
        operation
            .and_then(|group| group.get(name))
            .map_or(&[][..], |attribute| attribute.values.as_slice())
    };

    if let [Value::MimeMediaType(format)] = values("document-format")
        && !DOCUMENT_FORMATS.contains(&format.as_str())
    {
        return Err((
            status::DOCUMENT_FORMAT_NOT_SUPPORTED,
            "document format not supported",
        ));
    }
    let requested: Vec<&str> = values("requested-attributes")
        .iter()
        .filter_map(|value| match value {
            Value::Keyword(name) => Some(name.as_str()),
            _ => None,
        })
        .collect();

    let mut response = response(request.version, request.request_id, status::OK);
    response.groups.push(Group {
        tag: group_tag::PRINTER,
        attributes: printer.attributes(uri, &requested),
    });
    Ok(response)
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
fn check(request: &Message) -> Result<(), Failure> {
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

    const URI: &str = "ipp://pc:631/ipp/print";

    fn send(request: &Message) -> Message {
        handle(request, &Printer::new("test"), URI)
    }

    /// The names of the printer attributes returned for these requested ones.
    fn returned(requested: &[&str]) -> Vec<String> {
        let requested = requested
            .iter()
            .map(|name| Value::Keyword((*name).into()))
            .collect();
        let extra = vec![Attribute {
            name: "requested-attributes".into(),
            values: requested,
        }];
        let response = send(&request(operation::GET_PRINTER_ATTRIBUTES, extra));
        assert_eq!(response.code, status::OK);
        let group = response.group(group_tag::PRINTER).unwrap();
        group.attributes.iter().map(|a| a.name.clone()).collect()
    }

    #[test]
    fn get_printer_attributes_returns_a_printer() {
        let response = send(&request(operation::GET_PRINTER_ATTRIBUTES, Vec::new()));
        assert_eq!(response.code, status::OK);

        let printer = response.group(group_tag::PRINTER).unwrap();
        assert_eq!(
            printer.get("printer-uri-supported").unwrap().values,
            [Value::Uri(URI.into())]
        );
        assert!(printer.get("media-col-default").is_some());
        assert!(printer.get("media-col-database").is_none());

        let mut names: Vec<_> = printer.attributes.iter().map(|a| &a.name).collect();
        let count = names.len();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), count, "an attribute is listed twice");

        // The whole response must fit the wire format.
        let bytes = crate::ipp::encode(&response).unwrap();
        assert_eq!(crate::ipp::parse(&bytes).unwrap().0, response);
    }

    #[test]
    fn returns_only_what_was_requested() {
        assert_eq!(
            returned(&["printer-name", "media-col-database", "no-such-thing"]),
            ["printer-name", "media-col-database"]
        );

        let job_template = returned(&["job-template"]);
        assert!(job_template.contains(&"copies-supported".to_string()));
        assert!(job_template.contains(&"media-col-ready".to_string()));
        assert!(!job_template.contains(&"printer-name".to_string()));

        let description = returned(&["printer-description"]);
        assert!(description.contains(&"document-format-supported".to_string()));
        assert!(!description.contains(&"copies-supported".to_string()));
    }

    #[test]
    fn rejects_an_unsupported_document_format() {
        let format = Value::MimeMediaType("image/urf".into());
        let extra = vec![attribute("document-format", format)];
        let response = send(&request(operation::GET_PRINTER_ATTRIBUTES, extra));
        assert_eq!(response.code, status::DOCUMENT_FORMAT_NOT_SUPPORTED);
    }

    #[test]
    fn unknown_operation_is_not_supported() {
        let response = send(&request(0x4FFF, Vec::new()));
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
            assert_eq!(send(&bad).code, expected, "case {index}");
        }
    }
}
