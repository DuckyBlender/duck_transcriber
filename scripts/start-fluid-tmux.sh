#!/usr/bin/env bash
set -euo pipefail

SESSION="${FLUID_TMUX_SESSION:-fluid}"
FLUID_DIR="${FLUID_DIR:-"$HOME/fluid"}"
# Fluid Speech Pro is FluidVoice's 25-language fine-tune of NVIDIA's Parakeet
# TDT 0.6B v3. This is its 941 MB 8-bit GGUF for parakeet.cpp, which runs on the
# CPU, so it doesn't touch the GPU that whisper.cpp, llama.cpp and RE-USE share.
MODEL_URL="${FLUID_MODEL_URL:-https://huggingface.co/FluidVoice-Labs/fluid-speech-pro-gguf/resolve/main/fluid-speech-pro-q8_0.gguf}"
# The parakeet.cpp commit Fluid Speech Pro was tested with.
PARAKEET_COMMIT="${FLUID_PARAKEET_COMMIT:-2eac2e7}"
HOST="${FLUID_HOST:-0.0.0.0}"
PORT="${FLUID_PORT:-8082}"
THREADS="${FLUID_THREADS:-6}"

SRC_DIR="$FLUID_DIR/parakeet.cpp"
SERVER="$SRC_DIR/build/examples/server/parakeet-server"
MODEL="$FLUID_DIR/$(basename "$MODEL_URL")"

if ! command -v tmux >/dev/null 2>&1; then
    echo "tmux is required but was not found in PATH" >&2
    exit 1
fi

if tmux has-session -t "$SESSION" 2>/dev/null; then
    echo "Fluid server is already running in tmux session: $SESSION"
    exit 0
fi

if [[ ! -x "$SERVER" ]]; then
    echo "parakeet-server not found, building parakeet.cpp in $SRC_DIR..."
    mkdir -p "$FLUID_DIR"
    [[ -d "$SRC_DIR" ]] || git clone https://github.com/mudler/parakeet.cpp "$SRC_DIR"
    git -C "$SRC_DIR" checkout -q "$PARAKEET_COMMIT"
    git -C "$SRC_DIR" submodule update --init --recursive
    # CPU only: the GPU is full, and a CPU build keeps the server off it.
    cmake -S "$SRC_DIR" -B "$SRC_DIR/build" -DCMAKE_BUILD_TYPE=Release
    cmake --build "$SRC_DIR/build" -j "$(nproc)" --target parakeet-server
fi

if [[ ! -f "$MODEL" ]]; then
    echo "Downloading $(basename "$MODEL")..."
    curl -fL -o "$MODEL.part" "$MODEL_URL"
    mv "$MODEL.part" "$MODEL"
fi

cmd=(
    "$SERVER"
    --model "$MODEL"
    --host "$HOST"
    --port "$PORT"
    --threads "$THREADS"
)

printf -v run_cmd "%q " "${cmd[@]}"
# The bot cuts recordings into pieces of at most 35 seconds, so the server never
# sees a long one; parakeet.cpp's full attention over a 10 minute recording
# needs about 19 GB of RAM, and the server exits when it runs out. If it exits
# for any reason, the loop starts it again.
tmux new-session -d -s "$SESSION" -c "$FLUID_DIR" \
    "while true; do $run_cmd; echo 'parakeet-server exited, restarting in 5 seconds'; sleep 5; done"

echo "Started Fluid server in tmux session: $SESSION"
echo "Endpoint: http://$HOST:$PORT/v1/audio/transcriptions"
echo "Attach with: tmux attach -t $SESSION"
