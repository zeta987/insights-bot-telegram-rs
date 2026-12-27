//! Behavior is pinned to `media_document.go` and `media_document_test.go`.
//! Limits are repeated here as literals so a changed constant fails a test.

use std::cell::Cell;
use std::io::{self, Cursor, Read, Write};

use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use super::*;
use crate::services::media::MediaKind;

const MIB: usize = 1024 * 1024;
const PART_LIMIT: usize = 8 * MIB;
const TOTAL_LIMIT: usize = 24 * MIB;
const OUTPUT_LIMIT: usize = 12_000;

const DOCUMENT_PART: &str = "word/document.xml";
const WORD_OPEN: &str = concat!(
    r#"<?xml version="1.0" encoding="UTF-8"?>"#,
    r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>"#,
);
const WORD_CLOSE: &str = "</w:body></w:document>";

// ---------------------------------------------------------------------------
// Fixture builders
// ---------------------------------------------------------------------------

struct Part {
    name: String,
    body: Vec<u8>,
    padding: usize,
}

impl Part {
    fn new(name: impl Into<String>, body: impl AsRef<[u8]>) -> Self {
        Self {
            name: name.into(),
            body: body.as_ref().to_vec(),
            padding: 0,
        }
    }

    /// Pads the inflated part with trailing spaces up to exactly `total` bytes.
    fn padded_to(mut self, total: usize) -> Self {
        self.padding = total
            .checked_sub(self.body.len())
            .expect("fixture body exceeds its padded size");
        self
    }
}

/// Builds a deflated archive. Padding is streamed, never held in memory.
fn archive(parts: &[Part]) -> Vec<u8> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

    for part in parts {
        writer
            .start_file(part.name.as_str(), options)
            .expect("start fixture part");
        writer.write_all(&part.body).expect("write fixture part");
        io::copy(&mut io::repeat(b' ').take(part.padding as u64), &mut writer)
            .expect("pad fixture part");
    }

    writer.finish().expect("finish fixture").into_inner()
}

fn word(body: &str) -> String {
    format!("{WORD_OPEN}{body}{WORD_CLOSE}")
}

fn paragraph(text: &str) -> String {
    format!("<w:p><w:r><w:t>{text}</w:t></w:r></w:p>")
}

fn docx(document: impl AsRef<[u8]>) -> Vec<u8> {
    archive(&[Part::new(DOCUMENT_PART, document)])
}

fn docx_text(document: impl AsRef<[u8]>) -> String {
    extract_office_text(&docx(document), "notes.docx").expect("extract docx")
}

fn slide(text: &str) -> String {
    format!(
        concat!(
            r#"<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" "#,
            r#"xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">"#,
            "<a:p><a:r><a:t>{}</a:t></a:r></a:p></p:sld>",
        ),
        text
    )
}

fn slide_part(number: usize, text: &str) -> Part {
    Part::new(format!("ppt/slides/slide{number}.xml"), slide(text))
}

fn sheet(rows: &str) -> String {
    format!(
        concat!(
            r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">"#,
            "<sheetData>{}</sheetData></worksheet>",
        ),
        rows
    )
}

fn sheet_part(number: usize, rows: &str) -> Part {
    Part::new(format!("xl/worksheets/sheet{number}.xml"), sheet(rows))
}

fn shared_strings_part(items: &str) -> Part {
    Part::new(
        "xl/sharedStrings.xml",
        format!(
            concat!(
                r#"<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">"#,
                "{}</sst>",
            ),
            items
        ),
    )
}

fn xlsx_text(parts: &[Part]) -> String {
    extract_office_text(&archive(parts), "report.xlsx").expect("extract xlsx")
}

fn pptx_text(parts: &[Part]) -> String {
    extract_office_text(&archive(parts), "deck.pptx").expect("extract pptx")
}

// ---------------------------------------------------------------------------
// ZIP header tampering. Offsets follow the fixed ZIP record layouts.
// ---------------------------------------------------------------------------

fn u16_at(data: &[u8], at: usize) -> usize {
    usize::from(u16::from_le_bytes([data[at], data[at + 1]]))
}

fn u32_at(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]])
}

fn put_u32(data: &mut [u8], at: usize, value: u32) {
    data[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

/// Returns the offsets of the central and local headers of `name`.
fn headers(data: &[u8], name: &str) -> (usize, usize) {
    let end = data.len() - 22;
    assert_eq!(&data[end..end + 4], b"PK\x05\x06", "end record");

    let mut central = u32_at(data, end + 16) as usize;
    for _ in 0..u16_at(data, end + 10) {
        assert_eq!(&data[central..central + 4], b"PK\x01\x02", "central header");
        let name_length = u16_at(data, central + 28);
        if &data[central + 46..central + 46 + name_length] == name.as_bytes() {
            let local = u32_at(data, central + 42) as usize;
            assert_eq!(&data[local..local + 4], b"PK\x03\x04", "local header");
            return (central, local);
        }
        central += 46 + name_length + u16_at(data, central + 30) + u16_at(data, central + 32);
    }

    panic!("{name} is not in the fixture archive");
}

fn forge_inflated_size(data: &mut [u8], name: &str, size: u32) {
    let (central, local) = headers(data, name);
    assert!(
        u32_at(data, central + 24) > size,
        "the forged size is smaller"
    );
    put_u32(data, central + 24, size);
    put_u32(data, local + 22, size);
}

fn break_checksum(data: &mut [u8], name: &str) {
    let (central, local) = headers(data, name);
    // Never zero, because Go treats a zero CRC as absent.
    let wrong = (u32_at(data, central + 16) ^ 1).max(2);
    put_u32(data, central + 16, wrong);
    put_u32(data, local + 14, wrong);
}

/// Makes the first deflate block use the reserved block type.
fn break_deflate(data: &mut [u8], name: &str) {
    let (_, local) = headers(data, name);
    let start = local + 30 + u16_at(data, local + 26) + u16_at(data, local + 28);
    data[start] = 0x07;
}

// ---------------------------------------------------------------------------
// document_kind_and_handling
// ---------------------------------------------------------------------------

#[test]
fn kind_and_handling_matches_the_go_table() {
    use DocumentHandling::{File, OfficeText, Text};

    let document = |handling| Some((MediaKind::Document, handling));
    let cases = [
        // Cases of the Go test.
        (
            "report.xlsx",
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            document(OfficeText),
        ),
        ("paper.PDF", "application/pdf", document(File)),
        ("photo.png", "image/png", Some((MediaKind::Photo, File))),
        ("clip.mp4", "video/mp4", Some((MediaKind::Video, File))),
        ("song.mp3", "audio/mpeg", Some((MediaKind::Audio, File))),
        ("main.go", "application/octet-stream", document(Text)),
        ("README", "text/plain", document(Text)),
        ("archive.zip", "application/zip", None),
        ("photo.heic", "image/heic", None),
        // The branch order decides when the name and MIME type disagree.
        ("report.docx", "application/pdf", document(OfficeText)),
        ("report.pptx", "image/png", document(OfficeText)),
        ("main.go", "application/pdf", document(File)),
        ("paper.pdf", "image/png", document(File)),
        ("paper.pdf", "text/plain", document(File)),
        ("clip.mp4", "image/png", Some((MediaKind::Photo, File))),
        ("photo.png", "video/mp4", Some((MediaKind::Video, File))),
        ("photo.png", "text/plain", document(Text)),
        ("notes.md", "image/png", document(Text)),
        ("module.ts", "video/mp2t", document(Text)),
        // Media needs both a matching MIME class and a supported extension.
        ("photo.png", "application/octet-stream", None),
        ("photo.png", "", None),
        ("photo", "image/png", None),
        ("icon.svg", "image/svg+xml", None),
        ("clip.mkv", "video/x-matroska", None),
        ("song.flac", "audio/flac", None),
        ("sticker.tgs", "application/x-tgsticker", None),
        // Matching ignores case. Only the PDF type is compared in full.
        ("PHOTO.JPG", "IMAGE/JPEG", Some((MediaKind::Photo, File))),
        ("NOTES.TXT", "", document(Text)),
        ("DECK.PPTX", "", document(OfficeText)),
        ("paper", "Application/PDF", document(File)),
        ("paper", "application/pdf; version=1.7", None),
        ("page", "Text/HTML; charset=utf-8", document(Text)),
        // Go's path.Ext starts at the last dot of the last path element.
        (".docx", "", document(OfficeText)),
        (".txt", "", document(Text)),
        ("backup.docx.zip", "", None),
        ("folder.txt/README", "", None),
        ("trailing.", "", None),
        ("", "", None),
    ];

    for (name, mime, expected) in cases {
        assert_eq!(
            document_kind_and_handling(name, mime),
            expected,
            "name {name:?}, MIME type {mime:?}"
        );
    }
}

#[test]
fn every_listed_extension_is_classified() {
    let text = [
        "txt", "md", "markdown", "csv", "tsv", "json", "xml", "yaml", "yml", "toml", "ini", "log",
        "html", "htm", "css", "js", "ts", "tsx", "jsx", "go", "py", "java", "kt", "c", "h", "cpp",
        "cs", "rs", "rb", "php", "swift", "sh", "ps1", "sql", "lua", "srt", "vtt",
    ];
    for extension in text {
        assert_eq!(
            document_kind_and_handling(&format!("file.{extension}"), "application/octet-stream"),
            Some((MediaKind::Document, DocumentHandling::Text)),
            "{extension}"
        );
    }

    for extension in ["docx", "xlsx", "pptx"] {
        assert_eq!(
            document_kind_and_handling(&format!("file.{extension}"), ""),
            Some((MediaKind::Document, DocumentHandling::OfficeText)),
            "{extension}"
        );
    }

    let media = [
        ("image/x", "jpg jpeg png webp gif", MediaKind::Photo),
        ("audio/x", "oga ogg opus mp3 m4a wav", MediaKind::Audio),
        ("video/x", "mp4 mov webm", MediaKind::Video),
    ];
    for (mime, extensions, kind) in media {
        for extension in extensions.split(' ') {
            let actual = document_kind_and_handling(&format!("file.{extension}"), mime);
            let (actual_kind, handling) = actual.expect(extension);
            assert_eq!(actual_kind, kind, "{extension}");
            assert_eq!(handling, DocumentHandling::File, "{extension}");
        }
    }
}

// ---------------------------------------------------------------------------
// document_text
// ---------------------------------------------------------------------------

#[test]
fn document_text_strips_one_bom_and_trims() {
    let cases: [(&[u8], &str); 5] = [
        (b"\xef\xbb\xbf  hello  ", "hello"),
        ("店名\r\n\t營收\n".as_bytes(), "店名\r\n\t營收"),
        ("\u{a0}\u{3000}text\u{85}".as_bytes(), "text"),
        // Only one leading mark is removed, and it is not whitespace.
        ("\u{feff}\u{feff}twice".as_bytes(), "\u{feff}twice"),
        (" \u{feff}late".as_bytes(), "\u{feff}late"),
    ];

    for (data, expected) in cases {
        assert_eq!(document_text(data).expect("valid text"), expected);
    }
}

#[test]
fn document_text_rejects_binary_and_empty_data() {
    let cases: [&[u8]; 9] = [
        b"PK\x03\x04\x00\xff",
        b"valid prefix \xff",
        b"truncated \xe5\xba",
        b"surrogate \xed\xa0\x80",
        // UTF-8 permits NUL, but the reference treats it as binary.
        b"before\0after",
        b"\xef\xbb\xbftext\0",
        b"",
        b" \r\n\t ",
        b"\xef\xbb\xbf \n",
    ];

    for data in cases {
        assert!(document_text(data).is_err(), "accepted {data:?}");
    }
}

// ---------------------------------------------------------------------------
// read_zip_part
// ---------------------------------------------------------------------------

/// Never ends, and records how many bytes were taken from it.
struct EndlessReader<'a> {
    consumed: &'a Cell<usize>,
}

impl Read for EndlessReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        buffer.fill(b'a');
        self.consumed.set(self.consumed.get() + buffer.len());
        Ok(buffer.len())
    }
}

struct FailingReader;

impl Read for FailingReader {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Err(io::Error::other("fixture read failure"))
    }
}

#[test]
fn read_zip_part_charges_the_budget() {
    let part = [b'a'; 1000];

    let mut small = 500;
    assert!(read_zip_part(&part[..], &mut small).is_err());

    let mut budget = 2000;
    assert_eq!(read_zip_part(&part[..], &mut budget).expect("fits"), part);
    assert_eq!(budget, 1000);

    // A part may use the remaining budget exactly.
    assert_eq!(read_zip_part(&part[..], &mut budget).expect("fits"), part);
    assert_eq!(budget, 0);
}

#[test]
fn read_zip_part_without_budget_does_not_read() {
    let consumed = Cell::new(0);
    let mut budget = 0;

    let reader = EndlessReader {
        consumed: &consumed,
    };
    assert!(read_zip_part(reader, &mut budget).is_err());
    assert_eq!(consumed.get(), 0);

    // Even an empty part is refused once nothing is left.
    assert!(read_zip_part(io::empty(), &mut budget).is_err());
    assert_eq!(budget, 0);
}

#[test]
fn read_zip_part_stops_one_byte_past_the_limit() {
    for (budget, limit) in [(500, 500), (TOTAL_LIMIT, PART_LIMIT)] {
        let consumed = Cell::new(0);
        let mut remaining = budget;

        let reader = EndlessReader {
            consumed: &consumed,
        };
        assert!(read_zip_part(reader, &mut remaining).is_err());
        assert!(
            consumed.get() <= limit + 1,
            "read {} bytes with a limit of {limit}",
            consumed.get()
        );
        assert!(remaining <= budget, "a failed read cannot add budget");
    }
}

#[test]
fn read_zip_part_enforces_part_and_total_limits() {
    let mut budget = TOTAL_LIMIT;
    let oversized = io::repeat(b'a').take(PART_LIMIT as u64 + 1);
    assert!(read_zip_part(oversized, &mut budget).is_err());

    let mut budget = TOTAL_LIMIT;
    for remaining in [16 * MIB, 8 * MIB, 0] {
        let exact = io::repeat(b'a').take(PART_LIMIT as u64);
        let length = read_zip_part(exact, &mut budget)
            .expect("exact limit fits")
            .len();
        assert_eq!(length, PART_LIMIT);
        assert_eq!(budget, remaining);
    }
    assert!(read_zip_part(&b"a"[..], &mut budget).is_err());
}

#[test]
fn read_zip_part_returns_reader_errors() {
    let mut budget = 1000;
    let reader = (&b"partial"[..]).chain(FailingReader);
    assert!(read_zip_part(reader, &mut budget).is_err());
}

// ---------------------------------------------------------------------------
// DOCX
// ---------------------------------------------------------------------------

#[test]
fn docx_reads_paragraphs() {
    let document = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>
  <w:p><w:r><w:t>第一段</w:t></w:r><w:r><w:t xml:space="preserve"> 繼續</w:t></w:r></w:p>
  <w:p><w:r><w:t>Second paragraph</w:t></w:r></w:p>
</w:body></w:document>"#;

    assert_eq!(docx_text(document), "第一段 繼續\nSecond paragraph");
}

#[test]
fn docx_decodes_character_data() {
    let cases = [
        (
            "a &amp; b &lt;c&gt; &quot;d&quot; &apos;e&apos;",
            "a & b <c> \"d\" 'e'",
        ),
        ("&#x71DF;&#25910;", "營收"),
        ("a<![CDATA[ <raw> &amp; ]]>b", "a <raw> &amp; b"),
        ("a<!-- hidden -->b<?skip me?>c", "abc"),
        ("a\r\nb\rc", "a\nb\nc"),
        // Any nested element ends the text run in the reference.
        ("a<w:x/>b", "a"),
    ];

    for (source, expected) in cases {
        let actual = docx_text(word(&paragraph(source)));
        assert_eq!(actual, expected, "{source:?}");
    }
}

#[test]
fn docx_matches_local_names_and_ignores_other_text() {
    let document = concat!(
        r#"<x:document xmlns:x="urn:other"><x:p>stray"#,
        "<x:instrText>field</x:instrText><x:t>a</x:t><x:tab/>stray<x:t>b</x:t></x:p>",
        "<x:p/><x:p><x:t/>stray<x:t>c</x:t></x:p></x:document>",
    );

    // The self-closing paragraph contributes its own line break.
    assert_eq!(docx_text(document), "ab\n\nc");
}

#[test]
fn docx_keeps_text_before_malformed_xml() {
    let cases: [(&str, &[u8], &str); 7] = [
        (
            "mismatched end tag",
            b"<w:p><w:r><w:t>two</w:r><w:p><w:t>lost</w:t></w:p>",
            "kept\ntwo",
        ),
        ("end of file in text", b"<w:p><w:r><w:t>two", "kept\ntwo"),
        (
            "end of file in a tag",
            b"<w:p><w:r><w:t>two</w:t></w:r></w:p><w:p",
            "kept\ntwo",
        ),
        // The decoder rejects the whole run, including its valid start.
        (
            "unknown entity",
            b"<w:p><w:t>lost &bogus; lost</w:t></w:p><w:p><w:t>lost</w:t></w:p>",
            "kept",
        ),
        (
            "NUL character reference",
            b"<w:p><w:t>lost &#0; lost</w:t></w:p>",
            "kept",
        ),
        (
            "invalid UTF-8",
            b"<w:p><w:t>lost \xff lost</w:t></w:p>",
            "kept",
        ),
        ("unterminated CDATA", b"<w:p><w:t><![CDATA[lost", "kept"),
    ];

    for (label, tail, expected) in cases {
        let mut document = format!("{WORD_OPEN}{}", paragraph("kept")).into_bytes();
        document.extend_from_slice(tail);
        assert_eq!(docx_text(document), expected, "{label}");
    }
}

#[test]
fn docx_without_a_usable_main_part_is_an_error() {
    let mut corrupt = docx(word(&paragraph("text")));
    break_deflate(&mut corrupt, DOCUMENT_PART);
    let mut wrong_checksum = docx(word(&paragraph("text")));
    break_checksum(&mut wrong_checksum, DOCUMENT_PART);

    let cases = [
        (
            "missing part",
            archive(&[Part::new("word/header1.xml", word(&paragraph("text")))]),
        ),
        (
            "name in another case",
            archive(&[Part::new("Word/Document.xml", word(&paragraph("text")))]),
        ),
        ("corrupt deflate stream", corrupt),
        ("wrong checksum", wrong_checksum),
        ("no text", docx(word("<w:p/>"))),
        ("blank text", docx(word(&paragraph(" \t ")))),
        ("not XML", docx("plain text")),
        ("empty part", docx("")),
    ];

    for (label, data) in cases {
        assert!(extract_office_text(&data, "notes.docx").is_err(), "{label}");
    }
}

#[test]
fn docx_main_part_is_limited_to_eight_mebibytes() {
    let document =
        |size| archive(&[Part::new(DOCUMENT_PART, word(&paragraph("text"))).padded_to(size)]);

    assert_eq!(
        extract_office_text(&document(PART_LIMIT), "notes.docx").expect("exact limit fits"),
        "text"
    );
    assert!(extract_office_text(&document(PART_LIMIT + 1), "notes.docx").is_err());
}

// ---------------------------------------------------------------------------
// Archive handling shared by all formats
// ---------------------------------------------------------------------------

#[test]
fn office_text_rejects_non_zip_data_and_other_extensions() {
    assert!(extract_office_text(b"plain text", "fake.docx").is_err());
    assert!(extract_office_text(b"", "fake.docx").is_err());

    let data = docx(word(&paragraph("text")));
    for name in ["notes.zip", "notes.doc", "notes", "notes.docx/file", ""] {
        assert!(extract_office_text(&data, name).is_err(), "{name:?}");
    }
    for name in ["NOTES.DOCX", ".docx", "old.xlsx.docx"] {
        assert_eq!(
            extract_office_text(&data, name).expect("supported name"),
            "text",
            "{name:?}"
        );
    }

    // The extension selects the format, not the archive content.
    assert!(extract_office_text(&data, "notes.xlsx").is_err());
    assert!(extract_office_text(&data, "notes.pptx").is_err());
}

#[test]
fn forged_inflated_size_neither_truncates_nor_lifts_the_limit() {
    let mut small = docx(word(&paragraph("complete text")));
    forge_inflated_size(&mut small, DOCUMENT_PART, 1);
    // Rejecting the inconsistent header is fine; returning partial text is not.
    if let Ok(text) = extract_office_text(&small, "notes.docx") {
        assert_eq!(text, "complete text");
    }

    let oversized = Part::new("ppt/slides/slide2.xml", slide("oversized"));
    let mut deck = archive(&[
        slide_part(1, "first"),
        oversized.padded_to(PART_LIMIT + 1),
        slide_part(3, "after"),
    ]);
    forge_inflated_size(&mut deck, "ppt/slides/slide2.xml", 1);
    assert_eq!(
        extract_office_text(&deck, "deck.pptx").expect("the first slide is usable"),
        "Slide 1:\nfirst"
    );
}

#[test]
fn output_is_cut_to_twelve_thousand_scalars_before_trimming() {
    let cases = [
        ("營".repeat(OUTPUT_LIMIT), "營".repeat(OUTPUT_LIMIT)),
        ("營".repeat(OUTPUT_LIMIT + 1), "營".repeat(OUTPUT_LIMIT)),
        ("😀".repeat(OUTPUT_LIMIT + 1), "😀".repeat(OUTPUT_LIMIT)),
        // The last kept scalar is a space, which trimming then removes.
        (
            format!("{} tail", "a".repeat(OUTPUT_LIMIT - 1)),
            "a".repeat(OUTPUT_LIMIT - 1),
        ),
        // Leading whitespace uses up part of the limit.
        (
            format!("{}{}", " ".repeat(10), "a".repeat(OUTPUT_LIMIT)),
            "a".repeat(OUTPUT_LIMIT - 10),
        ),
    ];

    for (index, (source, expected)) in cases.into_iter().enumerate() {
        let actual = docx_text(word(&paragraph(&source)));
        assert_eq!(
            actual.chars().count(),
            expected.chars().count(),
            "case {index}"
        );
        assert!(actual == expected, "case {index} has different text");
    }

    // The slide heading counts toward the limit as well.
    let actual = pptx_text(&[slide_part(1, &"a".repeat(OUTPUT_LIMIT)), slide_part(2, "b")]);
    let heading = "Slide 1:\n";
    let expected = format!("{heading}{}", "a".repeat(OUTPUT_LIMIT - heading.len()));
    assert!(actual == expected, "slide text is cut at the wrong place");
}

// ---------------------------------------------------------------------------
// PPTX
// ---------------------------------------------------------------------------

#[test]
fn pptx_orders_slides_numerically() {
    let actual = pptx_text(&[
        // A number too large for an integer still sorts last.
        Part::new("ppt/slides/slide99999999999999999999.xml", slide("last")),
        slide_part(10, "十"),
        slide_part(2, "二"),
        slide_part(1, "一"),
        Part::new("ppt/slides/_rels/slide1.xml.rels", slide("relationship")),
        Part::new("ppt/slides/slide3.xml.bak", slide("backup")),
        Part::new("ppt/slideLayouts/slideLayout1.xml", slide("layout")),
        Part::new("ppt/notesSlides/notesSlide1.xml", slide("notes")),
    ]);

    // Headings number the position, not the file.
    assert_eq!(
        actual,
        "Slide 1:\n一\n\nSlide 2:\n二\n\nSlide 3:\n十\n\nSlide 4:\nlast"
    );
}

#[test]
fn pptx_reads_at_most_forty_slides() {
    let parts: Vec<Part> = (1..=42)
        .rev()
        .map(|number| slide_part(number, &format!("text {number}")))
        .collect();
    let expected: Vec<String> = (1..=40)
        .map(|number| format!("Slide {number}:\ntext {number}"))
        .collect();

    assert_eq!(pptx_text(&parts), expected.join("\n\n"));
}

#[test]
fn pptx_keeps_headings_of_slides_without_text() {
    let empty = |number: usize| Part::new(format!("ppt/slides/slide{number}.xml"), "<sld/>");

    assert_eq!(
        pptx_text(&[slide_part(1, "a"), empty(2), slide_part(3, "c")]),
        "Slide 1:\na\n\nSlide 2:\n\nSlide 3:\nc"
    );
    assert_eq!(pptx_text(&[empty(1)]), "Slide 1:");
}

#[test]
fn pptx_stops_at_an_unreadable_slide() {
    let mut deck = archive(&[
        slide_part(1, "first"),
        slide_part(2, "broken"),
        slide_part(3, "after"),
    ]);
    break_deflate(&mut deck, "ppt/slides/slide2.xml");
    assert_eq!(
        extract_office_text(&deck, "deck.pptx").expect("the first slide is usable"),
        "Slide 1:\nfirst"
    );

    let mut deck = archive(&[slide_part(1, "broken"), slide_part(2, "after")]);
    break_deflate(&mut deck, "ppt/slides/slide1.xml");
    assert!(extract_office_text(&deck, "deck.pptx").is_err());
}

#[test]
fn malformed_slides_still_use_up_the_total_limit() {
    let mut parts: Vec<Part> = (1..=4)
        .map(|number| {
            let body = format!("<sld><p><t>text {number}</t></p><p></wrong>");
            Part::new(format!("ppt/slides/slide{number}.xml"), body).padded_to(7 * MIB)
        })
        .collect();
    parts.push(slide_part(5, "after"));

    // Three slides use 21 MiB. The fourth does not fit in the remaining 3 MiB,
    // and nothing after it is read.
    assert_eq!(
        pptx_text(&parts),
        "Slide 1:\ntext 1\n\nSlide 2:\ntext 2\n\nSlide 3:\ntext 3"
    );
}

// ---------------------------------------------------------------------------
// XLSX
// ---------------------------------------------------------------------------

#[test]
fn xlsx_reads_shared_rich_inline_and_plain_cells() {
    let actual = xlsx_text(&[
        shared_strings_part("\n  <si><t>店名</t></si><si><r><t>營</t></r><r><t>收</t></r></si>\n"),
        sheet_part(
            1,
            concat!(
                "\n  ",
                r#"<row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="s"><v>1</v></c></row>"#,
                "\n  ",
                r#"<row r="2"><c r="A2"><v>120</v></c><c r="B2"><v>3.5</v></c>"#,
                r#"<c r="C2" t="inlineStr"><is><t>內聯</t></is></c></row>"#,
                r#"<row r="3"><c t="inlineStr"><is><r><t>a &amp; </t></r>"#,
                r#"<r><t><![CDATA[<b>]]></t></r></is></c>"#,
                r#"<c><f>SUM(A2:B2)</f><v>123.5</v></c><c t="b"><v>1</v></c></row>"#,
            ),
        ),
    ]);

    assert_eq!(
        actual,
        "Sheet 1:\n店名\t營收\n120\t3.5\t內聯\na & <b>\t123.5\t1"
    );
}

#[test]
fn xlsx_reads_three_sheets_of_eighty_non_empty_rows() {
    let rows = |sheet: usize| -> String {
        (1..=82)
            .map(|row| {
                format!(
                    concat!(
                        r#"<row/><row><c/><c t="s"><v>1</v></c></row>"#,
                        r#"<row><c t="s"><v>0</v></c>"#,
                        r#"<c t="inlineStr"><is><t>s{}</t></is></c><c><v>{}</v></c></row>"#,
                    ),
                    sheet, row
                )
            })
            .collect()
    };
    let actual = xlsx_text(&[
        sheet_part(11, &rows(11)),
        sheet_part(10, &rows(10)),
        sheet_part(2, &rows(2)),
        sheet_part(1, &rows(1)),
        // The second item is blank, so rows showing only it are skipped.
        shared_strings_part("<si><r><t>營</t></r><r><t>收</t></r></si><si><t> </t></si>"),
    ]);

    let expected: Vec<String> = [1, 2, 10]
        .into_iter()
        .enumerate()
        .map(|(index, sheet)| {
            let lines: Vec<String> = (1..=80)
                .map(|row| format!("營收\ts{sheet}\t{row}"))
                .collect();
            format!("Sheet {}:\n{}", index + 1, lines.join("\n"))
        })
        .collect();
    assert_eq!(actual, expected.join("\n\n"));
}

#[test]
fn xlsx_keeps_inner_blanks_and_drops_trailing_ones() {
    let actual = xlsx_text(&[sheet_part(
        1,
        concat!(
            "<row><c/><c><v> x </v></c><c/><c><v>y</v></c><c/><c/></row>",
            // Skipped cell references do not add columns.
            r#"<row><c r="A2"><v>a</v></c><c r="D2"><v>d</v></c></row>"#,
        ),
    )]);

    assert_eq!(actual, "Sheet 1:\n\tx\t\ty\na\td");
}

#[test]
fn xlsx_keeps_the_raw_value_of_unresolved_shared_strings() {
    let cells = |values: &[&str]| -> String {
        let cells: String = values
            .iter()
            .map(|value| format!(r#"<c t="s"><v>{value}</v></c>"#))
            .collect();
        format!("<row>{cells}</row>")
    };

    // The second item never ends, so only the first is available.
    let malformed = Part::new("xl/sharedStrings.xml", "<sst><si><t>ok</t></si><si><t>lost");
    assert_eq!(
        xlsx_text(&[
            malformed,
            sheet_part(1, &cells(&["0", "1", "-1", "x", "99999999999999999999"])),
        ]),
        "Sheet 1:\nok\t1\t-1\tx\t99999999999999999999"
    );

    assert_eq!(
        xlsx_text(&[sheet_part(1, &cells(&["0", "7"]))]),
        "Sheet 1:\n0\t7"
    );

    let mut corrupt = archive(&[
        shared_strings_part("<si><t>unreadable</t></si>"),
        sheet_part(1, &cells(&["0"])),
    ]);
    break_deflate(&mut corrupt, "xl/sharedStrings.xml");
    assert_eq!(
        extract_office_text(&corrupt, "report.xlsx").expect("the sheet is usable"),
        "Sheet 1:\n0"
    );
}

#[test]
fn xlsx_drops_the_unfinished_row_of_a_malformed_sheet() {
    let malformed = Part::new(
        "xl/worksheets/sheet1.xml",
        "<sheetData><row><c><v>kept</v></c></row><row><c><v>lost</v></c></wrong>",
    );

    assert_eq!(
        xlsx_text(&[malformed, sheet_part(2, "<row><c><v>next</v></c></row>")]),
        "Sheet 1:\nkept\n\nSheet 2:\nnext"
    );
}

#[test]
fn xlsx_stops_at_an_unreadable_sheet() {
    let row = |text: &str| format!("<row><c><v>{text}</v></c></row>");
    let mut data = archive(&[
        sheet_part(1, &row("first")),
        sheet_part(2, &row("broken")),
        sheet_part(3, &row("after")),
    ]);
    break_deflate(&mut data, "xl/worksheets/sheet2.xml");

    assert_eq!(
        extract_office_text(&data, "report.xlsx").expect("the first sheet is usable"),
        "Sheet 1:\nfirst"
    );
}

#[test]
fn xlsx_shared_strings_count_toward_the_total_limit() {
    let row = r#"<row><c t="s"><v>0</v></c></row>"#;

    // The first three parts use exactly 24 MiB, leaving nothing for sheet 3.
    assert_eq!(
        xlsx_text(&[
            shared_strings_part("<si><t>shared</t></si>").padded_to(PART_LIMIT),
            sheet_part(1, row).padded_to(PART_LIMIT),
            sheet_part(2, row).padded_to(PART_LIMIT),
            sheet_part(3, row),
        ]),
        "Sheet 1:\nshared\n\nSheet 2:\nshared"
    );
}

#[test]
fn xlsx_bounds_the_extraction_buffer_before_trimming_or_copying_the_result() {
    let shared = shared_strings_part(&format!("<si><t>{}</t></si>", "🐈".repeat(8_000)));
    let strings = SharedStrings::parse(&shared.body);
    let cells = r#"<c t="s"><v>0</v></c>"#.repeat(256);
    let xml = sheet(&format!("<row>{cells}</row>"));
    let mut output = BoundedText::new();
    sheet_text(xml.as_bytes(), &strings, &mut output);

    // Inspect the actual expansion buffer. A final truncated copy would hide
    // an allocation of almost 8 MiB for this single row.
    assert!(output.is_full());
    assert_eq!(output.text.chars().count(), OUTPUT_LIMIT);
    assert_eq!(output.text.chars().nth(8_000), Some('\t'));
    assert!(output.text.capacity() < MIB);
    output.push("another sheet");
    assert_eq!(output.text.chars().count(), OUTPUT_LIMIT);
}

#[test]
fn xlsx_limits_pending_cell_ranges_before_the_row_ends() {
    let mut row = Row::default();
    for _ in 0..=OUTPUT_LIMIT {
        row.push_cell(true, 0..1);
    }
    assert_eq!(row.cells.len(), OUTPUT_LIMIT);
}

#[test]
fn xlsx_reused_long_shared_strings_do_not_inflate_the_result() {
    // Expanding every reference would build about 15 MiB from a small archive.
    let long = "a".repeat(64 * 1024);
    let row = format!("<row>{}</row>", r#"<c t="s"><v>0</v></c>"#.repeat(3));
    let actual = xlsx_text(&[
        shared_strings_part(&format!("<si><t>{long}</t></si>")),
        sheet_part(1, &row.repeat(80)),
    ]);

    let heading = "Sheet 1:\n";
    let expected = format!("{heading}{}", "a".repeat(OUTPUT_LIMIT - heading.len()));
    assert!(actual == expected, "shared text is cut at the wrong place");
    assert!(
        actual.capacity() < MIB,
        "the result keeps {} bytes allocated",
        actual.capacity()
    );
}

#[test]
fn xlsx_trims_long_shared_strings_before_any_cut() {
    // The padding alone exceeds 12000 four-byte scalars.
    let padded = format!("{}tail", " ".repeat(50_000));

    assert_eq!(
        xlsx_text(&[
            shared_strings_part(&format!("<si><t>{padded}</t></si>")),
            sheet_part(1, r#"<row><c t="s"><v>0</v></c><c><v>next</v></c></row>"#),
        ]),
        "Sheet 1:\ntail\tnext"
    );
}
