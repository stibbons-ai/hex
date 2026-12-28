//! MIME extraction over the accepted raw email; no sender values enter diagnostics.

use std::borrow::Cow;
use std::collections::HashSet;

use hex_application::{CandidatePart, ReadEmail, UnreadableEmail};
use hex_domain::PartPosition;
use mail_parser::{MessageParser, PartFlags, PartKind};

pub struct MimeEmail(MessageParser);

impl Default for MimeEmail {
    fn default() -> Self {
        Self(MessageParser::default().max_encoded_nesting(0))
    }
}

impl ReadEmail for MimeEmail {
    fn parts<'a>(&self, raw: &'a [u8]) -> Result<Vec<CandidatePart<'a>>, UnreadableEmail> {
        let message = self.0.parse(raw).ok_or(UnreadableEmail)?;
        let root = message.root();
        if root.headers().iter().next().is_none()
            || root.root_part().flags().contains(PartFlags::NO_BLANK_LINE)
            || message.parts().any(|part| {
                part.flags().intersects(
                    PartFlags::LIMIT_REACHED
                        | PartFlags::HEADER_LIMIT
                        | PartFlags::FALLBACK_DELIMITER,
                )
                // A multipart in an attached email can consume a delimiter of the enclosing email.
                || (part.message().id() != root.id()
                    && part
                        .content_type()
                        .is_some_and(|ty| ty.ctype().eq_ignore_ascii_case("multipart")))
            })
        {
            return Err(UnreadableEmail);
        }
        if root.parts().any(|part| {
            part.flags()
                .intersects(PartFlags::UNTERMINATED | PartFlags::MISSING_DELIMITER)
                || (part
                    .content_type()
                    .is_some_and(|ty| ty.ctype().eq_ignore_ascii_case("multipart"))
                    && !matches!(part.kind(), PartKind::Multipart))
                || part.boundary().is_some_and(|boundary| {
                    !openings_match_children(
                        part.raw_body(),
                        boundary.as_bytes(),
                        part.children().len(),
                    )
                })
        }) {
            return Err(UnreadableEmail);
        }
        let mut references = HashSet::new();
        for part in root
            .html_body()
            .filter(|part| matches!(part.kind(), PartKind::Html))
        {
            if let Some(html) = part.text() {
                collect_references(&html, &mut references);
            }
        }
        let mut candidates = Vec::new();
        // mail-parser also indexes unencoded attached emails; the root view excludes their parts.
        for (index, part) in root.parts().enumerate() {
            let Some(ty) = part.content_type() else {
                continue;
            };
            let top = ty.ctype();
            // Neither a container, embedded message, nor text body can be a Document candidate.
            if !(top.eq_ignore_ascii_case("application") || top.eq_ignore_ascii_case("image")) {
                continue;
            }
            let Some(subtype) = ty.subtype() else {
                continue;
            };
            if part.flags().contains(PartFlags::NO_BLANK_LINE) {
                return Err(UnreadableEmail);
            }
            let referenced_by_cid = !references.is_empty()
                && part
                    .content_id()
                    .is_some_and(|value| references.contains(&normalize_id(value)));
            let bytes = match part.decoded() {
                Cow::Owned(bytes) => Cow::Owned(bytes),
                // The root offsets are relative to the accepted raw bytes. The decoder only
                // borrows when the body was left verbatim.
                Cow::Borrowed(_) => Cow::Borrowed(
                    raw.get(part.offset_body() as usize..part.offset_end() as usize)
                        .ok_or(UnreadableEmail)?,
                ),
            };
            let position = PartPosition::new(u32::try_from(index).map_err(|_| UnreadableEmail)?);
            candidates.push(CandidatePart {
                position,
                declared_type: format!("{top}/{subtype}").into(),
                name: part
                    .attachment_name()
                    .map(|name| Cow::Owned(name.to_owned())),
                referenced_by_cid,
                bytes,
            });
        }
        Ok(candidates)
    }
}

// Every opening line in a multipart's raw body must have started one child;
// an unmatched line can mean a Document was skipped.
fn openings_match_children(body: &[u8], boundary: &[u8], children: usize) -> bool {
    if boundary.iter().any(|byte| matches!(byte, b'\r' | b'\n')) {
        return false;
    }
    let mut openings = 0;
    for line in body.split_inclusive(|&byte| byte == b'\n') {
        let line = line
            .strip_suffix(b"\r\n")
            .or_else(|| line.strip_suffix(b"\n"))
            .unwrap_or(line);
        let Some(rest) = line
            .strip_prefix(b"--")
            .and_then(|line| line.strip_prefix(boundary))
        else {
            continue;
        };
        let padding = match rest {
            [b'-', b'-', padding @ ..] => padding,
            [] | [b' ' | b'\t' | b'\r', ..] => {
                openings += 1;
                rest
            }
            _ => continue,
        };
        if !padding.iter().all(|byte| matches!(byte, b' ' | b'\t')) {
            return false;
        }
    }
    openings == children
}

fn normalize_id(mut value: &str) -> String {
    value = value.trim();
    while let Some(inner) = value.strip_prefix('<').and_then(|v| v.strip_suffix('>')) {
        value = inner.trim();
    }
    value.to_lowercase()
}

/// The retired Intake's CID URL boundaries. A CID inside another URL is not a reference.
fn collect_references(html: &str, references: &mut HashSet<String>) {
    let mut chars = html.char_indices().peekable();
    while let Some((start, ch)) = chars.next() {
        if !matches!(ch, 'c' | 'C') {
            continue;
        }
        if start > 0 {
            let prev = html.as_bytes()[start - 1];
            if prev.is_ascii_alphanumeric() || b"_/.:%-".contains(&prev) {
                continue;
            }
        }
        if !html
            .as_bytes()
            .get(start..start + 4)
            .is_some_and(|bytes| bytes.eq_ignore_ascii_case(b"cid:"))
        {
            continue;
        }
        let token = start + 4;
        while chars
            .next_if(|&(at, ch)| {
                at < token
                    || (!ch.is_whitespace()
                        && !matches!(ch, '\u{feff}' | '"' | '\'' | '<' | '>' | '(' | ')'))
            })
            .is_some()
        {}
        let end = chars.peek().map_or(html.len(), |&(at, _)| at);
        if token < end {
            let raw = &html[token..end];
            references.insert(normalize_id(
                &percent_decode(raw).unwrap_or(Cow::Borrowed(raw)),
            ));
        }
    }
}

fn percent_decode(text: &str) -> Option<Cow<'_, str>> {
    if !text.contains('%') {
        return Some(Cow::Borrowed(text));
    }
    let mut decoded = Vec::with_capacity(text.len());
    let mut bytes = text.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let hi = char::from(bytes.next()?).to_digit(16)? as u8;
            let lo = char::from(bytes.next()?).to_digit(16)? as u8;
            decoded.push(hi << 4 | lo);
        } else {
            decoded.push(byte);
        }
    }
    String::from_utf8(decoded).ok().map(Cow::Owned)
}
