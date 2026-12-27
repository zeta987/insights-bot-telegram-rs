//! Go 91184ab media.go, exercised through Telegram's actual message decoder.

use serde_json::{Value, json};
use teloxide::types::Message;

use super::super::{MediaKind, document::DocumentHandling};
use super::{MediaAttachment, MediaPart};
use crate::config::MediaConfig;

const LIMIT: u64 = 10 << 20;
const SHORT: u64 = 14 * 86_400;
const LONG: u64 = 180 * 86_400;

fn config() -> MediaConfig {
    MediaConfig {
        enabled: true,
        model: "synthetic".into(),
        backups: Vec::new(),
        max_file_bytes: LIMIT,
        max_voice_seconds: 300,
        max_video_seconds: 180,
        language: "English".into(),
    }
}

fn message(mut fields: Value) -> Message {
    fields["message_id"] = json!(10);
    fields["date"] = json!(1_763_251_200);
    fields["chat"] = json!({"id": -100123, "type": "supergroup", "title": "media test"});
    fields["from"] = json!({"id": 42, "is_bot": false, "first_name": "Tester"});
    serde_json::from_value::<Message>(fields).expect("synthetic Telegram message")
}

fn part(fields: Value, marker: &str) -> MediaPart {
    let attachment = MediaAttachment::from_message(&message(fields)).expect("media attachment");
    let part = attachment.part(&config());
    assert_eq!(part.marker, marker);
    assert_eq!(part.render(""), format!("[{marker}]"));
    assert_eq!(part.render("描述"), format!("[{marker}: 描述]"));
    part
}

fn thumb() -> Value {
    json!({"file_id":"thumb-file","file_unique_id":"thumb-unique","width":128,"height":128,"file_size":4000})
}

#[test]
fn unrelated_message_kinds_and_empty_photo_lists_have_no_attachment() {
    for fields in [
        json!({"text":"plain"}),
        json!({"photo":[]}),
        json!({"location":{"latitude":25.0,"longitude":121.0}}),
    ] {
        assert!(MediaAttachment::from_message(&message(fields)).is_none());
    }
}

fn photo(id: &str, width: u32, height: u32, bytes: u64) -> Value {
    json!({"file_id":id,"file_unique_id":format!("unique-{id}"),
        "width":width,"height":height,"file_size":bytes})
}

#[test]
fn photo_picks_first_largest_eligible_area_and_never_includes_caption_in_marker() {
    let media = part(
        json!({
            "photo":[
                photo("too-wide", 1281, 1280, 1),
                photo("small", 90, 90, 512),
                photo("largest", 1280, 960, LIMIT),
                photo("tied", 960, 1280, 512),
                photo("too-tall", 1280, 1281, 1),
                photo("too-heavy", 1280, 1280, LIMIT + 1),
                photo("narrow", 1280, 400, 2)
            ],
            "caption":"看這個"
        }),
        "photo",
    );
    assert_eq!(
        media.render("一隻橘貓趴在鍵盤上"),
        "[photo: 一隻橘貓趴在鍵盤上]"
    );
    let source = media.source.unwrap();
    assert_eq!(source.kind, MediaKind::Photo);
    assert_eq!(source.file_id, "largest");
    assert_eq!(source.unique_id, "unique-largest");
    assert_eq!(source.file_size, LIMIT);
    assert_eq!(source.cache_kind, "photo");
    assert_eq!(source.ttl(), SHORT);
    assert!(source.thumbnail.is_empty() && source.hint.is_empty());
    assert!(source.document.is_none() && !source.repaint);
}

#[test]
fn photo_fallback_uses_minimum_area_even_if_over_budget_and_missing_size_counts_as_zero() {
    let media = part(
        json!({"photo":[
            photo("wide", 1400, 960, 2),
            photo("area-exceeds-u32", 65_536, 65_536, 5),
            photo("over", 128, 128, LIMIT + 1),
            photo("tied", 64, 256, LIMIT + 2),
            photo("tall", 100, 1600, 1)
        ]}),
        "photo",
    );
    let source = media.source.unwrap();
    assert_eq!(source.file_id, "over");
    assert_eq!(source.file_size, LIMIT + 1);
    let media = part(
        json!({"photo":[
            photo("small", 90, 90, 1),
            {"file_id":"unsized","file_unique_id":"unknown","width":1280,"height":1280}
        ]}),
        "photo",
    );
    let source = media.source.unwrap();
    assert_eq!(source.file_id, "unsized");
    assert_eq!(source.file_size, 0);
}

#[test]
fn configured_limits_apply_to_the_same_decoded_attachment() {
    let smaller = MediaConfig {
        max_file_bytes: 500,
        max_video_seconds: 9,
        max_voice_seconds: 8,
        ..config()
    };
    for fields in [
        json!({"voice":{"file_id":"v","file_unique_id":"v1","duration":9,"mime_type":"audio/ogg"}}),
        json!({"video_note":{"file_id":"n","file_unique_id":"n1","length":240,"duration":10}}),
        json!({"document":{"file_id":"d","file_unique_id":"d1","file_name":"paper.pdf","file_size":501}}),
    ] {
        let attachment = MediaAttachment::from_message(&message(fields)).unwrap();
        assert!(attachment.part(&config()).source.is_some());
        assert!(attachment.part(&smaller).source.is_none());
    }
    let photos = MediaAttachment::from_message(&message(json!({
        "photo":[photo("thumbnail", 90, 90, 500), photo("full", 800, 600, 501)]
    })))
    .unwrap();
    assert_eq!(photos.part(&config()).source.unwrap().file_id, "full");
    assert_eq!(photos.part(&smaller).source.unwrap().file_id, "thumbnail");
}

#[test]
fn voice_uses_duration_only_and_preserves_oversized_file_for_the_download_guard() {
    for (seconds, marker, allowed) in [
        (0, "voice 0:00", true),
        (72, "voice 1:12", true),
        (300, "voice 5:00", true),
        (301, "voice 5:01", false),
        (600, "voice 10:00", false),
        (3665, "voice 1:01:05", false),
    ] {
        let media = part(
            json!({"voice":{
                "file_id":"voice.oga","file_unique_id":"voice-key","mime_type":"audio/ogg",
                "duration":seconds,"file_size":LIMIT + 1
            }}),
            marker,
        );
        assert_eq!(media.source.is_some(), allowed, "{seconds}s");
        if let Some(source) = media.source {
            assert_eq!(source.kind, MediaKind::Voice);
            assert_eq!(source.file_id, "voice.oga");
            assert_eq!(source.unique_id, "voice-key");
            assert_eq!(source.file_size, LIMIT + 1);
            assert_eq!(source.cache_kind, "voice");
            assert_eq!(source.ttl(), SHORT);
        }
    }
}

#[test]
fn audio_compacts_performer_and_title_and_uses_the_file_name_as_a_hint() {
    for (artist, title, filename, marker, hint) in [
        (
            "Ada",
            "Demo",
            "a.mp3",
            "audio Ada - Demo 5:00",
            "File name: a.mp3",
        ),
        ("Ada", "", "x.mp3", "audio Ada 5:00", "File name: x.mp3"),
        ("", "Demo", "y.mp3", "audio Demo 5:00", "File name: y.mp3"),
        (
            "",
            "",
            "fallback.mp3",
            "audio fallback.mp3 5:00",
            "File name: fallback.mp3",
        ),
        ("", "", "", "audio  5:00", "File name:"),
    ] {
        let media = part(
            json!({"audio":{
                "file_id":"song","file_unique_id":"song-key","duration":300,
                "performer":artist,"title":title,"file_name":filename,
                "file_size":LIMIT,"thumbnail":thumb(),"mime_type":"audio/mpeg"
            }}),
            marker,
        );
        let source = media.source.unwrap();
        assert_eq!(source.kind, MediaKind::Audio);
        assert_eq!(source.file_id, "song");
        assert_eq!(source.unique_id, "song-key");
        assert_eq!(source.file_size, LIMIT);
        assert_eq!(source.hint, hint);
        assert!(source.thumbnail.is_empty());
        assert_eq!(source.cache_kind, "audio");
        assert_eq!(source.ttl(), SHORT);
    }
}

#[test]
fn audio_rejects_long_or_large_files_but_accepts_unknown_size() {
    for (duration, size, marker) in [
        (301, 1, "audio song.mp3 5:01"),
        (30, LIMIT + 1, "audio song.mp3 0:30"),
    ] {
        let media = part(
            json!({"audio":{
                "file_id":"song","file_unique_id":"song-key","file_name":"song.mp3",
                "duration":duration,"file_size":size,"mime_type":"audio/mpeg"
            }}),
            marker,
        );
        assert!(media.source.is_none());
    }
    let audio = part(
        json!({"audio":{
            "file_id":"song","file_unique_id":"song-key","title":"Talk","duration":1,
            "mime_type":"audio/mpeg"
        }}),
        "audio Talk 0:01",
    );
    assert_eq!(audio.source.unwrap().file_size, 0);
}

#[test]
fn video_notes_videos_and_animations_obey_the_same_inclusive_limits() {
    for (field, kind, cache, ttl, label) in [
        ("video", MediaKind::Video, "video", SHORT, "video"),
        (
            "video_note",
            MediaKind::Video,
            "video",
            SHORT,
            "round video",
        ),
        ("animation", MediaKind::Animation, "animation", LONG, "GIF"),
    ] {
        for (seconds, duration, size, allowed) in [
            (30, "0:30", None, true),
            (180, "3:00", Some(LIMIT), true),
            (181, "3:01", Some(1), false),
            (30, "0:30", Some(LIMIT + 1), false),
            (3600, "1:00:00", Some(1), false),
        ] {
            let mut file = json!({
                "file_id":"movie","file_unique_id":"movie-key","duration":seconds,
                "mime_type":"video/mp4","thumbnail":thumb()
            });
            if field == "video_note" {
                file["length"] = json!(320);
            } else {
                file["width"] = json!(320);
                file["height"] = json!(240);
            }
            if let Some(bytes) = size {
                file["file_size"] = json!(bytes);
            }
            let marker = if field == "animation" {
                label.to_owned()
            } else {
                format!("{label} {duration}")
            };
            let media = part(json!({(field):file}), &marker);
            assert_eq!(
                media.source.is_some(),
                allowed,
                "{field} {duration} {size:?}"
            );
            if let Some(source) = media.source {
                assert_eq!(source.kind, kind);
                assert_eq!(source.cache_kind, cache);
                assert_eq!(source.file_id, "movie");
                assert_eq!(source.unique_id, "movie-key");
                assert_eq!(source.file_size, size.unwrap_or_default());
                assert_eq!(source.thumbnail, "thumb-file");
                assert_eq!(source.ttl(), ttl);
            }
        }
    }
}

#[test]
fn gif_takes_precedence_over_telegram_compatibility_document() {
    let media = part(
        json!({
            "animation":{"file_id":"gif.mp4","file_unique_id":"gif-key","width":320,"height":240,
                "duration":3,"mime_type":"video/mp4","thumbnail":thumb()},
            "document":{"file_id":"compat","file_unique_id":"compat-key","file_name":"gif.mp4",
                "mime_type":"video/mp4"},
            "caption":"caption stays separate"
        }),
        "GIF",
    );
    let source = media.source.unwrap();
    assert_eq!(source.kind, MediaKind::Animation);
    assert_eq!(source.file_id, "gif.mp4");
    assert_eq!(source.unique_id, "gif-key");
    assert!(source.document.is_none());
    assert_eq!(source.ttl(), LONG);
}

fn sticker(animated: bool, video: bool) -> Value {
    json!({"file_id":"sticker-file","file_unique_id":"sticker-unique",
        "type":"regular","width":512,"height":512,"is_animated":animated,
        "is_video":video,"emoji":"😂","set_name":"pack","file_size":LIMIT + 1})
}

#[test]
fn still_and_video_stickers_retain_the_original_file_and_thumbnail() {
    for video in [false, true] {
        let mut value = sticker(false, video);
        value["thumbnail"] = thumb();
        let source = part(json!({"sticker":value}), "sticker 😂").source.unwrap();
        assert_eq!(source.kind, MediaKind::Sticker);
        assert_eq!(source.file_id, "sticker-file");
        assert_eq!(source.file_size, LIMIT + 1);
        assert_eq!(source.unique_id, "sticker-unique");
        assert_eq!(source.thumbnail, "thumb-file");
        assert_eq!(source.cache_kind, "sticker");
        assert_eq!(source.hint, "It stands for the emoji 😂.");
        assert!(!source.repaint);
        assert_eq!(source.ttl(), LONG);
    }
    let mut value = sticker(false, false);
    value.as_object_mut().unwrap().remove("emoji");
    let source = part(json!({"sticker":value}), "sticker").source.unwrap();
    assert!(source.hint.is_empty() && source.thumbnail.is_empty());
}

#[test]
fn tgs_uses_the_reply_thumbnail_but_keeps_the_sticker_identity_even_with_both_flags() {
    for video in [false, true] {
        let mut value = sticker(true, video);
        assert!(
            part(json!({"sticker":value}), "sticker 😂")
                .source
                .is_none()
        );
        value["thumbnail"] = thumb();
        let reply = message(json!({
            "text":"reply",
            "reply_to_message":{
                "message_id":9,"date":1_763_251_100,
                "chat":{"id":-100123,"type":"supergroup","title":"media test"},
                "from":{"id":43,"is_bot":false,"first_name":"Other"},
                "sticker":value
            }
        }));
        assert!(MediaAttachment::from_message(&reply).is_none());
        let media = MediaAttachment::from_message(reply.reply_to_message().unwrap())
            .unwrap()
            .part(&config());
        assert_eq!(media.render(""), "[sticker 😂]");
        let source = media.source.unwrap();
        assert_eq!(source.kind, MediaKind::Sticker);
        assert_eq!(source.file_id, "thumb-file");
        assert_eq!(source.file_size, 4000);
        assert_eq!(source.unique_id, "sticker-unique");
        assert_eq!(source.cache_kind, "sticker");
        assert!(source.thumbnail.is_empty());
        assert_eq!(source.hint, "It stands for the emoji 😂.");
        assert_eq!(source.ttl(), LONG);
    }
}

#[test]
fn document_marker_sizes_and_file_budget_match_go() {
    for (size, marker, allowed) in [
        (None, "file a.pdf", true),
        (Some(0), "file a.pdf", true),
        (Some(1), "file a.pdf 1 B", true),
        (Some(1023), "file a.pdf 1023 B", true),
        (Some(1024), "file a.pdf 1 KB", true),
        (Some(1536), "file a.pdf 1 KB", true),
        (Some((1 << 20) - 1), "file a.pdf 1023 KB", true),
        (Some(1 << 20), "file a.pdf 1.0 MB", true),
        (Some(3 << 19), "file a.pdf 1.5 MB", true),
        (Some(LIMIT), "file a.pdf 10.0 MB", true),
        (Some(LIMIT + 1), "file a.pdf 10.0 MB", false),
    ] {
        let mut doc = json!({"file_id":"doc","file_unique_id":"doc-key","file_name":"a.pdf","mime_type":"application/pdf"});
        if let Some(bytes) = size {
            doc["file_size"] = json!(bytes);
        }
        let media = part(json!({"document":doc}), marker);
        assert_eq!(media.source.is_some(), allowed, "{size:?}");
        if let Some(source) = media.source {
            assert_eq!(source.file_size, size.unwrap_or_default());
        }
    }
}

#[test]
fn document_hints_handling_and_cache_identity_survive_media_classification() {
    use DocumentHandling::{File, OfficeText, Text};
    for (name, mime, kind, handling) in [
        (
            "a.PDF",
            "application/octet-stream",
            MediaKind::Document,
            File,
        ),
        (
            "report.xlsx",
            "application/zip",
            MediaKind::Document,
            OfficeText,
        ),
        (
            "plan.docx",
            "application/pdf",
            MediaKind::Document,
            OfficeText,
        ),
        (
            "deck.PPTX",
            "application/octet-stream",
            MediaKind::Document,
            OfficeText,
        ),
        (
            "notes.md",
            "application/octet-stream",
            MediaKind::Document,
            Text,
        ),
        ("README", "text/plain", MediaKind::Document, Text),
        ("image.png", "image/png", MediaKind::Photo, File),
        ("clip.mp4", "video/mp4", MediaKind::Video, File),
        ("song.mp3", "audio/mpeg", MediaKind::Audio, File),
    ] {
        let media = part(
            json!({"document":{
            "file_id":"item","file_unique_id":"item-key","file_name":name,"mime_type":mime,
            "file_size":1500,"thumbnail":thumb()
        },"caption":"extra"}),
            &format!("file {name} 1 KB"),
        );
        let source = media.source.unwrap();
        assert_eq!(source.kind, kind);
        assert_eq!(source.document, Some(handling));
        assert_eq!(source.file_id, "item");
        assert_eq!(source.unique_id, "item-key");
        assert_eq!(source.file_name, name);
        assert_eq!(source.hint, format!("File name: {name}"));
        assert_eq!(source.cache_kind, "document");
        assert_eq!(source.thumbnail, "thumb-file");
        assert_eq!(source.ttl(), SHORT);
    }
}

#[test]
fn unsupported_file_types_are_only_placeholders() {
    for (name, mime) in [
        ("a.zip", "application/zip"),
        ("picture.heic", "image/heic"),
        ("photo.jpg", "application/octet-stream"),
        ("sticker.tgs", "application/x-tgsticker"),
    ] {
        let media = part(
            json!({"document":{
                "file_id":"ignored","file_unique_id":"ignored-key","file_name":name,
                "mime_type":mime,"file_size":2 << 20,"thumbnail":thumb()
            }}),
            &format!("file {name} 2.0 MB"),
        );
        assert!(media.source.is_none(), "{name}");
    }
    let media = part(
        json!({"document":{"file_id":"unknown","file_unique_id":"unknown-key"}}),
        "file",
    );
    assert!(media.source.is_none());
}
