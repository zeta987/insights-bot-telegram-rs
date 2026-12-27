//! Telegram attachment routing through the real queue and simulated model.

use super::*;
use std::io::{Cursor, Write};
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

// Binary transport fixtures. The visual and audio requests must preserve
// the supplied bytes. Codec playback is outside this middleware test.
const LOOP_MP4: &[u8] = b"\0\0\0\x18ftypisom\0\0\0\x01isommp42\0\0\0\x0cmdatLOOP";
const H264_MP4: &[u8] =
    b"\0\0\0\x18ftypisom\0\0\0\x01isomavc1\0\0\0\x10mdat\0\0\0\x04\x65\x88\x84\x21";
const OGG: &[u8] = b"OggS\0\x02\0\0\0\0\0\0\0\0\x01\0\0\0\0\0\0\0\0\0\0\0\x01\x13OpusHead\x01\x01\0\0\x80\xbb\0\0\0\0\0";
const PDF: &[u8] = b"%PDF-1.4\n1 0 obj\n<< /Title (Three blue lanterns) >>\nendobj\n%%EOF\n";

// Go TestMediaEnricherFallsBackOnThumbnailWhenModelRejectsVideo.
#[tokio::test]
async fn rejected_video_caches_the_provisional_thumbnail_for_thirty_minutes() {
    check_rejected_video(false).await;
}

// Go TestMediaEnricherKeepsRejectionWhenThumbnailIsUnreadable.
#[tokio::test]
async fn rejected_video_with_an_unreadable_thumbnail_keeps_the_placeholder_and_short_failure_ttl() {
    check_rejected_video(true).await;
}

async fn check_rejected_video(unreadable: bool) {
    use image::{DynamicImage, ImageFormat, Rgb, RgbImage};

    let runtime = Runtime::start(true).await;
    runtime.enable(A).await;
    // Go's fake source uses undecodable bytes. Supply a valid, large opaque
    // JPEG so the first still-frame request preserves the original bytes.
    let image = RgbImage::from_fn(320, 240, |x, y| Rgb([x as u8, y as u8, 0x60]));
    let mut jpeg = Cursor::new(Vec::new());
    DynamicImage::ImageRgb8(image)
        .write_to(&mut jpeg, ImageFormat::Jpeg)
        .unwrap();
    let jpeg = jpeg.into_inner();
    Mock::given(path(GET_FILE))
        .respond_with(|request: &Request| {
            let id = form_field(request, "file_id");
            ResponseTemplate::new(200).set_body_json(json!({
                "ok":true, "result":{"file_path":format!("frames/{id}")}
            }))
        })
        .expect(2)
        .mount(&runtime.server)
        .await;
    for (name, data) in [("laser.mp4", H264_MP4), ("frame.jpg", jpeg.as_slice())] {
        Mock::given(path(format!("/telegram/file/bottest-token/frames/{name}")))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(data.to_vec()))
            .expect(1)
            .mount(&runtime.server)
            .await;
    }
    Mock::given(path(MODEL))
        .respond_with(move |request: &Request| {
            let model = model_request(request);
            let uri = model["messages"][1]["content"][1]["image_url"]["url"].as_str().unwrap();
            if uri.starts_with("data:video/mp4;") {
                ResponseTemplate::new(400).set_body_json(json!({
                    "error":{"message":"video input is not supported","type":"invalid_request_error"}
                }))
            } else if unreadable {
                description("UNREADABLE")
            } else {
                description("貓咪追逐雷射光點")
            }
        })
        .mount(&runtime.server)
        .await;

    let video = json!({"video":{
        "file_id":"laser.mp4", "file_unique_id":"laser", "duration":12,
        "width":640, "height":480, "mime_type":"video/mp4",
        "thumbnail":{"file_id":"frame.jpg","file_unique_id":"frame","width":320,"height":240}
    }});
    record_message(runtime.ctx.for_update(), message(A, 1, video)).await;
    runtime.idle().await;

    let requests = runtime.server.received_requests().await.unwrap();
    let calls: Vec<_> = requests
        .iter()
        .filter(|r| r.url.path() == MODEL)
        .map(model_request)
        .collect();
    // A valid image gets an additional contrast-enhanced attempt only when
    // the original JPEG was unreadable. No checker is configured here.
    assert_eq!(calls.len(), if unreadable { 3 } else { 2 });
    assert_eq!(requests.len(), 4 + calls.len());
    for (index, body) in calls.iter().enumerate() {
        let content = &body["messages"][1]["content"];
        let (kind, mime) = [
            ("video", "video/mp4"),
            ("photo", "image/jpeg"),
            ("photo", "image/png"),
        ][index];
        assert_eq!(content[0]["text"], format!("Describe this {kind}."));
        let uri = content[1]["image_url"]["url"].as_str().unwrap();
        assert!(uri.starts_with(&format!("data:{mime};base64,")));
        if index == 1 {
            assert_eq!(
                uri,
                format!("data:image/jpeg;base64,{}", STANDARD.encode(&jpeg))
            );
        }
    }

    let (expected, cached) = if unreadable {
        ("[video 0:12]", "\0failed")
    } else {
        ("[video 0:12: 貓咪追逐雷射光點]", "貓咪追逐雷射光點")
    };
    // Check the TTL selected by the worker, independent of its constant.
    runtime.assert_cache(A, "video", "laser", cached, 30 * 60);
    let rows = runtime.rows(A).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].text, expected);
    assert_eq!(rows[0].updated_at, rows[0].created_at);
    runtime.shutdown().await;
}

fn tour_docx() -> Vec<u8> {
    let mut archive = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    archive.start_file("word/document.xml", options).unwrap();
    archive
        .write_all(
            br#"<?xml version="1.0" encoding="UTF-8"?>
        <w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
          <w:body>
            <w:p><w:r><w:t>Lighthouse tour at nine</w:t></w:r></w:p>
            <w:p><w:r><w:t>Three blue lanterns</w:t></w:r></w:p>
          </w:body>
        </w:document>"#,
        )
        .unwrap();
    archive.finish().unwrap().into_inner()
}

async fn check_attachment(
    field: &str,
    mut metadata: Value,
    name: &str,
    bytes: &[u8],
    kind: &str,
    marker: &str,
    answer: &str,
) {
    let runtime = Runtime::start(true).await;
    runtime.enable(A).await;
    let file_path = format!("attachments/{name}");
    let download = format!("/telegram/file/bottest-token/{file_path}");
    let file_id = format!("{field}-source");
    let unique_id = format!("{field}-key");
    metadata["file_id"] = json!(file_id);
    metadata["file_unique_id"] = json!(unique_id);
    metadata["file_size"] = json!(bytes.len());
    let mut fields = json!({(field):metadata,"caption":"harbor notes"});
    if field == "animation" {
        // Telegram includes a document for older clients. It must never win
        // the media selection or supply the cache identity.
        fields["document"] = json!({
            "file_id":"compat-file", "file_unique_id":"compat-key",
            "file_name":"compat.mp4", "mime_type":"video/mp4"
        });
    }
    Mock::given(path(GET_FILE))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok":true,"result":{"file_path":file_path,"file_size":bytes.len()}
        })))
        .expect(1)
        .mount(&runtime.server)
        .await;
    Mock::given(path(download.clone()))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(bytes.to_vec(), "application/octet-stream"),
        )
        .expect(1)
        .mount(&runtime.server)
        .await;
    Mock::given(path(MODEL))
        .respond_with(description(answer))
        .expect(1)
        .mount(&runtime.server)
        .await;

    record_message(runtime.ctx.for_update(), message(A, 23, fields)).await;
    runtime.idle().await;
    let requests = runtime.server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 3, "{name}");
    assert_eq!(requests[0].url.path(), GET_FILE);
    assert_eq!(form_field(&requests[0], "file_id"), file_id);
    assert_eq!(requests[1].method.to_string(), "GET");
    assert_eq!(requests[1].url.path(), download);
    assert_eq!(requests[2].url.path(), MODEL);
    let model = model_request(&requests[2]);
    assert_eq!(model["model"], "visual");
    assert_eq!(model["stream"], true);
    let parts = model["messages"][1]["content"].as_array().unwrap();
    assert_eq!(parts.len(), 2);
    let hint = if matches!(field, "audio" | "document") {
        format!(" Context: File name: {name}")
    } else {
        String::new()
    };
    assert_eq!(parts[0]["text"], format!("Describe this {kind}.{hint}"));
    if name.ends_with(".docx") {
        assert_eq!(
            parts[1],
            json!({
                "type":"text","text":"File content:\nLighthouse tour at nine\nThree blue lanterns"
            })
        );
    } else {
        let data = parts[1]["image_url"]["url"].as_str().unwrap();
        assert_eq!(parts[1]["type"], "image_url");
        if name.ends_with(".webp") {
            // The tiny transparent square is flattened and enlarged for the model.
            let png = STANDARD
                .decode(data.strip_prefix("data:image/png;base64,").unwrap())
                .unwrap();
            assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        } else {
            let mime = match kind {
                "animation" | "photo" if name.ends_with(".gif") => "image/gif",
                "animation" | "video" => "video/mp4",
                "voice" | "audio" => "audio/ogg",
                "document" => "application/pdf",
                _ => panic!("unexpected attachment kind {kind}"),
            };
            assert_eq!(
                data,
                format!("data:{mime};base64,{}", STANDARD.encode(bytes))
            );
        }
    }
    let rows = runtime.rows(A).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].message_id, 23);
    assert_eq!(rows[0].chatted_at, 1_710_000_023_000);
    assert_eq!(rows[0].updated_at, rows[0].created_at);
    assert_eq!(rows[0].text, format!("[{marker}: {answer}] harbor notes"));
    let days = if field == "animation" { 180 } else { 14 };
    runtime.assert_cache(A, field, &unique_id, answer, days * 86_400);
    assert!(
        runtime
            .store
            .raw_string(&media_key(A, "document", "compat-key"))
            .is_none()
    );
    runtime.shutdown().await;
}

#[tokio::test]
async fn telegram_animation_beats_its_compatibility_document_and_uses_the_long_ttl() {
    check_attachment(
        "animation",
        json!({"duration":3,"width":160,"height":120,"mime_type":"video/mp4"}),
        "lanterns.mp4",
        LOOP_MP4,
        "animation",
        "GIF",
        "Three blue lanterns flash",
    )
    .await;
}

#[tokio::test]
async fn opaque_offset_gif_reaches_the_model_intact_as_animation_and_document() {
    // Go decodes the opaque first frame at its own bounds. Treating the
    // uncovered canvas as transparency would replace both frames with a PNG.
    let mut encoder = gif::Encoder::new(Vec::new(), 400, 300, &[255, 0, 0, 0, 0, 255]).unwrap();
    for (left, top, width, height, color) in [(20, 10, 300, 260, 1), (0, 0, 400, 300, 0)] {
        let frame = gif::Frame {
            left,
            top,
            width,
            height,
            delay: 50,
            buffer: vec![color; usize::from(width) * usize::from(height)].into(),
            ..Default::default()
        };
        encoder.write_frame(&frame).unwrap();
    }
    let bytes = encoder.into_inner().unwrap();
    let thumbnail =
        json!({"file_id":"still.jpg","file_unique_id":"still","width":160,"height":120});
    check_attachment(
        "animation",
        json!({"duration":1,"width":400,"height":300,"mime_type":"image/gif","thumbnail":thumbnail}),
        "signal.gif",
        &bytes,
        "animation",
        "GIF",
        "Blue changes to red",
    )
    .await;
    check_attachment(
        "document",
        json!({"file_name":"signal.gif","mime_type":"image/gif","thumbnail":thumbnail}),
        "signal.gif",
        &bytes,
        "photo",
        &format!("file signal.gif {} B", bytes.len()),
        "Blue changes to red",
    )
    .await;
}

#[tokio::test]
async fn short_h264_video_keeps_its_duration_and_mp4_payload() {
    check_attachment(
        "video",
        json!({"duration":9,"width":320,"height":240,"mime_type":"video/mp4"}),
        "tour.mp4",
        H264_MP4,
        "video",
        "video 0:09",
        "A lighthouse by the harbor",
    )
    .await;
}

#[tokio::test]
async fn native_voice_uses_the_oga_file_and_voice_prompt() {
    check_attachment(
        "voice",
        json!({"duration":72,"mime_type":"audio/ogg"}),
        "guide.oga",
        OGG,
        "voice",
        "voice 1:12",
        "Lighthouse tour at nine",
    )
    .await;
}

#[tokio::test]
async fn ogg_uploaded_as_audio_retains_performer_title_and_file_hint() {
    check_attachment(
        "audio",
        json!({"duration":72,"mime_type":"audio/ogg","performer":"Guide","title":"Tour","file_name":"guide.ogg"}),
        "guide.ogg", OGG, "audio", "audio Guide - Tour 1:12", "A guide describes the harbor",
    ).await;
}

#[tokio::test]
async fn pdf_is_sent_in_full_as_a_binary_document() {
    check_attachment(
        "document",
        json!({"file_name":"map.pdf","mime_type":"application/pdf"}),
        "map.pdf",
        PDF,
        "document",
        &format!("file map.pdf {} B", PDF.len()),
        "Three blue lanterns",
    )
    .await;
}

#[tokio::test]
async fn docx_is_extracted_before_the_model_request() {
    let docx = tour_docx();
    check_attachment(
        "document",
        json!({"file_name":"tour.docx","mime_type":"application/vnd.openxmlformats-officedocument.wordprocessingml.document"}),
        "tour.docx", &docx, "document", &format!("file tour.docx {} B", docx.len()), "The tour starts at nine",
    ).await;
}

#[tokio::test]
async fn webp_uploaded_as_document_uses_the_photo_model_and_document_cache() {
    let webp = STANDARD.decode(SQUARE).unwrap();
    check_attachment(
        "document",
        json!({"file_name":"square.webp","mime_type":"image/webp"}),
        "square.webp",
        &webp,
        "photo",
        &format!("file square.webp {} B", webp.len()),
        "A black square",
    )
    .await;
}

#[tokio::test]
async fn document_one_byte_above_twenty_mib_keeps_only_the_file_marker() {
    let runtime = Runtime::start(true).await;
    runtime.enable(A).await;
    let fields = json!({"document":{
        "file_id":"oversized-file","file_unique_id":"oversized-key","file_name":"large.pdf",
        "mime_type":"application/pdf","file_size":(20_u64 << 20) + 1
    }});
    record_message(runtime.ctx.for_update(), message(A, 24, fields)).await;
    runtime.idle().await;
    let rows = runtime.rows(A).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].text, "[file large.pdf 20.0 MB]");
    assert_eq!(rows[0].chatted_at, 1_710_000_024_000);
    assert_eq!(rows[0].created_at, rows[0].updated_at);
    assert!(
        runtime
            .store
            .raw_string(&media_key(A, "document", "oversized-key"))
            .is_none()
    );
    assert!(runtime.server.received_requests().await.unwrap().is_empty());
    runtime.shutdown().await;
}
