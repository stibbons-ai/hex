use std::borrow::Cow;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use hex_adapters::{
    clock::SystemClock, documents::SqliteDocumentStore, intake::SqliteIntakeStore, mime::MimeEmail,
};
use hex_application::{
    DocumentStore, ExtractDocuments, Extraction, IntakeStore, ReadEmail, UnreadableEmail,
};
use hex_domain::{
    Category, DocumentId, DocumentType, EventId, IntakeAccepted, IntakeFailure, IntakeId,
    IntakeState, MailDelivery, MailSource, OccurredAt, PartPosition, RunId, Uid, UidValidity,
};

fn fixture(name: &str) -> Vec<u8> {
    fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../eval/fixtures/synthetic")
            .join(name),
    )
    .unwrap()
}

/// Independent base64 decoding of the only base64 body in fixtures 01 and 06.
fn decoded_fixture(raw: &[u8]) -> Vec<u8> {
    let mut lines = raw
        .split(|&b| b == b'\n')
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
        .skip_while(|line| *line != b"Content-Transfer-Encoding: base64")
        .skip(2);
    let base64 = lines
        .by_ref()
        .take_while(|line| !line.starts_with(b"--"))
        .flatten();
    let mut bits = 0u32;
    let mut count = 0;
    let mut decoded = Vec::new();
    for &byte in base64.take_while(|&&b| b != b'=') {
        let digit = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"
            .iter()
            .position(|&b| b == byte)
            .unwrap();
        bits = (bits << 6) | digit as u32;
        count += 6;
        if count >= 8 {
            count -= 8;
            decoded.push((bits >> count) as u8);
        }
    }
    decoded
}

#[test]
fn all_synthetic_intakes_store_the_expected_documents_in_order() {
    // Cases and names from eval/fixtures/synthetic/expected.json.
    let expected: [(&str, &[&str]); 14] = [
        ("01-de-pdf-invoice.eml", &["Rechnung-RE-2026-1042.pdf"]),
        ("02-en-pdf-invoice.eml", &["INV-2026-0815.pdf"]),
        ("03-de-iso-date.eml", &["Rechnung_2026-0457.pdf"]),
        ("04-de-long-date.eml", &["Abschlagsrechnung-2026-09.pdf"]),
        ("05-en-month-boundary.eml", &["PP-3301.pdf"]),
        ("06-de-scan-png.eml", &["Scan-Rechnung-W-778.png"]),
        ("07-en-scan-pdf.eml", &["scan-0001.pdf"]),
        ("08-de-inline-logo.eml", &["Rechnung-RE-2026-1077.pdf"]),
        ("09-en-outlook-signature.eml", &["Invoice_DC-0101.pdf"]),
        ("10-de-tracking-pixel.eml", &["Rechnung_2026-0311.pdf"]),
        ("11-en-zero-documents-ics.eml", &[]),
        ("12-de-zero-documents-plain.eml", &[]),
        (
            "13-de-multiple-documents.eml",
            &[
                "Rechnung-RE-2026-0612.pdf",
                "Gutschrift-GS-2026-0031.pdf",
                "Kassenbeleg.png",
            ],
        ),
        ("14-de-undated-document.eml", &["Kostenvoranschlag.pdf"]),
    ];
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let intakes = SqliteIntakeStore::open(dir.path()).unwrap();
    let store = SqliteDocumentStore::open(dir.path()).unwrap();
    let reader = MimeEmail::default();
    let extract = ExtractDocuments::new(&intakes, &reader, &store, &SystemClock);
    let source = MailSource::new("hex", "example.test", 993);
    for (index, (file, names)) in expected.into_iter().enumerate() {
        let raw = fixture(file);
        let mail = IntakeAccepted {
            id: EventId::generate(),
            intake: IntakeId::derive(&[&b"\r\n"[..], file.as_bytes()].concat()),
            run: RunId::generate(),
            category: Category::Er,
            at: OccurredAt::from_unix_millis(1),
            delivery: MailDelivery {
                validity: UidValidity::new(1).unwrap(),
                uid: Uid::new(index as u32 + 1).unwrap(),
            },
        };
        intakes.accept(&source, &mail, &raw).unwrap();
        let outcome = extract.extract(mail.intake).unwrap().unwrap();
        if names.is_empty() {
            assert_eq!(
                outcome,
                Extraction::Failed {
                    run: mail.run,
                    cause: IntakeFailure::NoDocuments
                },
                "{file}"
            );
            continue;
        }
        let Extraction::Extracted(ids) = outcome else {
            panic!("{file}: {outcome:?}")
        };
        if matches!(index, 0 | 5) {
            assert_eq!(ids, [DocumentId::derive(mail.intake, PartPosition::new(2))]);
        }
        let documents: Vec<_> = ids
            .into_iter()
            .map(|id| store.get(id).unwrap().unwrap().document)
            .collect();
        let actual: Vec<_> = documents
            .iter()
            .map(|document| document.name.as_deref().unwrap())
            .collect();
        assert_eq!(actual, names, "{file}");
        if matches!(index, 0 | 5) {
            assert_eq!(documents[0].bytes.as_ref(), decoded_fixture(&raw), "{file}");
        }
    }
}

type EligiblePart<'a> = (u32, DocumentType, Option<String>, Cow<'a, [u8]>);

fn eligible(raw: &[u8]) -> Vec<EligiblePart<'_>> {
    MimeEmail::default()
        .parts(raw)
        .unwrap()
        .into_iter()
        .filter_map(|part| {
            DocumentType::eligible(
                &part.declared_type,
                part.name.as_deref(),
                part.referenced_by_cid,
                part.bytes.len(),
            )
            .map(|kind| {
                (
                    part.position.get(),
                    kind,
                    part.name.map(Cow::into_owned),
                    part.bytes,
                )
            })
        })
        .collect()
}

#[test]
fn root_pdf_borrows_binary_and_encoded_names_are_decoded_without_sanitizing() {
    let raw = b"Content-Type: Application/PDF\r\nContent-Disposition: inline; filename*=UTF-8''%20r%C3%A9sum%C3%A9.pdf%20\r\n\r\n%PDF-1.7\0\xff";
    let docs = eligible(raw);
    assert_eq!(
        docs,
        [(
            0,
            DocumentType::Pdf,
            Some(" résumé.pdf ".into()),
            Cow::Borrowed(b"%PDF-1.7\0\xff".as_slice())
        )]
    );
    assert!(matches!(docs[0].3, Cow::Borrowed(_)));
    let raw = b"Content-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"=?UTF-8?Q?r=C3=A9sum=C3=A9.PDF?=\"\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\n%PDF-1.7=00=FF=x";
    assert_eq!(
        eligible(raw),
        [(
            0,
            DocumentType::Pdf,
            Some("résumé.PDF".into()),
            Cow::Borrowed(b"%PDF-1.7\0\xff=x".as_slice())
        )]
    );
}

fn cid_image() -> &'static str {
    std::str::from_utf8(&[b'x'; 10 * 1024]).unwrap()
}

#[test]
fn only_the_root_html_body_can_reference_a_part_and_no_other_url_can() {
    let mut raw = b"Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: text/html\r\n\r\n<img src='CID:Logo%40X'><i style='background:url(cid:a%zz)'></i> https://x/cid:scan@x\r\n--b\r\nContent-Type: text/html\r\nContent-Disposition: attachment; filename=example.html\r\n\r\n<img src='cid:scan@x'>\r\n--b\r\nContent-Type: image/png\r\nContent-ID: <A%ZZ>\r\n\r\n".to_vec();
    raw.extend(cid_image().as_bytes());
    raw.extend(b"\r\n--b\r\nContent-Type: image/png\r\nContent-ID: <logo@x>\r\nContent-Disposition: attachment\r\n\r\n");
    raw.extend([b'x'; 10 * 1024]);
    raw.extend(b"\r\n--b\r\nContent-Type: image/jpeg\r\nContent-ID: <scan@x>\r\nContent-Disposition: inline\r\n\r\n");
    raw.extend([b'x'; 10 * 1024]);
    raw.extend(b"\r\n--b\r\nContent-Type: image/jpeg\r\nContent-Disposition: inline\r\n\r\ntiny\r\n--b--\r\n");
    let docs = eligible(&raw);
    assert_eq!(
        docs,
        [(
            5,
            DocumentType::Jpeg,
            None,
            Cow::Borrowed([b'x'; 10 * 1024].as_slice())
        )]
    );
    assert_eq!(docs[0].1.model_media_type(&docs[0].3), None);
}

fn mail_with_cid_image_and_pdf(html: &str, cid: &str) -> String {
    let image = cid_image();
    format!(
        "Content-Type: multipart/mixed; boundary=b\r\n\r\n\
         --b\r\nContent-Type: text/html\r\n\r\n{html}\r\n\
         --b\r\nContent-Type: image/png\r\nContent-ID: <{cid}>\r\n\r\n{image}\r\n\
         --b\r\nContent-Type: application/pdf\r\n\r\n%PDF-second\r\n--b--\r\n"
    )
}

#[test]
fn cid_is_a_reference_only_at_the_start_of_an_attribute_or_css_url() {
    for (html, cid, referenced) in [
        (r#"<a href="https://foo/?q=cid:bill">x</a>"#, "bill", false),
        ("<a href=https://foo/?q=cid:bill>x</a>", "bill", false),
        (
            r#"<a href="https://foo/?x&q=cid:bill">x</a>"#,
            "bill",
            false,
        ),
        (r#"<a href="https://foo/#cid:bill">x</a>"#, "bill", false),
        (r#"<a href="https://foo/?a,cid:bill">x</a>"#, "bill", false),
        (
            r#"<a href="https://foo/?q='cid:bill'">x</a>"#,
            "bill",
            false,
        ),
        (
            r#"<a href="https://foo/?a b=cid:bill">x</a>"#,
            "bill",
            false,
        ),
        (
            r#"<i style="a:url(https://foo/?q=cid:bill)">"#,
            "bill",
            false,
        ),
        (
            r#"<i style='a:url("https://foo/?q=url(cid:bill)")'>"#,
            "bill",
            false,
        ),
        (
            r#"<i style="a:url(https://foo/?q=url(cid:bill))">"#,
            "bill",
            false,
        ),
        ("see cid:bill", "bill", false),
        (
            r#"<script>const s = '<img src="cid:bill">';</script>"#,
            "bill",
            false,
        ),
        ("<textarea><img src=cid:bill></textarea>", "bill", false),
        ("<title><img src=cid:bill></title>", "bill", false),
        ("<TITLE><img src=cid:bill></Title>", "bill", false),
        ("<title><img src=cid:bill>", "bill", false),
        ("<title></titles><img src=cid:bill></title>", "bill", false),
        ("<xmp><img src=cid:bill></xmp>", "bill", false),
        ("<iframe><img src=cid:bill></iframe>", "bill", false),
        ("<noembed><img src=cid:bill></noembed>", "bill", false),
        ("<noframes><img src=cid:bill></noframes>", "bill", false),
        ("<plaintext><img src=cid:bill>", "bill", false),
        ("<title>x</title><img src=cid:bill>", "bill", true),
        (
            "<script>if (a<b) {}</script><img src=cid:bill>",
            "bill",
            true,
        ),
        ("<textarea></textarea/><img src=cid:bill>", "bill", true),
        ("<iframe src=cid:bill></iframe>", "bill", true),
        (r#"<img src="cid:">"#, "bill", false),
        (r#"<img src="cid:bill"#, "bill", false),
        (r#"<img src="cid:bill""#, "bill", false),
        (r#"<img src="cid:bill">"#, "bill", true),
        ("<img src='cid:bill'>", "bill", true),
        ("<img src=cid:bill alt=x>", "bill", true),
        (r#"<img src = " CID:bill">"#, "bill", true),
        ("<img src=cid:bill>", "bill", true),
        (r#"<i style="a:url(cid:bill)">"#, "bill", true),
        (r#"<i style="a:url( 'cid:bill' )">"#, "bill", true),
        (
            "<style>.x { background: URL(cid:bill) }</style>",
            "bill",
            true,
        ),
        ("<style>/* url(cid:bill) */</style>", "bill", false),
        (
            r#"<style>.x { content: "url(cid:bill)" }</style>"#,
            "bill",
            false,
        ),
        (
            r#"<style>.x { content: "a\" url(cid:bill)" }</style>"#,
            "bill",
            false,
        ),
        (
            "<style>/* url(cid:bill) */ .x { background: url(cid:bill) }</style>",
            "bill",
            true,
        ),
        (
            r#"<style>.x { content: "url(cid:bill)"; background: url(cid:bill) }</style>"#,
            "bill",
            true,
        ),
        (
            r#"<style>.x { content: "a\" url(cid:bill)"; background: url(cid:bill) }</style>"#,
            "bill",
            true,
        ),
        (
            r#"<!--[if mso]><v:fill src="cid:bill"><![endif]-->"#,
            "bill",
            true,
        ),
        (r#"<img src="cid:bill%">"#, "bill%", true),
        (r#"<img src="cid:bill%FF">"#, "bill%ff", true),
    ] {
        let raw = mail_with_cid_image_and_pdf(html, cid);
        let docs = eligible(raw.as_bytes());
        assert_eq!(
            docs.iter().map(|doc| doc.0).collect::<Vec<_>>(),
            if referenced { &[3][..] } else { &[2, 3][..] },
            "{html}"
        );
    }
}

#[test]
fn a_link_query_does_not_hide_an_image_from_extraction() {
    let raw = mail_with_cid_image_and_pdf(r#"<a href="https://foo/?q=cid:bill">x</a>"#, "bill");
    assert_stored(
        raw.as_bytes(),
        &[(2, cid_image().as_bytes()), (3, b"%PDF-second")],
    );
}

#[test]
fn html_element_text_does_not_hide_an_image_from_extraction() {
    let raw = mail_with_cid_image_and_pdf(
        r#"<script>const s = '<img src="cid:bill">';</script>"#,
        "bill",
    );
    assert_stored(
        raw.as_bytes(),
        &[(2, cid_image().as_bytes()), (3, b"%PDF-second")],
    );
}

#[test]
fn cid_referenced_pdfs_are_stored_with_or_without_a_sibling() {
    for kind in ["related", "mixed"] {
        for mime in ["application/pdf", "application/octet-stream"] {
            let raw = format!(
                "Content-Type: multipart/{kind}; boundary=b\r\n\r\n\
                 --b\r\nContent-Type: text/html\r\n\r\n<img src=\"cid:bill@x\">\r\n\
                 --b\r\nContent-Type: {mime}\r\nContent-Disposition: inline; filename=bill.pdf\r\n\
                 Content-ID: <bill@x>\r\n\r\n%PDF-first\r\n"
            );
            assert_stored(format!("{raw}--b--\r\n").as_bytes(), &[(2, b"%PDF-first")]);
            assert_stored(
                format!(
                    "{raw}--b\r\nContent-Type: application/pdf\r\n\r\n%PDF-second\r\n--b--\r\n"
                )
                .as_bytes(),
                &[(2, b"%PDF-first"), (3, b"%PDF-second")],
            );
        }
    }
}

fn related(start: &str, first: &str, second: &str) -> String {
    format!(
        "Content-Type: multipart/related; boundary=b; type=\"text/html\"; start=\"{start}\"\r\n\
         \r\n--b\r\n{first}\r\n--b\r\n{second}\r\n--b--\r\n"
    )
}

#[test]
fn attached_multipart_html_cannot_hide_documents() {
    let image = cid_image();
    let raw = |kind, disposition, extra| {
        format!(
            "Content-Type: multipart/mixed; boundary=b\r\n\r\n\
             --b\r\nContent-Type: text/html\r\n\r\nbody\r\n\
             --b\r\nContent-Type: multipart/{kind}; boundary=c\r\n{disposition}\r\n\
             --c\r\nContent-Type: text/html\r\n\r\n<img src=cid:bill@x>\r\n{extra}--c--\r\n\
             --b\r\nContent-Type: image/png\r\nContent-ID: <bill@x>\r\n\r\n{image}\r\n\
             --b\r\nContent-Type: application/pdf\r\n\r\n%PDF-second\r\n--b--\r\n"
        )
    };
    let attachment = "Content-Disposition: attachment\r\n";
    assert_stored(
        raw("mixed", attachment, "").as_bytes(),
        &[(4, image.as_bytes()), (5, b"%PDF-second")],
    );
    let extra = "--c\r\nContent-Type: application/pdf\r\n\r\n%PDF-nested\r\n";
    for (kind, disposition, extra, positions) in [
        ("related", attachment, "", &[4, 5][..]),
        ("mixed", "", "", &[5]),
        ("mixed", attachment, extra, &[4, 5, 6]),
    ] {
        let mail = raw(kind, disposition, extra);
        let docs = eligible(mail.as_bytes());
        assert_eq!(docs.iter().map(|doc| doc.0).collect::<Vec<_>>(), positions);
        if !extra.is_empty() {
            assert_eq!(docs[0].3.as_ref(), b"%PDF-nested");
        }
    }

    let documents: [(u32, &[u8]); 2] = [(2, image.as_bytes()), (3, b"%PDF-y")];
    let attachment = "Content-Disposition: attachment; filename=package.mht\r\n";
    for (kind, disposition, html_disposition, expected) in [
        ("related", attachment, attachment, &documents[..]),
        ("mixed", attachment, "", &documents[..]),
        (
            "related",
            "Content-Disposition: inline\r\n",
            attachment,
            &documents[1..],
        ),
        ("related", "", attachment, &documents[1..]),
    ] {
        let raw = format!(
            "Content-Type: multipart/{kind}; boundary=b; type=\"text/html\"\r\n{disposition}\r\n\
             --b\r\nContent-Type: text/html\r\n{html_disposition}\r\n\
             <a href=\"cid:bill@x\">Invoice</a>\r\n\
             --b\r\nContent-Type: image/png\r\nContent-ID: <bill@x>\r\n\r\n{image}\r\n\
             --b\r\nContent-Type: application/pdf\r\n\r\n%PDF-y\r\n--b--\r\n"
        );
        assert_stored(raw.as_bytes(), expected);
    }
}

#[test]
fn related_body_root_can_be_marked_attachment() {
    let logo = format!(
        "Content-Type: image/png\r\nContent-ID: <logo@x>\r\n\r\n{}",
        "x".repeat(10 * 1024)
    );
    let html = "Content-Type: text/html\r\nContent-ID: <body@x>\r\n\
                Content-Disposition: attachment\r\n\r\n<img src=cid:logo@x>";
    let default = related("", html, &logo).replace("; start=\"\"", "");
    assert_stored(default.as_bytes(), &[]);
    assert_stored(related("<body@x>", &logo, html).as_bytes(), &[]);

    let alternative = "Content-Type: multipart/alternative; boundary=c\r\n\
                       Content-ID: <body@x>\r\nContent-Disposition: attachment\r\n\r\n\
                       --c\r\nContent-Type: text/plain\r\n\r\nplain\r\n\
                       --c\r\nContent-Type: text/html\r\n\r\n<img src=cid:logo@x>\r\n--c--";
    assert!(eligible(related("<body@x>", &logo, alternative).as_bytes()).is_empty());
}

#[test]
fn explicit_related_html_root_excludes_its_logo_from_extraction() {
    let logo = format!(
        "Content-Type: image/png\r\nContent-ID: <logo@x>\r\n\r\n{}",
        "x".repeat(10 * 1024)
    );
    let html = "Content-Type: text/html\r\nContent-ID: <body@x>\r\n\r\n<img src=\"cid:logo@x\">";
    assert_stored(related("<body@x>", &logo, html).as_bytes(), &[]);
}

#[test]
fn related_start_selects_the_body_subtree_or_leaves_the_default_body() {
    let image = format!(
        "Content-Type: image/png\r\nContent-ID: <bill>\r\n\r\n{}",
        cid_image()
    );
    let decorates = "Content-Type: text/html\r\nContent-ID: <first>\r\n\r\n<img src=cid:bill>";
    let ignores = "Content-Type: text/html\r\nContent-ID: <second>\r\n\r\nplain";
    let alternative = "Content-Type: multipart/alternative; boundary=c\r\nContent-ID: <alternative>\r\n\r\n\
                       --c\r\nContent-Type: text/plain\r\n\r\nplain\r\n\
                       --c\r\nContent-Type: text/html\r\n\r\n<img src=cid:bill>\r\n--c--";
    assert!(eligible(related("<ALTERNATIVE>", &image, alternative).as_bytes()).is_empty());

    let with_image = |start: &str| {
        let mut raw = related(start, decorates, ignores);
        raw.truncate(raw.len() - "--b--\r\n".len());
        raw.push_str(&format!("--b\r\n{image}\r\n--b--\r\n"));
        raw
    };
    assert_eq!(
        eligible(with_image("<second>").as_bytes())
            .iter()
            .map(|doc| doc.0)
            .collect::<Vec<_>>(),
        [3]
    );
    assert!(eligible(with_image("<missing>").as_bytes()).is_empty());
}

#[test]
fn each_related_multipart_uses_only_its_own_root_for_cid_references() {
    let plain = "Content-Type: text/html\r\n\r\nplain";
    let decorates = "Content-Type: text/html\r\nContent-ID: <body>\r\n\r\n<img src=cid:bill>";
    let inner = |start: &str, first: &str, second: &str| {
        format!(
            "Content-Type: multipart/related; boundary=c{start}\r\n\
             Content-ID: <chosen>\r\n\r\n--c\r\n{first}\r\n--c\r\n{second}\r\n--c--"
        )
    };
    let mixed =
        format!("Content-Type: multipart/mixed; boundary=c\r\n\r\n--c\r\n{decorates}\r\n--c--");
    let image = cid_image();
    let outer = |start: &str, body: &str| {
        format!(
            "Content-Type: multipart/related; boundary=b{start}\r\n\r\n\
             --b\r\n{body}\r\n\
             --b\r\nContent-Type: image/png\r\nContent-ID: <bill>\r\n\r\n{image}\r\n\
             --b\r\nContent-Type: application/pdf\r\n\r\n%PDF-second\r\n--b--\r\n"
        )
    };
    let chosen = "; start=\"<chosen>\"";
    let first_root = inner("", plain, decorates);
    let nested = outer(chosen, &first_root);
    for (case, raw, expected) in [
        ("default inner root", nested.as_str(), &[4, 5][..]),
        (
            "unmatched inner start",
            &outer(chosen, &inner("; start=\"<missing>\"", plain, decorates)),
            &[4, 5],
        ),
        (
            "non-root mixed",
            &outer("", &format!("{plain}\r\n--b\r\n{mixed}")),
            &[4, 5],
        ),
        (
            "non-root related with matching start",
            &outer(
                "",
                &format!(
                    "{plain}\r\n--b\r\n{}",
                    inner("; start=\"<body>\"", plain, decorates)
                ),
            ),
            &[5, 6],
        ),
        (
            "selected container has its own referencing root",
            &outer(chosen, &inner("", decorates, plain)),
            &[5],
        ),
    ] {
        let docs = eligible(raw.as_bytes());
        assert_eq!(
            docs.iter().map(|doc| doc.0).collect::<Vec<_>>(),
            expected,
            "{case}"
        );
    }
    assert_stored(
        nested.as_bytes(),
        &[(4, image.as_bytes()), (5, b"%PDF-second")],
    );
}

const VALID_PDF: &str = "Content-Type: application/pdf\r\n\r\n%PDF-valid";

fn mixed(first: &str, second: &str) -> String {
    format!(
        "Content-Type: multipart/mixed; boundary=b\r\n\r\n\
         --b\r\n{first}\r\n--b\r\n{second}\r\n--b--\r\n"
    )
}

fn assert_uninterpretable_part(headers: &str, body: &str) {
    let part = format!("{headers}\r\n\r\n{body}");
    assert_unreadable_without_storing(part.as_bytes());
    assert_unreadable_without_storing(mixed(VALID_PDF, &part).as_bytes());
}

#[test]
fn uninterpretable_content_types_prevent_all_storage() {
    for value in [
        "application/\r\n pdf",
        "application/\r\n\tpdf",
        "application",
        "",
        "application/pdf name=bill.pdf",
        "application/pdf (c) x",
        "appli\r\n cation/pdf",
        "appli@cation/pdf",
        "(a\r\n b) application/pdf",
    ] {
        assert_uninterpretable_part(&format!("Content-Type: {value}"), "%PDF-data");
    }
    assert_uninterpretable_part("Content-Type: image/\r\n png", cid_image());
}

#[test]
fn ambiguous_attachment_headers_prevent_all_storage() {
    for headers in [
        "Content-Type: application/pdf\r\nContent-Type: text/plain",
        "Content-Type: text/plain\r\nContent-Type: application/pdf",
        "Content-Type: application/pdf\r\nContent-Transfer-Encoding: base64\r\nContent-Transfer-Encoding: 7bit",
    ] {
        assert_uninterpretable_part(headers, "%PDF-data");
    }
}

#[test]
fn unknown_attachment_transfer_encodings_prevent_all_storage() {
    for value in ["(MIME) base64", "base64;", "x-uuencode", "", "base\r\n 64"] {
        assert_uninterpretable_part(
            &format!("Content-Type: application/pdf\r\nContent-Transfer-Encoding: {value}"),
            "JVBERi0=",
        );
    }
}

#[test]
fn interpretable_attachment_headers_keep_exact_pdf_bytes() {
    for value in [
        "Application/PDF",
        "application/pdf (c)",
        "application/pdf(c); name=x.pdf",
        "application/pdf\r\n ; name=x.pdf",
        "application/pdf;\r\n name=x.pdf",
    ] {
        let raw = format!("Content-Type: {value}\r\n\r\n%PDF-data");
        assert_stored(raw.as_bytes(), &[(0, b"%PDF-data")]);
    }

    for (encoding, body) in [
        ("7bit", "%PDF-"),
        ("8BIT", "%PDF-"),
        ("binary", "%PDF-"),
        ("base64 (MIME)", "JVBERi0="),
        ("\r\n base64", "JVBERi0="),
        ("quoted-printable", "=25PDF-"),
    ] {
        let raw = format!(
            "Content-Type: application/pdf\r\nContent-Transfer-Encoding: {encoding}\r\n\r\n{body}"
        );
        assert_stored(raw.as_bytes(), &[(0, b"%PDF-")]);
    }
    assert_stored(
        b"Content-Type: application/pdf\r\n\r\n%PDF-",
        &[(0, b"%PDF-")],
    );
}

#[test]
fn declarations_in_text_and_attached_emails_do_not_block_documents() {
    for headers in [
        "Content-Type: text",
        "Content-Type: text/\r\n plain",
        "Content-Type: text/plain\r\nContent-Transfer-Encoding: x-uuencode",
        "Content-Transfer-Encoding: x-uuencode",
        "Content-Type: message/rfc822\r\n\r\nContent-Type: application/\r\n pdf",
        "Content-Type: message/rfc822\r\n\r\nContent-Type: application/pdf\r\nContent-Transfer-Encoding: (MIME) base64",
    ] {
        let raw = mixed(&format!("{headers}\r\n\r\ntext"), VALID_PDF);
        assert_stored(raw.as_bytes(), &[(2, b"%PDF-valid")]);
    }
}

fn assert_stored(raw: &[u8], expected: &[(u32, &[u8])]) {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let intakes = SqliteIntakeStore::open(dir.path()).unwrap();
    let store = SqliteDocumentStore::open(dir.path()).unwrap();
    let reader = MimeEmail::default();
    let source = MailSource::new("hex", "example.test", 993);
    let mail = IntakeAccepted {
        id: EventId::generate(),
        intake: IntakeId::derive(b"\r\nmime fixture"),
        run: RunId::generate(),
        category: Category::Er,
        at: OccurredAt::from_unix_millis(1),
        delivery: MailDelivery {
            validity: UidValidity::new(1).unwrap(),
            uid: Uid::new(1).unwrap(),
        },
    };
    intakes.accept(&source, &mail, raw).unwrap();
    let extract = ExtractDocuments::new(&intakes, &reader, &store, &SystemClock);
    let outcome = extract.extract(mail.intake).unwrap().unwrap();
    let state = intakes.intakes(&source).unwrap()[0].state;
    let id = |position| DocumentId::derive(mail.intake, PartPosition::new(position));
    if expected.is_empty() {
        assert_eq!(
            outcome,
            Extraction::Failed {
                run: mail.run,
                cause: IntakeFailure::NoDocuments,
            }
        );
        assert_eq!(state, IntakeState::Failed(IntakeFailure::NoDocuments));
        assert!(store.get(id(1)).unwrap().is_none());
    } else {
        assert_eq!(
            outcome,
            Extraction::Extracted(expected.iter().map(|&(position, _)| id(position)).collect())
        );
        assert_eq!(state, IntakeState::Extracted);
        for &(position, bytes) in expected {
            assert_eq!(
                store.get(id(position)).unwrap().unwrap().document.bytes,
                bytes
            );
        }
    }
}

#[test]
fn forwarded_mail_is_not_extracted_and_does_not_shift_the_sibling_position() {
    let nested = b"Content-Type: application/pdf\r\n\r\n%PDF-nested";
    let mut raw = b"Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: message/rfc822\r\n\r\n".to_vec();
    raw.extend(nested);
    let mut alone = raw.clone();
    alone.extend(b"\r\n--b--\r\n");
    assert!(eligible(&alone).is_empty());
    // The transfer-encoded forward contains a multipart with a PDF of its own.
    raw.extend(b"\r\n--b\r\nContent-Type: message/rfc822\r\nContent-Transfer-Encoding: base64\r\n\r\nQ29udGVudC1UeXBlOiBtdWx0aXBhcnQvbWl4ZWQ7IGJvdW5kYXJ5PWMNCg0KLS1jDQpDb250ZW50LVR5cGU6IGFwcGxpY2F0aW9uL3BkZg0KDQolUERGLWVuY2xvc2VkDQotLWMtLQ0K\r\n--b\r\nContent-Type: application/pdf\r\n\r\n%PDF-sibling\r\n--b--\r\n");
    assert_eq!(
        eligible(&raw),
        [(
            3,
            DocumentType::Pdf,
            None,
            Cow::Borrowed(b"%PDF-sibling".as_slice())
        )]
    );

    // Defective content inside a forwarded email does not make the outer MIME unreadable.
    let raw = b"Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: message/rfc822\r\n\r\nnot a nested header\r\n--b\r\nContent-Type: application/pdf\r\n\r\n%PDF-sibling\r\n--b--\r\n";
    assert_eq!(
        eligible(raw),
        [(
            2,
            DocumentType::Pdf,
            None,
            Cow::Borrowed(b"%PDF-sibling".as_slice())
        )]
    );
}

#[test]
fn damaged_base64_keeps_decoded_bytes_and_intact_siblings() {
    let raw = b"Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: application/pdf\r\nContent-Transfer-Encoding: base64\r\n\r\nYW!Jj\r\n--b\r\nContent-Type: application/pdf\r\nContent-Transfer-Encoding: base64\r\n\r\nZGVm\r\n--b--\r\n";
    assert_eq!(
        eligible(raw),
        [
            (1, DocumentType::Pdf, None, Cow::Borrowed(b"abc".as_slice())),
            (2, DocumentType::Pdf, None, Cow::Borrowed(b"def".as_slice())),
        ]
    );
}

fn assert_unreadable_without_storing(raw: &[u8]) {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let intakes = SqliteIntakeStore::open(dir.path()).unwrap();
    let store = SqliteDocumentStore::open(dir.path()).unwrap();
    let reader = MimeEmail::default();
    let mail = IntakeAccepted {
        id: EventId::generate(),
        intake: IntakeId::derive(b"\r\nmime fixture"),
        run: RunId::generate(),
        category: Category::Er,
        at: OccurredAt::from_unix_millis(1),
        delivery: MailDelivery {
            validity: UidValidity::new(1).unwrap(),
            uid: Uid::new(1).unwrap(),
        },
    };
    let source = MailSource::new("hex", "example.test", 993);
    intakes.accept(&source, &mail, raw).unwrap();
    assert_eq!(
        ExtractDocuments::new(&intakes, &reader, &store, &SystemClock)
            .extract(mail.intake)
            .unwrap(),
        Some(Extraction::Failed {
            run: mail.run,
            cause: IntakeFailure::UnreadableEmail,
        })
    );
    assert!(matches!(reader.parts(raw), Err(UnreadableEmail)));
    assert_eq!(
        intakes.intakes(&source).unwrap()[0].state,
        IntakeState::Failed(IntakeFailure::UnreadableEmail)
    );
    for position in 0..=4 {
        let id = DocumentId::derive(mail.intake, PartPosition::new(position));
        assert!(store.get(id).unwrap().is_none());
    }
}

#[test]
fn root_headers_without_a_separator_are_unreadable() {
    assert_unreadable_without_storing(b"Subject: example\r\n");
}

#[test]
fn malformed_pdf_headers_are_unreadable() {
    for raw in [
        b"Content-Type: application/pdf\r\n%PDF-1.7\r\n\r\npayload".as_slice(),
        b"Content-Type: application/pdf\r\n%PDF-1.7\r1 0 obj\r<</A:b>>\r\n\r\npayload",
        b"Content-Type: application/pdf\r%PDF-1.7\r\n\r\npayload",
        b"Content-Type: application/pdf\r\nContent-Transfer-Encoding: base64\r\nJVBERi0x\r\n\r\nLjc=",
    ] {
        assert_unreadable_without_storing(raw);
    }
}

#[test]
fn malformed_headers_anywhere_in_the_email_prevent_all_storage() {
    for raw in [
        b"Content-Type: multipart/mixed; boundary=b\r\n\r\n\
          --b\r\nContent-Type: application/pdf\r\n\r\n%PDF-valid\r\n\
          --b\r\nContent-Type: application/pdf\r\n%PDF-1.7\r\n\r\npayload\r\n--b--\r\n"
            .as_slice(),
        b"Content-Type: multipart/mixed; boundary=b\r\n\r\n\
          --b\r\nContent-Type: application/pdf\r\n\r\n%PDF-valid\r\n\
          --b\r\nContent-Type: text/plain\r\nNot a header\r\n\r\ntext\r\n--b--\r\n",
        b"Content-Type: multipart/mixed; boundary=b\r\nNot a header\r\n\r\n\
          --b\r\nContent-Type: application/pdf\r\n\r\n%PDF-valid\r\n--b--\r\n",
        b" Subject: orphan continuation\r\nContent-Type: application/pdf\r\n\r\n%PDF-valid",
        b"Bad Name: value\r\nContent-Type: application/pdf\r\n\r\n%PDF-valid",
        b"Content-Type: application/pdf\r\n: value\r\n\r\n%PDF-valid",
    ] {
        assert_unreadable_without_storing(raw);
    }
}

#[test]
fn valid_header_forms_keep_exact_pdf_bytes() {
    for raw in [
        b"Content-Type:\r\n application/pdf\r\n\r\n%PDF-data".as_slice(),
        b"Content-Type:\r\n\tapplication/pdf\r\n\r\n%PDF-data",
        b"Subject: example\r\n folded without a colon\r\nContent-Type: application/pdf\r\n\r\n%PDF-data",
        b"Content-Type : application/pdf\r\n\r\n%PDF-data",
        b"Content-Type: application/pdf\n\n%PDF-data",
        b"Content-Type: application/pdf\r\nX-Empty:\r\n\r\n%PDF-data",
    ] {
        assert_stored(raw, &[(0, b"%PDF-data")]);
    }
    assert_stored(
        b"Content-Type: multipart/mixed; boundary=b\r\n\r\n\
          --b\r\n\r\ntext\r\n\
          --b\r\nContent-Type: application/pdf\r\n\r\n%PDF-data\r\n--b--\r\n",
        &[(2, b"%PDF-data")],
    );
}

#[test]
fn boundaryless_multipart_beside_a_document_is_unreadable() {
    assert_unreadable_without_storing(
        b"Content-Type: multipart/mixed; boundary=b\r\n\r\n\
          --b\r\nContent-Type: application/pdf\r\n\r\n%PDF-valid\r\n\
          --b\r\nContent-Type: multipart/mixed\r\n\r\nmissing boundary\r\n--b--\r\n",
    );
}

#[test]
fn midline_boundary_does_not_replace_a_missing_close() {
    assert_unreadable_without_storing(
        b"Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: application/pdf\r\n\r\n%PDF-data--b--tail",
    );
}

#[test]
fn nested_multipart_with_only_a_closing_delimiter_is_unreadable() {
    assert_unreadable_without_storing(
        b"Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: application/pdf\r\n\r\n%PDF-valid\r\n--b\r\nContent-Type: multipart/mixed; boundary=c\r\n\r\n--c--\r\n--b--\r\n",
    );
}

#[test]
fn midline_boundary_text_is_preserved_when_a_real_close_exists() {
    let raw = b"Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: application/pdf\r\n\r\n%PDF-data--b--tail\r\n--b--\r\n";
    assert_eq!(
        eligible(raw),
        [(
            1,
            DocumentType::Pdf,
            None,
            Cow::Borrowed(b"%PDF-data--b--tail".as_slice())
        )]
    );
}

#[test]
fn closing_delimiter_with_trailing_text_is_unreadable_at_eof() {
    assert_unreadable_without_storing(
        b"Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: application/pdf\r\n\r\n%PDF-data\r\n--b--tail",
    );
}

#[test]
fn closing_delimiter_with_trailing_text_cannot_hide_a_later_pdf() {
    assert_unreadable_without_storing(
        b"Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: application/pdf\r\n\r\n%PDF-data\r\n--b--tail\r\n--b\r\nContent-Type: application/pdf\r\n\r\n%PDF-second\r\n--b--\r\n",
    );
}

#[test]
fn midline_close_inside_a_forward_is_unreadable() {
    assert_unreadable_without_storing(
        b"Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: application/pdf\r\n\r\n%PDF-data\r\n--b\r\nContent-Type: message/rfc822\r\n\r\nSubject: enclosed\r\n\r\ntext--b--tail",
    );
}

#[test]
fn closing_delimiter_with_trailing_text_inside_a_forward_is_unreadable() {
    assert_unreadable_without_storing(
        b"Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: application/pdf\r\n\r\n%PDF-data\r\n--b\r\nContent-Type: message/rfc822\r\n\r\nSubject: enclosed\r\n\r\ntext\r\n--b--tail",
    );
}

#[test]
fn opening_delimiter_with_trailing_text_cannot_cut_a_pdf() {
    let prefix = b"Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: application/pdf\r\n\r\n%PDF-data\r\n--b";
    for suffix in [b" tail".as_slice(), b"\rtail"] {
        let mut raw = prefix.to_vec();
        raw.extend(suffix);
        raw.extend(b"\r\nContent-Type: application/pdf\r\n\r\n%PDF-second\r\n--b--\r\n");
        assert_unreadable_without_storing(&raw);
    }
}

#[test]
fn closing_delimiter_with_trailing_text_inside_a_nested_multipart_is_unreadable() {
    assert_unreadable_without_storing(
        b"Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: multipart/mixed; boundary=c\r\n\r\n--c\r\nContent-Type: application/pdf\r\n\r\n%PDF-data\r\n--c--tail\r\n--b--\r\n",
    );
}

#[test]
fn opening_delimiter_after_a_real_close_cannot_hide_a_later_pdf() {
    assert_unreadable_without_storing(
        b"Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: application/pdf\r\n\r\n%PDF-data\r\n--b--\r\n--b\r\nContent-Type: application/pdf\r\n\r\n%PDF-second\r\n--b--\r\n",
    );
}

#[test]
fn boundary_with_a_line_break_is_unreadable() {
    for raw in [
        b"Content-Type: multipart/mixed; boundary*=utf-8''b%0D%0Ac\r\n\r\n--b\r\nc\r\nContent-Type: application/pdf\r\n\r\n%PDF-data\r\n--b\r\nc--tail\r\n--b\r\nc\r\nContent-Type: application/pdf\r\n\r\n%PDF-second\r\n--b\r\nc--\r\n".as_slice(),
        b"Content-Type: multipart/mixed; boundary*=utf-8''b%0Ac\r\n\r\n--b\nc\r\nContent-Type: application/pdf\r\n\r\n%PDF-data\r\n--b\nc--tail\r\n--b\nc\r\nContent-Type: application/pdf\r\n\r\n%PDF-second\r\n--b\nc--\r\n",
        b"Content-Type: multipart/mixed; boundary*=utf-8''b%0D\r\n\r\n--b\r \r\nContent-Type: application/pdf\r\n\r\n%PDF-data\r\n--b\r--\r\n",
    ] {
        assert_unreadable_without_storing(raw);
    }
}

#[test]
fn forward_cannot_let_epilogue_html_hide_an_image() {
    let image = cid_image();
    assert_unreadable_without_storing(
        format!("Content-Type: multipart/mixed; boundary=b--x\r\n\r\n--b--x\r\nContent-Type: image/png\r\nContent-ID: <bill>\r\n\r\n{image}\r\n--b--x\r\nContent-Type: application/pdf\r\n\r\n%PDF-other\r\n--b--x\r\nContent-Type: message/rfc822\r\n\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\nforward\r\n--b--x--\r\n--b--x\r\nContent-Type: text/html\r\n\r\n<img src=\"cid:bill\">\r\n--b--x--\r\n").as_bytes(),
    );
}

#[test]
fn forward_cannot_let_an_epilogue_pdf_be_extracted() {
    assert_unreadable_without_storing(
        b"Content-Type: multipart/mixed; boundary=b--x\r\n\r\n--b--x\r\nContent-Type: message/rfc822\r\n\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\nforward\r\n--b--x--\r\n--b--x\r\nContent-Type: application/pdf\r\n\r\n%PDF-epilogue\r\n--b--x--\r\n",
    );
}

#[test]
fn nested_multipart_cannot_take_an_outer_close() {
    assert_unreadable_without_storing(
        b"Content-Type: multipart/mixed; boundary=b--x\r\n\r\n--b--x\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\nnested\r\n--b--x--\r\n--b--x\r\nContent-Type: application/pdf\r\n\r\n%PDF-epilogue\r\n--b--x--\r\n",
    );
}

#[test]
fn empty_parts_do_not_make_a_pdf_unreadable() {
    for (raw, position) in [
        (
            b"Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\n--b\r\nContent-Type: application/pdf\r\n\r\n%PDF-data\r\n--b--\r\n".as_slice(),
            2,
        ),
        (
            b"Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: application/pdf\r\n\r\n%PDF-data\r\n--b\r\n--b--\r\n",
            1,
        ),
    ] {
        assert_eq!(
            eligible(raw),
            [(
                position,
                DocumentType::Pdf,
                None,
                Cow::Borrowed(b"%PDF-data".as_slice())
            )]
        );
    }
}

#[test]
fn legal_closing_lines_keep_exact_pdf_bytes_and_position() {
    let prefix = b"Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: application/pdf\r\n\r\n%PDF-data\r\n";
    for close in [
        b"--b-- \t\r\n".as_slice(),
        b"--b--",
        b"--b--\r\nEpilogue\r\n",
        b"--b--\r\n--b--\r\n",
    ] {
        let mut raw = prefix.to_vec();
        raw.extend(close);
        assert_eq!(
            eligible(&raw),
            [(
                1,
                DocumentType::Pdf,
                None,
                Cow::Borrowed(b"%PDF-data".as_slice())
            )]
        );
    }

    assert_eq!(
        eligible(b"Content-Type: multipart/mixed; boundary=b\n\n--b\nContent-Type: application/pdf\n\n%PDF-data\n--b--\n"),
        [(1, DocumentType::Pdf, None, Cow::Borrowed(b"%PDF-data".as_slice()))]
    );
}

#[test]
fn nested_multipart_can_extend_the_outer_boundary_name() {
    let raw = b"Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: multipart/mixed; boundary=bc\r\n\r\n--bc\r\nContent-Type: application/pdf\r\n\r\n%PDF-data\r\n--bc--\r\n--b--\r\n";
    assert_eq!(
        eligible(raw),
        [(
            2,
            DocumentType::Pdf,
            None,
            Cow::Borrowed(b"%PDF-data".as_slice())
        )]
    );
}

#[test]
fn multipart_in_a_well_formed_forward_is_unreadable_beside_a_pdf() {
    assert_unreadable_without_storing(
        b"Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: message/rfc822\r\n\r\nContent-Type: multipart/mixed; boundary=c\r\n\r\n--c\r\nContent-Type: application/pdf\r\n\r\n%PDF-enclosed\r\n--c--\r\n--b\r\nContent-Type: application/pdf\r\n\r\n%PDF-sibling\r\n--b--\r\n",
    );
}

#[test]
fn attached_email_declaring_multipart_without_a_boundary_is_unreadable() {
    assert_unreadable_without_storing(
        b"Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: message/rfc822\r\n\r\nContent-Type: multipart/mixed\r\n\r\ntext\r\n--b\r\nContent-Type: application/pdf\r\n\r\n%PDF-sibling\r\n--b--\r\n",
    );
}

#[test]
fn multipart_two_attached_emails_deep_is_unreadable() {
    assert_unreadable_without_storing(
        b"Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: message/rfc822\r\n\r\nContent-Type: message/rfc822\r\n\r\nContent-Type: Multipart/Mixed; boundary=c\r\n\r\n--c\r\nContent-Type: application/pdf\r\n\r\n%PDF-enclosed\r\n--c--\r\n--b\r\nContent-Type: application/pdf\r\n\r\n%PDF-sibling\r\n--b--\r\n",
    );
}

#[test]
fn partial_mime_and_parser_limits_are_unreadable() {
    let reader = MimeEmail::default();
    for raw in [b"just a body".as_slice(), b"Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: application/pdf\r\n\r\n%PDF-incomplete", b"Content-Type: multipart/mixed; boundary=b\r\n\r\nno delimiter"] {
        assert!(reader.parts(raw).is_err());
    }
    let mut too_many = b"Content-Type: multipart/mixed; boundary=b\r\n\r\n".to_vec();
    for _ in 0..10_001 {
        too_many.extend(b"--b\r\nContent-Type: application/pdf\r\n\r\na\r\n");
    }
    too_many.extend(b"--b--\r\n");
    assert!(reader.parts(&too_many).is_err());
    let mut deep = Vec::new();
    for index in 0..65 {
        deep.extend(
            format!("Content-Type: multipart/mixed; boundary=b{index}\r\n\r\n--b{index}\r\n")
                .bytes(),
        );
    }
    deep.extend(b"Content-Type: application/pdf\r\n\r\na\r\n");
    for index in (0..65).rev() {
        deep.extend(format!("--b{index}--\r\n").bytes());
    }
    assert!(reader.parts(&deep).is_err());
}

#[test]
fn a_parser_limit_inside_an_unencoded_forward_is_unreadable() {
    let mut attached = b"Content-Type: multipart/mixed; boundary=outer\r\n\r\n--outer\r\nContent-Type: application/pdf\r\n\r\n%PDF-valid\r\n--outer\r\n".to_vec();
    for _ in 0..65 {
        attached.extend(b"Content-Type: message/rfc822\r\n\r\n");
    }
    attached.extend(b"Subject: enclosed\r\n\r\ntext\r\n--outer--\r\n");
    assert_unreadable_without_storing(&attached);
}

#[test]
fn the_header_limit_is_unreadable_even_after_a_valid_field() {
    let mut header_limit = b"Content-Type: application/pdf\r\nSubject: ".to_vec();
    header_limit.extend(vec![b'x'; 1 << 20]);
    header_limit.extend(b"\r\n\r\n%PDF-data");
    assert!(matches!(
        MimeEmail::default().parts(&header_limit),
        Err(UnreadableEmail)
    ));
}

#[test]
fn a_pdf_without_a_header_body_separator_is_unreadable_beside_a_valid_pdf() {
    let raw = b"Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: application/pdf\r\n\r\n%PDF-valid\r\n--b\r\nContent-Type: application/pdf\r\n--b--\r\n";
    assert!(matches!(
        MimeEmail::default().parts(raw),
        Err(UnreadableEmail)
    ));
}

#[test]
fn truncating_a_fixture_does_not_panic_or_yield_a_partial_document() {
    let raw = fixture("01-de-pdf-invoice.eml");
    let closing = raw
        .windows(b"--=_hex_01_1--".len())
        .rposition(|w| w == b"--=_hex_01_1--")
        .unwrap();
    let reader = MimeEmail::default();
    for index in (0..closing).step_by(113) {
        if let Ok(parts) = reader.parts(&raw[..index]) {
            assert!(
                parts
                    .iter()
                    .all(|part| part.declared_type != "application/pdf")
            );
        }
    }
}
