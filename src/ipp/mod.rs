//! IPP messages in the binary format of RFC 8010.
//!
//! Requests and responses share one layout: version, a 16-bit code (the
//! operation in a request, the status in a response), request id, attribute
//! groups, an end tag, then any document data.

// The codec covers the whole format, including tags and types the server does
// not use yet.
#![allow(dead_code)]

mod encode;
mod parse;

pub use encode::encode;
pub use parse::parse;

/// Delimiter tags, which start an attribute group or end the attributes.
pub mod group_tag {
    pub const OPERATION: u8 = 0x01;
    pub const JOB: u8 = 0x02;
    pub const END: u8 = 0x03;
    pub const PRINTER: u8 = 0x04;
    pub const UNSUPPORTED: u8 = 0x05;
}

/// Tags that give the type of an attribute value.
pub mod value_tag {
    pub const UNSUPPORTED: u8 = 0x10;
    pub const UNKNOWN: u8 = 0x12;
    pub const NO_VALUE: u8 = 0x13;
    pub const INTEGER: u8 = 0x21;
    pub const BOOLEAN: u8 = 0x22;
    pub const ENUM: u8 = 0x23;
    pub const OCTET_STRING: u8 = 0x30;
    pub const DATE_TIME: u8 = 0x31;
    pub const RESOLUTION: u8 = 0x32;
    pub const RANGE_OF_INTEGER: u8 = 0x33;
    pub const BEGIN_COLLECTION: u8 = 0x34;
    pub const TEXT_WITH_LANGUAGE: u8 = 0x35;
    pub const NAME_WITH_LANGUAGE: u8 = 0x36;
    pub const END_COLLECTION: u8 = 0x37;
    pub const TEXT: u8 = 0x41;
    pub const NAME: u8 = 0x42;
    pub const KEYWORD: u8 = 0x44;
    pub const URI: u8 = 0x45;
    pub const URI_SCHEME: u8 = 0x46;
    pub const CHARSET: u8 = 0x47;
    pub const NATURAL_LANGUAGE: u8 = 0x48;
    pub const MIME_MEDIA_TYPE: u8 = 0x49;
    pub const MEMBER_ATTR_NAME: u8 = 0x4A;
}

/// How deeply collections may be nested. Real clients use two or three levels;
/// the limit stops a hostile request from overflowing the stack.
pub const MAX_COLLECTION_DEPTH: usize = 16;

/// A request or response, without its document data.
#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    /// Major and minor version, such as `(2, 0)`.
    pub version: (u8, u8),
    /// Operation id in a request, status code in a response.
    pub code: u16,
    pub request_id: i32,
    pub groups: Vec<Group>,
}

impl Message {
    /// The first group with this delimiter tag.
    pub fn group(&self, tag: u8) -> Option<&Group> {
        self.groups.iter().find(|group| group.tag == tag)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Group {
    /// One of the [`group_tag`] values.
    pub tag: u8,
    pub attributes: Vec<Attribute>,
}

impl Group {
    pub fn get(&self, name: &str) -> Option<&Attribute> {
        self.attributes.iter().find(|attr| attr.name == name)
    }
}

/// A named attribute with one or more values.
#[derive(Debug, Clone, PartialEq)]
pub struct Attribute {
    pub name: String,
    pub values: Vec<Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    /// `unsupported`, `unknown`, `no-value` and the like: a tag with no data.
    OutOfBand(u8),
    Integer(i32),
    Boolean(bool),
    Enum(i32),
    OctetString(Vec<u8>),
    /// The 11-byte `DateAndTime` form of RFC 2579.
    DateTime([u8; 11]),
    Resolution {
        cross_feed: i32,
        feed: i32,
        /// 3 is dots per inch, 4 is dots per centimetre.
        units: u8,
    },
    Range {
        lower: i32,
        upper: i32,
    },
    /// Member attributes, in order.
    Collection(Vec<Attribute>),
    TextWithLanguage {
        language: String,
        text: String,
    },
    NameWithLanguage {
        language: String,
        name: String,
    },
    Text(String),
    Name(String),
    Keyword(String),
    Uri(String),
    UriScheme(String),
    Charset(String),
    NaturalLanguage(String),
    MimeMediaType(String),
    /// A type this codec does not know, kept as raw bytes.
    Other {
        tag: u8,
        data: Vec<u8>,
    },
}
