#!/usr/bin/env python3
"""Live end-to-end verification suite for Toolcase Gateway Muse AI image & video APIs.

Tests against a live running toolcase-gateway HTTP server:
  1. Image generation (text-to-image)
  2. Image generation with attached image file (multipart/form-data)
  3. Video generation with attached image file (multipart/form-data, 10s)
  4. Multi-scene 20s video (2 x 10s auto-expanded)
  5. Multi-scene 30s video (3 x 10s auto-expanded)
  6. Multi-scene 1-Min Short (6 x 10s explicit scene turns with last-frame continuity)

Usage:
  python3 scripts/test_muse_live_e2e.py [--base-url http://127.0.0.1:28130] [--only image,image-attach,video-attach,video-20s,video-30s,video-60s]
"""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any


def _load_api_key(env_path: Path) -> str:
    for key in ("GW_API_KEY", "TOOLCASE_API_KEY"):
        val = os.environ.get(key, "").strip()
        if val:
            return val
    if env_path.is_file():
        for line in env_path.read_text(encoding="utf-8", errors="ignore").splitlines():
            line = line.strip()
            if not line or line.startswith("#") or "=" not in line:
                continue
            k, v = line.split("=", 1)
            k = k.strip()
            v = v.strip().strip('"').strip("'")
            if k in ("GW_API_KEY", "GW_API_KEYS") and v:
                return v.split(",")[0].strip()
    return ""


def _auth_headers(api_key: str) -> dict[str, str]:
    if not api_key:
        return {}
    return {"Authorization": f"Bearer {api_key}", "X-API-Key": api_key}


def _http_json(
    method: str,
    url: str,
    *,
    api_key: str,
    payload: dict[str, Any] | None = None,
    timeout: float = 30.0,
) -> tuple[int, dict[str, Any]]:
    headers = _auth_headers(api_key)
    data = None
    if payload is not None:
        headers["Content-Type"] = "application/json"
        data = json.dumps(payload).encode("utf-8")
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            body = resp.read().decode("utf-8", errors="replace")
            return resp.status, json.loads(body) if body.strip() else {}
    except urllib.error.HTTPError as exc:
        body = exc.read().decode("utf-8", errors="replace")
        try:
            parsed = json.loads(body)
        except Exception:
            parsed = {"raw": body}
        return exc.code, parsed


def _http_multipart(
    url: str,
    *,
    api_key: str,
    fields: dict[str, str],
    file_field: str,
    file_path: Path,
    mime_type: str = "image/png",
    timeout: float = 60.0,
) -> tuple[int, dict[str, Any]]:
    boundary = f"----ToolcaseLiveE2E{int(time.time() * 1000)}"
    chunks: list[bytes] = []
    for k, v in fields.items():
        chunks.append(
            f"--{boundary}\r\n"
            f'Content-Disposition: form-data; name="{k}"\r\n\r\n'
            f"{v}\r\n".encode("utf-8")
        )
    file_bytes = file_path.read_bytes()
    chunks.append(
        f"--{boundary}\r\n"
        f'Content-Disposition: form-data; name="{file_field}"; filename="{file_path.name}"\r\n'
        f"Content-Type: {mime_type}\r\n\r\n".encode("utf-8")
        + file_bytes
        + b"\r\n"
    )
    chunks.append(f"--{boundary}--\r\n".encode("utf-8"))
    body = b"".join(chunks)

    headers = _auth_headers(api_key)
    headers["Content-Type"] = f"multipart/form-data; boundary={boundary}"
    req = urllib.request.Request(url, data=body, headers=headers, method="POST")
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            raw = resp.read().decode("utf-8", errors="replace")
            return resp.status, json.loads(raw) if raw.strip() else {}
    except urllib.error.HTTPError as exc:
        raw = exc.read().decode("utf-8", errors="replace")
        try:
            parsed = json.loads(raw)
        except Exception:
            parsed = {"raw": raw}
        return exc.code, parsed


def _download_bytes(url: str, *, api_key: str, timeout: float = 120.0) -> tuple[int, str, bytes]:
    req = urllib.request.Request(url, headers=_auth_headers(api_key), method="GET")
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        return resp.status, resp.headers.get("Content-Type", ""), resp.read()


def _probe_video_info(mp4_path: Path) -> tuple[float | None, int | None, int | None]:
    proc = subprocess.run(
        [
            "ffprobe",
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "format=duration:stream=width,height",
            "-of",
            "json",
            str(mp4_path),
        ],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        return None, None, None
    try:
        parsed = json.loads(proc.stdout)
        dur = float(parsed.get("format", {}).get("duration", 0))
        streams = parsed.get("streams") or []
        w = int(streams[0]["width"]) if streams else None
        h = int(streams[0]["height"]) if streams else None
        return (dur if dur > 0 else None), w, h
    except Exception:
        return None, None, None


def _probe_image_dims(img_path: Path) -> tuple[int | None, int | None]:
    proc = subprocess.run(
        [
            "ffprobe",
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height",
            "-of",
            "csv=p=0",
            str(img_path),
        ],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        return None, None
    try:
        parts = proc.stdout.strip().split(",")
        return int(parts[0]), int(parts[1])
    except Exception:
        return None, None


def _create_sample_png(dest: Path) -> Path:
    proc = subprocess.run(
        [
            "ffmpeg",
            "-y",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=orange:s=256x256:d=0.1",
            "-frames:v",
            "1",
            str(dest),
        ],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0 or not dest.is_file():
        raise RuntimeError(f"Failed to create sample PNG fixture: {proc.stderr}")
    return dest


def _poll_job(
    base_url: str,
    api_key: str,
    kind: str,
    job_id: str,
    *,
    timeout_secs: int,
) -> dict[str, Any]:
    endpoint = f"{base_url}/muse-ai/v1/{'images' if kind == 'image' else 'videos'}/{job_id}"
    deadline = time.time() + timeout_secs
    last_summary = ""
    while time.time() < deadline:
        code, data = _http_json("GET", endpoint, api_key=api_key)
        if code == 404:
            time.sleep(2)
            continue
        if code >= 400:
            raise RuntimeError(f"Poll {endpoint} returned HTTP {code}: {data}")
        status = str(data.get("status", "")).lower()
        scenes_info = ""
        if data.get("total_scenes"):
            scenes_info = (
                f" scene={data.get('current_scene')}/{data.get('total_scenes')}"
                f" done={data.get('completed_scenes')} stitched={data.get('stitched')}"
            )
        summary = f"status={status}{scenes_info}"
        if summary != last_summary:
            print(f"    [{job_id}] {summary}", flush=True)
            last_summary = summary
        if status in ("completed", "artifact_reported"):
            return data
        if status in ("failed", "approval_required", "submission_unknown"):
            raise RuntimeError(f"Job {job_id} ended with status={status}: {data.get('error') or data}")
        time.sleep(4)
    raise TimeoutError(f"Timed out after {timeout_secs}s waiting for {kind} job {job_id}")


def _check_aspect(w: int | None, h: int | None, expected_aspect: str | None, label: str) -> None:
    if not expected_aspect:
        return
    if not w or not h or w <= 0 or h <= 0:
        raise RuntimeError(
            f"[{label}] Missing or non-positive media dimensions when expecting {expected_aspect}: {w}x{h}"
        )
    num_s, den_s = expected_aspect.split(":", 1)
    target_ratio = float(num_s) / float(den_s)
    actual_ratio = float(w) / float(h)
    if abs(actual_ratio - target_ratio) / target_ratio > 0.05:
        raise RuntimeError(
            f"[{label}] Aspect ratio mismatch: expected {expected_aspect} ({target_ratio:.3f}), got {w}x{h} ({actual_ratio:.3f})"
        )


def _verify_image_media(
    base_url: str,
    api_key: str,
    job: dict[str, Any],
    out_dir: Path,
    label: str,
    *,
    expected_aspect: str | None = None,
) -> None:
    url = str(job.get("image_url") or "")
    if not url:
        raise RuntimeError(f"[{label}] Missing image_url in completed job: {job}")
    full_url = f"{base_url}{url}" if url.startswith("/") else url
    code, ctype, raw = _download_bytes(full_url, api_key=api_key)
    if code != 200 or len(raw) < 256:
        raise RuntimeError(f"[{label}] Invalid image download: HTTP {code}, {len(raw)} bytes, ct={ctype}")
    is_valid_magic = (
        raw.startswith(b"\x89PNG\r\n\x1a\n")
        or raw.startswith(b"\xff\xd8\xff")
        or (len(raw) >= 12 and raw[:4] == b"RIFF" and raw[8:12] == b"WEBP")
    )
    if not is_valid_magic:
        raise RuntimeError(f"[{label}] Downloaded bytes are not valid PNG/JPEG/WEBP (len={len(raw)}, ct={ctype})")
    saved = out_dir / f"{label}.img"
    saved.write_bytes(raw)
    w, h = _probe_image_dims(saved)
    _check_aspect(w, h, expected_aspect, label)
    print(f"  PASS [{label}] {len(raw)} bytes ({ctype}, {w}x{h}) -> {saved}", flush=True)


def _verify_video_media(
    base_url: str,
    api_key: str,
    job: dict[str, Any],
    out_dir: Path,
    label: str,
    *,
    expect_scenes: int | None = None,
    expected_aspect: str | None = None,
) -> None:
    url = str(job.get("video_url") or "")
    if not url:
        raise RuntimeError(f"[{label}] Missing video_url in completed job: {job}")
    if expect_scenes is not None:
        got_scenes = job.get("total_scenes")
        if got_scenes != expect_scenes:
            raise RuntimeError(f"[{label}] Expected total_scenes={expect_scenes}, got {got_scenes}")
        if job.get("completed_scenes") != expect_scenes:
            raise RuntimeError(f"[{label}] Expected completed_scenes={expect_scenes}, got {job.get('completed_scenes')}")
    full_url = f"{base_url}{url}" if url.startswith("/") else url
    code, ctype, raw = _download_bytes(full_url, api_key=api_key)
    if code != 200 or len(raw) < 1024:
        raise RuntimeError(f"[{label}] Invalid video download: HTTP {code}, {len(raw)} bytes, ct={ctype}")
    saved = out_dir / f"{label}.mp4"
    saved.write_bytes(raw)
    dur, w, h = _probe_video_info(saved)
    if dur is None or dur <= 0.5:
        raise RuntimeError(f"[{label}] ffprobe failed or invalid duration ({dur}) for {saved}")
    _check_aspect(w, h, expected_aspect, label)
    print(
        f"  PASS [{label}] {len(raw)} bytes, {w}x{h}, ffprobe_duration={dur:.2f}s, "
        f"stitched={job.get('stitched')}, scenes={job.get('total_scenes', 1)} -> {saved}",
        flush=True,
    )


def main() -> int:
    parser = argparse.ArgumentParser(description="Live Muse AI E2E verification")
    parser.add_argument("--base-url", default="http://127.0.0.1:28130")
    parser.add_argument(
        "--only",
        default="image,image-9x16,image-attach,video-attach,video-16x9,video-1x1,video-20s,video-30s,video-60s",
        help="Comma-separated subset of tests to run",
    )
    args = parser.parse_args()

    base_url = args.base_url.rstrip("/")
    api_key = _load_api_key(Path(".env"))
    selected = {item.strip() for item in args.only.split(",") if item.strip()}

    out_dir = Path(tempfile.mkdtemp(prefix="muse-live-e2e-"))
    sample_png = _create_sample_png(out_dir / "reference.png")
    print(f"Live E2E target: {base_url} (artifacts in {out_dir})", flush=True)

    code, health = _http_json("GET", f"{base_url}/muse-ai/v1/models", api_key=api_key)
    if code != 200:
        print(f"ERROR: Gateway not ready at {base_url}/muse-ai/v1/models (HTTP {code}: {health})", file=sys.stderr)
        return 1
    print("Gateway reachable (/muse-ai/v1/models -> 200 OK)", flush=True)

    failures: list[str] = []

    def run_case(name: str, fn) -> None:
        if name not in selected:
            return
        print(f"\n==> Running live case: {name}", flush=True)
        started = time.time()
        try:
            fn()
            print(f"    Completed {name} in {time.time() - started:.1f}s", flush=True)
        except Exception as exc:
            msg = f"{name}: {exc}"
            print(f"  FAIL [{name}] {exc}", file=sys.stderr, flush=True)
            failures.append(msg)

    def test_image() -> None:
        code, resp = _http_json(
            "POST",
            f"{base_url}/muse-ai/v1/create-image",
            api_key=api_key,
            payload={
                "prompt": "A cozy sunlit bakery counter with fresh croissants, 3D cartoon style",
                "aspect_ratio": "1:1",
                "negative_prompt": "watermark, text, blurry",
                "async": True,
            },
        )
        if code >= 400 or not resp.get("id"):
            raise RuntimeError(f"Submit failed HTTP {code}: {resp}")
        done = _poll_job(base_url, api_key, "image", resp["id"], timeout_secs=240)
        _verify_image_media(base_url, api_key, done, out_dir, "image_t2i", expected_aspect="1:1")

    def test_image_9x16() -> None:
        code, resp = _http_json(
            "POST",
            f"{base_url}/muse-ai/v1/create-image",
            api_key=api_key,
            payload={
                "prompt": "A tall glowing neon lantern in a misty bamboo forest, 3D cartoon style",
                "aspect_ratio": "9:16",
                "async": True,
            },
        )
        if code >= 400 or not resp.get("id"):
            raise RuntimeError(f"9:16 image submit failed HTTP {code}: {resp}")
        done = _poll_job(base_url, api_key, "image", resp["id"], timeout_secs=240)
        _verify_image_media(base_url, api_key, done, out_dir, "image_9x16", expected_aspect="9:16")

    def test_image_attach() -> None:
        code, resp = _http_multipart(
            f"{base_url}/muse-ai/v1/create-image",
            api_key=api_key,
            fields={
                "prompt": "Transform this warm orange palette into a cute round fox baker character portrait",
                "aspect_ratio": "16:9",
                "async": "true",
            },
            file_field="file",
            file_path=sample_png,
        )
        if code >= 400 or not resp.get("id"):
            raise RuntimeError(f"Multipart submit failed HTTP {code}: {resp}")
        done = _poll_job(base_url, api_key, "image", resp["id"], timeout_secs=240)
        _verify_image_media(base_url, api_key, done, out_dir, "image_i2i_attach_16x9", expected_aspect="16:9")

    def test_video_16x9() -> None:
        code, resp = _http_json(
            "POST",
            f"{base_url}/muse-ai/v1/create-video",
            api_key=api_key,
            payload={
                "prompt": "A cozy rustic bakery counter at sunrise with golden steam rising from fresh bread",
                "aspect_ratio": "16:9",
                "duration": 10,
                "async": True,
            },
        )
        if code >= 400 or not resp.get("id"):
            raise RuntimeError(f"16:9 video submit failed HTTP {code}: {resp}")
        done = _poll_job(base_url, api_key, "video", resp["id"], timeout_secs=420)
        _verify_video_media(base_url, api_key, done, out_dir, "video_10s_16x9", expected_aspect="16:9")

    def test_video_1x1() -> None:
        code, resp = _http_json(
            "POST",
            f"{base_url}/muse-ai/v1/create-video",
            api_key=api_key,
            payload={
                "prompt": "A cheerful orange fox waving in a sunlit bakery",
                "aspect_ratio": "1:1",
                "duration": 10,
                "async": True,
            },
        )
        if code >= 400 or not resp.get("id"):
            raise RuntimeError(f"1:1 video submit failed HTTP {code}: {resp}")
        done = _poll_job(base_url, api_key, "video", resp["id"], timeout_secs=420)
        _verify_video_media(base_url, api_key, done, out_dir, "video_10s_1x1", expected_aspect="1:1")

    def test_video_attach() -> None:
        code, resp = _http_multipart(
            f"{base_url}/muse-ai/v1/create-video",
            api_key=api_key,
            fields={
                "prompt": "Animate a cheerful orange fox waving in a warm sunlit kitchen, slow push-in",
                "aspect_ratio": "9:16",
                "duration": "10",
                "async": "true",
            },
            file_field="file",
            file_path=sample_png,
        )
        if code >= 400 or not resp.get("id"):
            raise RuntimeError(f"Multipart video submit failed HTTP {code}: {resp}")
        done = _poll_job(base_url, api_key, "video", resp["id"], timeout_secs=420)
        _verify_video_media(base_url, api_key, done, out_dir, "video_10s_attach", expected_aspect="9:16")

    def test_video_20s() -> None:
        code, resp = _http_json(
            "POST",
            f"{base_url}/muse-ai/v1/create-video",
            api_key=api_key,
            payload={
                "prompt": "A cute orange fox baker kneading dough and smiling in a cozy rustic bakery at dawn",
                "aspect_ratio": "9:16",
                "duration": 20,
                "continuity": True,
                "async": True,
            },
        )
        if code >= 400 or not resp.get("id"):
            raise RuntimeError(f"20s video submit failed HTTP {code}: {resp}")
        done = _poll_job(base_url, api_key, "video", resp["id"], timeout_secs=720)
        _verify_video_media(base_url, api_key, done, out_dir, "video_20s", expect_scenes=2, expected_aspect="9:16")

    def test_video_30s() -> None:
        code, resp = _http_json(
            "POST",
            f"{base_url}/muse-ai/v1/create-video",
            api_key=api_key,
            payload={
                "prompt": "A tiny friendly robot preparing steaming neon ramen in a cozy futuristic Tokyo shop",
                "aspect_ratio": "9:16",
                "duration": 30,
                "continuity": True,
                "async": True,
            },
        )
        if code >= 400 or not resp.get("id"):
            raise RuntimeError(f"30s video submit failed HTTP {code}: {resp}")
        done = _poll_job(base_url, api_key, "video", resp["id"], timeout_secs=960)
        _verify_video_media(base_url, api_key, done, out_dir, "video_30s", expect_scenes=3, expected_aspect="9:16")

    def test_video_60s() -> None:
        scenes = [
            {"title": "Turn 1: Opening Hook", "prompt": "Vertical 9:16 3D cartoon animation: wide sunrise reveal of a cozy woodland bakery as a round orange fox baker opens the wooden shutters", "duration": 10},
            {"title": "Turn 2: Dough Prep", "prompt": "Vertical 9:16 3D cartoon animation: the orange fox baker dusts flour on a wooden table and happily kneads golden bread dough", "duration": 10},
            {"title": "Turn 3: Shaping", "prompt": "Vertical 9:16 3D cartoon animation: close-up of the fox baker shaping a braided croissant with sparkles of flour floating in warm light", "duration": 10},
            {"title": "Turn 4: Oven Glow", "prompt": "Vertical 9:16 3D cartoon animation: the fox baker slides the baking tray into a glowing stone oven and watches warmly", "duration": 10},
            {"title": "Turn 5: Golden Reveal", "prompt": "Vertical 9:16 3D cartoon animation: the fox baker pulls out steaming golden croissants with a delighted expression", "duration": 10},
            {"title": "Turn 6: Cozy Finale", "prompt": "Vertical 9:16 3D cartoon animation: gentle pull-back as the fox baker places the warm basket on the counter in golden morning light", "duration": 10},
        ]
        code, resp = _http_json(
            "POST",
            f"{base_url}/muse-ai/v1/create-video",
            api_key=api_key,
            payload={
                "aspect_ratio": "9:16",
                "model": "muse-video",
                "continuity": True,
                "negative_prompt": "watermark, text, logos",
                "scenes": scenes,
                "async": True,
            },
        )
        if code >= 400 or not resp.get("id"):
            raise RuntimeError(f"60s video submit failed HTTP {code}: {resp}")
        done = _poll_job(base_url, api_key, "video", resp["id"], timeout_secs=1800)
        _verify_video_media(base_url, api_key, done, out_dir, "video_60s_1min", expect_scenes=6, expected_aspect="9:16")

    run_case("image", test_image)
    run_case("image-9x16", test_image_9x16)
    run_case("image-attach", test_image_attach)
    run_case("video-attach", test_video_attach)
    run_case("video-16x9", test_video_16x9)
    run_case("video-1x1", test_video_1x1)
    run_case("video-20s", test_video_20s)
    run_case("video-30s", test_video_30s)
    run_case("video-60s", test_video_60s)

    print("\n=== Live E2E Summary ===", flush=True)
    if failures:
        for f in failures:
            print(f"  FAILED: {f}", file=sys.stderr)
        return 1
    print("ALL SELECTED LIVE E2E TESTS PASSED!", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
