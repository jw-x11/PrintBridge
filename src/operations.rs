//! What the server does with each IPP request (RFC 8011).

use crate::ipp::value_tag::NO_VALUE;
use crate::ipp::{Attribute, Group, Message, Value, group_tag};
use crate::jobs::{self, AddError, CancelError, Job, Jobs, State, Ticket};
use crate::printer::{DOCUMENT_FORMATS, Printer, paper_name};

pub mod operation {
    pub const PRINT_JOB: u16 = 0x0002;
    pub const VALIDATE_JOB: u16 = 0x0004;
    pub const CREATE_JOB: u16 = 0x0005;
    pub const SEND_DOCUMENT: u16 = 0x0006;
    pub const CANCEL_JOB: u16 = 0x0008;
    pub const GET_JOB_ATTRIBUTES: u16 = 0x0009;
    pub const GET_JOBS: u16 = 0x000A;
    pub const GET_PRINTER_ATTRIBUTES: u16 = 0x000B;
}

pub mod status {
    pub const OK: u16 = 0x0000;
    pub const OK_IGNORED_OR_SUBSTITUTED: u16 = 0x0001;
    pub const BAD_REQUEST: u16 = 0x0400;
    pub const NOT_POSSIBLE: u16 = 0x0404;
    pub const NOT_FOUND: u16 = 0x0406;
    pub const DOCUMENT_FORMAT_NOT_SUPPORTED: u16 = 0x040A;
    pub const ATTRIBUTES_NOT_SUPPORTED: u16 = 0x040B;
    pub const CHARSET_NOT_SUPPORTED: u16 = 0x040D;
    pub const COMPRESSION_NOT_SUPPORTED: u16 = 0x040F;
    pub const DOCUMENT_FORMAT_ERROR: u16 = 0x0411;
    pub const INTERNAL_ERROR: u16 = 0x0500;
    pub const OPERATION_NOT_SUPPORTED: u16 = 0x0501;
    pub const VERSION_NOT_SUPPORTED: u16 = 0x0503;
    pub const MULTIPLE_DOCUMENTS_NOT_SUPPORTED: u16 = 0x0509;
}

/// What a request is handled with.
#[derive(Clone, Copy)]
pub struct Service<'a> {
    pub printer: &'a Printer,
    pub jobs: &'a Jobs,
    /// The address the client used to reach the printer.
    pub uri: &'a str,
}

/// The response to a request. `document` is the data that followed it.
pub fn handle(request: &Message, document: &[u8], service: Service) -> Message {
    let Service { printer, uri, .. } = service;
    let result = check(request).and_then(|()| match request.code {
        operation::PRINT_JOB => print_job(request, document, service),
        operation::GET_PRINTER_ATTRIBUTES => get_printer_attributes(request, service),
        operation::VALIDATE_JOB => validate_job(request, printer, uri),
        operation::CREATE_JOB => create_empty_job(request, service),
        operation::SEND_DOCUMENT => send_document(request, document, service),
        operation::GET_JOB_ATTRIBUTES => get_job_attributes(request, service),
        operation::GET_JOBS => get_jobs(request, service),
        operation::CANCEL_JOB => cancel_job(request, service),
        _ => Err((status::OPERATION_NOT_SUPPORTED, "operation not supported")),
    });
    result.unwrap_or_else(|(code, reason)| error(request.version, request.request_id, code, reason))
}

/// Why a request failed: the status code and a message for the client.
type Failure = (u16, &'static str);

fn get_printer_attributes(request: &Message, service: Service) -> Result<Message, Failure> {
    check_document_format(request)?;
    let requested = requested_attributes(request);

    let mut response = response(request.version, request.request_id, status::OK);
    response.groups.push(Group {
        tag: group_tag::PRINTER,
        attributes: service
            .printer
            .attributes(service.uri, &requested, service.jobs.activity()),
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

/// Accepts a job and its document, and queues it for printing.
fn print_job(request: &Message, document: &[u8], service: Service) -> Result<Message, Failure> {
    let mut response = validate_job(request, service.printer, service.uri)?;
    // Refused because of its settings.
    if response.code >= status::BAD_REQUEST {
        return Ok(response);
    }

    // Checked before there is a job, so a bad document leaves none behind.
    let extension = document_type(request, document)?;
    let id = create_job(request, service);
    service
        .jobs
        .add_document(id, document, extension)
        .map_err(add_failure)?;
    service.jobs.submit(id);
    push_job(&mut response, id, service)?;
    Ok(response)
}

/// Adds a job whose document comes later, with Send-Document.
fn create_empty_job(request: &Message, service: Service) -> Result<Message, Failure> {
    let mut response = validate_job(request, service.printer, service.uri)?;
    if response.code >= status::BAD_REQUEST {
        return Ok(response);
    }
    let id = create_job(request, service);
    push_job(&mut response, id, service)?;
    Ok(response)
}

/// Takes the document of a job made with Create-Job. `last-document` says the
/// job is complete; some clients say so in a second request with no data.
fn send_document(request: &Message, document: &[u8], service: Service) -> Result<Message, Failure> {
    let id = job_id(request)?;
    let [Value::Boolean(last)] = *operation_values(request, "last-document") else {
        return Err((status::BAD_REQUEST, "last-document is required"));
    };
    let job = service
        .jobs
        .get(id)
        .ok_or((status::NOT_FOUND, "no such job"))?;
    if job.state != State::Held {
        return Err((
            status::NOT_POSSIBLE,
            "the job is not waiting for a document",
        ));
    }

    if !document.is_empty() {
        check_document_format(request)?;
        let extension = document_type(request, document)?;
        service
            .jobs
            .add_document(id, document, extension)
            .map_err(add_failure)?;
    }
    if last {
        service.jobs.submit(id);
    }

    let mut response = response(request.version, request.request_id, status::OK);
    push_job(&mut response, id, service)?;
    Ok(response)
}

fn cancel_job(request: &Message, service: Service) -> Result<Message, Failure> {
    let id = job_id(request)?;
    service.jobs.cancel(id).map_err(|problem| match problem {
        CancelError::NoSuchJob => (status::NOT_FOUND, "no such job"),
        CancelError::Finished => (status::NOT_POSSIBLE, "the job is already finished"),
    })?;
    Ok(response(request.version, request.request_id, status::OK))
}

fn get_job_attributes(request: &Message, service: Service) -> Result<Message, Failure> {
    let id = job_id(request)?;
    let job = service
        .jobs
        .get(id)
        .ok_or((status::NOT_FOUND, "no such job"))?;
    let mut response = response(request.version, request.request_id, status::OK);
    response
        .groups
        .push(job_group(&job, &requested_attributes(request), service));
    Ok(response)
}

/// Lists jobs: by default the unfinished ones, in the order they will print.
fn get_jobs(request: &Message, service: Service) -> Result<Message, Failure> {
    let which = match operation_values(request, "which-jobs") {
        [] => "not-completed",
        [Value::Keyword(which)] => which,
        _ => "",
    };
    if !matches!(which, "completed" | "not-completed" | "all") {
        return Err((status::ATTRIBUTES_NOT_SUPPORTED, "which-jobs not supported"));
    }
    let limit = match operation_values(request, "limit") {
        [Value::Integer(limit)] => usize::try_from(*limit).unwrap_or(0),
        _ => usize::MAX,
    };
    let only_user = match (
        operation_values(request, "my-jobs"),
        operation_values(request, "requesting-user-name"),
    ) {
        ([Value::Boolean(true)], [Value::Name(user)]) => Some(user),
        _ => None,
    };
    let mut requested = requested_attributes(request);
    if requested.is_empty() {
        requested = vec!["job-id", "job-uri"];
    }

    let mut jobs = service.jobs.list();
    jobs.retain(|job| {
        only_user.is_none_or(|user| job.user == *user)
            && (which == "all" || job.state.is_done_for_clients() == (which == "completed"))
    });
    // Finished jobs are listed newest first.
    if which == "completed" {
        jobs.reverse();
    }

    let mut response = response(request.version, request.request_id, status::OK);
    response.groups.extend(
        jobs.iter()
            .take(limit)
            .map(|job| job_group(job, &requested, service)),
    );
    Ok(response)
}

fn requested_attributes(request: &Message) -> Vec<&str> {
    operation_values(request, "requested-attributes")
        .iter()
        .filter_map(|value| match value {
            Value::Keyword(name) => Some(name.as_str()),
            _ => None,
        })
        .collect()
}

/// A job group holding the requested attributes; all of them if none are named.
fn job_group(job: &Job, requested: &[&str], service: Service) -> Group {
    let all = requested.is_empty()
        || requested
            .iter()
            .any(|name| matches!(*name, "all" | "job-description" | "job-template"));
    let mut attributes = job_attributes(job, service);
    attributes.retain(|attribute| all || requested.contains(&attribute.name.as_str()));
    Group {
        tag: group_tag::JOB,
        attributes,
    }
}

/// The job a request is about, from its `job-uri` or `job-id`.
fn job_id(request: &Message) -> Result<i32, Failure> {
    let id = match operation_values(request, "job-uri") {
        [Value::Uri(uri)] => uri.rsplit('/').next().and_then(|id| id.parse().ok()),
        _ => match operation_values(request, "job-id") {
            [Value::Integer(id)] => Some(*id),
            _ => None,
        },
    };
    id.ok_or((status::BAD_REQUEST, "job-id or job-uri is required"))
}

/// Adds a job with the request's name, user and settings.
fn create_job(request: &Message, service: Service) -> i32 {
    let text = |name, fallback: &str| match operation_values(request, name) {
        [Value::Name(text) | Value::NameWithLanguage { name: text, .. }] => text.clone(),
        _ => fallback.to_string(),
    };
    service.jobs.create(
        text("job-name", "Untitled"),
        text("requesting-user-name", "anonymous"),
        ticket(request, service),
    )
}

/// The settings to print with. Those the printer cannot honour are left out.
fn ticket(request: &Message, service: Service) -> Ticket {
    let mut ticket = Ticket::default();
    let Some(job) = request.group(group_tag::JOB) else {
        return ticket;
    };
    let unsupported = service.printer.unsupported(service.uri, job);
    let supported = job
        .attributes
        .iter()
        .filter(|setting| !unsupported.iter().any(|u| u.name == setting.name));

    for setting in supported {
        match (setting.name.as_str(), setting.values.as_slice()) {
            ("copies", [Value::Integer(copies)]) => {
                ticket.copies = u16::try_from(*copies).unwrap_or(1);
            }
            ("print-color-mode", [Value::Keyword(mode)]) => {
                ticket.color = match mode.as_str() {
                    "color" => Some(true),
                    "monochrome" => Some(false),
                    _ => None,
                };
            }
            ("sides", [Value::Keyword(sides)]) => ticket.sides = Some(sides.clone()),
            ("media", [Value::Keyword(media)]) => ticket.paper = Some(media.clone()),
            ("media-col", [Value::Collection(members)]) => {
                let size = members.iter().find(|member| member.name == "media-size");
                if let Some([size]) = size.map(|size| size.values.as_slice()) {
                    ticket.paper = paper_name(size).map(str::to_string);
                }
            }
            _ => {}
        }
    }
    ticket
}

fn add_failure(problem: AddError) -> Failure {
    match problem {
        AddError::NoSuchJob => (status::NOT_FOUND, "no such job"),
        AddError::SecondDocument => (
            status::MULTIPLE_DOCUMENTS_NOT_SUPPORTED,
            "a job can only have one document",
        ),
        AddError::Finished => (status::NOT_POSSIBLE, "the job is already finished"),
        AddError::Save(problem) => {
            tracing::error!("{problem:#}");
            (status::INTERNAL_ERROR, "cannot save the document")
        }
    }
}

/// Appends a job group describing job `id`.
fn push_job(response: &mut Message, id: i32, service: Service) -> Result<(), Failure> {
    let job = service
        .jobs
        .get(id)
        .ok_or((status::NOT_FOUND, "no such job"))?;
    response.groups.push(job_group(&job, &[], service));
    Ok(())
}

/// Everything there is to say about a job.
fn job_attributes(job: &Job, service: Service) -> Vec<Attribute> {
    let (state, reason) = match job.state {
        State::Held => (4, "job-incoming"),
        // See `State::is_done_for_clients`.
        State::AwaitingRelease => (9, "job-completed-successfully"),
        State::Pending => (3, "none"),
        State::Processing => (5, "job-printing"),
        State::Canceled => (7, "job-canceled-by-user"),
        State::Aborted => (8, "aborted-by-system"),
        State::Completed => (9, "job-completed-successfully"),
    };
    let time = |time: Option<i32>| time.map_or(Value::OutOfBand(NO_VALUE), Value::Integer);
    vec![
        attribute("job-id", Value::Integer(job.id)),
        attribute("job-uri", Value::Uri(format!("{}/{}", service.uri, job.id))),
        attribute("job-printer-uri", Value::Uri(service.uri.into())),
        attribute("job-name", Value::Name(job.name.clone())),
        attribute("job-originating-user-name", Value::Name(job.user.clone())),
        attribute("job-state", Value::Enum(state)),
        attribute("job-state-reasons", Value::Keyword(reason.into())),
        attribute("time-at-creation", Value::Integer(job.created)),
        attribute("time-at-processing", time(job.processing)),
        attribute(
            "time-at-completed",
            time(
                job.completed
                    .or_else(|| (job.state == State::AwaitingRelease).then_some(job.created)),
            ),
        ),
        attribute(
            "job-printer-up-time",
            Value::Integer(service.jobs.up_time()),
        ),
    ]
}

/// The file extension for a document, judged by its first bytes. A client that
/// names a format must have sent that format.
fn document_type(request: &Message, document: &[u8]) -> Result<&'static str, Failure> {
    if document.is_empty() {
        return Err((status::BAD_REQUEST, "no document data"));
    }
    let (format, extension) = jobs::sniff(document).ok_or((
        status::DOCUMENT_FORMAT_NOT_SUPPORTED,
        "unknown kind of document",
    ))?;
    match operation_values(request, "document-format") {
        [Value::MimeMediaType(declared)]
            if declared != format && declared != "application/octet-stream" =>
        {
            Err((
                status::DOCUMENT_FORMAT_ERROR,
                "document does not match its format",
            ))
        }
        _ => Ok(extension),
    }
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
    use std::time::Instant;

    use super::*;
    use crate::ipp::value_tag;
    use crate::spool::Spool;
    use crate::spool::tests::TempDir;

    /// A printer and job list with their own spool folder.
    struct Harness {
        dir: TempDir,
        printer: Printer,
        jobs: std::sync::Arc<Jobs>,
        _queue: tokio::sync::mpsc::UnboundedReceiver<i32>,
    }

    impl Harness {
        fn new() -> Self {
            let dir = TempDir::new();
            let spool = Spool::open(&dir).unwrap();
            let (jobs, queue) = Jobs::new(spool, Instant::now(), true);
            Self {
                dir,
                printer: Printer::new("test"),
                jobs,
                _queue: queue,
            }
        }

        fn send(&self, request: &Message, document: &[u8]) -> Message {
            let service = Service {
                printer: &self.printer,
                jobs: &self.jobs,
                uri: URI,
            };
            handle(request, document, service)
        }

        fn files(&self) -> Vec<String> {
            std::fs::read_dir(&*self.dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect()
        }
    }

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
        Harness::new().send(request, b"")
    }

    /// Sends a Print-Job, and returns the response and the files it saved.
    fn print(
        format: &str,
        document: &[u8],
        job: Vec<Attribute>,
        fidelity: bool,
    ) -> (Message, Vec<String>) {
        let extra = vec![
            attribute("document-format", Value::MimeMediaType(format.into())),
            attribute("ipp-attribute-fidelity", Value::Boolean(fidelity)),
        ];
        let mut request = request(operation::PRINT_JOB, extra);
        request.groups.push(Group {
            tag: group_tag::JOB,
            attributes: job,
        });

        let harness = Harness::new();
        let response = harness.send(&request, document);
        (response, harness.files())
    }

    #[test]
    fn print_job_saves_the_document() {
        let jpeg: &[u8] = &[0xFF, 0xD8, 0xFF, 0xE0];
        for (format, document, file) in [
            ("application/pdf", &b"%PDF-1.7"[..], "job-1.pdf"),
            ("application/octet-stream", jpeg, "job-1.jpg"),
            ("image/png", b"\x89PNG\r\n\x1a\n", "job-1.png"),
        ] {
            let (response, files) = print(format, document, Vec::new(), false);
            assert_eq!(response.code, status::OK);
            assert_eq!(files, [file]);
            let job = response.group(group_tag::JOB).unwrap();
            assert_eq!(job.get("job-id").unwrap().values, [Value::Integer(1)]);
            assert_eq!(
                job.get("job-uri").unwrap().values,
                [Value::Uri(format!("{URI}/1"))]
            );
        }
    }

    #[test]
    fn print_job_refuses_bad_documents() {
        let cases = [
            ("application/pdf", &b""[..], status::BAD_REQUEST),
            (
                "application/octet-stream",
                b"hello",
                status::DOCUMENT_FORMAT_NOT_SUPPORTED,
            ),
            ("image/jpeg", b"%PDF-1.7", status::DOCUMENT_FORMAT_ERROR),
            ("image/tiff", b"II*", status::DOCUMENT_FORMAT_NOT_SUPPORTED),
        ];
        for (format, document, expected) in cases {
            let (response, files) = print(format, document, Vec::new(), false);
            assert_eq!(response.code, expected, "{format}");
            assert!(files.is_empty());
        }
    }

    #[test]
    fn print_job_applies_attribute_fidelity() {
        let two_sided = attribute("sides", Value::Keyword("two-sided-long-edge".into()));

        let (response, files) = print(
            "application/pdf",
            b"%PDF-1.7",
            vec![two_sided.clone()],
            true,
        );
        assert_eq!(response.code, status::ATTRIBUTES_NOT_SUPPORTED);
        assert!(files.is_empty());

        let (response, files) = print("application/pdf", b"%PDF-1.7", vec![two_sided], false);
        assert_eq!(response.code, status::OK_IGNORED_OR_SUBSTITUTED);
        assert_eq!(files.len(), 1);
        // The unsupported group must come before the job group.
        let tags: Vec<u8> = response.groups.iter().map(|group| group.tag).collect();
        assert_eq!(
            tags,
            [group_tag::OPERATION, group_tag::UNSUPPORTED, group_tag::JOB]
        );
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
        let format = Value::MimeMediaType("image/tiff".into());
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

    fn job_value(response: &Message, name: &str) -> Value {
        let job = response.group(group_tag::JOB).unwrap();
        job.get(name).unwrap().values[0].clone()
    }

    fn send_document_request(id: i32, last: bool) -> Message {
        let extra = vec![
            attribute("job-id", Value::Integer(id)),
            attribute("last-document", Value::Boolean(last)),
        ];
        request(operation::SEND_DOCUMENT, extra)
    }

    #[test]
    fn create_job_then_send_document() {
        // The document comes with the last request, or before an empty one.
        for split in [false, true] {
            let harness = Harness::new();
            let created = harness.send(&request(operation::CREATE_JOB, Vec::new()), b"");
            assert_eq!(created.code, status::OK);
            assert_eq!(job_value(&created, "job-state"), Value::Enum(4));
            let Value::Integer(id) = job_value(&created, "job-id") else {
                panic!("job-id is not a number");
            };

            let mut sent = harness.send(&send_document_request(id, !split), b"%PDF-1.7");
            if split {
                assert_eq!(job_value(&sent, "job-state"), Value::Enum(4));
                sent = harness.send(&send_document_request(id, true), b"");
            }
            assert_eq!(sent.code, status::OK);
            assert_eq!(job_value(&sent, "job-state"), Value::Enum(3));
            assert_eq!(harness.files(), [format!("job-{id}.pdf")]);
        }
    }

    #[test]
    fn send_document_refuses_wrong_requests() {
        let harness = Harness::new();
        harness.send(&request(operation::CREATE_JOB, Vec::new()), b"");

        let unknown = harness.send(&send_document_request(9, true), b"%PDF-1.7");
        assert_eq!(unknown.code, status::NOT_FOUND);

        harness.send(&send_document_request(1, false), b"%PDF-1.7");
        let second = harness.send(&send_document_request(1, true), b"%PDF-1.7");
        assert_eq!(second.code, status::MULTIPLE_DOCUMENTS_NOT_SUPPORTED);

        let extra = vec![attribute("job-id", Value::Integer(1))];
        let no_last = harness.send(&request(operation::SEND_DOCUMENT, extra), b"");
        assert_eq!(no_last.code, status::BAD_REQUEST);
    }

    /// The ids and attribute names of the jobs that Get-Jobs returns.
    fn get_jobs(harness: &Harness, extra: Vec<Attribute>) -> Vec<(Value, usize)> {
        let response = harness.send(&request(operation::GET_JOBS, extra), b"");
        assert_eq!(response.code, status::OK);
        response
            .groups
            .iter()
            .filter(|group| group.tag == group_tag::JOB)
            .map(|group| {
                let id = group.get("job-id").unwrap().values[0].clone();
                (id, group.attributes.len())
            })
            .collect()
    }

    #[test]
    fn get_jobs_lists_the_jobs_asked_for() {
        let harness = Harness::new();
        for _ in 0..2 {
            harness.send(&request(operation::CREATE_JOB, Vec::new()), b"");
        }
        harness.jobs.cancel(1).unwrap();
        let which = |which: &str| vec![attribute("which-jobs", Value::Keyword(which.into()))];

        // By default only unfinished jobs, with their id and address.
        assert_eq!(get_jobs(&harness, Vec::new()), [(Value::Integer(2), 2)]);
        assert_eq!(
            get_jobs(&harness, which("completed")),
            [(Value::Integer(1), 2)]
        );
        assert_eq!(get_jobs(&harness, which("all")).len(), 2);

        let mut limited = which("all");
        limited.push(attribute("limit", Value::Integer(1)));
        assert_eq!(get_jobs(&harness, limited).len(), 1);

        let mine = vec![
            attribute("my-jobs", Value::Boolean(true)),
            attribute("requesting-user-name", Value::Name("someone else".into())),
        ];
        assert!(get_jobs(&harness, mine).is_empty());

        let bad = harness.send(&request(operation::GET_JOBS, which("held")), b"");
        assert_eq!(bad.code, status::ATTRIBUTES_NOT_SUPPORTED);
    }

    #[test]
    fn get_job_attributes_by_id_or_uri() {
        let harness = Harness::new();
        harness.send(&request(operation::CREATE_JOB, Vec::new()), b"");
        for target in [
            attribute("job-id", Value::Integer(1)),
            attribute("job-uri", Value::Uri(format!("{URI}/1"))),
        ] {
            let request = request(operation::GET_JOB_ATTRIBUTES, vec![target]);
            let response = harness.send(&request, b"");
            assert_eq!(response.code, status::OK);
            assert_eq!(job_value(&response, "job-state"), Value::Enum(4));
            assert_eq!(
                job_value(&response, "job-name"),
                Value::Name("Untitled".into())
            );
        }
        let extra = vec![attribute("job-id", Value::Integer(5))];
        let missing = harness.send(&request(operation::GET_JOB_ATTRIBUTES, extra), b"");
        assert_eq!(missing.code, status::NOT_FOUND);
    }

    #[test]
    fn a_held_job_looks_done_to_the_client() {
        let harness = Harness::new();
        harness.jobs.set_manual_release(true).unwrap();
        for id in [1, 2] {
            let sent = harness.send(&request(operation::PRINT_JOB, Vec::new()), b"%PDF-1.7");
            assert_eq!(job_value(&sent, "job-state"), Value::Enum(9));
            assert!(matches!(
                job_value(&sent, "time-at-completed"),
                Value::Integer(_)
            ));
            // It is still waiting on the server.
            assert_eq!(harness.jobs.get(id).unwrap().state, State::AwaitingRelease);
        }
        assert_eq!(harness.jobs.activity(), (false, 0));
        assert!(get_jobs(&harness, Vec::new()).is_empty());
        let which = vec![attribute("which-jobs", Value::Keyword("completed".into()))];
        assert_eq!(get_jobs(&harness, which).len(), 2);
    }

    #[test]
    fn cancel_job_cancels_once() {
        let harness = Harness::new();
        harness.send(&request(operation::PRINT_JOB, Vec::new()), b"%PDF-1.7");
        let cancel = |id| {
            let extra = vec![attribute("job-id", Value::Integer(id))];
            harness
                .send(&request(operation::CANCEL_JOB, extra), b"")
                .code
        };
        assert_eq!(cancel(1), status::OK);
        assert_eq!(cancel(1), status::NOT_POSSIBLE);
        assert_eq!(cancel(2), status::NOT_FOUND);
        assert!(harness.files().is_empty());
    }

    #[test]
    fn a_printer_that_can_duplex_accepts_two_sided_jobs() {
        let mut harness = Harness::new();
        harness.printer.duplex = true;
        let mut job = request(operation::VALIDATE_JOB, Vec::new());
        job.groups.push(Group {
            tag: group_tag::JOB,
            attributes: vec![attribute(
                "sides",
                Value::Keyword("two-sided-long-edge".into()),
            )],
        });
        assert_eq!(harness.send(&job, b"").code, status::OK);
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
