//! Office text and rendered pixels exported by Go 91184ab.

use std::{io::Cursor, sync::LazyLock};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use image::{ImageFormat, ImageReader};
use serde::Deserialize;

use super::{
    document::extract_office_text,
    render::{ImageError, ImageVariant, prepare_image},
};

#[derive(Deserialize)]
struct Fixture {
    source: String,
    office: Vec<Office>,
    images: Vec<Image>,
}

static GO: LazyLock<Fixture> = LazyLock::new(|| {
    let fixture: Fixture = serde_json::from_str(include_str!(
        "../../../tests/fixtures/go-91184ab/media-image-office.json"
    ))
    .unwrap();
    assert_eq!(fixture.source, "91184ab");
    fixture
});

#[derive(Deserialize)]
struct Office {
    name: String,
    zip: String,
    ok: bool,
    text: String,
    runes: Option<usize>,
    tail: Option<String>,
}

#[derive(Deserialize)]
struct Image {
    name: String,
    bytes: String,
    variants: Vec<Variant>,
}

#[derive(Deserialize)]
struct Variant {
    kind: usize,
    ok: bool,
    mime: String,
    #[serde(default)]
    na: bool,
    #[serde(default)]
    width: u32,
    #[serde(default)]
    height: u32,
    #[serde(default)]
    samples: Vec<(u32, u32, u8, u8, u8, u8)>,
}

#[test]
fn go_office_text_matches_including_partial_xml_and_unicode_cutoff() {
    assert_eq!(GO.office.len(), 7);
    for case in &GO.office {
        let data = STANDARD.decode(&case.zip).unwrap();
        let result = extract_office_text(&data, &case.name);
        assert_eq!(result.is_ok(), case.ok, "{}", case.name);
        if !case.ok {
            continue;
        }
        let actual = result.unwrap();
        if case.name == "limit.docx" {
            // The export abbreviates the repeated prefix of this one input.
            assert_eq!(case.runes, Some(12_000));
            assert_eq!(actual.chars().count(), 12_000);
            assert!(actual.ends_with(case.tail.as_deref().unwrap()));
            assert!(actual.chars().take(11_999).all(|ch| ch == '字'));
            assert!(actual.ends_with('🏮'));
        } else {
            assert_eq!(actual, case.text, "{}", case.name);
        }
    }
}

#[test]
fn go_image_variants_match_applicability_dimensions_and_every_rgba_sample() {
    assert_eq!(GO.images.len(), 4);
    let mut differences = Vec::new();
    let mut sampled = 0;
    let mut inapplicable = 0;
    for case in &GO.images {
        let data = STANDARD.decode(&case.bytes).unwrap();
        let variants = [
            ImageVariant::Contrast,
            ImageVariant::Inverse,
            ImageVariant::Silhouette,
            ImageVariant::Enhance,
            ImageVariant::Light,
            ImageVariant::Dark,
        ];
        assert_eq!(case.variants.len(), variants.len(), "{}", case.name);
        for (index, (variant, expected)) in variants.into_iter().zip(&case.variants).enumerate() {
            let label = format!("{} {variant:?}", case.name);
            assert_eq!(expected.kind, index, "{label}");
            let actual = prepare_image(&data, variant);
            if !expected.ok {
                assert!(expected.na && expected.mime.is_empty(), "{label}");
                assert!(matches!(actual, Err(ImageError::NotApplicable)), "{label}");
                inapplicable += 1;
                continue;
            }
            assert!(!expected.na, "{label}");
            assert_eq!(expected.mime, "image/png", "{label}");
            let png = actual.unwrap_or_else(|err| panic!("{label}: {err:?}"));
            let reader = ImageReader::new(Cursor::new(png))
                .with_guessed_format()
                .unwrap();
            assert_eq!(reader.format(), Some(ImageFormat::Png), "{label}");
            let output = reader.decode().unwrap().to_rgba8();
            assert_eq!(
                output.dimensions(),
                (expected.width, expected.height),
                "{label}"
            );
            assert_eq!(expected.samples.len(), 5, "{label}");
            for &(x, y, r, g, b, a) in &expected.samples {
                let got = output.get_pixel(x, y).0;
                let want = [r, g, b, a];
                if got != want {
                    differences.push(format!("{label} ({x}, {y}): Go {want:?}, Rust {got:?}"));
                }
                sampled += 1;
            }
        }
    }
    assert_eq!(inapplicable, 5);
    assert_eq!(sampled, 95);
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}

#[test]
fn all_go_attachment_markers_and_model_targets_match() {
    use super::part::MediaAttachment;
    use crate::{config::MediaConfig, redis::media::media_key};
    let cases: Vec<serde_json::Value> = serde_json::from_str(include_str!(
        "../../../tests/fixtures/go-91184ab/media-parts.json"
    ))
    .unwrap();
    assert_eq!(cases.len(), 81);
    let config = MediaConfig {
        enabled: true,
        model: "local".into(),
        backups: vec![],
        max_file_bytes: 10 << 20,
        max_voice_seconds: 300,
        max_video_seconds: 180,
        language: "English".into(),
    };
    for (n, case) in cases.into_iter().enumerate() {
        let msg: teloxide::types::Message =
            serde_json::from_value(case["message"].clone()).unwrap();
        let part = MediaAttachment::from_message(&msg)
            .unwrap_or_else(|| panic!("missing attachment {n}"))
            .part(&config);
        assert_eq!(part.render(""), case["marker"], "case {n}");
        assert_eq!(part.render("文字 42"), case["rendered"], "case {n}");
        assert_eq!(part.source.is_some(), case["enabled"], "case {n}");
        if let Some(source) = part.source {
            assert_eq!(source.kind.as_str(), case["model_kind"], "case {n}");
            assert_eq!(source.hint, case["hint"], "case {n}");
            assert_eq!(
                media_key(msg.chat.id.0, source.cache_kind, &source.unique_id),
                format!("media/description/{}", case["key"].as_str().unwrap())
            );
        }
    }
}
