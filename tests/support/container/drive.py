"""Exercise the shipped binary on an internal Docker network with synthetic updates."""

import http.client
import itertools
import json
import re
import sys
import time
from collections import Counter

CHAT = {"id": -1000000007701, "type": "supergroup", "title": "Fixture Port"}
ACTOR = {"id": 700001, "is_bot": False, "first_name": "Ari", "language_code": "en"}
UPDATES = {"message", "edited_message", "channel_post", "callback_query", "my_chat_member"}
NEXT = itertools.count(1 if sys.argv[1] == "manual" else 100)
PATH = "/hook/800001:fixture"


def request(host, port, path, body=None, secret=None, status=200):
    conn = http.client.HTTPConnection(host, port, timeout=15)
    try:
        if body is None:
            conn.request("GET", path)
        else:
            conn.request("POST", path, json.dumps(body), {
                "Content-Type": "application/json",
                "X-Telegram-Bot-Api-Secret-Token": secret,
            })
        response = conn.getresponse()
        data = response.read()
        assert response.status == status, ("unexpected HTTP status", response.status)
        return json.loads(data) if data else None
    finally:
        conn.close()


def events():
    rows = request("fake", 8080, "/events")
    assert not any(e["method"] in ("unexpected", "deletewebhook", "getupdates") for e in rows), \
        "unknown request or unexpected transport switch"
    return rows


def calls(method, rows=None):
    return [e for e in (events() if rows is None else rows) if e["method"] == method]


def obj(value):
    return json.loads(value) if isinstance(value, str) else value


def update(kind, value):
    body = {"update_id": next(NEXT), kind: value}
    request("bot", 7071, PATH, body, SECRET)


def message(mid, text, **extra):
    value = {"message_id": mid, "from": ACTOR, "chat": CHAT, "date": int(time.time()),
             "text": text, **extra}
    if text.startswith("/"):
        value["entities"] = [{"type": "bot_command", "offset": 0, "length": len(text)}]
    update("message", value)
    return value


def callback(name, data, msg):
    update("callback_query", {"id": name, "from": ACTOR, "chat_instance": "fixture",
                              "message": msg, "data": data})
    answers = [e["body"] for e in calls("answercallbackquery")
               if e["body"]["callback_query_id"] == name]
    assert len(answers) == 1 and not answers[0].get("show_alert"), ("callback", name)


def keyboard(sent):
    return obj(sent["body"]["reply_markup"])["inline_keyboard"]


def markdown(event):
    return obj(event["body"]["rich_message"])["markdown"]


def public(rows):
    return [e for e in calls("sendrichmessage", rows)
            if "ephemeral_message_parameters" not in e["body"]]


def verify_delivery(count):
    end = time.monotonic() + 45
    while time.monotonic() < end:
        rows = events()
        if len(public(rows)) >= count and calls("deletemessage", rows):
            break
        time.sleep(0.15)
    assert len(public(rows)) == count, ("public deliveries", len(public(rows)), Counter(
        row["method"] for row in rows))
    msg = public(rows)[-1]
    assert int(msg["body"]["chat_id"]) == CHAT["id"]
    text = markdown(msg)
    assert "LANTERN-NEW" in text and "LANTERN-OLD" not in text and "rl:" in text
    assert "{{tg-ref:" not in text and "https://t.me/c/" in text
    models = [row["body"] for row in calls("completion", rows)]
    expected = {"detail-model": count, "proof": 3 * count,
                "condensed-model": count, "linguist": 2 * count}
    assert Counter(c["model"] for c in models) == expected, "wrong generation or verification count"
    assert all(c["stream"] and c["stream_options"]["include_usage"] for c in models)
    assert all("LANTERN-OLD" not in json.dumps(c) for c in models)
    assert all("LANTERN-NEW" in c["messages"][1]["content"]
               for c in models if c["model"] == "detail-model")
    assert all("UNAUTHORIZED" not in json.dumps(c) for c in models)
    return msg


def switch(msg, cycle):
    text = markdown(msg)
    original = msg["result"]
    assert original["message_id"] > 0
    data = re.search(r'data="(rl:[a-zA-Z0-9_-]+:zh-TW)"', text).group(1)
    offset = len(events())
    callback(cycle + "-translate", data, original)
    first = events()[offset:]
    assert [e["method"] for e in first] == ["sendrichmessage", "answercallbackquery"]
    copy = first[0]
    params = obj(copy["body"]["ephemeral_message_parameters"])
    assert params == {"callback_query_id": cycle + "-translate",
                      "replace_callback_query_message": True}
    assert "chat_id" not in copy["body"]
    assert "燈塔" in markdown(copy) and "已就緒" in markdown(copy) and "初稿" not in markdown(copy)
    ephemeral_id = copy["result"]["ephemeral_message_id"]
    assert ephemeral_id > 0
    next_data = re.search(r'data="(rl:[a-zA-Z0-9_-]+:zh-CN)"', markdown(copy)).group(1)
    assert next_data.split(":")[1] == data.split(":")[1]
    offset = len(events())
    callback(cycle + "-again", next_data, {**original,
             "ephemeral_message_id": ephemeral_id, "receiver_user": ACTOR})
    second = events()[offset:]
    assert [e["method"] for e in second] == ["editephemeralmessagetext", "answercallbackquery"]
    changed = second[0]
    assert int(changed["body"]["chat_id"]) == CHAT["id"]
    assert int(changed["body"]["receiver_user_id"]) == ACTOR["id"]
    assert int(changed["body"]["ephemeral_message_id"]) == ephemeral_id
    assert "灯塔" in markdown(changed) and "已就绪" in markdown(changed) and "初稿" not in markdown(changed)
    assert public(events())[0] == msg, "public message changed"


def final_deliveries(count):
    # Observe the whole event sequence after SIGTERM and worker drain. A
    # failed rich response must not be followed by a plain error or retry.
    rows = events()
    panel, selector = calls("sendmessage", rows)
    ids = [panel["result"]["message_id"], selector["result"]["message_id"]]
    edits = calls("editmessagetext", rows)
    assert [int(row["body"]["message_id"]) for row in edits] == ids
    assert not calls("editmessagereplymarkup", rows)
    assert [int(e["body"]["message_id"]) for e in calls("deletemessage", rows)] == [ids[-1]]
    assert len(calls("answercallbackquery", rows)) == 2 + 2 * count
    assert len(calls("sendrichmessage", rows)) == 2 * count
    assert len(calls("editephemeralmessagetext", rows)) == count
    assert len(calls("completion", rows)) == 7 * count
    sent = public(rows)
    assert len(sent) == count
    assert obj(sent[0]["body"]["reply_parameters"])["message_id"] == 27
    if count == 2:
        assert "reply_parameters" not in sent[1]["body"]
        assert sent[0]["result"]["message_id"] != sent[1]["result"]["message_id"]
        print(sent[1]["result"]["message_id"])


def manual():
    request("bot", 7071, PATH, {"update_id": 0, "message": {
        "message_id": 10, "text": "UNAUTHORIZED", "chat": CHAT,
        "from": ACTOR, "date": int(time.time())}}, "deliberately-incorrect", 401)
    command = message(11, "/configure_recap")
    panel = calls("sendmessage")[-1]
    buttons = keyboard(panel)
    assert len(buttons) == 7
    callback("enable", buttons[1][0]["callback_data"],
             {**panel["result"], "reply_to_message": command,
              "reply_markup": {"inline_keyboard": buttons}})
    redraw = keyboard(calls("editmessagetext")[-1])
    assert len(redraw) == 11 and "🔘" in redraw[1][0]["text"]
    first = message(20, "The official harbor order is LANTERN-OLD.")
    for i in range(21, 27):
        message(i, f"Port checklist {i}: the lanterns are ready.")
    update("edited_message", {**first, "text": "The official harbor order is LANTERN-NEW.",
                              "edit_date": int(time.time())})
    command = message(27, "/recap")
    prompt = calls("sendmessage")[-1]
    hours = keyboard(prompt)
    assert sum(map(len, hours)) == 6
    callback("manual", hours[0][0]["callback_data"],
             {**prompt["result"], "reply_to_message": command,
              "reply_markup": {"inline_keyboard": hours}})
    msg = verify_delivery(1)
    switch(msg, "first")
    print("PASS webhook auth, configure, edit, manual, checked translations, two private taps")


def automatic():
    rows = events()
    assert len(public(rows)) == 1, "reseed caused unexpected immediate delivery"
    assert len(calls("completion", rows)) == 7
    print("PASS restart with a due job and a future job: no premature sends")


def delivered():
    verify_delivery(2)
    old = public(events())[0]
    switch(old, "restored")
    rows = events()
    assert len(calls("completion", rows)) == 14
    assert len(public(rows)) == 2 and len(calls("editephemeralmessagetext", rows)) == 2
    assert len(calls("getchat", rows)) >= 1, "no automatic group lookup"
    print("PASS automatic delivery, pre-restart translation token and no extra model calls")


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("This test requires assertions")
    mode = sys.argv[1]
    if mode in ("manual-stop", "scheduled-stop"):
        final_deliveries(1 if mode == "manual-stop" else 2)
        sys.exit(0)
    health = request("bot", 7069 if mode == "manual" else 7191, "/health")
    assert health["status"] == "up" and len(health["details"]) == 3
    assert all(v["status"] == "up" for v in health["details"].values())
    registrations = calls("setwebhook")
    assert len(registrations) == (1 if mode == "manual" else 2)
    for registration in registrations:
        payload = registration["body"]
        assert payload["url"] == "http://bot:7071" + PATH
        assert set(payload["allowed_updates"]) == UPDATES
        assert not payload.get("drop_pending_updates")
    SECRET = registrations[-1]["body"]["secret_token"]
    assert SECRET and len({r["body"]["secret_token"] for r in registrations}) == len(registrations)
    {"manual": manual, "automatic": automatic, "delivered": delivered}[mode]()
