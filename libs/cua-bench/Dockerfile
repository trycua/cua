# cua-bench container for local batch processing
FROM python:3.12-slim

# Install system dependencies
RUN apt-get update && \
    apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    build-essential \
    python3-dev \
    portaudio19-dev \
    libsndfile1 \
    bash \
    xz-utils \
    && apt-get clean && rm -rf /var/lib/apt/lists/*

# CUA-1948: the compromised eMudhra intermediates. Ubuntu's ca-certificates >= 20260816ubuntu0.<release>.1 drops the
# roots they chain to; Debian has not shipped that yet, so disable both roots explicitly (a no-op once they are gone).
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates \
 && sed -i -E 's#^(mozilla/(emSign_ECC_Root_CA_-_G3|Comodo_AAA_Services_root)\.crt)$#!\1#' /etc/ca-certificates.conf \
 && update-ca-certificates \
 && rm -rf /var/lib/apt/lists/*

# Node.js and the Claude Code CLI (its native build), each checked against its pinned sha256 before it is
# unpacked. Node: https://nodejs.org/dist/v<version>/SHASUMS256.txt, the same pins as libs/images/linux/Dockerfile.
ARG NODE_VERSION=24.21.0
ARG NODE_SHA256_AMD64=fd8e59d5a511510f6a298afb548f18c7d2b1be404d8b4a27d94fbe49f56cb2d6
ARG NODE_SHA256_ARM64=6ad1325edbdb5649c379b75a237147a666c95d4f9ae8d340fef2d1575d289ad2
ARG CLAUDE_CODE_VERSION=2.1.358
ARG CLAUDE_CODE_SHA256_AMD64=2da49c7c61ec87f27789f9f2e0cbd40b39a1dffa156f10df74c3e674cd83368a
ARG CLAUDE_CODE_SHA256_ARM64=481284aeba50821b2ba3dbd10a9e94e348f85ccc3133b9b8b50ac80123693844
RUN set -eu; \
    arch="$(dpkg --print-architecture)"; \
    case "$arch" in \
      amd64) npm_arch=x64; node_sha="$NODE_SHA256_AMD64"; claude_sha="$CLAUDE_CODE_SHA256_AMD64" ;; \
      arm64) npm_arch=arm64; node_sha="$NODE_SHA256_ARM64"; claude_sha="$CLAUDE_CODE_SHA256_ARM64" ;; \
      *) echo "unsupported architecture $arch" >&2; exit 1 ;; \
    esac; \
    fetch() { curl -fsSL --retry 5 --retry-all-errors --retry-delay 2 -o "$1" "$2" && echo "$3  $1" | sha256sum -c -; }; \
    cd /tmp; \
    fetch node.tar.xz "https://nodejs.org/dist/v${NODE_VERSION}/node-v${NODE_VERSION}-linux-${npm_arch}.tar.xz" "$node_sha"; \
    fetch claude.tgz "https://registry.npmjs.org/@anthropic-ai/claude-code-linux-${npm_arch}/-/claude-code-linux-${npm_arch}-${CLAUDE_CODE_VERSION}.tgz" "$claude_sha"; \
    tar -xJf node.tar.xz -C /usr/local --strip-components=1 --no-same-owner; \
    tar -xzf claude.tgz -C /usr/local/bin --strip-components=1 --no-same-owner package/claude; \
    rm node.tar.xz claude.tgz; \
    node --version; npm --version; claude --version

WORKDIR /app

# Copy the cua-bench package
COPY cua_bench /app/cua_bench
COPY pyproject.toml /app/pyproject.toml
COPY README.md /app/README.md

# Install Python dependencies as root
RUN python -m pip install --upgrade pip && \
    python -m pip install --no-cache-dir -e .[all]

# Install cua-agent and non torch optional deps
RUN python -m pip install --no-cache-dir soundfile cua-agent[qwen,gemini] cua-som && \
    python -m pip install --no-cache-dir opentelemetry-sdk opentelemetry-exporter-otlp-proto-http

# Create a non-root user and set ownership
RUN useradd -m -u 1000 cuauser && \
    chown -R cuauser:cuauser /app && \
    mkdir -p /home/cuauser/.cache && \
    chown -R cuauser:cuauser /home/cuauser/.cache

# Switch to non-root user
USER cuauser

# Set PATH for user installations
ENV PATH="/home/cuauser/.local/bin:$PATH"

# Create Claude settings directory and configure default permissions for the user
RUN mkdir -p ~/.claude && \
    echo '{\n  "permissions": {\n    "defaultMode": "bypassPermissions"\n  }\n}' > ~/.claude/settings.json

# CLAUDE_CODE_OAUTH_TOKEN should be passed at runtime via -e flag, not baked into image
ENV PYTHONUNBUFFERED="TRUE" 

# Default command (will be overridden by batch script)
CMD ["python", "-m", "cua_bench.batch.solver"]
