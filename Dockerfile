# Build stage
FROM rust:1.99.1-alpine AS builder

# Install build dependencies
RUN apk add --no-cache build-base openssl-dev openssl-libs-static pkgconf

WORKDIR /app

# Copy manifests first for better caching
COPY Cargo.toml Cargo.lock ./

# Create dummy src to cache dependencies
RUN mkdir src && echo "fn main() {}" > src/main.rs
RUN cargo build --locked --release && rm -rf src

# Copy actual source code
COPY src ./src
COPY migrations ./migrations
COPY locales ./locales

# Build the actual binary
RUN touch src/main.rs && cargo build --locked --release

# Runtime stage
FROM alpine:3.20

# Install runtime dependencies
RUN apk add --no-cache ca-certificates curl tzdata

WORKDIR /app

# Copy the binary from builder
COPY --from=builder /app/target/release/insights-bot-telegram-rs /app/insights-bot

# Copy locale files
COPY locales /app/locales

# Copy migrations (for reference, actual migration handled by app)
COPY migrations /app/migrations

# Create required directories
RUN mkdir -p /app/data /app/logs

# Set environment defaults
ENV LOG_LEVEL=info
ENV LOCALES_DIR=/app/locales

# Default health and webhook listeners. Startup waits for the data stores.
EXPOSE 7069 7071
HEALTHCHECK --interval=10s --timeout=5s --start-period=60s --retries=3 \
    CMD wget -q -Y off -T 4 -O /dev/null "http://127.0.0.1:${HEALTH_HTTP_PORT:-7069}/health" || exit 1

# Run the binary
CMD ["/app/insights-bot"]
