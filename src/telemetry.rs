use std::{
    fs::{self, OpenOptions},
    path::Path,
};

use anyhow::Result;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::{
    EnvFilter, Layer, Registry, filter::filter_fn, fmt, layer::SubscriberExt,
};

use crate::config::AppConfig;

#[cfg(test)]
mod tests;

fn telemetry_filter(log_level: &str) -> Result<impl Layer<Registry>> {
    let configured = EnvFilter::try_new(log_level).or_else(|_| EnvFilter::try_new("info"))?;
    // Enforce this on both events and spans before either formatter sees
    // their fields. A more specific user directive must never override it.
    Ok(configured.and_then(filter_fn(|metadata| {
        let target = metadata.target();
        // Raw protocol diagnostics can contain entire messages and session
        // keys even at ERROR. The application reports safe failures on mtproto.
        if target.starts_with("grammers_") {
            return false;
        }
        // async-openai logs upstream response bodies at WARN.
        if target == "async_openai::client" || target.starts_with("async_openai::client::") {
            return *metadata.level() == tracing::Level::ERROR;
        }
        true
    })))
}

/// Initialize tracing with optional file logging.
/// Returns a WorkerGuard that must be held for the duration of the program
/// to ensure all logs are flushed to the file.
pub fn init_tracing(config: &AppConfig) -> Result<Option<WorkerGuard>> {
    let filter = telemetry_filter(&config.log_level)?;

    // If LOG_FILE_PATH is set, output to both stdout and file
    if let Some(ref log_path) = config.log_file_path {
        if let Some(parent) = Path::new(log_path).parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }

        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)?;

        let (non_blocking, guard) = tracing_appender::non_blocking(file);

        let subscriber = Registry::default()
            .with(filter)
            // Stdout layer with colors
            .with(fmt::layer().with_target(true).with_line_number(true))
            // File layer without ANSI colors
            .with(
                fmt::layer()
                    .with_writer(non_blocking)
                    .with_ansi(false)
                    .with_target(true)
                    .with_line_number(true),
            );

        tracing::subscriber::set_global_default(subscriber)?;
        return Ok(Some(guard));
    }

    // Only stdout logging
    let subscriber = Registry::default()
        .with(filter)
        .with(fmt::layer().with_target(true).with_line_number(true));

    tracing::subscriber::set_global_default(subscriber)?;
    Ok(None)
}
