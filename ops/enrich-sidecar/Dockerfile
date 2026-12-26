# Lightweight local offline Whisper.cpp + RapidOCR (ONNX PP-OCRv6) HTTP sidecar for `wx-db enrich`.
# Exposes:
#   POST /ocr        (raw image bytes -> {"text": "..."})
#   POST /transcribe (raw 16 kHz mono WAV bytes -> {"text": "...", "segments": [{start_ms, end_ms, text}]})
#   GET  /health     ({"ok": true, ...})

FROM debian:bookworm-slim AS whisper-builder

ARG WHISPER_CPP_REF=master

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    cmake \
    g++ \
    git \
    make \
    && rm -rf /var/lib/apt/lists/*

RUN git init /tmp/whisper.cpp \
    && git -C /tmp/whisper.cpp remote add origin https://github.com/ggml-org/whisper.cpp.git \
    && git -C /tmp/whisper.cpp fetch --depth 1 origin "${WHISPER_CPP_REF}" \
    && git -C /tmp/whisper.cpp checkout --detach FETCH_HEAD \
    && cmake -S /tmp/whisper.cpp -B /tmp/whisper.cpp/build \
       -DCMAKE_BUILD_TYPE=Release \
       -DBUILD_SHARED_LIBS=OFF \
       -DWHISPER_BUILD_EXAMPLES=ON \
       -DWHISPER_BUILD_SERVER=ON \
       -DWHISPER_BUILD_TESTS=OFF \
       -DGGML_NATIVE=OFF \
    && cmake --build /tmp/whisper.cpp/build --target whisper-cli whisper-server -j"$(nproc)" \
    && install -m 755 /tmp/whisper.cpp/build/bin/whisper-cli /usr/local/bin/whisper-cli \
    && install -m 755 /tmp/whisper.cpp/build/bin/whisper-server /usr/local/bin/whisper-server

FROM debian:bookworm-slim AS llama-builder

ARG LLAMA_CPP_REF=master

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    cmake \
    g++ \
    git \
    make \
    && rm -rf /var/lib/apt/lists/*

RUN git init /tmp/llama.cpp \
    && git -C /tmp/llama.cpp remote add origin https://github.com/ggml-org/llama.cpp.git \
    && git -C /tmp/llama.cpp fetch --depth 1 origin "${LLAMA_CPP_REF}" \
    && git -C /tmp/llama.cpp checkout --detach FETCH_HEAD \
    && cmake -S /tmp/llama.cpp -B /tmp/llama.cpp/build \
       -DCMAKE_BUILD_TYPE=Release \
       -DBUILD_SHARED_LIBS=OFF \
       -DLLAMA_BUILD_SERVER=ON \
       -DLLAMA_BUILD_TESTS=OFF \
       -DLLAMA_BUILD_EXAMPLES=OFF \
       -DLLAMA_CURL=OFF \
       -DGGML_NATIVE=OFF \
    && cmake --build /tmp/llama.cpp/build --target llama-server -j"$(nproc)" \
    && install -m 755 /tmp/llama.cpp/build/bin/llama-server /usr/local/bin/llama-server

FROM python:3.11-slim-bookworm

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    libgl1 \
    libglib2.0-0 \
    libgomp1 \
    libxcb1 \
    && rm -rf /var/lib/apt/lists/*

RUN pip install --no-cache-dir \
    onnxruntime \
    pillow \
    rapidocr \
    && python3 -c "\
import cv2, numpy as np; \
from rapidocr import ModelType, OCRVersion, RapidOCR; \
img = np.full((120, 420, 3), 255, dtype=np.uint8); \
cv2.putText(img, 'Hello OCR 123', (20, 80), cv2.FONT_HERSHEY_SIMPLEX, 1.5, (0, 0, 0), 3); \
eng = RapidOCR(params={'Det.ocr_version': OCRVersion.PPOCRV6, 'Det.model_type': ModelType.SMALL, 'Rec.ocr_version': OCRVersion.PPOCRV6, 'Rec.model_type': ModelType.SMALL, 'EngineConfig.onnxruntime.intra_op_num_threads': 1, 'EngineConfig.onnxruntime.inter_op_num_threads': 1}); \
res = eng(img); \
assert res.txts, f'PP-OCRv6 warmup failed: {res}'"

COPY --from=whisper-builder /usr/local/bin/whisper-cli /usr/local/bin/whisper-cli
COPY --from=whisper-builder /usr/local/bin/whisper-server /usr/local/bin/whisper-server
COPY --from=llama-builder /usr/local/bin/llama-server /usr/local/bin/llama-server
COPY server.py /app/server.py
RUN useradd --system --create-home --uid 1000 --shell /usr/sbin/nologin wxdb \
    && chown -R wxdb:wxdb /usr/local/lib/python*/site-packages/rapidocr/models

ENV WHISPER_MODEL=/models/ggml-large-v3-turbo-q5_0.bin \
    WHISPER_LANG=zh \
    WHISPER_THREADS=6 \
    EMBED_MODEL=/models/Qwen3-Embedding-0.6B-Q8_0.gguf \
    EMBED_IDLE_UNLOAD_SECS=300 \
    EMBED_NO_GPU=1 \
    OCR_VERSION=PP-OCRv6 \
    OCR_INSTANCES=1 \
    OCR_CONCURRENCY=10 \
    OCR_INTRA_THREADS=1 \
    PORT=8788

USER wxdb
VOLUME ["/models"]
EXPOSE 8788
STOPSIGNAL SIGTERM
HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 \
    CMD curl -fsS http://127.0.0.1:8788/health >/dev/null || exit 1

CMD ["python3", "-u", "/app/server.py"]
