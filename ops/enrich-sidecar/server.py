#!/usr/bin/env python3
"""Minimal local offline HTTP sidecar providing RapidOCR (/ocr) and whisper.cpp (/transcribe)
for `wx-db enrich --endpoint`.

Features:
- Persistent `whisper-server` child process (keeps model resident in GPU/RAM with zero cold-start
  reload per request) with persistent HTTP/1.1 connection reuse, Simplified Chinese punctuation
  prompt support, and fallback to `whisper-cli`.
- Shared thread-safe RapidOCR v3 engine(s) (PP-OCRv6 SMALL on ONNX Runtime by default,
  configurable via `OCR_VERSION` and `OCR_INSTANCES`, defaulting to 1 instance) bounded by a
  concurrency semaphore (`OCR_CONCURRENCY`), cutting OCR model RAM usage by ~90%.
- Bounded `ThreadPoolExecutor` HTTP/1.1 server with keep-alive socket timeouts and graceful
  `SIGTERM`/`SIGINT` shutdown so PID 1 cleans up `whisper-server` reliably.
"""

import atexit
from concurrent.futures import ThreadPoolExecutor
import hmac
import http.client
from http.server import BaseHTTPRequestHandler, HTTPServer
import io
import itertools
import json
import logging
import os
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import uuid
import warnings

OCR_MAX_PIXELS = max(1, int(os.environ.get("OCR_MAX_PIXELS", str(25_000_000))))
OCR_MAX_IMAGE_DIM = max(1, int(os.environ.get("OCR_MAX_IMAGE_DIM", "16384")))

# Configure OpenCV decompression-bomb bounds before importing cv2 so imgcodecs
# rejects oversized images prior to allocating pixel buffers.
os.environ.setdefault("OPENCV_IO_MAX_IMAGE_PIXELS", str(OCR_MAX_PIXELS))
os.environ.setdefault("OPENCV_IO_MAX_IMAGE_WIDTH", str(OCR_MAX_IMAGE_DIM))
os.environ.setdefault("OPENCV_IO_MAX_IMAGE_HEIGHT", str(OCR_MAX_IMAGE_DIM))

import cv2
import numpy as np
from PIL import Image, ImageFile
from rapidocr import ModelType, OCRVersion, RapidOCR

Image.MAX_IMAGE_PIXELS = OCR_MAX_PIXELS
ImageFile.LOAD_TRUNCATED_IMAGES = False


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
OCR_CONCURRENCY = max(
    1, int(os.environ.get("OCR_CONCURRENCY", os.environ.get("OCR_WORKERS", "10")))
)
OCR_INSTANCES = max(1, int(os.environ.get("OCR_INSTANCES", "1")))
OCR_INTRA_THREADS = max(1, int(os.environ.get("OCR_INTRA_THREADS", "1")))
OCR_MAX_SIDE = max(0, int(os.environ.get("OCR_MAX_SIDE", "2560")))
OCR_PREWARM = os.environ.get("OCR_PREWARM", "1") != "0"

HTTP_MAX_WORKERS = max(
    4, int(os.environ.get("HTTP_MAX_WORKERS", str(max(32, OCR_CONCURRENCY * 8))))
)
HTTP_KEEPALIVE_TIMEOUT = max(1.0, float(os.environ.get("HTTP_KEEPALIVE_TIMEOUT", "15")))
MAX_REQUEST_BYTES = max(1, int(os.environ.get("MAX_REQUEST_BYTES", str(64 * 1024 * 1024))))
MAX_OCR_REQUEST_BYTES = max(
    1, int(os.environ.get("MAX_OCR_REQUEST_BYTES", str(32 * 1024 * 1024)))
)
MAX_EMBED_REQUEST_BYTES = max(
    1, int(os.environ.get("MAX_EMBED_REQUEST_BYTES", str(4 * 1024 * 1024)))
)
ENRICH_AUTH_TOKEN = os.environ.get("ENRICH_AUTH_TOKEN", "").strip()

BIND_ADDR = os.environ.get("ENRICH_BIND", "0.0.0.0")
PORT = int(os.environ.get("PORT", "8788"))

_ocr_init_lock = threading.Lock()
_ocr_engines = None
_ocr_semaphore = threading.Semaphore(OCR_CONCURRENCY)
_ocr_rr_counter = itertools.count()

_whisper_lock = threading.Lock()
_whisper_infer_lock = threading.Lock()
_whisper_conn_lock = threading.Lock()
_whisper_proc = None
_whisper_conn = None

EMBED_SERVER_BIN = os.environ.get("EMBED_SERVER_BIN", "/usr/local/bin/llama-server")
EMBED_SERVER_PORT = int(os.environ.get("EMBED_SERVER_PORT", "8790"))
EMBED_MODEL = os.environ.get("EMBED_MODEL", "/models/Qwen3-Embedding-0.6B-Q8_0.gguf")
EMBED_THREADS = os.environ.get("EMBED_THREADS", "4")
EMBED_CTX_SIZE = os.environ.get("EMBED_CTX_SIZE", "4096")
EMBED_BATCH_SIZE = os.environ.get("EMBED_BATCH_SIZE", "2048")
EMBED_UBATCH_SIZE = os.environ.get("EMBED_UBATCH_SIZE", "2048")
EMBED_PARALLEL = os.environ.get("EMBED_PARALLEL", "2")
EMBED_POOLING = os.environ.get("EMBED_POOLING", "").strip()
EMBED_NO_GPU = os.environ.get("EMBED_NO_GPU", "0") == "1"
EMBED_GPU_LAYERS = "0" if EMBED_NO_GPU else os.environ.get("EMBED_GPU_LAYERS", "99")
EMBED_IDLE_UNLOAD_SECS = max(0, int(os.environ.get("EMBED_IDLE_UNLOAD_SECS", "300")))
EMBED_PREWARM = os.environ.get("EMBED_PREWARM", "0") == "1"

_embed_lock = threading.Lock()
_embed_state_lock = threading.Lock()
_embed_proc = None
_embed_inflight = 0
_embed_last_used = 0.0


class TransientError(RuntimeError):
    """Retryable upstream/subprocess failure mapped to HTTP 503."""


class ClientError(RuntimeError):
    """Deterministic client error mapped to an explicit 4xx HTTP status."""

    def __init__(self, status: int, message: str):
        super().__init__(message)
        self.status = status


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


def _get_ocr_engines():
    global _ocr_engines
    if _ocr_engines is None:
        with _ocr_init_lock:
            if _ocr_engines is None:
                _ocr_engines = [_build_ocr_engine() for _ in range(OCR_INSTANCES)]
    return _ocr_engines


def _prewarm_ocr_engines():
    try:
        t0 = time.monotonic()
        _get_ocr_engines()
        print(
            f"ocr engine prewarmed ({OCR_INSTANCES} instance(s), concurrency={OCR_CONCURRENCY} "
            f"in {time.monotonic() - t0:.2f}s)",
            flush=True,
        )
    except Exception as exc:
        print(f"ocr engine prewarm failed: {exc}", file=sys.stderr, flush=True)


def _check_image_dimensions(width: int, height: int) -> None:
    if width <= 0 or height <= 0:
        raise ClientError(400, "invalid image dimensions")
    if width > OCR_MAX_IMAGE_DIM or height > OCR_MAX_IMAGE_DIM:
        raise ClientError(
            413,
            f"image dimensions {width}x{height} exceed max side {OCR_MAX_IMAGE_DIM}",
        )
    pixels = width * height
    if pixels > OCR_MAX_PIXELS:
        raise ClientError(
            413,
            f"image pixel count {pixels} ({width}x{height}) exceeds limit {OCR_MAX_PIXELS}",
        )


def _precheck_image_header(raw_bytes: bytes) -> None:
    """Inspect image dimensions lazily via Pillow without decompressing pixel buffers."""
    if not raw_bytes:
        raise ClientError(400, "empty image payload")
    try:
        with warnings.catch_warnings():
            warnings.simplefilter("ignore", Image.DecompressionBombWarning)
            with Image.open(io.BytesIO(raw_bytes)) as img:
                w, h = img.size
    except Image.DecompressionBombError as exc:
        raise ClientError(413, f"image exceeds pixel limit: {exc}") from exc
    except Exception:
        # Format may be unsupported by Pillow or malformed; let OpenCV / fallback decode handle it.
        return
    _check_image_dimensions(int(w), int(h))


def _decode_image(raw_bytes: bytes, *, prechecked: bool = False) -> np.ndarray:
    if not prechecked:
        _precheck_image_header(raw_bytes)

    # OpenCV imdecode tolerates trailing padding bytes after PNG IEND / JPEG EOI.
    arr = np.frombuffer(raw_bytes, dtype=np.uint8)
    try:
        bgr = cv2.imdecode(arr, cv2.IMREAD_COLOR)
    except cv2.error as exc:
        msg = str(exc)
        if (
            "CV_IO_MAX_IMAGE" in msg
            or "OPENCV_IO_MAX_IMAGE" in msg
            or "validateInputImageSize" in msg
        ):
            raise ClientError(413, f"image exceeds pixel/dimension limit: {msg}") from exc
        raise ClientError(400, f"failed to decode image: {msg}") from exc

    if bgr is not None:
        h, w = bgr.shape[:2]
        _check_image_dimensions(int(w), int(h))
        if OCR_MAX_SIDE > 0:
            longest = max(h, w)
            if longest > OCR_MAX_SIDE:
                scale = OCR_MAX_SIDE / float(longest)
                bgr = cv2.resize(
                    bgr,
                    (max(1, int(w * scale)), max(1, int(h * scale))),
                    interpolation=cv2.INTER_AREA,
                )
        rgb = cv2.cvtColor(bgr, cv2.COLOR_BGR2RGB)
        del bgr
        return rgb

    try:
        with warnings.catch_warnings():
            warnings.simplefilter("ignore", Image.DecompressionBombWarning)
            with Image.open(io.BytesIO(raw_bytes)) as img:
                w, h = img.size
                _check_image_dimensions(int(w), int(h))
                rgb = np.array(img.convert("RGB"))
    except ClientError:
        raise
    except Image.DecompressionBombError as exc:
        raise ClientError(413, f"image exceeds pixel limit: {exc}") from exc
    except Exception as exc:
        raise ClientError(400, f"failed to decode image: {exc}") from exc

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
    return rgb


def run_ocr(raw_bytes: bytes) -> dict:
    # Reject oversized images from header metadata before occupying an OCR concurrency slot.
    _precheck_image_header(raw_bytes)

    engines = _get_ocr_engines()
    engine = engines[0] if len(engines) == 1 else engines[next(_ocr_rr_counter) % len(engines)]
    with _ocr_semaphore:
        rgb = None
        try:
            rgb = _decode_image(raw_bytes, prechecked=True)
            res = engine(rgb)
        finally:
            rgb = None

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


def _close_whisper_conn():
    global _whisper_conn
    with _whisper_conn_lock:
        conn = _whisper_conn
        _whisper_conn = None
    if conn is not None:
        try:
            conn.close()
        except Exception:
            pass


def _take_whisper_conn() -> tuple[http.client.HTTPConnection, bool]:
    global _whisper_conn
    with _whisper_conn_lock:
        conn = _whisper_conn
        _whisper_conn = None
    if conn is not None:
        return conn, True
    return http.client.HTTPConnection("127.0.0.1", WHISPER_SERVER_PORT, timeout=180), False


def _return_whisper_conn(conn: http.client.HTTPConnection):
    global _whisper_conn
    replaced = None
    with _whisper_conn_lock:
        replaced = _whisper_conn
        _whisper_conn = conn
    if replaced is not None:
        try:
            replaced.close()
        except Exception:
            pass


def _ensure_whisper_server() -> bool:
    global _whisper_proc
    if not _can_use_whisper_server():
        return False
    with _whisper_lock:
        if _whisper_proc is not None and _whisper_proc.poll() is None:
            return True
        _close_whisper_conn()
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
    _close_whisper_conn()
    with _whisper_lock:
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


def _can_use_embed_server() -> bool:
    return (
        os.path.isfile(EMBED_SERVER_BIN)
        and os.access(EMBED_SERVER_BIN, os.X_OK)
        and os.path.isfile(EMBED_MODEL)
    )


def _embed_health_ready(timeout: float = 0.5) -> bool:
    conn = None
    try:
        conn = http.client.HTTPConnection("127.0.0.1", EMBED_SERVER_PORT, timeout=timeout)
        conn.request("GET", "/health")
        resp = conn.getresponse()
        resp.read()
        return resp.status == 200
    except OSError:
        return False
    except http.client.HTTPException:
        return False
    finally:
        if conn is not None:
            try:
                conn.close()
            except Exception:
                pass


def _ensure_embed_server() -> bool:
    global _embed_proc, _embed_last_used
    if not _can_use_embed_server():
        return False
    with _embed_lock:
        if _embed_proc is not None and _embed_proc.poll() is None:
            return True
        cmd = [
            EMBED_SERVER_BIN,
            "-m",
            EMBED_MODEL,
            "--embedding",
            "-c",
            EMBED_CTX_SIZE,
            "-b",
            EMBED_BATCH_SIZE,
            "-ub",
            EMBED_UBATCH_SIZE,
            "-np",
            EMBED_PARALLEL,
            "-ngl",
            EMBED_GPU_LAYERS,
            "-t",
            EMBED_THREADS,
            "--host",
            "127.0.0.1",
            "--port",
            str(EMBED_SERVER_PORT),
        ]
        if EMBED_POOLING:
            cmd.extend(["--pooling", EMBED_POOLING])
        print(f"starting llama-server (embedding): {' '.join(cmd)}", flush=True)
        _embed_proc = subprocess.Popen(cmd, stdout=sys.stdout, stderr=sys.stderr)
        deadline = time.monotonic() + 60.0
        while time.monotonic() < deadline:
            if _embed_proc.poll() is not None:
                print(
                    f"llama-server exited early with code {_embed_proc.returncode}",
                    file=sys.stderr,
                    flush=True,
                )
                _embed_proc = None
                return False
            if _embed_health_ready(timeout=0.5):
                with _embed_state_lock:
                    _embed_last_used = time.monotonic()
                print("llama-server (embedding) is ready", flush=True)
                return True
            time.sleep(0.15)
        print("llama-server timed out waiting for /health 200", file=sys.stderr, flush=True)
        proc = _embed_proc
        _embed_proc = None
        if proc is not None and proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5)
        return False


def _stop_embed_server(reason: str = "shutdown"):
    global _embed_proc
    with _embed_lock:
        proc = _embed_proc
        _embed_proc = None
    if proc is not None and proc.poll() is None:
        print(f"stopping llama-server (embedding): {reason}", flush=True)
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5)


atexit.register(_stop_embed_server)


def _embed_idle_watchdog(stop_event: threading.Event):
    global _embed_proc
    while not stop_event.wait(15.0):
        if EMBED_IDLE_UNLOAD_SECS <= 0:
            continue
        should_unload = False
        with _embed_state_lock:
            if (
                _embed_proc is not None
                and _embed_proc.poll() is None
                and _embed_inflight == 0
                and _embed_last_used > 0.0
                and (time.monotonic() - _embed_last_used) >= EMBED_IDLE_UNLOAD_SECS
            ):
                should_unload = True
        if should_unload:
            with _embed_lock:
                with _embed_state_lock:
                    still_idle = (
                        _embed_proc is not None
                        and _embed_proc.poll() is None
                        and _embed_inflight == 0
                        and (time.monotonic() - _embed_last_used) >= EMBED_IDLE_UNLOAD_SECS
                    )
                    proc = _embed_proc if still_idle else None
                    if proc is not None:
                        _embed_proc = None
                if proc is not None:
                    print(
                        f"unloading llama-server after {EMBED_IDLE_UNLOAD_SECS}s idle",
                        flush=True,
                    )
                    proc.terminate()
                    try:
                        proc.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        proc.kill()
                        proc.wait(timeout=5)


def run_embeddings(raw_json_bytes: bytes) -> tuple[int, bytes]:
    global _embed_inflight, _embed_last_used
    if not os.path.isfile(EMBED_MODEL):
        raise TransientError(f"embedding model not found at {EMBED_MODEL}")
    with _embed_state_lock:
        _embed_inflight += 1
        _embed_last_used = time.monotonic()
    try:
        if not _ensure_embed_server():
            raise TransientError("failed to start llama-server for embeddings")
        conn = http.client.HTTPConnection("127.0.0.1", EMBED_SERVER_PORT, timeout=180)
        try:
            headers = {
                "Content-Type": "application/json",
                "Content-Length": str(len(raw_json_bytes)),
                "Connection": "close",
            }
            conn.request("POST", "/v1/embeddings", body=raw_json_bytes, headers=headers)
            resp = conn.getresponse()
            body = resp.read()
            if resp.status >= 500 or resp.status == 429:
                raise TransientError(
                    f"llama-server HTTP {resp.status}: {body.decode('utf-8', 'replace')[:300]}"
                )
            return resp.status, body
        except (OSError, TimeoutError, http.client.HTTPException) as exc:
            _stop_embed_server("connection failure")
            raise TransientError(f"llama-server connection failed: {exc}") from exc
        finally:
            try:
                conn.close()
            except Exception:
                pass
    finally:
        with _embed_state_lock:
            _embed_inflight = max(0, _embed_inflight - 1)
            _embed_last_used = time.monotonic()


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


def _run_transcribe_server_locked(raw_bytes: bytes) -> dict:
    body, content_type = _encode_multipart(raw_bytes)
    headers = {
        "Content-Type": content_type,
        "Content-Length": str(len(body)),
        "Connection": "keep-alive",
    }
    payload = None
    for _ in range(2):
        conn, reused = _take_whisper_conn()
        keep_conn = False
        try:
            conn.request("POST", "/inference", body=body, headers=headers)
            resp = conn.getresponse()
            payload = resp.read()
            keep_conn = not resp.will_close
            if resp.status >= 500 or resp.status == 429:
                raise TransientError(
                    f"whisper-server HTTP {resp.status}: {payload.decode('utf-8', 'replace')[:300]}"
                )
            if resp.status != 200:
                raise RuntimeError(
                    f"whisper-server HTTP {resp.status}: {payload.decode('utf-8', 'replace')[:300]}"
                )
            break
        except (
            http.client.RemoteDisconnected,
            http.client.BadStatusLine,
            BrokenPipeError,
            ConnectionResetError,
        ) as exc:
            keep_conn = False
            if reused:
                # Stale keep-alive socket; retry once on a fresh connection.
                continue
            _stop_whisper_server()
            raise TransientError(f"whisper-server connection failed: {exc}") from exc
        except (OSError, TimeoutError, http.client.HTTPException) as exc:
            keep_conn = False
            # Reset crashed/wedged child so the next retry restarts whisper-server cleanly.
            _stop_whisper_server()
            raise TransientError(f"whisper-server connection failed: {exc}") from exc
        finally:
            if keep_conn:
                _return_whisper_conn(conn)
            else:
                try:
                    conn.close()
                except Exception:
                    pass
    return _parse_whisper_server_json(json.loads(payload.decode("utf-8")))


def _run_transcribe_cli_locked(raw_bytes: bytes) -> dict:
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
    # Check/restart whisper-server inside `_whisper_infer_lock` so a queued request after
    # an earlier crash restarts the child cleanly instead of failing with 503.
    with _whisper_infer_lock:
        if _ensure_whisper_server():
            return _run_transcribe_server_locked(raw_bytes)
        return _run_transcribe_cli_locked(raw_bytes)


class EnrichHTTPServer(HTTPServer):
    allow_reuse_address = True
    request_queue_size = 128

    def __init__(self, server_address, RequestHandlerClass, max_workers: int = HTTP_MAX_WORKERS):
        self._executor = ThreadPoolExecutor(
            max_workers=max_workers, thread_name_prefix="enrich-http"
        )
        self.shutting_down = threading.Event()
        self._idle_lock = threading.Lock()
        self._idle_sockets: set[socket.socket] = set()
        super().__init__(server_address, RequestHandlerClass)

    def mark_socket_idle(self, sock: socket.socket) -> bool:
        with self._idle_lock:
            if self.shutting_down.is_set():
                return False
            self._idle_sockets.add(sock)
            return True

    def unmark_socket_idle(self, sock: socket.socket):
        with self._idle_lock:
            self._idle_sockets.discard(sock)

    def begin_shutdown(self):
        with self._idle_lock:
            self.shutting_down.set()
            idle = list(self._idle_sockets)
            self._idle_sockets.clear()
        for sock in idle:
            try:
                sock.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass

    def process_request(self, request, client_address):
        if self.shutting_down.is_set():
            self.shutdown_request(request)
            return
        try:
            self._executor.submit(self._process_request_thread, request, client_address)
        except RuntimeError:
            self.shutdown_request(request)

    def _process_request_thread(self, request, client_address):
        try:
            self.finish_request(request, client_address)
        except Exception:
            self.handle_error(request, client_address)
        finally:
            self.unmark_socket_idle(request)
            self.shutdown_request(request)

    def server_close(self):
        self.begin_shutdown()
        super().server_close()
        self._executor.shutdown(wait=True, cancel_futures=False)


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    timeout = HTTP_KEEPALIVE_TIMEOUT

    def log_message(self, fmt, *args):
        pass

    def handle_one_request(self):
        if not self.server.mark_socket_idle(self.connection):
            self.close_connection = True
            return
        try:
            super().handle_one_request()
        except OSError:
            if self.server.shutting_down.is_set():
                self.close_connection = True
                return
            raise
        finally:
            self.server.unmark_socket_idle(self.connection)

    def parse_request(self):
        self.server.unmark_socket_idle(self.connection)
        return super().parse_request()

    def _send_json(
        self,
        status: int,
        obj: dict,
        close: bool = False,
        extra_headers: dict[str, str] | None = None,
    ):
        body = json.dumps(obj, ensure_ascii=False).encode("utf-8")
        client_wants_close = (self.headers.get("Connection") or "").lower() == "close"
        should_close = close or client_wants_close or self.server.shutting_down.is_set()
        if should_close:
            self.close_connection = True
        self.send_response(status)
        self.send_header("Content-Type", "application/json; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        if extra_headers:
            for k, v in extra_headers.items():
                self.send_header(k, v)
        if should_close:
            self.send_header("Connection", "close")
        self.end_headers()
        try:
            self.wfile.write(body)
        except (BrokenPipeError, ConnectionResetError):
            self.close_connection = True

    def _check_auth(self, close_on_fail: bool = False) -> bool:
        expected = ENRICH_AUTH_TOKEN
        if not expected:
            return True
        auth = self.headers.get("Authorization") or ""
        scheme, sep, token = auth.partition(" ")
        if (
            sep != " "
            or scheme.lower() != "bearer"
            or not token
            or not hmac.compare_digest(token.encode("utf-8"), expected.encode("utf-8"))
        ):
            self._send_json(
                401,
                {"error": "unauthorized"},
                close=close_on_fail,
                extra_headers={"WWW-Authenticate": "Bearer"},
            )
            return False
        return True

    def _read_body(self, max_bytes: int | None = None) -> bytes | None:
        limit = MAX_REQUEST_BYTES if max_bytes is None else min(max_bytes, MAX_REQUEST_BYTES)
        if self.headers.get("Transfer-Encoding"):
            self._send_json(
                400, {"error": "chunked transfer encoding not supported"}, close=True
            )
            return None
        cl_values = self.headers.get_all("Content-Length") or []
        if len(cl_values) != 1:
            self._send_json(400, {"error": "invalid content length"}, close=True)
            return None
        cl_str = cl_values[0].strip()
        if not cl_str or not cl_str.isascii() or not cl_str.isdigit():
            self._send_json(400, {"error": "invalid content length"}, close=True)
            return None
        length = int(cl_str)
        if length <= 0:
            self._send_json(400, {"error": "invalid content length"}, close=True)
            return None
        if length > limit:
            self._send_json(
                413,
                {"error": f"payload too large (max {limit} bytes)"},
                close=True,
            )
            return None
        raw = self.rfile.read(length)
        if len(raw) != length:
            self._send_json(400, {"error": "truncated request body"}, close=True)
            return None
        return raw

    def do_GET(self):
        if self.path == "/health":
            proc = _whisper_proc
            server_ready = proc is not None and proc.poll() is None
            eproc = _embed_proc
            embed_loaded = eproc is not None and eproc.poll() is None
            self._send_json(
                200,
                {
                    "ok": True,
                    "whisper_model_ready": os.path.isfile(WHISPER_MODEL),
                    "whisper_model": os.path.basename(WHISPER_MODEL),
                    "whisper_backend": "server" if server_ready else "cli",
                    "embed_model_ready": os.path.isfile(EMBED_MODEL),
                    "embed_model": os.path.basename(EMBED_MODEL),
                    "embed_loaded": embed_loaded,
                    "embed_idle_unload_secs": EMBED_IDLE_UNLOAD_SECS,
                    "ocr_version": OCR_VERSION_STR,
                    "ocr_engine": "onnxruntime",
                    "ocr_instances": OCR_INSTANCES,
                    "ocr_concurrency": OCR_CONCURRENCY,
                    "ocr_workers": OCR_CONCURRENCY,
                    "ocr_max_side": OCR_MAX_SIDE,
                    "ocr_max_pixels": OCR_MAX_PIXELS,
                    "max_request_bytes": MAX_REQUEST_BYTES,
                    "http_max_workers": HTTP_MAX_WORKERS,
                },
            )
        else:
            if not self._check_auth():
                return
            self._send_json(404, {"error": "not found"})

    def _send_raw_json(self, status: int, body: bytes, close: bool = False):
        client_wants_close = (self.headers.get("Connection") or "").lower() == "close"
        should_close = close or client_wants_close or self.server.shutting_down.is_set()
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

    def do_POST(self):
        if not self._check_auth(close_on_fail=True):
            return
        if self.path == "/ocr":
            max_bytes = MAX_OCR_REQUEST_BYTES
        elif self.path == "/transcribe":
            max_bytes = MAX_REQUEST_BYTES
        elif self.path in ("/v1/embeddings", "/embed"):
            max_bytes = MAX_EMBED_REQUEST_BYTES
        else:
            self._send_json(404, {"error": "unknown endpoint"}, close=True)
            return
        raw = self._read_body(max_bytes=max_bytes)
        if raw is None:
            return
        try:
            if self.path == "/ocr":
                self._send_json(200, run_ocr(raw))
            elif self.path == "/transcribe":
                self._send_json(200, run_transcribe(raw))
            elif self.path in ("/v1/embeddings", "/embed"):
                status, body = run_embeddings(raw)
                self._send_raw_json(status, body)
        except ClientError as exc:
            self._send_json(exc.status, {"error": str(exc)[:300]})
        except (TransientError, subprocess.TimeoutExpired) as exc:
            print(
                f"wx-db-enrich transient error on {self.path}: {exc}",
                file=sys.stderr,
                flush=True,
            )
            self._send_json(503, {"error": str(exc)[:300]})
        except Exception as exc:
            print(f"wx-db-enrich error on {self.path}: {exc}", file=sys.stderr, flush=True)
            self._send_json(500, {"error": f"processing failed: {exc}"[:300]})


def _prewarm_whisper_server():
    try:
        _ensure_whisper_server()
    except Exception as exc:
        print(f"whisper-server prewarm failed: {exc}", file=sys.stderr, flush=True)


def main():
    # Bind the HTTP listener first so `/health` and `/ocr` respond immediately while
    # whisper-server and RapidOCR warm up in background daemon threads.
    server = EnrichHTTPServer((BIND_ADDR, PORT), Handler, max_workers=HTTP_MAX_WORKERS)
    if _can_use_whisper_server():
        threading.Thread(
            target=_prewarm_whisper_server, name="whisper-prewarm", daemon=True
        ).start()
    if OCR_PREWARM:
        threading.Thread(target=_prewarm_ocr_engines, name="ocr-prewarm", daemon=True).start()
    embed_watchdog_stop = threading.Event()
    if EMBED_IDLE_UNLOAD_SECS > 0:
        threading.Thread(
            target=_embed_idle_watchdog,
            args=(embed_watchdog_stop,),
            name="embed-idle-watchdog",
            daemon=True,
        ).start()
    elif EMBED_PREWARM and _can_use_embed_server():
        threading.Thread(
            target=_ensure_embed_server, name="embed-prewarm", daemon=True
        ).start()
    shutdown_started = threading.Event()

    def _handle_shutdown_signal(signum, _frame):
        if shutdown_started.is_set():
            return
        shutdown_started.set()
        sig_name = signal.Signals(signum).name

        def _do_shutdown():
            print(f"wx-db-enrich received {sig_name}, shutting down gracefully", flush=True)
            server.begin_shutdown()
            server.shutdown()

        # server.shutdown() must run off the main serve_forever() thread to avoid deadlock.
        threading.Thread(target=_do_shutdown, name="http-shutdown", daemon=True).start()

    signal.signal(signal.SIGTERM, _handle_shutdown_signal)
    signal.signal(signal.SIGINT, _handle_shutdown_signal)

    print(
        f"wx-db-enrich listening on {BIND_ADDR}:{PORT} "
        f"(ocr={OCR_VERSION_STR}, ocr_instances={OCR_INSTANCES}, "
        f"ocr_concurrency={OCR_CONCURRENCY}, ocr_intra_threads={OCR_INTRA_THREADS}, "
        f"ocr_max_side={OCR_MAX_SIDE}, http_max_workers={HTTP_MAX_WORKERS})",
        flush=True,
    )
    try:
        server.serve_forever()
    finally:
        embed_watchdog_stop.set()
        server.server_close()
        _stop_embed_server("shutdown")
        _stop_whisper_server()
        print("wx-db-enrich stopped", flush=True)


if __name__ == "__main__":
    main()
