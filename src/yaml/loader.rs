//! Turns the parser's events into the flat event list of one document.
//!
//! The parser is `granit-parser`; nothing outside this file names it. The
//! list has the shape `serde_yaml` 0.9 built from libyaml's events, because
//! the deserializer in `de.rs` is written against that shape.

use std::borrow::Cow;
use std::collections::BTreeMap;

use granit_parser::{ErrorKind, Event as ParserEvent, Parser, ScalarStyle as ParserStyle, Tag};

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

/// The options that make the parser read what libyaml read.
fn options(bom_as_content: bool) -> granit_parser::Options {
    granit_parser::options! {
        emit_anchor_events: true,
        bom_inside_document_as_content: bom_as_content,
        block_scalar_eof_without_line_feed: true,
        block_scalar_indent_at_least_one: true,
    }
}

const BOM: char = '\u{feff}';

/// In how many places byte order marks between tokens are rewritten in one
/// input. Each place costs another pass over the text before it; marks on
/// consecutive lines are one place.
const SKIPPED_MARKS_LIMIT: usize = 256;

/// Rewrites the byte order marks of a document so that the parser reads them
/// the way libyaml did.
///
/// Between two tokens, libyaml skipped a byte order mark that starts a line
/// and counted one column for it. A mark anywhere else was text: inside a
/// scalar, or where a token starts after the first column. The parser used
/// here reads a mark where a token starts as the beginning of a plain scalar
/// in both cases, and skips one before the content of a document without
/// counting a column.
///
/// So each mark the parser finds at the start of a line where a token would
/// start is replaced: by `#` when only spaces or a comment follow on the
/// line, which makes the line a comment, and by a space otherwise. Every
/// other mark inside the document is left to be read as text.
///
/// A scalar before such a mark ended there for libyaml. A space would let a
/// plain or block scalar run on over it, into text libyaml then refused, so
/// that is refused too.
///
/// The mark before the first line of content is replaced by a space as well
/// when the document can be read that way. Where libyaml refused the document
/// for that column (every document of several lines that starts in the first
/// column, which is what an editor that writes a mark produces), the mark is
/// left to the parser, which skips it.
pub(super) fn with_skipped_marks_rewritten(input: &str) -> Result<Cow<'_, str>, Error> {
    if !input.contains(BOM) {
        return Ok(Cow::Borrowed(input));
    }
    if let Some(offset) = mark_before_the_content(input) {
        let mut counted = input.to_owned();
        counted.replace_range(offset..offset + BOM.len_utf8(), " ");
        if let Ok(counted) = with_marks_between_tokens_rewritten(Cow::Owned(counted))
            && is_one_document(&counted)
        {
            return Ok(counted);
        }
    }
    with_marks_between_tokens_rewritten(Cow::Borrowed(input))
}

/// The offset of a byte order mark that starts the first line with anything
/// but spaces and a comment on it.
fn mark_before_the_content(input: &str) -> Option<usize> {
    let mut offset = 0;
    for line in input.split_inclusive(['\n', '\r']) {
        if !is_blank_or_comment(line.strip_prefix(BOM).unwrap_or(line)) {
            return line.starts_with(BOM).then_some(offset);
        }
        offset += line.len();
    }
    None
}

fn is_one_document(input: &str) -> bool {
    let mut loader = Loader::new(input);
    matches!(loader.next_document(), Some(document) if document.error.is_none())
        && loader.next_document().is_none()
}

fn with_marks_between_tokens_rewritten(input: Cow<'_, str>) -> Result<Cow<'_, str>, Error> {
    if !matches!(input.rfind(BOM), Some(offset) if offset > 0) {
        return Ok(input);
    }
    let mut text = input.into_owned();
    // Where a mark became a space.
    let mut spaces: Vec<Space> = Vec::new();
    // The marks that start a token after the first column. They are a letter
    // while the others are looked for, and marks again in the result.
    let mut kept = Vec::new();
    let mut passes = 0;
    let mut searched_to = 0;
    while let Some((offset, column)) = mark_where_a_token_starts(&text, &spaces)? {
        if offset < searched_to || !text[offset..].starts_with(BOM) {
            break;
        }
        if passes == SKIPPED_MARKS_LIMIT {
            return Err(Error::new(format!(
                "byte order marks in more than {SKIPPED_MARKS_LIMIT} places between the tokens of a document"
            )));
        }
        passes += 1;
        if column != 0 {
            kept.push(offset);
            text.replace_range(offset..offset + BOM.len_utf8(), "x");
            searched_to = offset + 1;
            continue;
        }
        // A line that became a comment leaves the next line between tokens
        // too, so a mark that starts it is rewritten in the same pass.
        let mut line = offset;
        loop {
            let rest = text[line..].strip_prefix(BOM);
            if !is_blank_or_comment(rest.unwrap_or(&text[line..])) {
                if let Some(rest) = rest {
                    let indentation = rest.len() - rest.trim_start_matches(' ').len();
                    spaces.push(Space {
                        offset: line,
                        content: line + 1 + indentation,
                    });
                    text.replace_range(line..line + BOM.len_utf8(), " ");
                }
                break;
            }
            if rest.is_some() {
                text.replace_range(line..line + BOM.len_utf8(), "#");
            }
            match text[line..].find(['\n', '\r']) {
                Some(end) if text[line + end..].starts_with("\r\n") => line += end + 2,
                Some(end) => line += end + 1,
                None => break,
            }
        }
        searched_to = offset + 1;
    }
    let mut mark = [0; 4];
    for offset in kept.into_iter().rev() {
        text.replace_range(offset..offset + 1, BOM.encode_utf8(&mut mark));
    }
    Ok(Cow::Owned(text))
}

/// Whether the line that `text` starts with holds spaces and a comment only.
fn is_blank_or_comment(text: &str) -> bool {
    let rest = text.trim_start_matches(' ');
    rest.is_empty() || rest.starts_with(['\n', '\r', '#'])
}

/// A space that stands for a byte order mark at the start of a line.
struct Space {
    offset: usize,
    /// The offset of what follows the spaces after it.
    content: usize,
}

/// The byte offset and the column of the first byte order mark at which a
/// token would start, other than in the prefix of a document.
///
/// It is an error for a scalar to take in the text after one of `spaces`,
/// which are in ascending order: the scalar ended before the mark that was
/// there.
fn mark_where_a_token_starts(
    input: &str,
    spaces: &[Space],
) -> Result<Option<(usize, usize)>, Error> {
    let mut parser = Parser::new_from_str_with_options(input, options(false));
    loop {
        match parser.next_event() {
            None => return Ok(None),
            Some(Ok((ParserEvent::Scalar { style, .. }, span))) => {
                let (Some(start), Some(end)) = (span.start.byte_offset(), span.end.byte_offset())
                else {
                    continue;
                };
                // The span of a block scalar starts at its first line of
                // text, and of any other scalar at its first character.
                let next = if matches!(
                    style,
                    ParserStyle::Literal { .. } | ParserStyle::Folded { .. }
                ) {
                    spaces.partition_point(|space| space.content < start)
                } else {
                    spaces.partition_point(|space| space.offset <= start)
                };
                if spaces.get(next).is_some_and(|space| space.content < end) {
                    return Err(Error::at(
                        "found a byte order mark at the start of a line inside a scalar",
                        Mark {
                            line: span.start.line(),
                            column: span.start.col() + 1,
                        },
                    ));
                }
            }
            Some(Ok(_)) => {}
            Some(Err(error)) => {
                if !matches!(error.kind(), ErrorKind::BomInsideDocument) {
                    return Ok(None);
                }
                let marker = error.marker();
                return Ok(marker.byte_offset().map(|offset| (offset, marker.col())));
            }
        }
    }
}

impl<'input> Loader<'input> {
    pub(super) fn new(input: &'input str) -> Self {
        Loader {
            parser: Some(Parser::new_from_str_with_options(input, options(true))),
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
