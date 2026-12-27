"""Compact synthetic Telegram Bot API and OpenAI SSE fixture for Docker E2E tests."""

from __future__ import annotations

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import re
import threading
import time
from typing import Any
from urllib.parse import parse_qsl

BIND_ADDR = ("0.0.0.0", 8080)
MAX_BODY_BYTES = 8 * 1024 * 1024
BOT_TOKEN = "800001:fixture"
BOT_ID, ACTOR_ID, CHAT_ID = 800001, 700001, -1000000007701

BOT_USER = {"id": BOT_ID, "is_bot": True, "first_name": "Parity Fixture Bot", "username": "ParityFixtureBot"}
BOT_ME = {**BOT_USER, "can_join_groups": True, "can_read_all_group_messages": True, "supports_inline_queries": False}
ACTOR_USER = {"id": ACTOR_ID, "is_bot": False, "first_name": "Ari", "username": "ari", "language_code": "en"}
ACTOR_CREATOR = {"user": ACTOR_USER, "status": "creator", "is_anonymous": False, "custom_title": None}
BOT_ADMIN = {
    "user": BOT_USER, "status": "administrator", "is_anonymous": False, "can_be_edited": False,
    "can_manage_chat": True, "can_change_info": True, "can_delete_messages": True,
    "can_manage_video_chats": True, "can_invite_users": True, "can_restrict_members": True,
    "can_pin_messages": True, "can_promote_members": True,
}
DETAIL_MD = "## Harbor\n\n- LANTERN-NEW is ready {{tg-ref:1}}"
OVERVIEW_TEXT = "The harbor selected LANTERN-NEW."
CLEANUP_JSON = '{"remove":[]}'
TG_REF_RE = re.compile(r"\{\{tg-ref:[^}]+\}\}")
TRANSLATIONS = {
    ("zh-TW", False): ("港口初稿選擇了 LANTERN-NEW 燈塔。", "## 港口\n\n- 燈塔初稿：LANTERN-NEW 已就緒", "- 燈塔初稿 LANTERN-NEW 分段"),
    ("zh-TW", True): ("港口已選擇 LANTERN-NEW 燈塔。", "## 港口\n\n- 燈塔 LANTERN-NEW 已就緒", "- 燈塔 LANTERN-NEW 分段"),
    ("zh-CN", False): ("港口初稿选择了 LANTERN-NEW 灯塔。", "## 港口\n\n- 灯塔初稿：LANTERN-NEW 已就绪", "- 灯塔初稿 LANTERN-NEW 分段"),
    ("zh-CN", True): ("港口已选择 LANTERN-NEW 灯塔。", "## 港口\n\n- 灯塔 LANTERN-NEW 已就绪", "- 灯塔 LANTERN-NEW 分段"),
}
JSON_FIELDS = frozenset({"reply_markup", "rich_message", "reply_parameters", "ephemeral_message_parameters"})
TG_METHODS = frozenset({
    "getme", "getchatmember", "getchat", "getchatadministrators", "setwebhook", "setmycommands",
    "sendmessage", "editmessagetext", "sendrichmessage", "editephemeralmessagetext", "deletemessage",
    "answercallbackquery", "sendchataction", "editmessagereplymarkup", "pinchatmessage", "unpinchatmessage",
})

LOCK = threading.Lock()
EVENTS: list[dict[str, Any]] = []
NEXT_IDS = {"msg": 300, "cmpl": 1}


def _translate(raw_json: str, *, verified: bool) -> str:
    try:
        data = json.loads(raw_json)
    except json.JSONDecodeError:
        raise ValueError("invalid_translation_payload")
    target = data.get("target_language") if isinstance(data, dict) else None
    src = data.get("source") if (verified and isinstance(data, dict)) else data
    parts = src.get("detailed_parts") if isinstance(src, dict) else None
    spec = TRANSLATIONS.get((target, verified)) if isinstance(target, str) else None
    if spec is None or not isinstance(parts, list) or not parts or not all(isinstance(p, str) for p in parts):
        raise ValueError("invalid_translation_payload")
    condensed, lead, extra = spec
    out = [
        (lead if i == 0 else f"{extra} {i + 1}") + (f" {' '.join(refs)}" if (refs := TG_REF_RE.findall(p)) else "")
        for i, p in enumerate(parts)
    ]
    return json.dumps({"condensed": condensed, "detailed_parts": out}, ensure_ascii=False)


def _format_sse(cid: str, created: int, model: str, text: str, prompt: str) -> bytes:
    mid = len(text) // 2
    pt, ct = max(1, len(prompt) // 4), max(1, len(text) // 4)
    base = {"id": cid, "object": "chat.completion.chunk", "created": created, "model": model}
    chunks = [
        {**base, "choices": [{"index": 0, "delta": {"role": "assistant", "content": text[:mid]}, "finish_reason": None}]},
        {**base, "choices": [{"index": 0, "delta": {"content": text[mid:]}, "finish_reason": None}]},
        {**base, "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]},
        {**base, "choices": [], "usage": {"prompt_tokens": pt, "completion_tokens": ct, "total_tokens": pt + ct}},
    ]
    lines = [f"data: {json.dumps(c, ensure_ascii=False, separators=(',', ':'))}\n\n" for c in chunks]
    return ("".join(lines) + "data: [DONE]\n\n").encode("utf-8")


def _handle_completion(body: dict[str, Any]) -> bytes:
    model, messages = body.get("model"), body.get("messages")
    if body.get("stream") is not True or not isinstance(model, str) or not isinstance(messages, list) or not messages:
        raise ValueError("invalid_completion_request")
    if not all(isinstance(m, dict) and isinstance(m.get("content"), str) for m in messages):
        raise ValueError("invalid_message_content")
    texts = [m["content"] for m in messages]
    full_text, final_turn = "\n".join(texts), texts[-1].strip()
    if "LANTERN-OLD" in full_text:
        raise ValueError("forbidden_old_marker")

    result_text: str | None = None
    if model == "detail-model" and "LANTERN-NEW" in full_text:
        result_text = DETAIL_MD
    elif model == "condensed-model":
        result_text = OVERVIEW_TEXT
    elif model == "linguist" and len(texts) >= 3 and final_turn.startswith("Translate the recap JSON"):
        result_text = _translate(texts[1], verified=False)
    elif model == "proof":
        if final_turn.startswith("Report the lines to delete"):
            result_text = CLEANUP_JSON
        elif final_turn.startswith("Rewrite the summary"):
            result_text = OVERVIEW_TEXT
        elif len(texts) >= 3 and final_turn.startswith("Verify and repair"):
            result_text = _translate(texts[1], verified=True)
    if result_text is None:
        raise ValueError("invalid_model_request")

    with LOCK:
        cid, created = f"chatcmpl-{NEXT_IDS['cmpl']}", int(time.time())
        NEXT_IDS["cmpl"] += 1
        EVENTS.append({"method": "completion", "body": body, "result": result_text})
    return _format_sse(cid, created, model, result_text, full_text)


def parse_request(raw: bytes, content_type: str) -> dict[str, Any]:
    if not raw.strip():
        return {}
    if content_type == "application/json":
        body = json.loads(raw)
        if not isinstance(body, dict):
            raise ValueError("request is not an object")
        return body
    if content_type != "application/x-www-form-urlencoded":
        raise ValueError("unsupported request")
    fields = parse_qsl(raw.decode("utf-8"), keep_blank_values=True)
    return {k: json.loads(value) if k in JSON_FIELDS else value for k, value in fields}


CHAT = {"id": CHAT_ID, "type": "supergroup", "title": "Fixture Port"}


def telegram(method, body):
    if "chat_id" in body and int(body["chat_id"]) != CHAT_ID:
        raise ValueError("unexpected destination")
    if method == "getme":
        return BOT_ME
    if method == "getchatmember":
        return {BOT_ID: BOT_ADMIN, ACTOR_ID: ACTOR_CREATOR}[int(body["user_id"])]
    if method == "getchatadministrators":
        return [ACTOR_CREATOR, BOT_ADMIN]
    if method == "getchat":
        return {**CHAT, "max_reaction_count": 11}
    if method in {"editmessagetext", "editmessagereplymarkup"}:
        mid = int(body["message_id"])
    elif method in {"sendmessage", "sendrichmessage"}:
        mid = NEXT_IDS["msg"]
        NEXT_IDS["msg"] += 1
        if "ephemeral_message_parameters" in body:
            return {"message_id": 0, "ephemeral_message_id": mid,
                    "chat": CHAT, "receiver_user": ACTOR_USER}
        if "chat_id" not in body:
            raise ValueError("missing public destination")
    else:
        return True

    text = body["rich_message"]["markdown"] if method == "sendrichmessage" else body.get("text", "")
    message = {"message_id": mid, "date": int(time.time()), "from": BOT_USER,
               "chat": CHAT, "text": text}
    if "reply_markup" in body:
        message["reply_markup"] = body["reply_markup"]
    return message


class FixtureHandler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        # The webhook secret and Bot API token must stay off stdout and stderr.
        pass

    def reply(self, payload, status=200):
        stream = isinstance(payload, bytes)
        data = payload if stream else json.dumps(payload, ensure_ascii=False).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "text/event-stream" if stream else "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(data)

    def send_error(self, code, *args):
        with LOCK:
            EVENTS.append({"method": "unexpected", "body": {}, "result": code})
        self.reply({"ok": False, "error_code": code}, code)

    def do_GET(self):
        if self.path == "/ready":
            return self.reply({"ok": True})
        if self.path == "/events":
            with LOCK:
                snapshot = list(EVENTS)
            return self.reply(snapshot)
        self.send_error(404)

    def do_POST(self):
        try:
            length = int(self.headers.get("Content-Length", "0"))
            if self.headers.get("Transfer-Encoding") or not 0 <= length <= MAX_BODY_BYTES:
                raise ValueError("unsupported framing")
            raw = self.rfile.read(length)
            if len(raw) != length:
                raise ValueError("truncated request")
            body = parse_request(raw, self.headers.get_content_type())
            if self.path == "/v1/chat/completions":
                return self.reply(_handle_completion(body))
            prefix, sep, method = self.path.rpartition("/")
            method = method.lower()
            if sep != "/" or prefix != "/bot" + BOT_TOKEN or method not in TG_METHODS:
                return self.send_error(404)
            with LOCK:
                result = telegram(method, body)
                EVENTS.append({"method": method, "body": body, "result": result})
            self.reply({"ok": True, "result": result})
        except (KeyError, TypeError, ValueError, IndexError):
            self.send_error(400)


class FixtureServer(ThreadingHTTPServer):
    def handle_error(self, request, client_address):
        with LOCK:
            EVENTS.append({"method": "unexpected", "body": {}, "result": 500})


if __name__ == "__main__":
    FixtureServer(BIND_ADDR, FixtureHandler).serve_forever()
