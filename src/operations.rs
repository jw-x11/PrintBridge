//! What the server does with each IPP request (RFC 8011).

use crate::ipp::{Attribute, Group, Message, Value, group_tag};
use crate::printer::{DOCUMENT_FORMATS, Printer};

pub mod operation {
    pub const VALIDATE_JOB: u16 = 0x0004;
    pub const GET_PRINTER_ATTRIBUTES: u16 = 0x000B;
}

pub mod status {
    pub const OK: u16 = 0x0000;
    pub const OK_IGNORED_OR_SUBSTITUTED: u16 = 0x0001;
    pub const BAD_REQUEST: u16 = 0x0400;
    pub const DOCUMENT_FORMAT_NOT_SUPPORTED: u16 = 0x040A;
    pub const ATTRIBUTES_NOT_SUPPORTED: u16 = 0x040B;
    pub const CHARSET_NOT_SUPPORTED: u16 = 0x040D;
    pub const COMPRESSION_NOT_SUPPORTED: u16 = 0x040F;
    pub const OPERATION_NOT_SUPPORTED: u16 = 0x0501;
    pub const VERSION_NOT_SUPPORTED: u16 = 0x0503;
}

/// The response to a request sent to the printer at `uri`.
pub fn handle(request: &Message, printer: &Printer, uri: &str) -> Message {
    let result = check(request).and_then(|()| match request.code {
        operation::GET_PRINTER_ATTRIBUTES => get_printer_attributes(request, printer, uri),
        operation::VALIDATE_JOB => validate_job(request, printer, uri),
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
    check_document_format(request)?;
    let requested: Vec<&str> = operation_values(request, "requested-attributes")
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

/// Answers whether a job with these settings would be accepted, without
/// sending the document.
fn validate_job(request: &Message, printer: &Printer, uri: &str) -> Result<Message, Failure> {
    check_document_format(request)?;
    if let [Value::Keyword(compression)] = operation_values(request, "compression")
        && compression != "none"
    {
        return Err((
            status::COMPRESSION_NOT_SUPPORTED,
            "compression not supported",
        ));
    }

    let unsupported = request
        .group(group_tag::JOB)
        .map_or_else(Vec::new, |job| printer.unsupported(uri, job));
    if unsupported.is_empty() {
        return Ok(response(request.version, request.request_id, status::OK));
    }

    // With fidelity the client wants the job exactly as asked or not at all.
    // Without it, the server prints and ignores what it cannot do.
    let strict = operation_values(request, "ipp-attribute-fidelity") == [Value::Boolean(true)];
    let mut response = if strict {
        error(
            request.version,
            request.request_id,
            status::ATTRIBUTES_NOT_SUPPORTED,
            "job settings not supported",
        )
    } else {
        response(
            request.version,
            request.request_id,
            status::OK_IGNORED_OR_SUBSTITUTED,
        )
    };
    response.groups.push(Group {
        tag: group_tag::UNSUPPORTED,
        attributes: unsupported,
    });
    Ok(response)
}

/// The values of an operation attribute, or none if it was not sent.
fn operation_values<'a>(request: &'a Message, name: &str) -> &'a [Value] {
    request
        .group(group_tag::OPERATION)
        .and_then(|group| group.get(name))
        .map_or(&[], |attribute| attribute.values.as_slice())
}

fn check_document_format(request: &Message) -> Result<(), Failure> {
    if let [Value::MimeMediaType(format)] = operation_values(request, "document-format")
        && !DOCUMENT_FORMATS.contains(&format.as_str())
    {
        return Err((
            status::DOCUMENT_FORMAT_NOT_SUPPORTED,
            "document format not supported",
        ));
    }
    Ok(())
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
    use crate::ipp::value_tag;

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

    /// Validates a job with these job attributes.
    fn validate(job: Vec<Attribute>, fidelity: bool) -> Message {
        let extra = vec![attribute(
            "ipp-attribute-fidelity",
            Value::Boolean(fidelity),
        )];
        let mut request = request(operation::VALIDATE_JOB, extra);
        request.groups.push(Group {
            tag: group_tag::JOB,
            attributes: job,
        });
        send(&request)
    }

    fn media_col(width: i32, margin: i32) -> Attribute {
        let size = Value::Collection(vec![
            attribute("x-dimension", Value::Integer(width)),
            attribute("y-dimension", Value::Integer(29700)),
        ]);
        let members = vec![
            attribute("media-size", size),
            attribute("media-top-margin", Value::Integer(margin)),
        ];
        attribute("media-col", Value::Collection(members))
    }

    #[test]
    fn accepts_supported_job_settings() {
        let job = vec![
            attribute("copies", Value::Integer(99)),
            attribute("sides", Value::Keyword("one-sided".into())),
            attribute("print-color-mode", Value::Keyword("monochrome".into())),
            attribute("media", Value::Keyword("iso_a4_210x297mm".into())),
            attribute("orientation-requested", Value::Enum(4)),
            attribute("print-quality", Value::Enum(4)),
            media_col(21000, 423),
        ];
        let response = validate(job, true);
        assert_eq!(response.code, status::OK);
        assert!(response.group(group_tag::UNSUPPORTED).is_none());
    }

    #[test]
    fn paper_size_members_may_come_in_any_order() {
        let size = Value::Collection(vec![
            attribute("y-dimension", Value::Integer(29700)),
            attribute("x-dimension", Value::Integer(21000)),
        ]);
        let col = Value::Collection(vec![attribute("media-size", size)]);
        let response = validate(vec![attribute("media-col", col)], true);
        assert_eq!(response.code, status::OK);
    }

    #[test]
    fn reports_unsupported_job_settings() {
        let cases = [
            attribute("copies", Value::Integer(100)),
            attribute("copies", Value::Keyword("two".into())),
            attribute("sides", Value::Keyword("two-sided-long-edge".into())),
            attribute("media", Value::Keyword("iso_a3_297x420mm".into())),
            media_col(12345, 423),
            media_col(21000, 0),
        ];
        for setting in cases {
            let response = validate(vec![setting.clone()], false);
            assert_eq!(response.code, status::OK_IGNORED_OR_SUBSTITUTED);
            let unsupported = response.group(group_tag::UNSUPPORTED).unwrap();
            assert_eq!(unsupported.attributes, [setting]);
        }
    }

    #[test]
    fn unknown_job_setting_is_reported_without_its_value() {
        let response = validate(vec![attribute("page-ranges", Value::Integer(1))], true);
        assert_eq!(response.code, status::ATTRIBUTES_NOT_SUPPORTED);
        let unsupported = response.group(group_tag::UNSUPPORTED).unwrap();
        assert_eq!(
            unsupported.attributes,
            [attribute(
                "page-ranges",
                Value::OutOfBand(value_tag::UNSUPPORTED)
            )]
        );
    }

    #[test]
    fn rejects_compressed_documents() {
        let extra = vec![attribute("compression", Value::Keyword("gzip".into()))];
        let response = send(&request(operation::VALIDATE_JOB, extra));
        assert_eq!(response.code, status::COMPRESSION_NOT_SUPPORTED);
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
