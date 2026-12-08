#!/bin/sh
set -eu

model_path="${QWARK_MODEL_PATH:-/model.gguf}"

if [ ! -f "$model_path" ] || [ ! -r "$model_path" ]; then
    echo "Qwark model file is missing or unreadable: $model_path" >&2
    exit 1
fi

# The model is mounted read-only by Qwark. No model downloads, writable
# caches, caller-supplied flags, or network listeners are enabled here.
# The pinned tiny integration GGUF has no usable embedded chat template;
# force the matching ChatML template instead of relying on model metadata.
exec /usr/local/bin/llama-server \
    --model "$model_path" \
    --host 127.0.0.1 \
    --port 8080 \
    --ctx-size 2048 \
    --threads 2 \
    --threads-batch 2 \
    --batch-size 256 \
    --ubatch-size 128 \
    --parallel 1 \
    --chat-template chatml
