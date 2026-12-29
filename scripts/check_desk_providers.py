#!/usr/bin/env python3
"""Probe the Desk provider contracts with synthetic data and no Verdaxis account."""

import argparse
import json
import os
import sys
from time import monotonic

import httpx

try:
    # Optional in CI and for developers checking text only.
    from websockets.sync.client import connect
except ImportError:
    connect = None

# Keep these in sync with runtime/desk_config.rs, desk/llm/mistral.rs and
# desk/voice/gemini.rs. Never take a provider URL or credential on the CLI.
CHAT_URL = "https://api.mistral.ai/v1/chat/completions"
VOICE_URL = (
    "wss://generativelanguage.googleapis.com/ws/"
    "google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent"
)
CHAT_MODEL = "deepseek-v4-1-flash-1017"
MISTRAL_5_FLASH = "mistral-5-flash"
CHAT_MODELS = (CHAT_MODEL, MISTRAL_5_FLASH)
VOICE_MODEL = "gemini-3.8-live"
VOICE_NAME = "Kore"
DICTATION_MODEL = "gemini-3.5-transcribe-live"
KEYS = {
    "text": "MISTRAL_API_KEY",
    "voice": "GEMINI_API_KEY",
    "dictate": "GEMINI_API_KEY",
}
TOOL = {
    "name": "read_sample",
    "description": "Read the synthetic sample.",
    "parameters": {"type": "object", "properties": {}, "additionalProperties": False},
}


def text_probe(key: str, model: str) -> str:
    request = {
        "model": model,
        "messages": [
            {"role": "user", "content": "Call read_sample once with no arguments."}
        ],
        "max_tokens": 512,
        "stream": False,
        "tools": [{"type": "function", "function": TOOL}],
        "tool_choice": "auto",
    }
    if model == MISTRAL_5_FLASH:
        request["reasoning_effort"] = "low"
    else:
        request["temperature"] = 0
    with httpx.stream(
        "POST",
        CHAT_URL,
        json=request,
        headers={"Authorization": f"Bearer {key}"},
        follow_redirects=False,
        timeout=30,
    ) as response:
        if response.status_code != 200:
            return f"HTTP {response.status_code}"
        body = bytearray()
        for chunk in response.iter_bytes():
            if len(body) + len(chunk) > 512 * 1024:
                return "provider response too large"
            body.extend(chunk)
    (choice,) = json.loads(body)["choices"]
    (call,) = choice["message"]["tool_calls"]
    function = call["function"]
    arguments = function["arguments"]
    if isinstance(arguments, str):
        arguments = json.loads(arguments)
    if not isinstance(call["id"], str) or not call["id"]:
        return "missing tool call ID"
    if function["name"] != TOOL["name"] or arguments != {}:
        return "unexpected tool call"
    return "ok"


def voice_probe(key: str) -> str:
    declaration = {
        "name": TOOL["name"],
        "description": TOOL["description"],
        "parametersJsonSchema": TOOL["parameters"],
    }
    setup = {
        "model": f"models/{VOICE_MODEL}",
        "generationConfig": {
            "responseModalities": ["AUDIO"],
            "speechConfig": {
                "voiceConfig": {"prebuiltVoiceConfig": {"voiceName": VOICE_NAME}}
            },
        },
        "inputAudioTranscription": {},
        "outputAudioTranscription": {},
        "tools": [{"functionDeclarations": [declaration]}],
    }
    return check_setup(key, setup)


def dictate_probe(key: str) -> str:
    return check_setup(
        key, {"model": f"models/{DICTATION_MODEL}", "inputAudioTranscription": {}}
    )


def check_setup(key: str, setup: dict) -> str:
    deadline = monotonic() + 10
    with connect(
        VOICE_URL,
        additional_headers={"x-goog-api-key": key},
        open_timeout=10,
        close_timeout=2,
        max_size=8 * 1024 * 1024,
    ) as socket:
        socket.send(json.dumps({"setup": setup}))
        while (remaining := deadline - monotonic()) > 0:
            message = json.loads(socket.recv(timeout=remaining))
            if not isinstance(message, dict) or "error" in message:
                return "setup rejected"
            if isinstance(message.get("setupComplete"), dict):
                return "ok"
            if "serverContent" in message or "toolCall" in message:
                return "unexpected content before setup"
    return "setup timed out"


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("target", choices=[*KEYS, "both"])
    parser.add_argument(
        "--live", action="store_true", help="send billable provider requests"
    )
    parser.add_argument(
        "--chat-model",
        choices=CHAT_MODELS,
        default=CHAT_MODEL,
        help="the model that the text probe calls",
    )
    args = parser.parse_args(argv)
    targets = ["text", "voice"] if args.target == "both" else [args.target]
    ready = True
    for target in targets:
        name = KEYS[target]
        key = os.environ.get(name, "")
        if (
            not 1 <= len(key) <= 512
            or not key.isascii()
            or not key.isprintable()
            or " " in key
        ):
            print(f"{target}: missing or invalid {name}", file=sys.stderr)
            ready = False
    if any(target != "text" for target in targets) and connect is None:
        print("voice: install websockets from constraints.txt", file=sys.stderr)
        ready = False
    if not ready:
        return 2
    if not args.live:
        print(
            "Local configuration ready. No network requests sent. Use --live to test providers."
        )
        return 0

    failed = False
    for target in targets:
        key = os.environ[KEYS[target]]
        try:
            if target == "text":
                result = text_probe(key, args.chat_model)
            elif target == "voice":
                result = voice_probe(key)
            else:
                result = dictate_probe(key)
        except (ValueError, KeyError, TypeError):
            result = "unexpected provider response"
        except (TimeoutError, httpx.TimeoutException):
            result = "timed out"
        except Exception:
            # Exception messages can contain handshake headers and response bodies.
            result = "connection or protocol error"
        print(f"{target}: {result}")
        failed |= result != "ok"
    return int(failed)


if __name__ == "__main__":
    sys.exit(main())
