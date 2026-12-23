use std::path::Path;

use crate::Diagnostic;

const FENCE: &str = "---";
const BYTE_ORDER_MARK: char = '\u{feff}';
const COMMENT: char = '#';
const QUOTES: [char; 2] = ['"', '\''];

pub(crate) struct Field<'a> {
    pub(crate) key: &'a str,
    pub(crate) value: &'a str,
    pub(crate) line: usize,
}

pub(crate) struct Frontmatter<'a> {
    pub(crate) fields: Vec<Field<'a>>,
    pub(crate) body: &'a str,
}

pub(crate) fn split<'a>(
    path: &Path,
    text: &'a str,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<Frontmatter<'a>> {
    let text = text.strip_prefix(BYTE_ORDER_MARK).unwrap_or(text);
    let mut lines = text.split_inclusive('\n');
    let opened = lines.next().is_some_and(|first| first.trim_end() == FENCE);
    if !opened {
        return Some(Frontmatter {
            fields: Vec::new(),
            body: text,
        });
    }
    let mut offset = text.find('\n').map_or(text.len(), |end| end + 1);
    let mut fields = Vec::new();
    for (index, line) in lines.enumerate() {
        offset += line.len();
        let number = index + 2;
        let content = line.trim_end();
        if content == FENCE {
            return Some(Frontmatter {
                fields,
                body: &text[offset..],
            });
        }
        if content.trim().is_empty() || content.trim_start().starts_with(COMMENT) {
            continue;
        }
        match content.split_once(':') {
            Some((key, value))
                if !key.trim().is_empty() && !key.starts_with(char::is_whitespace) =>
            {
                fields.push(Field {
                    key: key.trim(),
                    value: unquote(value.trim()),
                    line: number,
                });
            }
            _ => diagnostics.push(Diagnostic::warning(
                path,
                format!("frontmatter line {number} is not `key: value`; ignored"),
            )),
        }
    }
    diagnostics.push(Diagnostic::warning(
        path,
        format!("frontmatter opened with {FENCE} is never closed; file ignored"),
    ));
    None
}

fn unquote(value: &str) -> &str {
    QUOTES
        .into_iter()
        .find_map(|quote| {
            value
                .strip_prefix(quote)
                .and_then(|inner| inner.strip_suffix(quote))
        })
        .unwrap_or(value)
}
