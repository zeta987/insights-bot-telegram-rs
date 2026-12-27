//! Offline session contracts. No real credentials or Telegram connection.

use std::{io, time::Duration};

use grammers_mtproto::{mtp::DeserializeError, transport::Error as TransportError};
use grammers_mtsender::{InvocationError, RpcError};

use super::{Disconnect, Fault, Login, StoredSession, VerifyError, check_identity, classify};

fn rpc(code: i32, name: &str) -> InvocationError {
    // Exercise grammers' actual extraction of numeric suffixes into RpcError::value.
    InvocationError::Rpc(RpcError::from(grammers_tl_types::types::RpcError {
        error_code: code,
        error_message: name.to_owned(),
    }))
}

#[test]
fn every_unauthorized_rpc_and_each_go_revocation_name_invalidates_the_session() {
    // Go 91184ab messageverify/session.go, isSessionRevoked.
    for error in [
        rpc(401, "UNRECOGNIZED"),
        rpc(401, "CHANNEL_INVALID"),
        rpc(401, "FLOOD_WAIT_30"),
        rpc(400, "AUTH_KEY_UNREGISTERED"),
        rpc(406, "AUTH_KEY_DUPLICATED"),
        rpc(400, "SESSION_EXPIRED"),
        rpc(400, "SESSION_REVOKED"),
    ] {
        assert_eq!(classify(&error), Fault::Connection(Disconnect::Revoked));
    }
}

#[test]
fn unavailable_channels_and_flood_waits_do_not_revoke_the_session() {
    for error in [
        rpc(406, "CHANNEL_PRIVATE"),
        rpc(406, "OTHER_ERROR"),
        rpc(400, "SESSION_REVOKED_EXTRA"),
        rpc(404, "UNKNOWN_RPC"),
        rpc(500, "INTERNAL"),
    ] {
        assert_eq!(classify(&error), Fault::Request(VerifyError::Unavailable));
    }
    assert_eq!(
        classify(&rpc(400, "CHANNEL_INVALID")),
        Fault::Request(VerifyError::ChannelInvalid)
    );
    assert_eq!(
        classify(&rpc(420, "FLOOD_WAIT_37")),
        Fault::Request(VerifyError::FloodWait(Duration::from_secs(37)))
    );
    assert_eq!(
        classify(&rpc(303, "USER_MIGRATE_4")),
        Fault::Connection(Disconnect::Migrate(4))
    );
}

#[test]
fn only_transport_status_404_means_missing_authorization_in_both_error_paths() {
    for status in [404, 429, 500] {
        let transport = TransportError::BadStatus { status };
        for error in [
            InvocationError::Transport(transport.clone()),
            InvocationError::Deserialize(DeserializeError::Transport(transport)),
        ] {
            let reason = if status == 404 {
                Disconnect::Revoked
            } else {
                Disconnect::Transient
            };
            assert_eq!(
                classify(&error),
                Fault::Connection(reason),
                "status {status}"
            );
        }
    }
}

#[test]
fn ordinary_failures_are_transient_and_never_echo_error_details() {
    const PRIVATE: &str = "SYNTHETIC_PRIVATE_DETAIL";
    for error in [
        InvocationError::Io(io::Error::new(io::ErrorKind::TimedOut, PRIVATE)),
        InvocationError::Session(Box::new(io::Error::other(PRIVATE))),
        InvocationError::Transport(TransportError::BadLen { got: 404 }),
        InvocationError::Deserialize(DeserializeError::MessageBufferTooSmall),
        InvocationError::Deserialize(DeserializeError::DecompressionFailed),
        InvocationError::Deserialize(DeserializeError::Transport(TransportError::MissingBytes)),
        InvocationError::Io(io::Error::other("SESSION_REVOKED")),
    ] {
        let fault = classify(&error);
        assert!(!format!("{fault:?}").contains(PRIVATE));
        assert!(fault == Fault::Connection(Disconnect::Transient));
    }
    let fault = classify(&rpc(500, PRIVATE));
    assert!(!format!("{fault:?}").contains(PRIVATE));
    assert!(fault == Fault::Request(VerifyError::Unavailable));
}

#[test]
fn only_a_bot_with_the_full_expected_id_is_accepted() {
    let expected = (1_i64 << 32) + 42;
    assert_eq!(check_identity(expected, expected, true), Ok(()));
    for (observed, is_bot) in [
        (expected, false),
        (42, true),
        (expected + 1, true),
        (0, false),
    ] {
        assert_eq!(
            check_identity(expected, observed, is_bot),
            Err(Disconnect::WrongAccount)
        );
    }
}

#[test]
fn stored_session_round_trips_all_builtin_dcs_and_every_byte() {
    let key = std::array::from_fn(|index| index as u8);
    for dc in 1..=5 {
        let encoded = StoredSession { dc, key }.encode();
        assert_eq!(encoded.first(), Some(&1));
        let session = StoredSession::decode(&encoded).expect("valid synthetic session");
        assert_eq!(session.dc, dc);
        // Never print either byte buffer in an assertion failure.
        assert!(
            session.key == key,
            "session bytes changed during round trip"
        );
    }
}

#[test]
fn stored_session_rejects_every_truncation_appended_bytes_and_unknown_versions() {
    let mut encoded = StoredSession {
        dc: 2,
        key: [0x5a; 256],
    }
    .encode();
    assert!(StoredSession::decode(&encoded).is_ok());
    for len in 0..encoded.len() {
        assert!(
            StoredSession::decode(&encoded[..len]).is_err(),
            "accepted length {len}"
        );
    }
    for version in [0, 2, 255] {
        encoded[0] = version;
        assert!(
            StoredSession::decode(&encoded).is_err(),
            "accepted version {version}"
        );
    }
    encoded[0] = 1;
    encoded.push(0);
    assert!(StoredSession::decode(&encoded).is_err());
    encoded.extend_from_slice(&[0x5a; 256]);
    assert!(StoredSession::decode(&encoded).is_err());
}

#[test]
fn stored_session_rejects_unknown_dcs_and_an_all_zero_key() {
    for dc in [-1, 0, 6, 255] {
        let encoded = StoredSession {
            dc,
            key: [0x5a; 256],
        }
        .encode();
        assert!(StoredSession::decode(&encoded).is_err(), "accepted DC {dc}");
    }
    let empty = StoredSession {
        dc: 1,
        key: [0; 256],
    }
    .encode();
    assert!(StoredSession::decode(&empty).is_err());
}

#[test]
fn debug_output_is_independent_of_credentials_and_session_bytes() {
    let login = |hash: &str, token: &str| Login {
        api_id: 9001,
        api_hash: hash.to_owned(),
        token: token.to_owned(),
        bot_id: 42,
    };
    let first = login("synthetic-hash-A", "42:synthetic-token-A");
    let second = login("different-hash", "42:different-token");
    let one = StoredSession {
        dc: 3,
        key: [0xa5; 256],
    };
    let two = StoredSession {
        dc: 3,
        key: [0x3c; 256],
    };
    // Compare without assert_eq! so a regression cannot print the secret values.
    assert!(format!("{first:?}") == format!("{second:?}"));
    assert!(format!("{first:#?}") == format!("{second:#?}"));
    assert!(format!("{one:?}") == format!("{two:?}"));
    assert!(format!("{one:#?}") == format!("{two:#?}"));
}
