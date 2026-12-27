//! VERIFY-16: raw protocol events and spans must never reach either formatter.

use std::{
    io::{self, Write},
    sync::{Arc, Mutex},
};

use tracing_subscriber::{Registry, fmt, layer::SubscriberExt};

use super::telemetry_filter;

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl Write for Capture {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn captured(level: &str, emit: impl FnOnce()) -> [String; 2] {
    let outputs = [Capture::default(), Capture::default()];
    let [console, file] = outputs.clone();
    let subscriber = Registry::default()
        .with(telemetry_filter(level).unwrap())
        .with(
            fmt::layer()
                .without_time()
                .with_ansi(true)
                .with_writer(move || console.clone()),
        )
        .with(
            fmt::layer()
                .without_time()
                .with_ansi(false)
                .with_writer(move || file.clone()),
        );
    tracing::subscriber::with_default(subscriber, emit);
    outputs.map(|output| String::from_utf8(output.0.lock().unwrap().clone()).unwrap())
}

macro_rules! raw_protocol_events {
    ($target:expr) => {{
        tracing::trace!(target: $target, session = ?[17_u8, 43, 79], "raw-session");
        tracing::debug!(target: $target, request = ?"synthetic-token", "raw-auth");
        tracing::info!(target: $target, api_hash = "synthetic-api-hash", "raw-config");
        tracing::warn!(target: $target, access_hash = 7_654_321_987_i64, "raw-channel");
        tracing::error!(target: $target, result = ?["synthetic-message"], "raw-response");
    }};
}

fn emit_protocol_and_application_events() {
    macro_rules! emit {
        ($name:literal) => {{
            raw_protocol_events!($name);
            raw_protocol_events!(concat!($name, "::wire::response"));
        }};
    }
    emit!("grammers_mtsender");
    emit!("grammers_mtproto");
    emit!("grammers_session");
    emit!("grammers_tl_types");
    emit!("grammers_crypto");

    // An enabled dependency span could leak fields through a safe child event
    // even when its own events have been dropped.
    let _span = tracing::error_span!(
        target: "grammers_mtsender::wire::response", "raw-span", auth = "synthetic-session"
    )
    .entered();
    tracing::warn!(target: "mtproto", attempt = 3, "verification unavailable");
    tracing::error!(target: "mtproto", dc = 2, "verification failed");
    tracing::info!(target: "insights_bot_telegram_rs::bot", "application ready");
    tracing::trace!(target: "insights_bot_telegram_rs::bot", "application trace");
}

#[test]
fn dependency_events_and_span_values_cannot_escape_through_either_output() {
    let explicit = concat!(
        "off,insights_bot_telegram_rs=info,mtproto=warn,",
        "grammers_mtsender=trace,grammers_mtsender::wire::response=trace,",
        "grammers_mtproto=trace,grammers_mtproto::wire::response=trace,",
        "grammers_session=trace,grammers_session::wire::response=trace,",
        "grammers_tl_types=trace,grammers_tl_types::wire::response=trace,",
        "grammers_crypto=trace,grammers_crypto::wire::response=trace",
    );
    for level in ["trace", explicit] {
        for output in captured(level, emit_protocol_and_application_events) {
            for allowed in [
                "verification unavailable",
                "verification failed",
                "application ready",
            ] {
                assert_eq!(
                    output.matches(allowed).count(),
                    1,
                    "lost diagnostic: {allowed}"
                );
            }
            assert_eq!(output.matches("mtproto").count(), 2);
            assert_eq!(output.contains("application trace"), level == "trace");
            assert_eq!(output.lines().count(), if level == "trace" { 4 } else { 3 });
            for forbidden in [
                "grammers_",
                "raw-",
                "synthetic-",
                "7654321987",
                "[17, 43, 79]",
            ] {
                assert!(
                    !output.contains(forbidden),
                    "raw protocol field or event escaped"
                );
            }
        }
    }
}

#[test]
fn openai_client_still_suppresses_response_bodies_below_error() {
    for level in [
        "trace",
        "info,async_openai::client=trace,async_openai::client::request=trace",
    ] {
        for output in captured(level, || {
            tracing::debug!(target: "async_openai::client", "raw-debug");
            tracing::info!(target: "async_openai::client", "raw-info");
            tracing::warn!(target: "async_openai::client", "raw-provider-response");
            tracing::warn!(target: "async_openai::client::request", "raw-provider-child");
            tracing::error!(target: "async_openai::client", "provider failure");
            tracing::info!(target: "insights_bot_telegram_rs::services", "application ready");
        }) {
            assert!(!output.contains("raw-"));
            assert!(output.contains("provider failure"));
            assert!(output.contains("application ready"));
            assert_eq!(output.lines().count(), 2);
        }
    }
}

#[test]
fn application_filter_remains_effective_for_non_protocol_targets() {
    for output in captured("warn,insights_bot_telegram_rs::services=info", || {
        tracing::info!(target: "insights_bot_telegram_rs::services", "service ready");
        tracing::info!(target: "insights_bot_telegram_rs::bot", "below threshold");
        tracing::warn!(target: "insights_bot_telegram_rs::bot", "allowed warning");
    }) {
        assert!(output.contains("service ready") && output.contains("allowed warning"));
        assert!(!output.contains("below threshold"));
        assert_eq!(output.lines().count(), 2);
    }
}
