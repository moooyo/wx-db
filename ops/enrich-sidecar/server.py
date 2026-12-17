#!/usr/bin/env python3
"""Minimal local offline HTTP sidecar providing RapidOCR (/ocr) and whisper.cpp (/transcribe)
for `wx-db enrich --endpoint`.

Features:
- Persistent `whisper-server` child process (keeps model resident in GPU/RAM with zero cold-start
  reload per request), with Simplified Chinese punctuation prompt support and fallback to `whisper-cli`.
- Thread-safe pool of RapidOCR v3 workers (PP-OCRv6 SMALL on ONNX Runtime by default,
  configurable via `OCR_VERSION`) with explicit ONNX Runtime intra/inter op thread limits.
"""

import atexit
import http.client
import io
import json
import logging
import os
import queue
import socket
import subprocess
import sys
import tempfile
import threading
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import cv2
import numpy as np
from PIL import Image, ImageFile
from rapidocr import ModelType, OCRVersion, RapidOCR

ImageFile.LOAD_TRUNCATED_IMAGES = True


class _SuppressEmptyOcrWarning(logging.Filter):
    def filter(self, record: logging.LogRecord) -> bool:
        if record.levelno == logging.WARNING:
            msg = record.getMessage()
            if "result is empty" in msg:
                return False
        return True


logging.getLogger("RapidOCR").addFilter(_SuppressEmptyOcrWarning())

WHISPER_BIN = os.environ.get("WHISPER_BIN", "/usr/local/bin/whisper-cli")
WHISPER_SERVER_BIN = os.environ.get("WHISPER_SERVER_BIN", "/usr/local/bin/whisper-server")
WHISPER_USE_SERVER = os.environ.get("WHISPER_USE_SERVER", "1") != "0"
WHISPER_SERVER_PORT = int(os.environ.get("WHISPER_SERVER_PORT", "8789"))
WHISPER_MODEL = os.environ.get("WHISPER_MODEL", "/models/ggml-large-v3-turbo-q5_0.bin")
WHISPER_LANG = os.environ.get("WHISPER_LANG", "zh")
WHISPER_THREADS = os.environ.get("WHISPER_THREADS", "4")
WHISPER_NO_GPU = os.environ.get("WHISPER_NO_GPU", "0") == "1"
_DEFAULT_ZH_PROMPT = "以下是普通话的句子，使用简体中文和规范标点符号。"
WHISPER_PROMPT = os.environ.get(
    "WHISPER_PROMPT",
    _DEFAULT_ZH_PROMPT if WHISPER_LANG.lower().startswith("zh") else "",
)

OCR_VERSION_STR = os.environ.get("OCR_VERSION", "PP-OCRv6").strip()
OCR_WORKERS = max(1, int(os.environ.get("OCR_WORKERS", "10")))
OCR_INTRA_THREADS = max(1, int(os.environ.get("OCR_INTRA_THREADS", "1")))
OCR_MAX_SIDE = max(0, int(os.environ.get("OCR_MAX_SIDE", "2560")))
OCR_PREWARM = os.environ.get("OCR_PREWARM", "1") != "0"

BIND_ADDR = os.environ.get("ENRICH_BIND", "0.0.0.0")
PORT = int(os.environ.get("PORT", "8788"))

_ocr_pool_lock = threading.Lock()
_ocr_pool = None

_whisper_lock = threading.Lock()
_whisper_infer_lock = threading.Lock()
_whisper_proc = None


class TransientError(RuntimeError):
    """Retryable upstream/subprocess failure mapped to HTTP 503."""


def _resolve_ocr_version():
    key = OCR_VERSION_STR.upper().replace("-", "").replace("_", "")
    if key == "PPOCRV6":
        return OCRVersion.PPOCRV6, ModelType.SMALL
    if key == "PPOCRV4":
        return OCRVersion.PPOCRV4, ModelType.MOBILE
    return OCRVersion.PPOCRV5, ModelType.MOBILE


def _build_ocr_engine():
    ver, mtype = _resolve_ocr_version()
    # Keep ONNX Runtime as the sole OCR backend: OpenVINO CPU grows memory without bound
    # on varied chat image dimensions (per-worker oneDNN dynamic-shape kernel caches).
    return RapidOCR(
        params={
            "Global.log_level": "warning",
            "Det.ocr_version": ver,
            "Det.model_type": mtype,
            "Rec.ocr_version": ver,
            "Rec.model_type": mtype,
            "EngineConfig.onnxruntime.intra_op_num_threads": OCR_INTRA_THREADS,
            "EngineConfig.onnxruntime.inter_op_num_threads": 1,
        }
    )


def _get_ocr_pool():
    global _ocr_pool
    if _ocr_pool is None:
        with _ocr_pool_lock:
            if _ocr_pool is None:
                pool = queue.Queue(maxsize=OCR_WORKERS)
                for _ in range(OCR_WORKERS):
                    pool.put(_build_ocr_engine())
                _ocr_pool = pool
    return _ocr_pool


def _prewarm_ocr_pool():
    try:
        t0 = time.monotonic()
        _get_ocr_pool()
        print(
            f"ocr pool prewarmed ({OCR_WORKERS} workers in {time.monotonic() - t0:.2f}s)",
            flush=True,
        )
    except Exception as exc:
        print(f"ocr pool prewarm failed: {exc}", file=sys.stderr, flush=True)


def run_ocr(raw_bytes: bytes) -> dict:
    # OpenCV imdecode tolerates trailing padding bytes after PNG IEND / JPEG EOI.
    arr = np.frombuffer(raw_bytes, dtype=np.uint8)
    bgr = cv2.imdecode(arr, cv2.IMREAD_COLOR)
    if bgr is not None:
        rgb = cv2.cvtColor(bgr, cv2.COLOR_BGR2RGB)
    else:
        rgb = np.array(Image.open(io.BytesIO(raw_bytes)).convert("RGB"))

    if OCR_MAX_SIDE > 0:
        h, w = rgb.shape[:2]
        longest = max(h, w)
        if longest > OCR_MAX_SIDE:
            scale = OCR_MAX_SIDE / float(longest)
            rgb = cv2.resize(
                rgb,
                (max(1, int(w * scale)), max(1, int(h * scale))),
                interpolation=cv2.INTER_AREA,
            )

    pool = _get_ocr_pool()
    engine = pool.get()
    try:
        res = engine(rgb)
    finally:
        pool.put(engine)

    txts = getattr(res, "txts", None)
    if not txts:
        return {"text": ""}
    lines = [str(t).strip() for t in txts if str(t).strip()]
    return {"text": "\n".join(lines)}


def _can_use_whisper_server() -> bool:
    return (
        WHISPER_USE_SERVER
        and os.path.isfile(WHISPER_SERVER_BIN)
        and os.access(WHISPER_SERVER_BIN, os.X_OK)
        and os.path.isfile(WHISPER_MODEL)
    )


def _port_open(host: str, port: int, timeout: float = 0.5) -> bool:
    try:
        with socket.create_connection((host, port), timeout=timeout):
            return True
    except OSError:
        return False


def _ensure_whisper_server() -> bool:
    global _whisper_proc
    if not _can_use_whisper_server():
        return False
    with _whisper_lock:
        if _whisper_proc is not None and _whisper_proc.poll() is None:
            return True
        cmd = [
            WHISPER_SERVER_BIN,
            "-m",
            WHISPER_MODEL,
            "-l",
            WHISPER_LANG,
            "-t",
            WHISPER_THREADS,
            "--host",
            "127.0.0.1",
            "--port",
            str(WHISPER_SERVER_PORT),
        ]
        if WHISPER_PROMPT:
            cmd.extend(["--prompt", WHISPER_PROMPT, "--carry-initial-prompt"])
        if WHISPER_NO_GPU:
            cmd.append("--no-gpu")
        print(f"starting whisper-server: {' '.join(cmd)}", flush=True)
        _whisper_proc = subprocess.Popen(cmd, stdout=sys.stdout, stderr=sys.stderr)
        deadline = time.monotonic() + 45.0
        while time.monotonic() < deadline:
            if _whisper_proc.poll() is not None:
                print(
                    f"whisper-server exited early with code {_whisper_proc.returncode}",
                    file=sys.stderr,
                    flush=True,
                )
                _whisper_proc = None
                return False
            if _port_open("127.0.0.1", WHISPER_SERVER_PORT):
                print("whisper-server is ready", flush=True)
                return True
            time.sleep(0.2)
        print("whisper-server timed out waiting for port", file=sys.stderr, flush=True)
        proc = _whisper_proc
        _whisper_proc = None
        if proc is not None and proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5)
        return False


def _stop_whisper_server():
    global _whisper_proc
    proc = _whisper_proc
    _whisper_proc = None
    if proc is not None and proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5)


atexit.register(_stop_whisper_server)


def _encode_multipart(wav_bytes: bytes) -> tuple[bytes, str]:
    boundary = f"----wxdb{uuid.uuid4().hex}"
    b = boundary.encode("ascii")
    parts = [
        b"--" + b + b"\r\n"
        b'Content-Disposition: form-data; name="response_format"\r\n\r\n'
        b"verbose_json\r\n",
        b"--" + b + b"\r\n"
        b'Content-Disposition: form-data; name="temperature"\r\n\r\n'
        b"0.0\r\n",
        b"--" + b + b"\r\n"
        b'Content-Disposition: form-data; name="file"; filename="in.wav"\r\n'
        b"Content-Type: audio/wav\r\n\r\n" + wav_bytes + b"\r\n",
        b"--" + b + b"--\r\n",
    ]
    return b"".join(parts), f"multipart/form-data; boundary={boundary}"


def _parse_whisper_server_json(data: dict) -> dict:
    segments = []
    parts = []
    raw_segs = data.get("segments") or data.get("transcription") or []
    for item in raw_segs:
        txt = (item.get("text") or "").strip()
        if not txt:
            continue
        if "offsets" in item and isinstance(item["offsets"], dict):
            start_ms = int(item["offsets"].get("from", 0))
            end_ms = int(item["offsets"].get("to", 0))
        elif "start" in item or "end" in item:
            start_ms = int(round(float(item.get("start", 0.0)) * 1000.0))
            end_ms = int(round(float(item.get("end", 0.0)) * 1000.0))
        else:
            start_ms = int(item.get("t0", 0)) * 10
            end_ms = int(item.get("t1", 0)) * 10
        segments.append({"start_ms": start_ms, "end_ms": end_ms, "text": txt})
        parts.append(txt)
    full_text = " ".join(parts).strip() if parts else (data.get("text") or "").strip()
    return {"text": full_text, "segments": segments}


def _run_transcribe_server(raw_bytes: bytes) -> dict:
    body, content_type = _encode_multipart(raw_bytes)
    with _whisper_infer_lock:
        conn = http.client.HTTPConnection("127.0.0.1", WHISPER_SERVER_PORT, timeout=180)
        try:
            conn.request(
                "POST",
                "/inference",
                body=body,
                headers={
                    "Content-Type": content_type,
                    "Content-Length": str(len(body)),
                },
            )
            resp = conn.getresponse()
            payload = resp.read()
            if resp.status >= 500 or resp.status == 429:
                raise TransientError(
                    f"whisper-server HTTP {resp.status}: {payload.decode('utf-8', 'replace')[:300]}"
                )
            if resp.status != 200:
                raise RuntimeError(
                    f"whisper-server HTTP {resp.status}: {payload.decode('utf-8', 'replace')[:300]}"
                )
        except (OSError, TimeoutError, http.client.HTTPException) as exc:
            # Reset crashed/wedged child so the next retry restarts whisper-server cleanly.
            with _whisper_lock:
                _stop_whisper_server()
            raise TransientError(f"whisper-server connection failed: {exc}") from exc
        finally:
            conn.close()
    return _parse_whisper_server_json(json.loads(payload.decode("utf-8")))


def _run_transcribe_cli(raw_bytes: bytes) -> dict:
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
        if WHISPER_PROMPT:
            cmd.extend(["--prompt", WHISPER_PROMPT])
        if WHISPER_NO_GPU:
            cmd.append("--no-gpu")
        proc = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=180)
        if proc.returncode != 0:
            raise RuntimeError(proc.stderr.decode("utf-8", "replace")[:400])
        json_path = out_prefix + ".json"
        with open(json_path, "r", encoding="utf-8") as f:
            data = json.load(f)
        return _parse_whisper_server_json(data)


def run_transcribe(raw_bytes: bytes) -> dict:
    if not os.path.isfile(WHISPER_MODEL):
        raise RuntimeError(f"whisper model not found at {WHISPER_MODEL}")
    if _ensure_whisper_server():
        return _run_transcribe_server(raw_bytes)
    return _run_transcribe_cli(raw_bytes)


class EnrichHTTPServer(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True
    request_queue_size = 128


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        pass

    def _send_json(self, status: int, obj: dict, close: bool = False):
        body = json.dumps(obj, ensure_ascii=False).encode("utf-8")
        client_wants_close = (self.headers.get("Connection") or "").lower() == "close"
        should_close = close or client_wants_close
        if should_close:
            self.close_connection = True
        self.send_response(status)
        self.send_header("Content-Type", "application/json; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        if should_close:
            self.send_header("Connection", "close")
        self.end_headers()
        try:
            self.wfile.write(body)
        except (BrokenPipeError, ConnectionResetError):
            self.close_connection = True

    def do_GET(self):
        if self.path == "/health":
            server_ready = _whisper_proc is not None and _whisper_proc.poll() is None
            self._send_json(
                200,
                {
                    "ok": True,
                    "whisper_model_ready": os.path.isfile(WHISPER_MODEL),
                    "whisper_model": os.path.basename(WHISPER_MODEL),
                    "whisper_backend": "server" if server_ready else "cli",
                    "ocr_version": OCR_VERSION_STR,
                    "ocr_engine": "onnxruntime",
                    "ocr_workers": OCR_WORKERS,
                    "ocr_max_side": OCR_MAX_SIDE,
                },
            )
        else:
            self._send_json(404, {"error": "not found"})

    def do_POST(self):
        try:
            length = int(self.headers.get("Content-Length") or "0")
        except ValueError:
            self._send_json(400, {"error": "invalid content length"}, close=True)
            return
        if length <= 0 or length > 64 * 1024 * 1024:
            self._send_json(400, {"error": "invalid content length"}, close=True)
            return
        raw = self.rfile.read(length)
        if len(raw) != length:
            self._send_json(400, {"error": "truncated request body"}, close=True)
            return
        try:
            if self.path == "/ocr":
                self._send_json(200, run_ocr(raw))
            elif self.path == "/transcribe":
                self._send_json(200, run_transcribe(raw))
            else:
                self._send_json(404, {"error": "unknown endpoint"})
        except (TransientError, subprocess.TimeoutExpired) as exc:
            print(f"wx-db-enrich transient error on {self.path}: {exc}", file=sys.stderr, flush=True)
            self._send_json(503, {"error": str(exc)[:300]})
        except Exception as exc:
            print(f"wx-db-enrich error on {self.path}: {exc}", file=sys.stderr, flush=True)
            self._send_json(500, {"error": f"processing failed: {exc}"[:300]})


if __name__ == "__main__":
    if _can_use_whisper_server():
        _ensure_whisper_server()
    if OCR_PREWARM:
        threading.Thread(target=_prewarm_ocr_pool, name="ocr-prewarm", daemon=True).start()
    print(
        f"wx-db-enrich listening on {BIND_ADDR}:{PORT} "
        f"(ocr={OCR_VERSION_STR}, ocr_workers={OCR_WORKERS}, ocr_intra_threads={OCR_INTRA_THREADS}, "
        f"ocr_max_side={OCR_MAX_SIDE})",
        flush=True,
    )
    EnrichHTTPServer((BIND_ADDR, PORT), Handler).serve_forever()
