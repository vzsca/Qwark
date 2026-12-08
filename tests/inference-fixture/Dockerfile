FROM rust:1.89-slim AS build

RUN apt-get update \
    && apt-get install --yes --no-install-recommends musl-tools \
    && rm -rf /var/lib/apt/lists/* \
    && rustup target add x86_64-unknown-linux-musl

WORKDIR /src
COPY server.rs ./server.rs
COPY stdio_proxy.rs ./stdio_proxy.rs
RUN rustc --edition=2024 --target x86_64-unknown-linux-musl \
    -C opt-level=2 -C strip=symbols -C linker=musl-gcc server.rs -o /qwark-inference-fixture \
    && rustc --edition=2024 --target x86_64-unknown-linux-musl \
    -C opt-level=2 -C strip=symbols -C linker=musl-gcc stdio_proxy.rs -o /qwark-stdio-proxy

FROM scratch
COPY --from=build /qwark-inference-fixture /qwark-inference-fixture
COPY --from=build /qwark-stdio-proxy /qwark-stdio-proxy
USER 65532:65532
ENV QWARK_MODEL_PATH=/model.gguf
EXPOSE 8080
ENTRYPOINT ["/qwark-inference-fixture"]
