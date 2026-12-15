#!/usr/bin/env python3
"""Minimal local offline HTTP sidecar providing RapidOCR (/ocr) and whisper.cpp (/transcribe)
for `wx-db enrich --endpoint`.
"""

import io
import json
import os
import subprocess
import sys
import tempfile
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import cv2
import numpy as np
from PIL import Image, ImageFile
from rapidocr_onnxruntime import RapidOCR

ImageFile.LOAD_TRUNCATED_IMAGES = True

WHISPER_BIN = os.environ.get("WHISPER_BIN", "/usr/local/bin/whisper-cli")
WHISPER_MODEL = os.environ.get("WHISPER_MODEL", "/models/ggml-small-q5_1.bin")
WHISPER_LANG = os.environ.get("WHISPER_LANG", "zh")
WHISPER_THREADS = os.environ.get("WHISPER_THREADS", "6")
BIND_ADDR = os.environ.get("ENRICH_BIND", "0.0.0.0")
PORT = int(os.environ.get("PORT", "8788"))

_ocr_engine = None


def get_ocr():
    global _ocr_engine
    if _ocr_engine is None:
        _ocr_engine = RapidOCR()
    return _ocr_engine


def run_ocr(raw_bytes: bytes) -> dict:
    # OpenCV imdecode tolerates trailing padding bytes after PNG IEND / JPEG EOI.
    arr = np.frombuffer(raw_bytes, dtype=np.uint8)
    bgr = cv2.imdecode(arr, cv2.IMREAD_COLOR)
    if bgr is not None:
        rgb = cv2.cvtColor(bgr, cv2.COLOR_BGR2RGB)
    else:
        rgb = np.array(Image.open(io.BytesIO(raw_bytes)).convert("RGB"))
    result, _ = get_ocr()(rgb)
    if not result:
        return {"text": ""}
    lines = [str(item[1]).strip() for item in result if len(item) >= 2 and str(item[1]).strip()]
    return {"text": "\n".join(lines)}


def run_transcribe(raw_bytes: bytes) -> dict:
    if not os.path.isfile(WHISPER_MODEL):
        raise RuntimeError(f"whisper model not found at {WHISPER_MODEL}")
    with tempfile.TemporaryDirectory() as td:
        wav_path = os.path.join(td, "in.wav")
        out_prefix = os.path.join(td, "out")
        with open(wav_path, "wb") as f:
            f.write(raw_bytes)
        cmd = [
            WHISPER_BIN,
            "-m",
            WHISPER_MODEL,
            "-f",
            wav_path,
            "-l",
            WHISPER_LANG,
            "-t",
            WHISPER_THREADS,
            "--output-json",
            "-of",
            out_prefix,
            "-np",
        ]
        proc = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=180)
        if proc.returncode != 0:
            raise RuntimeError(proc.stderr.decode("utf-8", "replace")[:400])
        json_path = out_prefix + ".json"
        with open(json_path, "r", encoding="utf-8") as f:
            data = json.load(f)
        segments = []
        parts = []
        for item in data.get("transcription") or []:
            txt = (item.get("text") or "").strip()
            if not txt:
                continue
            off = item.get("offsets") or {}
            segments.append(
                {
                    "start_ms": int(off.get("from", 0)),
                    "end_ms": int(off.get("to", 0)),
                    "text": txt,
                }
            )
            parts.append(txt)
        return {"text": " ".join(parts), "segments": segments}


class Handler(BaseHTTPRequestHandler):
    def log_message(self, fmt, *args):
        pass

    def _send_json(self, status: int, obj: dict):
        body = json.dumps(obj, ensure_ascii=False).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        if self.path == "/health":
            self._send_json(
                200,
                {
                    "ok": True,
                    "whisper_model_ready": os.path.isfile(WHISPER_MODEL),
                },
            )
        else:
            self._send_json(404, {"error": "not found"})

    def do_POST(self):
        try:
            length = int(self.headers.get("Content-Length") or "0")
        except ValueError:
            self._send_json(400, {"error": "invalid content length"})
            return
        if length <= 0 or length > 64 * 1024 * 1024:
            self._send_json(400, {"error": "invalid content length"})
            return
        raw = self.rfile.read(length)
        try:
            if self.path == "/ocr":
                self._send_json(200, run_ocr(raw))
            elif self.path == "/transcribe":
                self._send_json(200, run_transcribe(raw))
            else:
                self._send_json(404, {"error": "unknown endpoint"})
        except Exception as exc:
            print(f"wx-db-enrich error on {self.path}: {exc}", file=sys.stderr, flush=True)
            self._send_json(500, {"error": "processing failed"})


if __name__ == "__main__":
    print(f"wx-db-enrich listening on {BIND_ADDR}:{PORT}", flush=True)
    ThreadingHTTPServer((BIND_ADDR, PORT), Handler).serve_forever()
