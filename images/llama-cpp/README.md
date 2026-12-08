# Qwark llama.cpp CPU reference image

This directory contains Qwark's first maintained inference-engine image recipe.

## Provenance

- Engine: [ggml-org/llama.cpp](https://github.com/ggml-org/llama.cpp)
- Source revision: `6e782a1e679bc9dcc1d9ea65b0f97baa97666008`
- Source revision is fetched by full commit SHA, not a mutable branch or tag.
- Build target: CPU-only `llama-server`; GPU backends are deliberately not included in this first reference image.
- Runtime base: Ubuntu 24.04.
- The image includes Qwark's fixed `/qwark-stdio-proxy` helper, compiled statically for Linux x86_64.

## Qwark runtime contract

The fixed entrypoint reads only `QWARK_MODEL_PATH` (default `/model.gguf`) and starts llama-server with:

- bind address `127.0.0.1:8080`;
- a 2048-token context and one server slot;
- two CPU threads for generation and prompt processing;
- no model download, shell command, or caller-controlled arguments.

Qwark mounts the selected GGUF read-only, starts the container as UID/GID 65532, drops capabilities, sets `no-new-privileges`, uses a read-only root filesystem and `--network=none`. The stdio helper connects only to the server's container-loopback address; the Core exposes only its own host-loopback proxy.

This is a CPU reference implementation, not a GPU image. The fixed thread and context defaults are conservative starting values and will need configurable workload profiles before production tuning.

## Build

From the repository root:

```sh
docker build --file images/llama-cpp/Dockerfile --tag qwark/llama-cpp-cpu:local .
```

The final image must be addressed by its immutable registry digest in Qwark's trusted runtime configuration. Do not configure a mutable tag as a managed inference image.

## Real-model CI smoke test

Docker CI uses `SmolLM2-135M-Instruct-Q4_K_M.gguf` from [unsloth/SmolLM2-135M-Instruct-GGUF](https://huggingface.co/unsloth/SmolLM2-135M-Instruct-GGUF), pinned to revision `9e6855bc4be717fca1ef21360a1db4b29d5c559a`. The workflow verifies the downloaded file's GGUF magic, minimum size and SHA-256 before mounting it. This small instruction-tuned model is used only to validate real GGUF loading and the OpenAI-compatible API, not useful response quality or performance.

## Validation status

The Docker fixture suite validates Qwark's container security and stdio transport using a tiny HTTP fixture. The real-GGUF Docker integration test also passes in CI, covering model loading, non-streaming and streaming chat, restart, stop and removal. The recipe is not yet a published image and no production digest is claimed; cancellation under load and other supported host/runtime combinations remain to be validated before release.
