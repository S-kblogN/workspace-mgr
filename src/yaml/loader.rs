//! Turns the parser's events into the flat event list of one document.
//!
//! The parser is `granit-parser`; nothing outside this file names it. The
//! list has the shape `serde_yaml` 0.9 built from libyaml's events, because
//! the deserializer in `de.rs` is written against that shape.

use std::collections::BTreeMap;

use granit_parser::{Event as ParserEvent, Parser, ScalarStyle as ParserStyle, Tag};

use super::error::{Error, Mark};

#[derive(Debug)]
pub(super) enum Event {
    /// The number of the anchor the alias names; see [`Document::aliases`].
    Alias(usize),
    Scalar(Scalar),
    SequenceStart(Option<String>),
    SequenceEnd,
    MappingStart(Option<String>),
    MappingEnd,
    /// The whole of a stream without a document.
    Void,
}

#[derive(Debug)]
pub(super) struct Scalar {
    /// The resolved tag in full: `!name` for a local tag,
    /// `tag:yaml.org,2002:name` for `!!name`.
    pub(super) tag: Option<String>,
    pub(super) value: String,
    pub(super) style: ScalarStyle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ScalarStyle {
    Plain,
    SingleQuoted,
    DoubleQuoted,
    Literal,
    Folded,
}

pub(super) struct Document {
    pub(super) events: Vec<(Event, Mark)>,
    /// A syntax error ends the list early and is reported once the events
    /// before it are consumed.
    pub(super) error: Option<Error>,
    /// From an anchor's number to the position of its node in `events`.
    pub(super) aliases: BTreeMap<usize, usize>,
}

pub(super) struct Loader<'input> {
    parser: Option<Parser<'input, granit_parser::StrInput<'input>>>,
    document_count: usize,
}

fn full_tag(tag: &Tag) -> String {
    format!("{}{}", tag.handle(), tag.suffix())
}

impl<'input> Loader<'input> {
    pub(super) fn new(input: &'input str) -> Self {
        // The options that make the parser read what libyaml read.
        let options = granit_parser::options! {
            emit_anchor_events: true,
            bom_inside_document_as_content: true,
            block_scalar_eof_without_line_feed: true,
            block_scalar_indent_at_least_one: true,
        };
        Loader {
            parser: Some(Parser::new_from_str_with_options(input, options)),
            document_count: 0,
        }
    }

    pub(super) fn next_document(&mut self) -> Option<Document> {
        let parser = self.parser.as_mut()?;
        let first = self.document_count == 0;
        self.document_count += 1;

        // An anchor is numbered by how many names are known when it is
        // defined, and each number leads to the node defined last under it.
        // A name defined again therefore shares its number with the next new
        // name, and an alias written before that name follows it there.
        // `serde_yaml` resolved aliases this way and so does this.
        let mut anchors: BTreeMap<String, usize> = BTreeMap::new();
        let mut names: BTreeMap<usize, String> = BTreeMap::new();
        let mut document = Document {
            events: Vec::new(),
            error: None,
            aliases: BTreeMap::new(),
        };

        loop {
            let (event, span) = match parser.next_event() {
                Some(Ok(event)) => event,
                Some(Err(error)) => {
                    document.error = Some(Error::syntax(&error));
                    return Some(document);
                }
                None => {
                    self.parser = None;
                    return first.then_some(document);
                }
            };
            let mark = Mark {
                line: span.start.line(),
                column: span.start.col() + 1,
            };
            let event = match event {
                ParserEvent::StreamStart { .. } => continue,
                ParserEvent::DocumentStart { version, .. } => {
                    // libyaml read YAML 1.1 and 1.2 documents only.
                    if let Some(version) = version
                        && !matches!((version.major, version.minor), (1, 1) | (1, 2))
                    {
                        document.error = Some(Error::at("found incompatible YAML document", mark));
                        return Some(document);
                    }
                    continue;
                }
                ParserEvent::StreamEnd { .. } => {
                    self.parser = None;
                    return if first {
                        if document.events.is_empty() {
                            document.events.push((Event::Void, mark));
                        }
                        Some(document)
                    } else {
                        None
                    };
                }
                ParserEvent::DocumentEnd { .. } => return Some(document),
                ParserEvent::Anchor {
                    anchor_id, name, ..
                } => {
                    let id = anchors.len();
                    anchors.insert(name.to_string(), id);
                    names.insert(anchor_id, name.into_owned());
                    document.aliases.insert(id, document.events.len() - 1);
                    continue;
                }
                ParserEvent::Alias { anchor_id, .. } => {
                    match names.get(&anchor_id).and_then(|name| anchors.get(name)) {
                        Some(id) => Event::Alias(*id),
                        None => {
                            document.error = Some(Error::at("unknown anchor", mark));
                            return Some(document);
                        }
                    }
                }
                ParserEvent::Scalar {
                    value, style, tag, ..
                } => {
                    let mut value = value.into_owned();
                    let style = match style {
                        ParserStyle::Plain { implicit, .. } => {
                            // A node without content has no text.
                            if implicit {
                                value.clear();
                            }
                            ScalarStyle::Plain
                        }
                        ParserStyle::SingleQuoted { .. } => ScalarStyle::SingleQuoted,
                        ParserStyle::DoubleQuoted { .. } => ScalarStyle::DoubleQuoted,
                        ParserStyle::Literal { .. } => ScalarStyle::Literal,
                        ParserStyle::Folded { .. } => ScalarStyle::Folded,
                        other => {
                            document.error = Some(Error::at(
                                format!("unsupported YAML scalar style: {other:?}"),
                                mark,
                            ));
                            return Some(document);
                        }
                    };
                    Event::Scalar(Scalar {
                        tag: tag.as_deref().map(full_tag),
                        value,
                        style,
                    })
                }
                ParserEvent::SequenceStart { tag, .. } => {
                    Event::SequenceStart(tag.as_deref().map(full_tag))
                }
                ParserEvent::SequenceEnd { .. } => Event::SequenceEnd,
                ParserEvent::MappingStart { tag, .. } => {
                    Event::MappingStart(tag.as_deref().map(full_tag))
                }
                ParserEvent::MappingEnd { .. } => Event::MappingEnd,
                other => {
                    document.error = Some(Error::at(
                        format!("unsupported YAML event: {other:?}"),
                        mark,
                    ));
                    return Some(document);
                }
            };
            document.events.push((event, mark));
        }
    }
}
