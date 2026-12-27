//! Both fixtures opt in by port. Neither falls back to a local default.

use std::env;

pub fn parse_port(port: Option<&str>, require: Option<&str>) -> Result<Option<u16>, &'static str> {
    let required = match require {
        None | Some("0") => false,
        Some("1") => true,
        _ => return Err("IB_REQUIRE_SERVICES must be 0 or 1"),
    };
    let Some(port) = port else {
        return if required {
            Err("missing port with IB_REQUIRE_SERVICES=1")
        } else {
            Ok(None)
        };
    };
    if !port.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err("expected a decimal port number");
    }
    match port.parse::<u16>() {
        Ok(5432 | 6379) => Err("refusing a reserved local database port"),
        Ok(0) | Err(_) => Err("expected a port between 1 and 65535"),
        Ok(port) => Ok(Some(port)),
    }
}

pub fn test_port(name: &str) -> Option<u16> {
    let read = |key: &str| {
        env::var_os(key).map(|s| s.into_string().unwrap_or_else(|_| panic!("invalid {key}")))
    };
    let port = parse_port(
        read(name).as_deref(),
        read("IB_REQUIRE_SERVICES").as_deref(),
    )
    .unwrap_or_else(|reason| panic!("{name}: {reason}"));
    if port.is_none() {
        eprintln!("skipping service test because {name} is unset");
    }
    port
}
