# Base image using Debian for arm64 architecture (optimized for Apple Silicon)
FROM debian:bookworm-slim AS lumier-base

# Set environment variables for Lume API server configuration
ENV LUME_API_HOST="host.docker.internal"

# Default VM configuration (can be overridden at runtime)
ENV VERSION="ghcr.io/trycua/macos-sequoia-vanilla:latest"
ENV RAM_SIZE="8192"
ENV CPU_CORES="4"
ENV DISK_SIZE="100"
ENV DISPLAY="1024x768"
ENV VM_NAME="lumier"
ENV HOST_SHARED_PATH=""
ENV LUMIER_DEBUG="0"

# Install necessary tools and noVNC dependencies
RUN apt-get update && \
    apt-get install -y \
    netcat-traditional \
    curl \
    sshpass \
    wget \
    unzip \
    git \
    python3 \
    python3-pip \
    python3-numpy \
    procps && \
    rm -rf /var/lib/apt/lists/*

# CUA-1948: the compromised eMudhra intermediates. Ubuntu's ca-certificates >= 20260816ubuntu0.<release>.1 drops the
# roots they chain to; Debian has not shipped that yet, so disable both roots explicitly (a no-op once they are gone).
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates \
 && sed -i -E 's#^(mozilla/(emSign_ECC_Root_CA_-_G3|Comodo_AAA_Services_root)\.crt)$#!\1#' /etc/ca-certificates.conf \
 && update-ca-certificates \
 && rm -rf /var/lib/apt/lists/*

# noVNC and websockify at fixed commits, which git checks against their content.
# websockify (v0.13.0) has to be here: without it novnc_proxy clones the default
# branch and runs it whenever a new container starts.
ARG NOVNC_COMMIT=ad7012fc021ee785a2877067f5b69ee94c3948c6
ARG WEBSOCKIFY_COMMIT=e81894751365afc19fe64fc9d0e5c6fc52655c36
RUN set -e; \
    fetch() { \
        git init -q "$3"; \
        git -C "$3" fetch -q --depth 1 "$1" "$2"; \
        git -C "$3" checkout -q --detach FETCH_HEAD; \
        rm -rf "$3/.git"; \
    }; \
    fetch https://github.com/trycua/noVNC.git "$NOVNC_COMMIT" /opt/noVNC; \
    fetch https://github.com/novnc/websockify.git "$WEBSOCKIFY_COMMIT" /opt/noVNC/utils/websockify; \
    test -x /opt/noVNC/utils/novnc_proxy; \
    test -x /opt/noVNC/utils/websockify/run

# Set environment variables for noVNC
ENV NOVNC_PATH="/opt/noVNC"

# Create necessary directories
RUN mkdir -p /run/bin /run/lib /run/config /run/hooks /run/lifecycle

# Copy scripts to the container
COPY src/config/constants.sh /run/config/
COPY src/bin/entry.sh /run/bin/entry.sh

# Copy library files if they exist
COPY src/lib/ /run/lib/
COPY src/hooks/ /run/hooks/

# Copy on-logon script to lifecycle directory
COPY src/hooks/on-logon.sh /run/lifecycle/

# Make scripts executable
RUN chmod +x \
    /run/bin/* \
    /run/hooks/* \
    /run/lifecycle/* 2>/dev/null || true

# Expose ports for noVNC and Lume API
EXPOSE 8006

# VOLUME setup
VOLUME [ "/storage" ]
VOLUME [ "/data" ]

# Default entrypoint
ENTRYPOINT ["/run/bin/entry.sh"]