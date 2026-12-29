//! Document identity inputs, eligibility, and model media types.

use std::fmt;

/// Zero-based MIME part index in document order, including containers but not attached mail's parts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PartPosition(u32);

impl PartPosition {
    pub const fn new(index: u32) -> Self {
        Self(index)
    }

    pub const fn get(self) -> u32 {
        self.0
    }
}

/// The recorded extraction state of an accepted Intake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntakeState {
    Pending,
    Extracted,
    Failed(IntakeFailure),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntakeFailure {
    NoDocuments,
    UnreadableEmail,
}

impl fmt::Display for IntakeFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NoDocuments => "no Documents",
            Self::UnreadableEmail => "unreadable email",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocumentType {
    Pdf,
    Jpeg,
    Png,
    Gif,
    Webp,
    Heic,
    Heif,
    Tiff,
    Bmp,
}

impl DocumentType {
    const TYPES: [(Self, &'static str); 9] = [
        (Self::Pdf, "application/pdf"),
        (Self::Jpeg, "image/jpeg"),
        (Self::Png, "image/png"),
        (Self::Gif, "image/gif"),
        (Self::Webp, "image/webp"),
        (Self::Heic, "image/heic"),
        (Self::Heif, "image/heif"),
        (Self::Tiff, "image/tiff"),
        (Self::Bmp, "image/bmp"),
    ];

    pub fn as_mime(self) -> &'static str {
        Self::TYPES[self as usize].1
    }

    /// Parses canonical stored MIME text, not the sender's declaration.
    pub fn parse(mime: &str) -> Option<Self> {
        Self::TYPES
            .iter()
            .find_map(|&(kind, text)| (text == mime).then_some(kind))
    }

    /// Determines eligibility by declared type; only images are excluded by CID or decoded size.
    /// Signatures and Content-Disposition do not decide eligibility.
    pub fn eligible(mime: &str, name: Option<&str>, referenced: bool, size: usize) -> Option<Self> {
        let mime = mime.split(';').next()?.trim();
        let kind =
            if mime.eq_ignore_ascii_case("image/jpg") || mime.eq_ignore_ascii_case("image/pjpeg") {
                Self::Jpeg
            } else if mime.eq_ignore_ascii_case("application/octet-stream") {
                name?
                    .trim()
                    .as_bytes()
                    .last_chunk::<4>()?
                    .eq_ignore_ascii_case(b".pdf")
                    .then_some(Self::Pdf)?
            } else {
                Self::TYPES
                    .iter()
                    .find_map(|&(kind, text)| mime.eq_ignore_ascii_case(text).then_some(kind))?
            };
        (kind == Self::Pdf || (!referenced && size >= 10 * 1024)).then_some(kind)
    }

    /// The media type to use with a model, if the bytes have a supported signature.
    pub fn model_media_type(self, bytes: &[u8]) -> Option<Self> {
        if self == Self::Pdf {
            return bytes
                .windows(5)
                .take(1024)
                .any(|window| window == b"%PDF-")
                .then_some(Self::Pdf);
        }
        match bytes {
            [0xff, 0xd8, ..] => Some(Self::Jpeg),
            [0x89, b'P', b'N', b'G', ..] => Some(Self::Png),
            [b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => Some(Self::Gif),
            [
                b'R',
                b'I',
                b'F',
                b'F',
                _,
                _,
                _,
                _,
                b'W',
                b'E',
                b'B',
                b'P',
                ..,
            ] => Some(Self::Webp),
            _ => None,
        }
    }
}
