//! What the server tells clients about the printer.

use std::time::Instant;

use uuid::Uuid;

use crate::ipp::{Attribute, Group, Value, value_tag};
use crate::jobs::INCOMING_TIMEOUT;

/// Name of the printer unless the config gives another.
const NAME: &str = "PC Print Server";

/// Formats the server accepts. `application/octet-stream` asks the server to
/// work the type out from the data.
pub const DOCUMENT_FORMATS: [&str; 6] = [
    "application/octet-stream",
    "application/pdf",
    "image/jpeg",
    "image/png",
    "image/urf",
    "image/pwg-raster",
];

/// What the URF decoder handles: version, copies, gray, color and 300 dpi.
/// `DM1` is added for a printer that can print on both sides.
pub const URF_SUPPORTED: [&str; 5] = ["V1.4", "CP1", "W8", "SRGB24", "RS300"];

/// Paper sizes as PWG 5101.1 names, with width and height in hundredths of a
/// millimetre. The first is the default.
const MEDIA: [(&str, i32, i32); 2] = [
    ("na_letter_8.5x11in", 21590, 27940),
    ("iso_a4_210x297mm", 21000, 29700),
];

/// Unprinted border on each side, in hundredths of a millimetre (1/6 inch).
const MARGIN: i32 = 423;

/// Attribute names, without their `-default` or `-supported` ending, that
/// belong to the `job-template` group rather than `printer-description`.
const JOB_TEMPLATE: [&str; 10] = [
    "copies",
    "finishings",
    "media",
    "media-col",
    "orientation-requested",
    "output-bin",
    "print-color-mode",
    "print-quality",
    "printer-resolution",
    "sides",
];

/// The PWG name of the paper with this `media-size` collection.
pub fn paper_name(size: &Value) -> Option<&'static str> {
    MEDIA
        .iter()
        .find(|media| allows(&[media_size(media.1, media.2)], size))
        .map(|media| media.0)
}

/// Whether a job is printing, and how many are not finished.
pub type Activity = (bool, i32);

/// The facts about this printer that are only known when the server runs.
pub struct Printer {
    /// Name shown to clients.
    pub name: String,
    pub uuid: Uuid,
    pub started: Instant,
    pub color: bool,
    pub duplex: bool,
}

impl Printer {
    /// A printer whose UUID stays the same as long as `identity` does.
    pub fn new(identity: &str) -> Self {
        Self {
            uuid: Uuid::new_v5(&Uuid::NAMESPACE_DNS, identity.as_bytes()),
            started: Instant::now(),
            name: NAME.into(),
            color: true,
            duplex: false,
        }
    }

    /// The attributes a Get-Printer-Attributes request asked for. `uri` is the
    /// address the client used to reach the printer. An empty `requested` list
    /// means everything.
    pub fn attributes(&self, uri: &str, requested: &[&str], activity: Activity) -> Vec<Attribute> {
        let wants_all = requested.is_empty() || requested.contains(&"all");
        self.all_attributes(uri, activity)
            .into_iter()
            .filter(|attribute| {
                let name = attribute.name.as_str();
                if requested.contains(&name) {
                    return true;
                }
                // Large, so only sent when asked for by name.
                if name == "media-col-database" {
                    return false;
                }
                let group = if is_job_template(name) {
                    "job-template"
                } else {
                    "printer-description"
                };
                wants_all || requested.contains(&group)
            })
            .collect()
    }

    /// The settings in a job's attribute group that this printer cannot honour,
    /// as they go in a response's unsupported group. A setting with a bad value
    /// is returned as sent; an unknown one gets the `unsupported` value.
    pub fn unsupported(&self, uri: &str, job: &Group) -> Vec<Attribute> {
        // Checked against what Get-Printer-Attributes advertises, so the two
        // cannot disagree.
        let printer = self.all_attributes(uri, (false, 0));
        let find = |name: &str| {
            printer
                .iter()
                .find(|attribute| attribute.name == name)
                .map_or(&[][..], |attribute| attribute.values.as_slice())
        };
        let settings = find("job-creation-attributes-supported");

        job.attributes
            .iter()
            .filter_map(|setting| {
                let name = setting.name.as_str();
                if !settings.contains(&Value::Keyword(name.into())) {
                    return Some(one(name, Value::OutOfBand(value_tag::UNSUPPORTED)));
                }
                let supported = setting.values.iter().all(|value| match value {
                    Value::Collection(members) if name == "media-col" => {
                        members.iter().all(|member| {
                            let allowed = find(&format!("{}-supported", member.name));
                            member.values.iter().all(|value| allows(allowed, value))
                        })
                    }
                    _ => allows(find(&format!("{name}-supported")), value),
                });
                (!supported).then(|| setting.clone())
            })
            .collect()
    }

    /// Paper sizes and resolution are placeholders until the real printer's
    /// abilities are known.
    fn all_attributes(&self, uri: &str, (printing, queued): Activity) -> Vec<Attribute> {
        use Value::{
            Boolean, Charset, Enum, Integer, Keyword, MimeMediaType, Name, NaturalLanguage, Text,
            Uri, UriScheme,
        };

        // Seconds since start; the value must be at least 1.
        let up_time = i32::try_from(self.started.elapsed().as_secs())
            .unwrap_or(i32::MAX)
            .saturating_add(1);
        let resolution = Value::Resolution {
            cross_feed: 300,
            feed: 300,
            units: 3,
        };
        let media_names = || MEDIA.iter().map(|media| Keyword(media.0.into())).collect();
        let media_cols: Vec<Value> = MEDIA
            .iter()
            .map(|media| media_col(media.1, media.2))
            .collect();

        vec![
            // Where and what the printer is.
            one("printer-uri-supported", Uri(uri.into())),
            one("uri-security-supported", Keyword("none".into())),
            one("uri-authentication-supported", Keyword("none".into())),
            one("printer-name", Name(self.name.clone())),
            one("printer-info", Text(self.name.clone())),
            one("printer-location", Text(String::new())),
            one("printer-make-and-model", Text(NAME.into())),
            one("printer-uuid", Uri(format!("urn:uuid:{}", self.uuid))),
            // State.
            one("printer-state", Enum(if printing { 4 } else { 3 })), // processing, idle
            one("printer-state-reasons", Keyword("none".into())),
            one("printer-is-accepting-jobs", Boolean(true)),
            one("queued-job-count", Integer(queued)),
            one("printer-up-time", Integer(up_time)),
            // Protocol support. Add each operation here when it is built.
            many("ipp-versions-supported", keywords(&["1.1", "2.0"])),
            many(
                "operations-supported",
                vec![
                    Enum(0x0002),
                    Enum(0x0004),
                    Enum(0x0005),
                    Enum(0x0006),
                    Enum(0x0008),
                    Enum(0x0009),
                    Enum(0x000A),
                    Enum(0x000B),
                ],
            ),
            one("charset-configured", Charset("utf-8".into())),
            one("charset-supported", Charset("utf-8".into())),
            one("natural-language-configured", NaturalLanguage("en".into())),
            one(
                "generated-natural-language-supported",
                NaturalLanguage("en".into()),
            ),
            one(
                "document-format-default",
                MimeMediaType("application/octet-stream".into()),
            ),
            many(
                "document-format-supported",
                DOCUMENT_FORMATS
                    .iter()
                    .map(|format| MimeMediaType((*format).into()))
                    .collect(),
            ),
            one("compression-supported", Keyword("none".into())),
            many(
                "which-jobs-supported",
                keywords(&["completed", "not-completed", "all"]),
            ),
            one("pdl-override-supported", Keyword("attempted".into())),
            one("multiple-document-jobs-supported", Boolean(false)),
            one(
                "multiple-operation-time-out",
                Integer(INCOMING_TIMEOUT.as_secs() as i32),
            ),
            many("urf-supported", {
                let mut urf = keywords(&URF_SUPPORTED);
                if self.duplex {
                    urf.push(Keyword("DM1".into()));
                }
                urf
            }),
            one(
                "pwg-raster-document-resolution-supported",
                resolution.clone(),
            ),
            many(
                "pwg-raster-document-type-supported",
                keywords(&["sgray_8", "srgb_8"]),
            ),
            one("pwg-raster-document-sheet-back", Keyword("normal".into())),
            many(
                "job-creation-attributes-supported",
                keywords(&[
                    "copies",
                    "media",
                    "media-col",
                    "orientation-requested",
                    "print-color-mode",
                    "print-quality",
                    "sides",
                ]),
            ),
            // Job settings.
            one("copies-default", Integer(1)),
            one(
                "copies-supported",
                Value::Range {
                    lower: 1,
                    upper: 99,
                },
            ),
            one("color-supported", Boolean(self.color)),
            one("print-color-mode-default", Keyword("auto".into())),
            many(
                "print-color-mode-supported",
                keywords(if self.color {
                    &["auto", "color", "monochrome"]
                } else {
                    &["auto", "monochrome"]
                }),
            ),
            one("sides-default", Keyword("one-sided".into())),
            many(
                "sides-supported",
                keywords(if self.duplex {
                    &["one-sided", "two-sided-long-edge", "two-sided-short-edge"]
                } else {
                    &["one-sided"]
                }),
            ),
            one(
                "orientation-requested-default",
                Value::OutOfBand(value_tag::NO_VALUE),
            ),
            many("orientation-requested-supported", vec![Enum(3), Enum(4)]),
            one("print-quality-default", Enum(4)), // normal
            one("print-quality-supported", Enum(4)),
            one("printer-resolution-default", resolution.clone()),
            one("printer-resolution-supported", resolution),
            one("finishings-default", Enum(3)), // none
            one("finishings-supported", Enum(3)),
            one("output-bin-default", Keyword("face-down".into())),
            one("output-bin-supported", Keyword("face-down".into())),
            // Paper.
            one("media-default", Keyword(MEDIA[0].0.into())),
            many("media-supported", media_names()),
            many("media-ready", media_names()),
            many(
                "media-size-supported",
                MEDIA
                    .iter()
                    .map(|media| media_size(media.1, media.2))
                    .collect(),
            ),
            many(
                "media-col-supported",
                keywords(&[
                    "media-size",
                    "media-top-margin",
                    "media-bottom-margin",
                    "media-left-margin",
                    "media-right-margin",
                ]),
            ),
            one("media-col-default", media_cols[0].clone()),
            many("media-col-ready", media_cols.clone()),
            many("media-col-database", media_cols),
            one("media-top-margin-supported", Integer(MARGIN)),
            one("media-bottom-margin-supported", Integer(MARGIN)),
            one("media-left-margin-supported", Integer(MARGIN)),
            one("media-right-margin-supported", Integer(MARGIN)),
            one("uri-scheme-supported", UriScheme("ipp".into())),
        ]
    }
}

/// Whether `value` is one of the `supported` values or inside their range.
fn allows(supported: &[Value], value: &Value) -> bool {
    supported.iter().any(|allowed| match (allowed, value) {
        (Value::Range { lower, upper }, Value::Integer(number)) => {
            (lower..=upper).contains(&number)
        }
        // Collection members may come in any order.
        (Value::Collection(expected), Value::Collection(members)) => {
            expected.len() == members.len()
                && expected.iter().all(|member| members.contains(member))
        }
        _ => allowed == value,
    })
}

fn is_job_template(name: &str) -> bool {
    name.strip_suffix("-default")
        .or_else(|| name.strip_suffix("-supported"))
        .or_else(|| name.strip_suffix("-ready"))
        .is_some_and(|stem| JOB_TEMPLATE.contains(&stem))
}

fn one(name: &str, value: Value) -> Attribute {
    many(name, vec![value])
}

fn many(name: &str, values: Vec<Value>) -> Attribute {
    Attribute {
        name: name.into(),
        values,
    }
}

fn keywords(words: &[&str]) -> Vec<Value> {
    words
        .iter()
        .map(|word| Value::Keyword((*word).into()))
        .collect()
}

fn media_size(width: i32, height: i32) -> Value {
    Value::Collection(vec![
        one("x-dimension", Value::Integer(width)),
        one("y-dimension", Value::Integer(height)),
    ])
}

fn media_col(width: i32, height: i32) -> Value {
    Value::Collection(vec![
        one("media-size", media_size(width, height)),
        one("media-top-margin", Value::Integer(MARGIN)),
        one("media-bottom-margin", Value::Integer(MARGIN)),
        one("media-left-margin", Value::Integer(MARGIN)),
        one("media-right-margin", Value::Integer(MARGIN)),
    ])
}
