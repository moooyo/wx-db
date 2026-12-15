# Lightweight local offline Whisper.cpp + RapidOCR (ONNX PP-OCRv4) HTTP sidecar for `wx-db enrich`.
# Exposes:
#   POST /ocr        (raw image bytes -> {"text": "..."})
#   POST /transcribe (raw 16 kHz mono WAV bytes -> {"text": "...", "segments": [{start_ms, end_ms, text}]})
#   GET  /health     ({"ok": true, ...})

FROM debian:bookworm-slim AS whisper-builder

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    cmake \
    g++ \
    git \
    make \
    && rm -rf /var/lib/apt/lists/*

RUN git clone --depth 1 https://github.com/ggml-org/whisper.cpp.git /tmp/whisper.cpp \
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
    pillow \
    rapidocr-onnxruntime

COPY --from=whisper-builder /usr/local/bin/whisper-cli /usr/local/bin/whisper-cli
COPY --from=whisper-builder /usr/local/bin/whisper-server /usr/local/bin/whisper-server
COPY server.py /app/server.py
RUN useradd --system --create-home --uid 1000 --shell /usr/sbin/nologin wxdb \
    && chown -R wxdb:wxdb /app

ENV WHISPER_MODEL=/models/ggml-small-q5_1.bin \
    WHISPER_LANG=zh \
    WHISPER_THREADS=6 \
    PORT=8788

USER wxdb
VOLUME ["/models"]
EXPOSE 8788

CMD ["python3", "-u", "/app/server.py"]
