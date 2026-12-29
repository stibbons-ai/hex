use hex_domain::DocumentType::{self, *};

#[test]
fn eligibility_depends_on_declared_type_decoded_size_and_cid_not_content() {
    let big = 10 * 1024;
    for (mime, name, cid, size, expected) in [
        ("application/pdf", None, false, 0, Some(Pdf)),
        ("application/pdf", Some("r.pdf"), true, big, Some(Pdf)),
        (
            "application/octet-stream",
            Some("bill.pdf"),
            true,
            1,
            Some(Pdf),
        ),
        (
            "application/octet-stream",
            Some("scan.bin"),
            true,
            big,
            None,
        ),
        ("Application/PDF; name=r.pdf", None, false, 1, Some(Pdf)),
        (
            "application/octet-stream",
            Some(" Scan.PDF "),
            false,
            0,
            Some(Pdf),
        ),
        (
            "application/octet-stream",
            Some("scan.bin"),
            false,
            big,
            None,
        ),
        ("application/octet-stream", None, false, big, None),
        ("application/octet-stream", Some("pdf"), false, big, None),
        ("image/jpeg", Some("scan.jpg"), false, big, Some(Jpeg)),
        ("image/jpeg", Some("scan.jpg"), false, big - 1, None),
        ("image/jpg", None, false, big, Some(Jpeg)),
        ("image/pjpeg", None, false, big, Some(Jpeg)),
        ("IMAGE/PNG", Some("scan.png"), false, big, Some(Png)),
        ("image/png", Some("logo.png"), true, big, None),
        ("image/png", None, true, big, None),
        ("image/gif", None, false, big, Some(Gif)),
        ("image/webp", None, false, big, Some(Webp)),
        ("image/heic", Some("IMG_0001.HEIC"), false, big, Some(Heic)),
        ("image/heif", None, false, big, Some(Heif)),
        ("image/tiff", None, false, big, Some(Tiff)),
        ("image/bmp", None, false, big, Some(Bmp)),
        ("image/svg+xml", Some("logo.svg"), false, big, None),
        ("text/calendar", Some("invite.ics"), false, big, None),
        ("text/plain", Some("notes.txt"), false, big, None),
        (
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            Some("letter.docx"),
            false,
            big,
            None,
        ),
        ("message/rfc822", Some("forwarded.eml"), false, big, None),
    ] {
        assert_eq!(
            DocumentType::eligible(mime, name, cid, size),
            expected,
            "{mime} {name:?} {cid} {size}"
        );
    }
}

#[test]
fn storage_uses_only_canonical_types() {
    for (kind, mime) in [
        (Pdf, "application/pdf"),
        (Jpeg, "image/jpeg"),
        (Png, "image/png"),
        (Gif, "image/gif"),
        (Webp, "image/webp"),
        (Heic, "image/heic"),
        (Heif, "image/heif"),
        (Tiff, "image/tiff"),
        (Bmp, "image/bmp"),
    ] {
        assert_eq!(kind.as_mime(), mime);
        assert_eq!(DocumentType::parse(mime), Some(kind));
    }
    assert_eq!(DocumentType::parse("image/jpg"), None);
    assert_eq!(DocumentType::parse("text/plain"), None);
}

#[test]
fn model_sendability_uses_signatures_and_the_pdf_start_window() {
    for (kind, bytes, expected) in [
        (Pdf, b"%PDF-1.7".as_slice(), Some(Pdf)),
        (Pdf, b"%PDFx", None),
        (Pdf, b"", None),
        (Pdf, b"\x89PNG\r\n\x1a\n", None),
        (Jpeg, b"\xff\xd8\xff\xe0", Some(Jpeg)),
        (Jpeg, b"\x89PNG\r\n\x1a\n", Some(Png)),
        (Gif, b"GIF87a", Some(Gif)),
        (Png, b"GIF89a", Some(Gif)),
        (Heic, b"\xff\xd8\xff\xe0", Some(Jpeg)),
        (Png, b"RIFF\x10\0\0\0WEBPVP8 ", Some(Webp)),
        (Webp, b"RIFF\x10\0\0\0WAVEfmt ", None),
        (Webp, b"RIFF", None),
        (Jpeg, b"garbage", None),
        (Png, b"%PDF-1.7", None),
        (Heic, b"\0\0\0\x18ftypheic", None),
        (Heif, b"\0\0\0\x18ftypheif", None),
        (Tiff, b"II\x2a\0", None),
        (Bmp, b"BM6\0\0\0", None),
    ] {
        assert_eq!(kind.model_media_type(bytes), expected, "{kind:?} {bytes:?}");
    }
    for (offset, expected) in [(500, Some(Pdf)), (1023, Some(Pdf)), (1024, None)] {
        let mut bytes = vec![b' '; offset];
        bytes.extend(b"%PDF-1.4");
        assert_eq!(Pdf.model_media_type(&bytes), expected);
    }
}
