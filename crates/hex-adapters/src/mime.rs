//! MIME extraction over the accepted raw email; no sender values enter diagnostics.

use std::borrow::Cow;
use std::collections::HashSet;

use hex_application::{CandidatePart, ReadEmail, UnreadableEmail};
use hex_domain::PartPosition;
use mail_parser::{HeaderName, MessageParser, MessagePart, PartFlags, PartKind};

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
            !headers_are_well_formed(part.raw_headers())
                || !attachment_declarations_are_interpretable(part)
                || part
                    .flags()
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
        collect_body_references(root.root_part(), false, &mut references);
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
            let subtype = ty.subtype().ok_or(UnreadableEmail)?;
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

// The parser can skip malformed header lines and then store a truncated Document.
fn headers_are_well_formed(headers: &[u8]) -> bool {
    let mut field_seen = false;
    for mut line in headers.split(|&byte| byte == b'\n') {
        while let Some(rest) = line.strip_suffix(b"\r") {
            line = rest;
        }
        if line.contains(&b'\r') {
            return false;
        }
        if line.iter().all(|byte| matches!(byte, b' ' | b'\t')) {
            continue;
        }
        if matches!(line.first(), Some(b' ' | b'\t')) {
            if !field_seen {
                return false;
            }
            continue;
        }
        let Some(colon) = line.iter().position(|&byte| byte == b':') else {
            return false;
        };
        let mut name = &line[..colon];
        while matches!(name.last(), Some(b' ' | b'\t')) {
            name = &name[..name.len() - 1];
        }
        if name.is_empty() || !name.iter().all(|byte| (33..=126).contains(byte)) {
            return false;
        }
        field_seen = true;
    }
    true
}

// The parser can silently skip a mistyped attachment or keep its undecoded bytes.
fn attachment_declarations_are_interpretable(part: MessagePart<'_>) -> bool {
    let headers = part.headers();
    let mut types = headers.all(HeaderName::ContentType);
    let Some(header) = types.next() else {
        return true;
    };
    let is_body = |header: mail_parser::Header<'_>| {
        header.value().as_content_type().is_some_and(|ty| {
            ["text", "multipart", "message"]
                .iter()
                .any(|body_type| ty.ctype().eq_ignore_ascii_case(body_type))
        })
    };
    if is_body(header) && types.clone().all(is_body) {
        return true;
    }
    if types.next().is_some()
        || headers
            .all(HeaderName::ContentTransferEncoding)
            .nth(1)
            .is_some()
        || !part.has_known_transfer_encoding()
    {
        return false;
    }

    let Some(ty) = header.value().as_content_type() else {
        return false;
    };
    let Some(subtype) = ty.subtype() else {
        return false;
    };
    let token = |value: &str| {
        !value.is_empty()
            && value
                .bytes()
                .all(|b| (33..=126).contains(&b) && !b"()<>@,;:\\\"/[]?=".contains(&b))
    };
    let raw = header
        .raw_value()
        .split(|&b| matches!(b, b';' | b'('))
        .next()
        .unwrap_or_default()
        .trim_ascii();
    let mut pieces = raw.splitn(2, |&b| b == b'/');
    token(ty.ctype())
        && token(subtype)
        && pieces
            .next()
            .is_some_and(|top| top.eq_ignore_ascii_case(ty.ctype().as_bytes()))
        && pieces
            .next()
            .is_some_and(|sub| sub.eq_ignore_ascii_case(subtype.as_bytes()))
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

fn collect_body_references(
    part: MessagePart<'_>,
    related_root: bool,
    references: &mut HashSet<String>,
) {
    if part.is_multipart() {
        if !related_root
            && part
                .content_disposition()
                .is_some_and(|ty| ty.is_attachment())
        {
            return;
        }
        if let Some(ty) = part
            .content_type()
            .filter(|ty| ty.subtype() == Some("related"))
        {
            let named_root = ty.attribute("start").and_then(|start| {
                let start = normalize_id(start);
                part.children().find(|child| {
                    child
                        .content_id()
                        .is_some_and(|id| normalize_id(id) == start)
                })
            });
            if let Some(root) = named_root.or_else(|| part.children().next()) {
                collect_body_references(root, true, references);
            }
        } else {
            for child in part.children() {
                collect_body_references(child, false, references);
            }
        }
    } else if matches!(part.kind(), PartKind::Html)
        && (related_root || part.in_html_body())
        && let Some(html) = part.text()
    {
        collect_references(&html, references);
    }
}

fn cid_prefix(value: &str) -> bool {
    value
        .as_bytes()
        .get(..4)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case(b"cid:"))
}

fn collect_cid(value: &str, references: &mut HashSet<String>) {
    let value = value.trim();
    if cid_prefix(value) {
        let raw = &value[4..];
        if !raw.is_empty()
            && !raw.contains(|ch: char| {
                ch.is_whitespace() || matches!(ch, '\u{feff}' | '"' | '\'' | '<' | '>' | '(' | ')')
            })
        {
            references.insert(normalize_id(
                &percent_decode(raw).unwrap_or(Cow::Borrowed(raw)),
            ));
        }
    }
}

// A missed reference keeps extra decoration; a false reference can exclude an image.
fn collect_references(mut html: &str, references: &mut HashSet<String>) {
    let mut values = Vec::new();
    while let Some((_, rest)) = html.split_once('<') {
        html = rest;
        if !html.as_bytes().first().is_some_and(u8::is_ascii_alphabetic) {
            continue;
        }
        let name_end = html
            .find(|c: char| c.is_ascii_whitespace() || "/><".contains(c))
            .unwrap_or(html.len());
        let (tag, rest) = html.split_at(name_end);
        html = rest;
        values.clear();
        loop {
            html = html.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == '/');
            if let Some(rest) = html.strip_prefix('>') {
                html = rest;
                for (value, style) in values.drain(..) {
                    collect_cid(value, references);
                    if style {
                        collect_css_references(value, references);
                    }
                }
                if [
                    "style",
                    "script",
                    "title",
                    "textarea",
                    "xmp",
                    "iframe",
                    "noembed",
                    "noframes",
                    "plaintext",
                ]
                .iter()
                .any(|name| tag.eq_ignore_ascii_case(name))
                {
                    // shortcut: skip to the matching end tag; use an HTML tokenizer if browser equivalence is needed.
                    let end = html
                        .match_indices("</")
                        .find_map(|(at, _)| {
                            let (name, rest) =
                                html.as_bytes()[at + 2..].split_at_checked(tag.len())?;
                            (name.eq_ignore_ascii_case(tag.as_bytes())
                                && rest.first().is_some_and(|&byte| {
                                    matches!(byte, b'>' | b'/') || byte.is_ascii_whitespace()
                                }))
                            .then_some(at)
                        })
                        .unwrap_or(html.len());
                    if tag.eq_ignore_ascii_case("style") {
                        collect_css_references(&html[..end], references);
                    }
                    html = &html[end..];
                }
                break;
            }
            if html.is_empty() || html.starts_with('<') {
                break;
            }
            let name_end = html
                .find(|c: char| c.is_ascii_whitespace() || "=/><".contains(c))
                .unwrap_or(html.len());
            let (name, rest) = html.split_at(name_end);
            html = rest.trim_start_matches(|c: char| c.is_ascii_whitespace());
            let Some(rest) = html.strip_prefix('=') else {
                continue;
            };
            html = rest.trim_start_matches(|c: char| c.is_ascii_whitespace());
            let value;
            if let Some(quote @ ('"' | '\'')) = html.chars().next() {
                let Some((quoted, rest)) = html[1..].split_once(quote) else {
                    return;
                };
                value = quoted;
                html = rest;
            } else {
                let end = html
                    .find(|c: char| c.is_ascii_whitespace() || c == '>' || c == '<')
                    .unwrap_or(html.len());
                (value, html) = html.split_at(end);
            }
            let style = name.eq_ignore_ascii_case("style");
            if !name.is_empty() && (style || cid_prefix(value.trim_start())) {
                values.push((value, style));
            }
        }
    }
}

fn collect_css_references(css: &str, references: &mut HashSet<String>) {
    let bytes = css.as_bytes();
    let mut at = 0;
    while let Some(&byte) = bytes.get(at) {
        match byte {
            quote @ (b'\'' | b'"') => at = css_string_end(bytes, at, quote),
            b'/' if bytes.get(at + 1) == Some(&b'*') => {
                let Some(end) = css[at + 2..].find("*/") else {
                    return;
                };
                at += end + 4;
            }
            b'\\' => at += 2,
            _ if css_ident_byte(byte) => {
                let start = at;
                while bytes.get(at).is_some_and(|&byte| css_ident_byte(byte)) {
                    at += 1;
                }
                if !bytes[start..at].eq_ignore_ascii_case(b"url") || bytes.get(at) != Some(&b'(') {
                    continue;
                }
                at += 1;
                let start = at;
                let mut depth = 1;
                // Do not look for another URL inside this argument, even if it is malformed.
                while let Some(&byte) = bytes.get(at) {
                    match byte {
                        quote @ (b'\'' | b'"') => {
                            at = css_string_end(bytes, at, quote);
                            continue;
                        }
                        b'\\' => {
                            at += 2;
                            continue;
                        }
                        b'(' => depth += 1,
                        b')' => {
                            depth -= 1;
                            if depth == 0 {
                                let arg = css[start..at].trim();
                                let arg = arg
                                    .strip_prefix('"')
                                    .and_then(|s| s.strip_suffix('"'))
                                    .or_else(|| {
                                        arg.strip_prefix('\'').and_then(|s| s.strip_suffix('\''))
                                    })
                                    .unwrap_or(arg);
                                collect_cid(arg, references);
                                at += 1;
                                break;
                            }
                        }
                        _ => {}
                    }
                    at += 1;
                }
            }
            _ => at += 1,
        }
    }
}

fn css_ident_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_') || !byte.is_ascii()
}

fn css_string_end(bytes: &[u8], mut at: usize, quote: u8) -> usize {
    at += 1;
    while let Some(&byte) = bytes.get(at) {
        at += 1;
        if byte == quote {
            break;
        }
        if byte == b'\\' {
            at += 1;
        }
    }
    at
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
