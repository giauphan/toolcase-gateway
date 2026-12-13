# Chuẩn API Metadata, Media Endpoints & HMAC Webhook cho `tg-bot` ↔ Muse Video/Image (`v0.2.0`)

Tài liệu đặc tả giao thức kết nối giữa **Telegram Bot (`tg-bot`)** và module **Muse AI** trên `toolcase-gateway` (built-in `/muse-ai/...`) hoặc `gateway-modules` standalone (`/custom/muse-ai/...`), giúp luồng tạo Video (10s–60s multi-scene) và Image vận hành ổn định 24/7, không tốn băng thông RESI, không bị Telegram nén méo tỷ lệ hoặc biến ảnh WebP thành sticker.

## 1. Tổng quan Kiến trúc Kết nối `tg-bot` ↔ Gateway

| Thành phần | Cơ chế trong bản vá `v0.2.0` | Tác dụng trực tiếp với `tg-bot` |
| :--- | :--- | :--- |
| **Queue Isolation** | Tách riêng `muse_video_queue` và `muse_image_queue` | Lệnh `/img` (2–4s) không bao giờ bị nghẽn sau hàng đợi `/vid 60s` (90–150s) |
| **Rate-Limit Scoping** | Header `X-Telegram-User-Id: <tg_uid>` + miễn trừ `GET` polling đã xác thực API key | Nhiều user cùng bấm `/vid` qua 1 IP `tg-bot` không bị `429 Too Many Requests`; vòng lặp poll trạng thái không đốt quota |
| **Telegram Input URL** | Whitelist `api.telegram.org` + sniff magic-bytes (`PNG`/`JPEG`/`WEBP`/`GIF`) + tự che `bot[REDACTED]` | Gửi thẳng link `getFile` của Telegram (kể cả `Document` không đuôi file) vào `image_url` mà không lộ `BOT_TOKEN` trong log hay `.gw_state` |
| **Local Media Cache** | Tự động tải & lưu local cả `sandbox://` lẫn link `https://muse.ai/files/...` + retry Noise 1 lần | Link video/ảnh không bị hết hạn sau vài ngày; mọi job `completed` đều có file local sẵn sàng stream |
| **Active WS Heartbeat** | Socket `read_timeout` 20s + gửi `Message::Ping("muse-hb")` định kỳ | Giữ kết nối WebSocket sống qua Static ISP Proxy / NAT suốt 60–180s khi CVM render video im lặng |
| **FFmpeg Telegram Profile** | `H.264 yuv420p`, `24 fps`, `-movflags +faststart`, bù `anullsrc` cho clip câm, trích frame cuối chuẩn xác | Ghép 6 cảnh 60s mượt, không giật hình, không mất tiếng toàn video khi 1 cảnh thiếu track audio, phát ngay trên Telegram iOS/Android |

## 2. Header Chuẩn Khi `tg-bot` Gọi Gateway

Mọi request từ `tg-bot` sang `toolcase-gateway` nên đính kèm 3 header sau:

```http
Authorization: Bearer <GATEWAY_API_KEY>
X-Telegram-User-Id: 618293041
Content-Type: application/json
```

* `Authorization: Bearer <GATEWAY_API_KEY>`: Xác thực với Gateway; tự động cho phép các lệnh `GET /muse-ai/v1/videos/{id}`, `GET /muse-ai/v1/videos/{id}/content`, `GET /muse-ai/v1/videos/{id}/thumbnail`, `GET /muse-ai/v1/images/{id}`, và `GET /muse-ai/v1/images/{id}/content` đi qua `RateLimitTier::Bypass` để polling/tải file ở tần suất cao không bao giờ gặp lỗi `429`.
* `X-Telegram-User-Id` (hoặc `X-End-User-Id`): Khi request đã có API key hợp lệ (hoặc gọi từ loopback `127.0.0.1`), bộ giới hạn tốc độ `Generation` (`POST /create-video`, `POST /create-image`) sẽ chia bucket theo từng user Telegram thay vì gộp chung toàn bộ bot vào 1 IP.

## 3. Chuẩn Request Tạo Video & Image (Kèm Push Webhook)

### 3.1. Tạo Video (`POST /muse-ai/v1/create-video`)

Hỗ trợ cả single-scene (`duration <= 10`) và multi-scene tự động hoặc tường minh (`duration` từ `11` đến `60`, chia thành tối đa 6 cảnh 10s nối tiếp bằng frame cuối):

```json
{
  "model": "muse-video",
  "prompt": "A cinematic drone shot over Ha Long Bay at golden hour, warm sunlight on emerald water",
  "negative_prompt": "blurry, watermark, distorted text",
  "aspect_ratio": "9:16",
  "duration": 30,
  "image_url": "https://api.telegram.org/file/bot123456:AAF.../photos/file_42.jpg",
  "submission_key": "tg-618293041-msg-99182",
  "callback_url": "http://127.0.0.1:8081/webhooks/muse",
  "callback_secret": "whsec_tg_muse_prod_32bytes_secret",
  "callback_metadata": {
    "telegram_chat_id": -10021983712,
    "telegram_user_id": 618293041,
    "reply_to_message_id": 99182,
    "progress_message_id": 99183
  }
}
```

### 3.2. Tạo Ảnh (`POST /muse-ai/v1/create-image`)

```json
{
  "model": "nano-banana-pro",
  "prompt": "Minimalist isometric coffee kiosk in Saigon rain, warm neon signage",
  "aspect_ratio": "9:16",
  "submission_key": "tg-618293041-msg-99190",
  "callback_url": "http://127.0.0.1:8081/webhooks/muse",
  "callback_secret": "whsec_tg_muse_prod_32bytes_secret",
  "callback_metadata": {
    "telegram_chat_id": 618293041,
    "reply_to_message_id": 99190
  }
}
```

### Quy tắc bảo mật SSRF cho `callback_url`

* Cho phép `http://127.0.0.1:<port>/...`, `http://localhost:<port>/...` (khi `tg-bot` chạy cùng máy chủ với Gateway) và mọi domain public dùng `https://`.
* Chặn mặc định IP nội bộ RFC1918 (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`), link-local metadata (`169.254.169.254`), và CGNAT (`100.64.0.0/10`).
* Nếu `tg-bot` chạy trong Docker bridge network (ví dụ `http://tg-bot:8081/webhooks/muse`), khai báo biến môi trường `GW_MUSEAI_WEBHOOK_ALLOW_HOSTS=tg-bot` trên Gateway để cấp quyền tường minh.
* Nếu không truyền `callback_secret` trong từng request, Gateway sẽ tự động lấy secret mặc định từ biến môi trường `GW_MUSEAI_WEBHOOK_SECRET`.

## 4. Chuẩn Response Metadata & Các Endpoint Media Cho Telegram

### 4.1. JSON Metadata của Video (`GET /muse-ai/v1/videos/{id}`)

Khi `status == "completed"`, Gateway trả về đầy đủ thông số đã `ffprobe` (được cache vào sidecar `.vmeta.json` ngay lúc render xong nên các lần gọi `GET` tốn `< 0.1 ms`):

```json
{
  "id": "vid-8f2d41e9-3b7c-4a12-9c8a-0e5f1a2b3c4d",
  "object": "video.generation",
  "created": 1765617200,
  "provider": "muse_chat",
  "model": "muse",
  "requested_model": "muse-video",
  "prompt": "A cinematic drone shot over Ha Long Bay at golden hour",
  "requested_aspect_ratio": "9:16",
  "requested_duration": 30,
  "status": "completed",
  "output_verified": true,
  "media_validated": true,
  "video_url": "/muse-ai/v1/videos/vid-8f2d41e9-3b7c-4a12-9c8a-0e5f1a2b3c4d/content",
  "full_video_url": "http://127.0.0.1:28130/muse-ai/v1/videos/vid-8f2d41e9-3b7c-4a12-9c8a-0e5f1a2b3c4d/content",
  "thumbnail_url": "/muse-ai/v1/videos/vid-8f2d41e9-3b7c-4a12-9c8a-0e5f1a2b3c4d/thumbnail",
  "width": 704,
  "height": 1248,
  "duration_secs": 30.0,
  "file_size_bytes": 8912440,
  "has_audio": true,
  "supports_streaming": true
}
```

**Ánh xạ trực tiếp sang Telegram `sendVideo`:**

* `width` -> `width=meta["width"]` (bắt buộc truyền để Telegram Mobile giữ khung dọc `9:16` `704x1248`, không ép vuông `1:1`).
* `height` -> `height=meta["height"]`.
* `duration_secs` -> `duration=round(meta["duration_secs"])`.
* `supports_streaming` -> `supports_streaming=True`.
* `thumbnail_url` -> Tải JPEG từ `GET /muse-ai/v1/videos/{id}/thumbnail` (đã chuẩn hóa `<= 320px`, `< 200 KB`, `image/jpeg`) truyền vào tham số `thumbnail=` để chống màn hình đen trên Telegram iOS.
* `file_size_bytes` -> Nếu `file_size_bytes > 50 * 1024 * 1024` (giới hạn 50 MB của Bot API công cộng), `tg-bot` chủ động chuyển sang Local Bot API Server hoặc gửi kèm link tải trực tiếp thay vì bị lỗi `413 Request Entity Too Large`.

### 4.2. JSON Metadata của Image (`GET /muse-ai/v1/images/{id}`)

Muse xuất ảnh gốc ở định dạng `.webp` (`1600x1600` hoặc `1152x2048`). Nếu truyền thẳng `.webp` vào `sendPhoto`, nhiều client Telegram sẽ hiển thị lệch như sticker hoặc từ chối decode. Endpoint `?format=jpg` chuyển đổi và cache bản JPEG chất lượng cao (`-q:v 2`) ngay trên Gateway:

```json
{
  "id": "img-4a9c12b0-11ef-4c32-89a1-77bc9012de34",
  "object": "image.generation",
  "created": 1765617250,
  "provider": "muse_chat",
  "model": "muse",
  "requested_model": "nano-banana-pro",
  "prompt": "Minimalist isometric coffee kiosk in Saigon rain",
  "aspect_ratio": "9:16",
  "status": "completed",
  "output_verified": true,
  "media_validated": true,
  "image_url": "/muse-ai/v1/images/img-4a9c12b0-11ef-4c32-89a1-77bc9012de34/content",
  "jpeg_url": "/muse-ai/v1/images/img-4a9c12b0-11ef-4c32-89a1-77bc9012de34/content?format=jpg",
  "mime_type": "image/webp",
  "width": 1152,
  "height": 2048,
  "file_size_bytes": 378412,
  "data": [
    {
      "url": "/muse-ai/v1/images/img-4a9c12b0-11ef-4c32-89a1-77bc9012de34/content"
    }
  ]
}
```

**Ánh xạ sang Telegram:**

* Khi gửi preview ảnh nén chuẩn Telegram (`sendPhoto`): tải từ `jpeg_url` (`/muse-ai/v1/images/{id}/content?format=jpg`, luôn trả `image/jpeg`).
* Khi user bấm nút *"Tải ảnh gốc chất lượng cao"* (`sendDocument`): tải từ `image_url` (`/muse-ai/v1/images/{id}/content`, giữ nguyên file `.webp` / `.png` gốc).

## 5. Đặc tả Push Webhook & Xác thực Chữ ký HMAC-SHA256

Khi job kết thúc (`video.completed`, `video.failed`, `image.completed`, `image.failed`), Gateway đẩy `POST` bất đồng bộ (tối đa 3 lần thử với exponential backoff `0s -> 1s -> 3s`) tới `callback_url`:

### HTTP Headers gửi từ Gateway

```http
POST /webhooks/muse HTTP/1.1
Content-Type: application/json
User-Agent: toolcase-gateway-muse-webhook/1.0
X-Muse-Event: video.completed
X-Muse-Job-Id: vid-8f2d41e9-3b7c-4a12-9c8a-0e5f1a2b3c4d
X-Muse-Timestamp: 1765617238
X-Muse-Signature-256: sha256=5f8c9a1e...
```

### Công thức Ký & Kiểm chứng (`X-Muse-Signature-256`)

Chuỗi ký là `<X-Muse-Timestamp>.<raw_json_body_bytes>`:

$$
\text{signature} = \text{HMAC-SHA256}(\text{callback\_secret},\ \text{timestamp} \mathbin{\|} \text{"."} \mathbin{\|} \text{raw\_body})
$$

### JSON Body của Webhook

```json
{
  "event": "video.completed",
  "job_id": "vid-8f2d41e9-3b7c-4a12-9c8a-0e5f1a2b3c4d",
  "timestamp": 1765617238,
  "data": {
    "id": "vid-8f2d41e9-3b7c-4a12-9c8a-0e5f1a2b3c4d",
    "status": "completed",
    "video_url": "/muse-ai/v1/videos/vid-8f2d41e9-3b7c-4a12-9c8a-0e5f1a2b3c4d/content",
    "thumbnail_url": "/muse-ai/v1/videos/vid-8f2d41e9-3b7c-4a12-9c8a-0e5f1a2b3c4d/thumbnail",
    "width": 704,
    "height": 1248,
    "duration_secs": 30.0,
    "file_size_bytes": 8912440,
    "has_audio": true,
    "supports_streaming": true
  },
  "callback_metadata": {
    "telegram_chat_id": -10021983712,
    "telegram_user_id": 618293041,
    "reply_to_message_id": 99182,
    "progress_message_id": 99183
  }
}
```

## 6. Drop-in Python Client & Webhook Receiver cho `tg-bot` (`aiogram` 3.x + `httpx`)

Module dưới đây có thể thả trực tiếp vào dự án `tg-bot` của bạn, hỗ trợ cả **Push Webhook** (ưu tiên, độ trễ 0ms khi xong) lẫn **Polling Fallback** (nếu chạy bot ở chế độ local không mở cổng nội bộ):

```python
from __future__ import annotations

import asyncio
import hashlib
import hmac
import time
from dataclasses import dataclass
from typing import Any

import httpx
from aiogram import Bot
from aiogram.types import BufferedInputFile

TELEGRAM_STANDARD_BOT_API_LIMIT = 50 * 1024 * 1024  # 50 MiB


@dataclass(slots=True)
class MuseGatewayConfig:
    base_url: str = "http://127.0.0.1:28130"
    mount_prefix: str = "/muse-ai"  # Đổi thành "/custom/muse-ai" nếu dùng standalone module
    api_key: str = ""
    webhook_url: str | None = None
    webhook_secret: str | None = None


def verify_muse_webhook_signature(
    raw_body: bytes,
    timestamp_hdr: str | None,
    signature_hdr: str | None,
    secret: str,
    max_skew_secs: int = 300,
) -> bool:
    """Kiểm chứng chữ ký HMAC-SHA256 chống giả mạo và chống replay attack."""
    if not timestamp_hdr or not signature_hdr or not signature_hdr.startswith("sha256="):
        return False
    try:
        ts = int(timestamp_hdr)
    except ValueError:
        return False
    if abs(int(time.time()) - ts) > max_skew_secs:
        return False

    signed_payload = timestamp_hdr.encode("utf-8") + b"." + raw_body
    expected_hex = hmac.new(
        secret.encode("utf-8"),
        signed_payload,
        hashlib.sha256,
    ).hexdigest()
    provided_hex = signature_hdr.removeprefix("sha256=").strip()
    return hmac.compare_digest(expected_hex, provided_hex)


class MuseGenGatewayClient:
    """Async client kết nối tg-bot với Muse Video & Image trên toolcase-gateway."""

    def __init__(self, cfg: MuseGatewayConfig) -> None:
        self.cfg = cfg
        self._base = cfg.base_url.rstrip("/")
        self._mount = cfg.mount_prefix.rstrip("/")
        self._http = httpx.AsyncClient(
            base_url=self._base,
            timeout=httpx.Timeout(connect=10.0, read=60.0, write=30.0, pool=10.0),
        )

    async def aclose(self) -> None:
        await self._http.aclose()

    def _headers(self, telegram_user_id: int | str | None = None) -> dict[str, str]:
        headers: dict[str, str] = {}
        if self.cfg.api_key:
            headers["Authorization"] = f"Bearer {self.cfg.api_key}"
        if telegram_user_id is not None:
            headers["X-Telegram-User-Id"] = str(telegram_user_id)
        return headers

    def _resolve_path(self, rel_or_url: str) -> str:
        if rel_or_url.startswith(("http://", "https://")):
            return rel_or_url
        if rel_or_url.startswith("/muse-ai/") and self._mount != "/muse-ai":
            return f"{self._mount}/{rel_or_url.removeprefix('/muse-ai/')}"
        return rel_or_url

    async def submit_video(
        self,
        *,
        prompt: str,
        telegram_user_id: int,
        telegram_chat_id: int,
        reply_to_message_id: int,
        aspect_ratio: str = "9:16",
        duration: int = 10,
        image_url: str | None = None,
        negative_prompt: str | None = None,
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {
            "model": "muse-video",
            "prompt": prompt,
            "aspect_ratio": aspect_ratio,
            "duration": duration,
            "submission_key": f"tg-vid-{telegram_chat_id}-{reply_to_message_id}",
        }
        if image_url:
            payload["image_url"] = image_url
        if negative_prompt:
            payload["negative_prompt"] = negative_prompt
        if self.cfg.webhook_url:
            payload["callback_url"] = self.cfg.webhook_url
            if self.cfg.webhook_secret:
                payload["callback_secret"] = self.cfg.webhook_secret
            payload["callback_metadata"] = {
                "telegram_chat_id": telegram_chat_id,
                "telegram_user_id": telegram_user_id,
                "reply_to_message_id": reply_to_message_id,
            }

        resp = await self._http.post(
            f"{self._mount}/v1/create-video",
            headers=self._headers(telegram_user_id),
            json=payload,
        )
        resp.raise_for_status()
        return resp.json()

    async def submit_image(
        self,
        *,
        prompt: str,
        telegram_user_id: int,
        telegram_chat_id: int,
        reply_to_message_id: int,
        aspect_ratio: str = "1:1",
        image_url: str | None = None,
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {
            "model": "nano-banana-pro",
            "prompt": prompt,
            "aspect_ratio": aspect_ratio,
            "submission_key": f"tg-img-{telegram_chat_id}-{reply_to_message_id}",
        }
        if image_url:
            payload["image_url"] = image_url
        if self.cfg.webhook_url:
            payload["callback_url"] = self.cfg.webhook_url
            if self.cfg.webhook_secret:
                payload["callback_secret"] = self.cfg.webhook_secret
            payload["callback_metadata"] = {
                "telegram_chat_id": telegram_chat_id,
                "telegram_user_id": telegram_user_id,
                "reply_to_message_id": reply_to_message_id,
            }

        resp = await self._http.post(
            f"{self._mount}/v1/create-image",
            headers=self._headers(telegram_user_id),
            json=payload,
        )
        resp.raise_for_status()
        return resp.json()

    async def wait_for_job(
        self,
        kind: str,  # "videos" hoặc "images"
        job_id: str,
        *,
        telegram_user_id: int | None = None,
        poll_interval: float = 3.0,
        timeout_secs: float = 420.0,
    ) -> dict[str, Any]:
        deadline = time.monotonic() + timeout_secs
        while time.monotonic() < deadline:
            resp = await self._http.get(
                f"{self._mount}/v1/{kind}/{job_id}",
                headers=self._headers(telegram_user_id),
            )
            resp.raise_for_status()
            data = resp.json()
            if data.get("status") in ("completed", "failed", "approval_required"):
                return data
            await asyncio.sleep(poll_interval)
        raise TimeoutError(f"Muse {kind} job {job_id} timed out after {timeout_secs}s")

    async def download_bytes(self, rel_or_url: str) -> bytes:
        resp = await self._http.get(
            self._resolve_path(rel_or_url),
            headers=self._headers(),
        )
        resp.raise_for_status()
        return resp.content

    async def send_completed_video_to_telegram(
        self,
        bot: Bot,
        chat_id: int,
        job_data: dict[str, Any],
        *,
        reply_to_message_id: int | None = None,
        caption: str | None = None,
    ) -> None:
        job_id = job_data["id"]
        file_size = int(job_data.get("file_size_bytes") or 0)
        if file_size > TELEGRAM_STANDARD_BOT_API_LIMIT:
            full_url = job_data.get("full_video_url") or job_data["video_url"]
            await bot.send_message(
                chat_id=chat_id,
                text=f"Video đã hoàn tất ({file_size // (1024 * 1024)} MB > giới hạn 50 MB Bot API): {full_url}",
                reply_to_message_id=reply_to_message_id,
            )
            return

        mp4_bytes = await self.download_bytes(job_data["video_url"])
        thumb_file: BufferedInputFile | None = None
        if thumb_url := job_data.get("thumbnail_url"):
            thumb_bytes = await self.download_bytes(thumb_url)
            thumb_file = BufferedInputFile(thumb_bytes, filename=f"{job_id}.jpg")

        await bot.send_video(
            chat_id=chat_id,
            video=BufferedInputFile(mp4_bytes, filename=f"{job_id}.mp4"),
            thumbnail=thumb_file,
            width=job_data.get("width"),
            height=job_data.get("height"),
            duration=round(float(job_data["duration_secs"])) if job_data.get("duration_secs") else None,
            supports_streaming=bool(job_data.get("supports_streaming", True)),
            caption=caption,
            reply_to_message_id=reply_to_message_id,
        )

    async def send_completed_image_to_telegram(
        self,
        bot: Bot,
        chat_id: int,
        job_data: dict[str, Any],
        *,
        reply_to_message_id: int | None = None,
        caption: str | None = None,
    ) -> None:
        job_id = job_data["id"]
        # Luôn ưu tiên jpeg_url cho sendPhoto để không bị Telegram biến WebP thành sticker
        photo_path = job_data.get("jpeg_url") or job_data["image_url"]
        jpg_bytes = await self.download_bytes(photo_path)
        await bot.send_photo(
            chat_id=chat_id,
            photo=BufferedInputFile(jpg_bytes, filename=f"{job_id}.jpg"),
            caption=caption,
            reply_to_message_id=reply_to_message_id,
        )
```

### Ví dụ Endpoint Nhận Webhook (`aiohttp.web`, chạy chung event loop với `aiogram`)

```python
import json
from aiohttp import web


def build_muse_webhook_app(
    bot: Bot,
    muse_client: MuseGenGatewayClient,
    webhook_secret: str,
) -> web.Application:
    async def handle_muse_webhook(request: web.Request) -> web.Response:
        raw_body = await request.read()
        ok = verify_muse_webhook_signature(
            raw_body=raw_body,
            timestamp_hdr=request.headers.get("X-Muse-Timestamp"),
            signature_hdr=request.headers.get("X-Muse-Signature-256"),
            secret=webhook_secret,
        )
        if not ok:
            return web.json_response({"error": "invalid signature"}, status=401)

        envelope = json.loads(raw_body)
        event = envelope.get("event", "")
        job_data = envelope.get("data") or {}
        meta = envelope.get("callback_metadata") or {}
        chat_id = meta.get("telegram_chat_id")
        reply_id = meta.get("reply_to_message_id")
        if not chat_id:
            return web.json_response({"ok": True})

        if event == "video.completed":
            await muse_client.send_completed_video_to_telegram(
                bot,
                int(chat_id),
                job_data,
                reply_to_message_id=reply_id,
            )
        elif event == "image.completed":
            await muse_client.send_completed_image_to_telegram(
                bot,
                int(chat_id),
                job_data,
                reply_to_message_id=reply_id,
            )
        elif event in ("video.failed", "image.failed"):
            err = job_data.get("error") or "Quá trình tạo media thất bại, vui lòng thử lại."
            await bot.send_message(
                chat_id=int(chat_id),
                text=f"Lỗi Muse AI: {err}",
                reply_to_message_id=reply_id,
            )
        return web.json_response({"ok": True})

    app = web.Application()
    app.router.add_post("/webhooks/muse", handle_muse_webhook)
    return app
```