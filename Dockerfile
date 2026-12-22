FROM rust:1.94-bookworm AS build

WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked

FROM debian:bookworm-slim

# bookworm-slim has no CA bundle, and this network rejects plain HTTP to
# deb.debian.org. Seed apt from the build image, then install the real package.
COPY --from=build /etc/ssl/certs/ca-certificates.crt /tmp/ca-certificates.crt
RUN sed -i 's|http://deb.debian.org|https://deb.debian.org|g' /etc/apt/sources.list.d/debian.sources \
    && apt-get -o Acquire::https::CAInfo=/tmp/ca-certificates.crt -o Acquire::Retries=5 update \
    && apt-get -o Acquire::https::CAInfo=/tmp/ca-certificates.crt -o Acquire::Retries=5 install -y --no-install-recommends ca-certificates tzdata python3 python3-venv python3-matplotlib fonts-dejavu-core \
    && rm -f /tmp/ca-certificates.crt \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --home-dir /data --no-create-home knowsphere \
    && mkdir /data \
    && chown knowsphere:knowsphere /data

# Keep the PDF converter separate from the system Python used for plotting.
COPY src/mcp/markitdown-requirements.txt /tmp/markitdown-requirements.txt
RUN python3 -m venv /opt/markitdown \
    && /opt/markitdown/bin/python -m pip install --disable-pip-version-check --no-cache-dir -r /tmp/markitdown-requirements.txt \
    && /opt/markitdown/bin/markitdown-mcp --help > /dev/null

COPY --from=build /app/target/release/knowsphere /usr/local/bin/knowsphere

ENV CONVERSATION_STORE_PATH=/data/conversations.json \
    MEMORY_STORE_PATH=/data/memories.json \
    RAG_MARKITDOWN_MCP=/opt/markitdown/bin/markitdown-mcp \
    MPLBACKEND=Agg
WORKDIR /data
USER knowsphere
VOLUME ["/data"]

ENTRYPOINT ["/usr/local/bin/knowsphere"]
