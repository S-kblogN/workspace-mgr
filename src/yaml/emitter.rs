//! Writes YAML text from a stream of events.
//!
//! This is the block-style part of libyaml's emitter (Kirill Simonov and
//! others, MIT), as `serde_yaml` 0.9 configured it: two spaces of indentation,
//! no line folding, non-ASCII text written as is, `\n` line breaks. It is kept
//! decision for decision, because the files and reports written through it
//! are read by people, scripts and earlier releases: when a scalar is plain,
//! single-quoted, double-quoted or a literal block, where a sequence is
//! indented, when a key needs `? `, and how an empty collection is written.

use std::collections::VecDeque;

use super::error::Error;

type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub(super) enum Event {
    DocumentStart,
    DocumentEnd,
    Scalar {
        tag: Option<String>,
        value: String,
        style: ScalarStyle,
    },
    SequenceStart {
        tag: Option<String>,
    },
    SequenceEnd,
    MappingStart {
        tag: Option<String>,
    },
    MappingEnd,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ScalarStyle {
    /// Plain when the text allows it, otherwise quoted.
    Any,
    Plain,
    SingleQuoted,
    DoubleQuoted,
    Literal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    FirstDocumentStart,
    DocumentStart,
    DocumentContent,
    DocumentEnd,
    FlowSequenceFirstItem,
    FlowMappingFirstKey,
    BlockSequenceFirstItem,
    BlockSequenceItem,
    BlockMappingFirstKey,
    BlockMappingKey,
    BlockMappingSimpleValue,
    BlockMappingValue,
}

/// The tag of the event being written, split as it will be printed.
#[derive(Default)]
struct TagData {
    handle: Option<&'static str>,
    suffix: Option<String>,
}

/// What the analysis of a scalar's text allows.
#[derive(Default)]
struct ScalarData {
    value: String,
    length: usize,
    multiline: bool,
    flow_plain_allowed: bool,
    block_plain_allowed: bool,
    single_quoted_allowed: bool,
    block_allowed: bool,
    style: Option<ScalarStyle>,
}

const BEST_INDENT: i32 = 2;

/// The tag handles every document starts with.
const TAG_DIRECTIVES: [(&str, &str); 2] = [("!", "!"), ("!!", "tag:yaml.org,2002:")];

pub(super) struct Emitter {
    output: String,
    events: VecDeque<Event>,
    state: State,
    states: Vec<State>,
    indent: i32,
    indents: Vec<i32>,
    flow_level: i32,
    mapping_context: bool,
    simple_key_context: bool,
    column: i32,
    /// The last character written was a space or a line break.
    whitespace: bool,
    /// Only indentation has been written on the current line.
    indention: bool,
    tag_data: TagData,
    scalar_data: ScalarData,
}

fn is_space(ch: char) -> bool {
    ch == ' '
}

fn is_break(ch: char) -> bool {
    matches!(ch, '\r' | '\n' | '\u{85}' | '\u{2028}' | '\u{2029}')
}

/// A blank, a line break, or the end of the text.
fn is_blankz(ch: Option<char>) -> bool {
    match ch {
        None => true,
        Some(ch) => ch == ' ' || ch == '\t' || ch == '\0' || is_break(ch),
    }
}

fn is_printable(ch: char) -> bool {
    matches!(ch,
        '\n'
        | '\u{20}'..='\u{7e}'
        | '\u{a0}'..='\u{d7ff}'
        | '\u{e000}'..='\u{fefe}'
        | '\u{ff00}'..='\u{fffd}'
        | '\u{10000}'..='\u{10ffff}')
}

impl Emitter {
    pub(super) fn new() -> Self {
        Emitter {
            output: String::new(),
            events: VecDeque::new(),
            state: State::FirstDocumentStart,
            states: Vec::new(),
            indent: -1,
            indents: Vec::new(),
            flow_level: 0,
            mapping_context: false,
            simple_key_context: false,
            column: 0,
            whitespace: true,
            indention: true,
            tag_data: TagData::default(),
            scalar_data: ScalarData::default(),
        }
    }

    pub(super) fn into_output(self) -> String {
        self.output
    }

    /// Queues an event and writes every event whose form is decided. The
    /// start of a collection waits for the events that tell whether it is
    /// empty and whether it can be a simple key.
    pub(super) fn emit(&mut self, event: Event) -> Result<()> {
        self.events.push_back(event);
        while !self.need_more_events() {
            self.analyze_event()?;
            self.state_machine()?;
            self.events.pop_front();
        }
        Ok(())
    }

    fn need_more_events(&self) -> bool {
        let accumulate = match self.events.front() {
            None => return true,
            Some(Event::DocumentStart) => 1,
            Some(Event::SequenceStart { .. }) => 2,
            Some(Event::MappingStart { .. }) => 3,
            Some(_) => return false,
        };
        if self.events.len() > accumulate {
            return false;
        }
        let mut level = 0;
        for event in &self.events {
            match event {
                Event::DocumentStart | Event::SequenceStart { .. } | Event::MappingStart { .. } => {
                    level += 1;
                }
                Event::DocumentEnd | Event::SequenceEnd | Event::MappingEnd => level -= 1,
                Event::Scalar { .. } => {}
            }
            if level == 0 {
                return false;
            }
        }
        true
    }

    fn head(&self) -> &Event {
        self.events.front().expect("an event is being written")
    }

    fn pop_state(&mut self) -> State {
        self.states.pop().expect("a state to return to")
    }

    fn pop_indent(&mut self) -> i32 {
        self.indents.pop().expect("an indentation to return to")
    }

    fn increase_indent(&mut self, flow: bool, indentless: bool) {
        self.indents.push(self.indent);
        if self.indent < 0 {
            self.indent = if flow { BEST_INDENT } else { 0 };
        } else if !indentless {
            self.indent += BEST_INDENT;
        }
    }

    fn state_machine(&mut self) -> Result<()> {
        match self.state {
            State::FirstDocumentStart => self.emit_document_start(true),
            State::DocumentStart => self.emit_document_start(false),
            State::DocumentContent => {
                self.states.push(State::DocumentEnd);
                self.emit_node(false, false)
            }
            State::DocumentEnd => self.emit_document_end(),
            State::FlowSequenceFirstItem => self.emit_empty_flow_collection('[', ']'),
            State::FlowMappingFirstKey => self.emit_empty_flow_collection('{', '}'),
            State::BlockSequenceFirstItem => self.emit_block_sequence_item(true),
            State::BlockSequenceItem => self.emit_block_sequence_item(false),
            State::BlockMappingFirstKey => self.emit_block_mapping_key(true),
            State::BlockMappingKey => self.emit_block_mapping_key(false),
            State::BlockMappingSimpleValue => self.emit_block_mapping_value(true),
            State::BlockMappingValue => self.emit_block_mapping_value(false),
        }
    }

    fn emit_document_start(&mut self, first: bool) -> Result<()> {
        if !matches!(self.head(), Event::DocumentStart) {
            return Err(Error::new("expected DOCUMENT-START or STREAM-END"));
        }
        if !first {
            self.write_indent();
            self.write_indicator("---", true, false, false);
        }
        self.state = State::DocumentContent;
        Ok(())
    }

    fn emit_document_end(&mut self) -> Result<()> {
        if !matches!(self.head(), Event::DocumentEnd) {
            return Err(Error::new("expected DOCUMENT-END"));
        }
        self.write_indent();
        self.state = State::DocumentStart;
        Ok(())
    }

    /// Only an empty collection is written in flow style, so the event after
    /// its start is its end.
    fn emit_empty_flow_collection(&mut self, open: char, close: char) -> Result<()> {
        self.write_indicator(open.encode_utf8(&mut [0; 4]), true, true, false);
        self.increase_indent(true, false);
        self.flow_level += 1;
        debug_assert!(matches!(
            self.head(),
            Event::SequenceEnd | Event::MappingEnd
        ));
        self.flow_level -= 1;
        self.indent = self.pop_indent();
        self.write_indicator(close.encode_utf8(&mut [0; 4]), false, false, false);
        self.state = self.pop_state();
        Ok(())
    }

    fn emit_block_sequence_item(&mut self, first: bool) -> Result<()> {
        if first {
            self.increase_indent(false, self.mapping_context && !self.indention);
        }
        if matches!(self.head(), Event::SequenceEnd) {
            self.indent = self.pop_indent();
            self.state = self.pop_state();
            return Ok(());
        }
        self.write_indent();
        self.write_indicator("-", true, false, true);
        self.states.push(State::BlockSequenceItem);
        self.emit_node(false, false)
    }

    fn emit_block_mapping_key(&mut self, first: bool) -> Result<()> {
        if first {
            self.increase_indent(false, false);
        }
        if matches!(self.head(), Event::MappingEnd) {
            self.indent = self.pop_indent();
            self.state = self.pop_state();
            return Ok(());
        }
        self.write_indent();
        if self.check_simple_key() {
            self.states.push(State::BlockMappingSimpleValue);
            self.emit_node(true, true)
        } else {
            self.write_indicator("?", true, false, true);
            self.states.push(State::BlockMappingValue);
            self.emit_node(true, false)
        }
    }

    fn emit_block_mapping_value(&mut self, simple: bool) -> Result<()> {
        if simple {
            self.write_indicator(":", false, false, false);
        } else {
            self.write_indent();
            self.write_indicator(":", true, false, true);
        }
        self.states.push(State::BlockMappingKey);
        self.emit_node(true, false)
    }

    fn emit_node(&mut self, mapping: bool, simple_key: bool) -> Result<()> {
        self.mapping_context = mapping;
        self.simple_key_context = simple_key;
        match self.head() {
            Event::Scalar { .. } => self.emit_scalar(),
            Event::SequenceStart { .. } => {
                self.process_tag();
                self.state = if self.flow_level != 0 || self.check_empty_sequence() {
                    State::FlowSequenceFirstItem
                } else {
                    State::BlockSequenceFirstItem
                };
                Ok(())
            }
            Event::MappingStart { .. } => {
                self.process_tag();
                self.state = if self.flow_level != 0 || self.check_empty_mapping() {
                    State::FlowMappingFirstKey
                } else {
                    State::BlockMappingFirstKey
                };
                Ok(())
            }
            _ => Err(Error::new(
                "expected SCALAR, SEQUENCE-START, MAPPING-START, or ALIAS",
            )),
        }
    }

    fn emit_scalar(&mut self) -> Result<()> {
        self.select_scalar_style();
        self.process_tag();
        self.increase_indent(true, false);
        self.process_scalar();
        self.indent = self.pop_indent();
        self.state = self.pop_state();
        Ok(())
    }

    fn check_empty_sequence(&self) -> bool {
        matches!(self.events.front(), Some(Event::SequenceStart { .. }))
            && matches!(self.events.get(1), Some(Event::SequenceEnd))
    }

    fn check_empty_mapping(&self) -> bool {
        matches!(self.events.front(), Some(Event::MappingStart { .. }))
            && matches!(self.events.get(1), Some(Event::MappingEnd))
    }

    /// Whether the node being written fits before a `:` on one line.
    fn check_simple_key(&self) -> bool {
        let tag_length = self.tag_data.handle.map_or(0, str::len)
            + self.tag_data.suffix.as_ref().map_or(0, String::len);
        let length = match self.head() {
            Event::Scalar { .. } => {
                if self.scalar_data.multiline {
                    return false;
                }
                tag_length + self.scalar_data.length
            }
            Event::SequenceStart { .. } => {
                if !self.check_empty_sequence() {
                    return false;
                }
                tag_length
            }
            Event::MappingStart { .. } => {
                if !self.check_empty_mapping() {
                    return false;
                }
                tag_length
            }
            _ => return false,
        };
        length <= 128
    }

    fn select_scalar_style(&mut self) {
        let Event::Scalar { style, .. } = self.head() else {
            unreachable!("a scalar is being written");
        };
        let mut style = *style;
        if style == ScalarStyle::Any {
            style = ScalarStyle::Plain;
        }
        if self.simple_key_context && self.scalar_data.multiline {
            style = ScalarStyle::DoubleQuoted;
        }
        if style == ScalarStyle::Plain {
            if (self.flow_level != 0 && !self.scalar_data.flow_plain_allowed)
                || (self.flow_level == 0 && !self.scalar_data.block_plain_allowed)
            {
                style = ScalarStyle::SingleQuoted;
            }
            if self.scalar_data.length == 0 && (self.flow_level != 0 || self.simple_key_context) {
                style = ScalarStyle::SingleQuoted;
            }
        }
        if style == ScalarStyle::SingleQuoted && !self.scalar_data.single_quoted_allowed {
            style = ScalarStyle::DoubleQuoted;
        }
        if style == ScalarStyle::Literal
            && (!self.scalar_data.block_allowed || self.flow_level != 0 || self.simple_key_context)
        {
            style = ScalarStyle::DoubleQuoted;
        }
        self.scalar_data.style = Some(style);
    }

    fn process_tag(&mut self) {
        let Some(suffix) = self.tag_data.suffix.take() else {
            return;
        };
        match self.tag_data.handle {
            Some(handle) => {
                self.write_tag_handle(handle);
                self.write_tag_content(&suffix);
            }
            None => {
                self.write_indicator("!<", true, false, false);
                self.write_tag_content(&suffix);
                self.write_indicator(">", false, false, false);
            }
        }
        self.tag_data.suffix = Some(suffix);
    }

    fn process_scalar(&mut self) {
        let value = std::mem::take(&mut self.scalar_data.value);
        match self.scalar_data.style {
            Some(ScalarStyle::Plain) => self.write_plain_scalar(&value),
            Some(ScalarStyle::SingleQuoted) => self.write_single_quoted_scalar(&value),
            Some(ScalarStyle::DoubleQuoted) => self.write_double_quoted_scalar(&value),
            Some(ScalarStyle::Literal) => self.write_literal_scalar(&value),
            Some(ScalarStyle::Any) | None => unreachable!("a style was selected"),
        }
    }

    fn analyze_event(&mut self) -> Result<()> {
        self.tag_data = TagData::default();
        self.scalar_data = ScalarData::default();
        let (tag, value) = match self.head() {
            Event::Scalar { tag, value, .. } => (tag.clone(), Some(value.clone())),
            Event::SequenceStart { tag } | Event::MappingStart { tag } => (tag.clone(), None),
            Event::DocumentStart | Event::DocumentEnd | Event::SequenceEnd | Event::MappingEnd => {
                return Ok(());
            }
        };
        if let Some(tag) = tag {
            self.analyze_tag(&tag)?;
        }
        if let Some(value) = value {
            self.analyze_scalar(&value);
            self.scalar_data.value = value;
        }
        Ok(())
    }

    fn analyze_tag(&mut self, tag: &str) -> Result<()> {
        // The original passed the tag as a C string.
        let tag = tag.split('\0').next().unwrap_or_default();
        if tag.is_empty() {
            return Err(Error::new("tag value must not be empty"));
        }
        for (handle, prefix) in TAG_DIRECTIVES {
            if prefix.len() < tag.len() && tag.starts_with(prefix) {
                self.tag_data.handle = Some(handle);
                self.tag_data.suffix = Some(tag[prefix.len()..].to_owned());
                return Ok(());
            }
        }
        self.tag_data.suffix = Some(tag.to_owned());
        Ok(())
    }

    fn analyze_scalar(&mut self, value: &str) {
        let data = &mut self.scalar_data;
        data.length = value.len();
        if value.is_empty() {
            data.multiline = false;
            data.flow_plain_allowed = false;
            data.block_plain_allowed = true;
            data.single_quoted_allowed = true;
            data.block_allowed = false;
            return;
        }
        let mut block_indicators = false;
        let mut flow_indicators = false;
        let mut line_breaks = false;
        let mut special_characters = false;
        let mut leading_space = false;
        let mut leading_break = false;
        let mut trailing_space = false;
        let mut trailing_break = false;
        let mut break_space = false;
        let mut space_break = false;
        let mut previous_space = false;
        let mut previous_break = false;
        if value.starts_with("---") || value.starts_with("...") {
            block_indicators = true;
            flow_indicators = true;
        }
        let chars: Vec<char> = value.chars().collect();
        let mut preceded_by_whitespace = true;
        for (index, &ch) in chars.iter().enumerate() {
            let first = index == 0;
            let last = index + 1 == chars.len();
            let followed_by_whitespace = is_blankz(chars.get(index + 1).copied());
            if first {
                if matches!(
                    ch,
                    '#' | ','
                        | '['
                        | ']'
                        | '{'
                        | '}'
                        | '&'
                        | '*'
                        | '!'
                        | '|'
                        | '>'
                        | '\''
                        | '"'
                        | '%'
                        | '@'
                        | '`'
                ) {
                    flow_indicators = true;
                    block_indicators = true;
                }
                if ch == '?' || ch == ':' {
                    flow_indicators = true;
                    if followed_by_whitespace {
                        block_indicators = true;
                    }
                }
                if ch == '-' && followed_by_whitespace {
                    flow_indicators = true;
                    block_indicators = true;
                }
            } else {
                if matches!(ch, ',' | '?' | '[' | ']' | '{' | '}') {
                    flow_indicators = true;
                }
                if ch == ':' {
                    flow_indicators = true;
                    if followed_by_whitespace {
                        block_indicators = true;
                    }
                }
                if ch == '#' && preceded_by_whitespace {
                    flow_indicators = true;
                    block_indicators = true;
                }
            }
            // libyaml wrote U+2028 and U+2029 as themselves, as the line
            // breaks they were in YAML 1.1, in a single-quoted or block
            // scalar. The reader here refuses them unescaped, so a string
            // that holds one is written double-quoted, where they are `\L`
            // and `\P` to every reader. (U+0085 already was `\N`.)
            if !is_printable(ch) || matches!(ch, '\u{2028}' | '\u{2029}') {
                special_characters = true;
            }
            if is_break(ch) {
                line_breaks = true;
            }
            if is_space(ch) {
                if first {
                    leading_space = true;
                }
                if last {
                    trailing_space = true;
                }
                if previous_break {
                    break_space = true;
                }
                previous_space = true;
                previous_break = false;
            } else if is_break(ch) {
                if first {
                    leading_break = true;
                }
                if last {
                    trailing_break = true;
                }
                if previous_space {
                    space_break = true;
                }
                previous_space = false;
                previous_break = true;
            } else {
                previous_space = false;
                previous_break = false;
            }
            preceded_by_whitespace = is_blankz(Some(ch));
        }
        data.multiline = line_breaks;
        data.flow_plain_allowed = true;
        data.block_plain_allowed = true;
        data.single_quoted_allowed = true;
        data.block_allowed = true;
        if leading_space || leading_break || trailing_space || trailing_break {
            data.flow_plain_allowed = false;
            data.block_plain_allowed = false;
        }
        if trailing_space {
            data.block_allowed = false;
        }
        if break_space {
            data.flow_plain_allowed = false;
            data.block_plain_allowed = false;
            data.single_quoted_allowed = false;
        }
        if space_break || special_characters {
            data.flow_plain_allowed = false;
            data.block_plain_allowed = false;
            data.single_quoted_allowed = false;
            data.block_allowed = false;
        }
        if line_breaks {
            data.flow_plain_allowed = false;
            data.block_plain_allowed = false;
        }
        if flow_indicators {
            data.flow_plain_allowed = false;
        }
        if block_indicators {
            data.block_plain_allowed = false;
        }
    }

    fn put(&mut self, ch: char) {
        self.output.push(ch);
        self.column += 1;
    }

    fn put_break(&mut self) {
        self.output.push('\n');
        self.column = 0;
    }

    /// Writes a line break of the text: `\n` as the output's own break, any
    /// other break character as it is.
    fn write_break(&mut self, ch: char) {
        self.output.push(ch);
        self.column = 0;
    }

    fn write_indent(&mut self) {
        let indent = self.indent.max(0);
        if !self.indention || self.column > indent || (self.column == indent && !self.whitespace) {
            self.put_break();
        }
        while self.column < indent {
            self.put(' ');
        }
        self.whitespace = true;
        self.indention = true;
    }

    fn write_indicator(
        &mut self,
        indicator: &str,
        need_whitespace: bool,
        is_whitespace: bool,
        is_indention: bool,
    ) {
        if need_whitespace && !self.whitespace {
            self.put(' ');
        }
        for ch in indicator.chars() {
            self.put(ch);
        }
        self.whitespace = is_whitespace;
        self.indention = self.indention && is_indention;
    }

    fn write_tag_handle(&mut self, handle: &str) {
        if !self.whitespace {
            self.put(' ');
        }
        for ch in handle.chars() {
            self.put(ch);
        }
        self.whitespace = false;
        self.indention = false;
    }

    fn write_tag_content(&mut self, content: &str) {
        for ch in content.chars() {
            if ch.is_ascii_alphanumeric()
                || matches!(
                    ch,
                    '_' | '-'
                        | ';'
                        | '/'
                        | '?'
                        | ':'
                        | '@'
                        | '&'
                        | '='
                        | '+'
                        | '$'
                        | ','
                        | '.'
                        | '~'
                        | '*'
                        | '\''
                        | '('
                        | ')'
                        | '['
                        | ']'
                )
            {
                self.put(ch);
            } else {
                for byte in ch.encode_utf8(&mut [0; 4]).bytes() {
                    self.put('%');
                    self.put(
                        char::from_digit(u32::from(byte >> 4), 16)
                            .unwrap()
                            .to_ascii_uppercase(),
                    );
                    self.put(
                        char::from_digit(u32::from(byte & 0x0f), 16)
                            .unwrap()
                            .to_ascii_uppercase(),
                    );
                }
            }
        }
        self.whitespace = false;
        self.indention = false;
    }

    fn write_plain_scalar(&mut self, value: &str) {
        if !self.whitespace && (!value.is_empty() || self.flow_level != 0) {
            self.put(' ');
        }
        let mut breaks = false;
        for ch in value.chars() {
            if is_space(ch) {
                self.put(ch);
            } else if is_break(ch) {
                if !breaks && ch == '\n' {
                    self.put_break();
                }
                self.write_break(ch);
                self.indention = true;
                breaks = true;
            } else {
                if breaks {
                    self.write_indent();
                }
                self.put(ch);
                self.indention = false;
                breaks = false;
            }
        }
        self.whitespace = false;
        self.indention = false;
    }

    fn write_single_quoted_scalar(&mut self, value: &str) {
        self.write_indicator("'", true, false, false);
        let mut breaks = false;
        for ch in value.chars() {
            if is_space(ch) {
                self.put(ch);
            } else if is_break(ch) {
                if !breaks && ch == '\n' {
                    self.put_break();
                }
                self.write_break(ch);
                self.indention = true;
                breaks = true;
            } else {
                if breaks {
                    self.write_indent();
                }
                if ch == '\'' {
                    self.put('\'');
                }
                self.put(ch);
                self.indention = false;
                breaks = false;
            }
        }
        if breaks {
            self.write_indent();
        }
        self.write_indicator("'", false, false, false);
        self.whitespace = false;
        self.indention = false;
    }

    fn write_double_quoted_scalar(&mut self, value: &str) {
        self.write_indicator("\"", true, false, false);
        for ch in value.chars() {
            if !is_printable(ch) || ch == '\u{feff}' || is_break(ch) || ch == '"' || ch == '\\' {
                self.put('\\');
                let code = u32::from(ch);
                let short = match code {
                    0x00 => Some('0'),
                    0x07 => Some('a'),
                    0x08 => Some('b'),
                    0x09 => Some('t'),
                    0x0a => Some('n'),
                    0x0b => Some('v'),
                    0x0c => Some('f'),
                    0x0d => Some('r'),
                    0x1b => Some('e'),
                    0x22 => Some('"'),
                    0x5c => Some('\\'),
                    0x85 => Some('N'),
                    0xa0 => Some('_'),
                    0x2028 => Some('L'),
                    0x2029 => Some('P'),
                    _ => None,
                };
                match short {
                    Some(short) => self.put(short),
                    None => {
                        let escaped = if code <= 0xff {
                            format!("x{code:02X}")
                        } else if code <= 0xffff {
                            format!("u{code:04X}")
                        } else {
                            format!("U{code:08X}")
                        };
                        for ch in escaped.chars() {
                            self.put(ch);
                        }
                    }
                }
            } else {
                self.put(ch);
            }
        }
        self.write_indicator("\"", false, false, false);
        self.whitespace = false;
        self.indention = false;
    }

    /// The indentation and chomping indicators after `|`.
    fn write_block_scalar_hints(&mut self, value: &str) {
        let mut chars = value.chars();
        if chars
            .next()
            .is_some_and(|first| is_space(first) || is_break(first))
        {
            self.write_indicator("2", false, false, false);
        }
        let mut reversed = value.chars().rev();
        let chomp_hint = match reversed.next() {
            None => Some("-"),
            Some(last) if !is_break(last) => Some("-"),
            Some(_) => match reversed.next() {
                None => Some("+"),
                Some(before) if is_break(before) => Some("+"),
                Some(_) => None,
            },
        };
        if let Some(chomp_hint) = chomp_hint {
            self.write_indicator(chomp_hint, false, false, false);
        }
    }

    fn write_literal_scalar(&mut self, value: &str) {
        self.write_indicator("|", true, false, false);
        self.write_block_scalar_hints(value);
        self.put_break();
        self.indention = true;
        self.whitespace = true;
        let mut breaks = true;
        for ch in value.chars() {
            if is_break(ch) {
                self.write_break(ch);
                self.indention = true;
                breaks = true;
            } else {
                if breaks {
                    self.write_indent();
                }
                self.put(ch);
                self.indention = false;
                breaks = false;
            }
        }
    }
}
