//! What `git diff --check` finds in the lines a change adds: Git's
//! whitespace rules (`ws.c`), conflict markers and blank lines added at the
//! end of a file.

use crate::error::{Error, Result};

const BLANK_AT_EOL: u32 = 0o100;
const SPACE_BEFORE_TAB: u32 = 0o200;
const INDENT_WITH_NON_TAB: u32 = 0o400;
const CR_AT_EOL: u32 = 0o1000;
pub(super) const BLANK_AT_EOF: u32 = 0o2000;
const TAB_IN_INDENT: u32 = 0o4000;
const TRAILING_SPACE: u32 = BLANK_AT_EOL | BLANK_AT_EOF;
pub(super) const DEFAULT_RULE: u32 = TRAILING_SPACE | SPACE_BEFORE_TAB | 8;
const TAB_WIDTH_MASK: u32 = 0o77;

/// The rule that only Git 2.53 and later know: an added last line without
/// a line feed. Kept apart from Git's bits, since what it finds is refused.
pub(super) const INCOMPLETE_LINE: u32 = 1 << 20;

/// The rules by name in Git's order: a name may be given by any start of
/// it, and the first rule it starts names it. Whether a rule loosens what
/// is an error, and whether `whitespace` set leaves it out.
const RULES: [(&[u8], u32, bool, bool); 7] = [
    (b"trailing-space", TRAILING_SPACE, false, false),
    (b"space-before-tab", SPACE_BEFORE_TAB, false, false),
    (b"indent-with-non-tab", INDENT_WITH_NON_TAB, false, false),
    (b"cr-at-eol", CR_AT_EOL, true, false),
    (b"blank-at-eol", BLANK_AT_EOL, false, false),
    (b"blank-at-eof", BLANK_AT_EOF, false, false),
    (b"tab-in-indent", TAB_IN_INDENT, false, true),
];

/// `isspace` of Git, which does not take a vertical tab or a form feed for
/// a space.
pub(super) fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r')
}

/// `atoi`.
pub(super) fn leading_number(text: &[u8]) -> i64 {
    let text = &text[text
        .iter()
        .take_while(|byte| matches!(byte, b' ' | b'\t' | b'\n' | 11 | 12 | b'\r'))
        .count()..];
    let (negative, digits) = match text.first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    let most = i128::from(i64::MAX) + 1;
    let mut number: i128 = 0;
    for byte in digits.iter().take_while(|byte| byte.is_ascii_digit()) {
        number = (number * 10 + i128::from(byte - b'0')).min(most);
    }
    let number = if negative { -number } else { number };
    number.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

/// `atoi`: what `strtol` reads, cut to an `int` as the C library cuts it.
pub(super) fn atoi(text: &[u8]) -> i32 {
    leading_number(text) as i32
}

/// The rule of `core.whitespace`, as `git` reads every value of it when it
/// starts and stops at one it cannot use, whatever the command.
pub(super) fn configured(facts: &super::super::facts::Facts) -> Result<u32> {
    let mut rule = DEFAULT_RULE;
    for value in facts.every("core.whitespace") {
        let Some(value) = value else {
            return Err(Error::message(
                "missing value for 'core.whitespace' in the Git configuration",
            ));
        };
        rule = parsed_rule(value)?;
    }
    Ok(rule)
}

/// `parse_whitespace_rule`: the rule a value of `core.whitespace` or of the
/// attribute `whitespace` names, starting from Git's default.
pub(super) fn parsed_rule(text: &[u8]) -> Result<u32> {
    let mut rule = DEFAULT_RULE;
    let mut rest = text;
    loop {
        rest = &rest[rest
            .iter()
            .take_while(|byte| matches!(byte, b',' | b' ' | b'\t' | b'\n' | b'\r'))
            .count()..];
        let end = rest
            .iter()
            .position(|byte| *byte == b',')
            .unwrap_or(rest.len());
        let mut token = &rest[..end];
        let negated = token.first() == Some(&b'-');
        if negated {
            token = &token[1..];
        }
        if token.is_empty() {
            break;
        }
        match RULES.iter().find(|(name, ..)| name.starts_with(token)) {
            Some((_, bits, ..)) if negated => rule &= !bits,
            Some((_, bits, ..)) => rule |= bits,
            // Later releases know one more rule, after all the others.
            None if b"incomplete-line".starts_with(token) => match negated {
                true => rule &= !INCOMPLETE_LINE,
                false => rule |= INCOMPLETE_LINE,
            },
            None => {}
        }
        if let Some(width) = token.strip_prefix(b"tabwidth=") {
            let width = atoi(width) as u32;
            if (1..0o100).contains(&width) {
                rule &= !TAB_WIDTH_MASK;
                rule |= width;
            }
        }
        rest = &rest[end..];
    }
    if rule & TAB_IN_INDENT != 0 && rule & INDENT_WITH_NON_TAB != 0 {
        return Err(Error::message(
            "the whitespace rules tab-in-indent and indent-with-non-tab cannot both be \
             enforced, and Git stops at them",
        ));
    }
    Ok(rule)
}

/// The rule of a path, from the value of its attribute `whitespace` and
/// the rule of `core.whitespace`.
pub(super) fn path_rule(attribute: &super::attributes::Value, configured: u32) -> Result<u32> {
    use super::attributes::Value;
    Ok(match attribute {
        Value::Set => {
            let mut rule = configured & TAB_WIDTH_MASK;
            for (_, bits, loosens, left_out) in RULES {
                if !loosens && !left_out {
                    rule |= bits;
                }
            }
            rule | INCOMPLETE_LINE
        }
        Value::Unset => configured & TAB_WIDTH_MASK,
        Value::Unspecified => configured,
        Value::Text(text) => parsed_rule(text)?,
    })
}

/// `ws_check`: the errors of one added line, which ends with its line
/// feed.
pub(super) fn line_errors(line: &[u8], rule: u32) -> u32 {
    let mut length = line.len();
    let mut result = 0;
    if length > 0 && line[length - 1] == b'\n' {
        length -= 1;
    }
    if rule & CR_AT_EOL != 0 && length > 0 && line[length - 1] == b'\r' {
        length -= 1;
    }
    let mut trailing = None;
    if rule & BLANK_AT_EOL != 0 {
        for at in (0..length).rev() {
            if is_space(line[at]) {
                trailing = Some(at);
                result |= BLANK_AT_EOL;
            } else {
                break;
            }
        }
    }
    let trailing = trailing.unwrap_or(length);
    let mut written = 0;
    let mut at = 0;
    while at < trailing {
        match line[at] {
            b' ' => {}
            b'\t' => {
                if rule & SPACE_BEFORE_TAB != 0 && written < at {
                    result |= SPACE_BEFORE_TAB;
                } else if rule & TAB_IN_INDENT != 0 {
                    result |= TAB_IN_INDENT;
                }
                written = at + 1;
            }
            _ => break,
        }
        at += 1;
    }
    if rule & INDENT_WITH_NON_TAB != 0 && at - written >= (rule & TAB_WIDTH_MASK) as usize {
        result |= INDENT_WITH_NON_TAB;
    }
    result
}

/// `whitespace_error_string`.
pub(super) fn error_text(errors: u32) -> String {
    let mut text = String::new();
    let mut add = |part: &str| {
        if !text.is_empty() {
            text.push_str(", ");
        }
        text.push_str(part);
    };
    if errors & TRAILING_SPACE == TRAILING_SPACE {
        add("trailing whitespace");
    } else {
        if errors & BLANK_AT_EOL != 0 {
            add("trailing whitespace");
        }
        if errors & BLANK_AT_EOF != 0 {
            add("new blank line at EOF");
        }
    }
    if errors & SPACE_BEFORE_TAB != 0 {
        add("space before tab in indent");
    }
    if errors & INDENT_WITH_NON_TAB != 0 {
        add("indent with spaces");
    }
    if errors & TAB_IN_INDENT != 0 {
        add("tab in indent");
    }
    text
}

/// `is_conflict_marker`, for a line that ends with its line feed.
pub(super) fn is_conflict_marker(line: &[u8], size: usize) -> bool {
    if line.len() < size + 1 {
        return false;
    }
    let first = line[0];
    if !matches!(first, b'=' | b'>' | b'<' | b'|') {
        return false;
    }
    line[1..size].iter().all(|byte| *byte == first) && is_space(line[size])
}

/// The size of conflict markers from the attribute `conflict-marker-size`.
pub(super) fn marker_size(attribute: &super::attributes::Value) -> usize {
    use super::attributes::Value;
    let text: &[u8] = match attribute {
        Value::Text(text) => text,
        // `atoi` of the words Git keeps for set and unset gives 0.
        Value::Set | Value::Unset => b"",
        Value::Unspecified => return 7,
    };
    match atoi(text) {
        size if size > 0 => size as usize,
        _ => 7,
    }
}

/// `count_trailing_blank`.
fn trailing_blank_lines(data: &[u8]) -> usize {
    if data.is_empty() {
        return 0;
    }
    let mut end = data.len() as isize - 1;
    if data[end as usize] == b'\n' {
        end -= 1;
    }
    let mut count = 0;
    while 0 < end {
        let mut previous = end;
        while previous >= 0 && data[previous as usize] != b'\n' {
            previous -= 1;
        }
        let line = &data[(previous + 1) as usize..=end as usize];
        if !line.iter().all(|byte| is_space(*byte)) {
            break;
        }
        count += 1;
        end = previous - 1;
    }
    count
}

/// `count_lines`.
fn line_count(data: &[u8]) -> usize {
    let breaks = data.iter().filter(|byte| **byte == b'\n').count();
    match data.last() {
        None => 0,
        Some(b'\n') => breaks,
        Some(_) => breaks + 1,
    }
}

/// The line of `new` at which the blank lines that a change from `old`
/// adds at the end begin, as `check_blank_at_eof` finds it.
pub(super) fn blank_at_end(old: &[u8], new: &[u8]) -> Option<usize> {
    let (before, after) = (trailing_blank_lines(old), trailing_blank_lines(new));
    (after > before).then(|| line_count(new) - after + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_are_named_as_git_names_them() {
        assert_eq!(parsed_rule(b"").unwrap(), DEFAULT_RULE);
        assert_eq!(
            parsed_rule(b"in").unwrap(),
            DEFAULT_RULE | INDENT_WITH_NON_TAB
        );
        assert_eq!(parsed_rule(b"-,in").unwrap(), DEFAULT_RULE);
        assert_eq!(
            parsed_rule(b",,in").unwrap(),
            DEFAULT_RULE | INDENT_WITH_NON_TAB
        );
        assert_eq!(
            parsed_rule(b"space,in").unwrap(),
            DEFAULT_RULE | INDENT_WITH_NON_TAB
        );
        assert_eq!(parsed_rule(b"-trail").unwrap(), SPACE_BEFORE_TAB | 8);
        assert_eq!(
            parsed_rule(b"tabwidth=4").unwrap(),
            TRAILING_SPACE | SPACE_BEFORE_TAB | 4
        );
        assert_eq!(parsed_rule(b"tabwidth=99").unwrap(), DEFAULT_RULE);
        assert_eq!(parsed_rule(b"inc").unwrap(), DEFAULT_RULE | INCOMPLETE_LINE);
        assert!(parsed_rule(b"tab-in-indent,indent-with-non-tab").is_err());
    }

    #[test]
    fn lines_are_checked_as_git_checks_them() {
        assert_eq!(line_errors(b"a \n", DEFAULT_RULE), BLANK_AT_EOL);
        assert_eq!(line_errors(b" \tx\n", DEFAULT_RULE), SPACE_BEFORE_TAB);
        assert_eq!(line_errors(b"x\x0b\n", DEFAULT_RULE), 0);
        assert_eq!(line_errors(b"a\r\n", DEFAULT_RULE), BLANK_AT_EOL);
        assert_eq!(line_errors(b"a\r\n", DEFAULT_RULE | CR_AT_EOL), 0);
        assert_eq!(
            line_errors(b"        x\n", DEFAULT_RULE | INDENT_WITH_NON_TAB),
            INDENT_WITH_NON_TAB
        );
        assert_eq!(
            error_text(TRAILING_SPACE | SPACE_BEFORE_TAB),
            "trailing whitespace, space before tab in indent"
        );
    }

    #[test]
    fn blank_lines_at_the_end_are_counted_as_git_counts_them() {
        assert_eq!(
            blank_at_end(b"a\nb\n\n", b"a \nb\n\n\n\nc  \n\n\n"),
            Some(7)
        );
        assert_eq!(blank_at_end(b"", b"\n\n"), None);
        assert_eq!(blank_at_end(b"", b"a\n\n"), Some(2));
        assert_eq!(blank_at_end(b"", b"  \n"), Some(1));
        assert_eq!(blank_at_end(b"", b" \n"), None);
    }
}
