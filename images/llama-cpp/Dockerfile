# Qwark's first maintained CPU reference image.
# Upstream source is pinned to a verified llama.cpp commit; do not replace it
# with a mutable branch or image tag.
FROM ubuntu:24.04 AS llama-build

ARG DEBIAN_FRONTEND=noninteractive
ARG LLAMA_CPP_REVISION=6e782a1e679bc9dcc1d9ea65b0f97baa97666008

RUN for attempt in 1 2 3 4 5; do \
        rm -rf /var/lib/apt/lists/*; \
        if apt-get -o Acquire::Retries=3 update; then break; fi; \
        if [ "$attempt" -eq 5 ]; then exit 1; fi; \
        sleep "$((attempt * 5))"; \
    done \
    && apt-get install --yes --no-install-recommends \
        build-essential \
        ca-certificates \
        cmake \
        git \
        libgomp1 \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src
RUN git init \
    && git remote add origin https://github.com/ggml-org/llama.cpp.git \
    && git fetch --depth 1 origin "${LLAMA_CPP_REVISION}" \
    && git checkout --detach FETCH_HEAD

RUN cmake -S . -B build \
        -DCMAKE_BUILD_TYPE=Release \
        -DBUILD_SHARED_LIBS=OFF \
        -DGGML_NATIVE=OFF \
        -DGGML_OPENMP=ON \
        -DGGML_BACKEND_DL=OFF \
        -DLLAMA_OPENSSL=OFF \
        -DLLAMA_BUILD_TESTS=OFF \
        -DLLAMA_BUILD_EXAMPLES=OFF \
        -DLLAMA_BUILD_APP=OFF \
        -DLLAMA_BUILD_TOOLS=ON \
        -DLLAMA_BUILD_SERVER=ON \
        -DLLAMA_BUILD_UI=OFF \
    && cmake --build build --config Release --target llama-server --parallel "$(nproc)" \
    && mkdir -p /out \
    && install -m 0555 build/bin/llama-server /out/llama-server

FROM rust:1.89-slim AS proxy-build

RUN for attempt in 1 2 3 4 5; do \
        rm -rf /var/lib/apt/lists/*; \
        if apt-get -o Acquire::Retries=3 update; then break; fi; \
        if [ "$attempt" -eq 5 ]; then exit 1; fi; \
        sleep "$((attempt * 5))"; \
    done \
    && apt-get install --yes --no-install-recommends musl-tools \
    && rm -rf /var/lib/apt/lists/* \
    && rustup target add x86_64-unknown-linux-musl

WORKDIR /src
COPY tests/inference-fixture/stdio_proxy.rs ./stdio_proxy.rs
RUN rustc --edition=2024 --target x86_64-unknown-linux-musl \
    -C opt-level=2 -C strip=symbols -C target-feature=+crt-static \
    -C linker=musl-gcc stdio_proxy.rs -o /qwark-stdio-proxy

FROM ubuntu:24.04 AS runtime

ARG DEBIAN_FRONTEND=noninteractive

RUN for attempt in 1 2 3 4 5; do \
        rm -rf /var/lib/apt/lists/*; \
        if apt-get -o Acquire::Retries=3 update; then break; fi; \
        if [ "$attempt" -eq 5 ]; then exit 1; fi; \
        sleep "$((attempt * 5))"; \
    done \
    && apt-get install --yes --no-install-recommends \
        ca-certificates \
        libgcc-s1 \
        libgomp1 \
        libstdc++6 \
    && rm -rf /var/lib/apt/lists/*

COPY --from=llama-build /out/llama-server /usr/local/bin/llama-server
# DockerRuntime invokes this exact absolute path through docker exec.
COPY --from=proxy-build /qwark-stdio-proxy /qwark-stdio-proxy
COPY images/llama-cpp/entrypoint.sh /usr/local/bin/qwark-entrypoint

RUN chmod 0555 \
        /usr/local/bin/llama-server \
        /qwark-stdio-proxy \
        /usr/local/bin/qwark-entrypoint \
    && test -x /qwark-stdio-proxy

ENV QWARK_MODEL_PATH=/model.gguf

USER 65532:65532
ENTRYPOINT ["/usr/local/bin/qwark-entrypoint"]
