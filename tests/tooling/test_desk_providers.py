"""Offline contract tests. Both provider transports are replaced in every case."""

import contextlib
import io
import json
import os
import unittest
from pathlib import Path
from unittest.mock import patch

import httpx

from scripts import check_desk_providers as smoke


def completion(arguments="{}", name="read_sample"):
    call = {"id": "call1", "function": {"name": name, "arguments": arguments}}
    return httpx.Response(200, json={"choices": [{"message": {"tool_calls": [call]}}]})


class DeskProviders(unittest.TestCase):
    def setUp(self):
        def patched(patcher):
            self.addCleanup(patcher.stop)
            return patcher.start()

        patched(
            patch.dict(
                os.environ,
                {
                    "MISTRAL_API_KEY": "text-sentinel",
                    "GEMINI_API_KEY": "voice-sentinel",
                },
                clear=True,
            )
        )
        self.http = patched(patch.object(smoke.httpx, "stream"))
        self.ws = patched(patch.object(smoke, "connect"))
        self.socket = self.ws.return_value.__enter__.return_value
        self.socket.recv.return_value = b'{"setupComplete":{}}'
        self.http.return_value.__enter__.return_value = completion()

    def run_probe(self, *args):
        output = io.StringIO()
        with contextlib.redirect_stdout(output), contextlib.redirect_stderr(output):
            status = smoke.main(args)
        self.assertNotIn("sentinel", output.getvalue())
        return status, output.getvalue()

    def test_requires_opt_in_and_preflights_both_keys_before_spending(self):
        self.assertEqual(self.run_probe("both")[0], 0)
        for key in ["", "bad\nvalue", "x" * 513]:
            os.environ["GEMINI_API_KEY"] = key
            status, output = self.run_probe("both", "--live")
            self.assertEqual(status, 2)
            self.assertIn("GEMINI_API_KEY", output)
        self.http.assert_not_called()
        self.ws.assert_not_called()

    def test_chat_uses_desk_tool_calling_and_never_follows_redirects(self):
        for arguments in ["{}", {}]:
            self.http.return_value.__enter__.return_value = completion(arguments)
            self.assertEqual(self.run_probe("text", "--live")[0], 0)
            args, options = self.http.call_args
            self.assertEqual(
                args, ("POST", "https://api.mistral.ai/v1/chat/completions")
            )
            self.assertFalse(options["follow_redirects"])
            self.assertEqual(
                options["headers"]["Authorization"], "Bearer text-sentinel"
            )
            self.assertEqual(options["json"]["model"], "deepseek-v4-1-flash-1017")
            self.assertEqual(options["json"]["tool_choice"], "auto")
            self.assertEqual(options["json"]["temperature"], 0)
            self.assertNotIn("sentinel", json.dumps(options["json"]))
        self.run_probe("text", "--live", "--chat-model", "mistral-5-flash")
        options = self.http.call_args.kwargs
        self.assertEqual(options["json"]["model"], "mistral-5-flash")
        self.assertEqual(options["json"]["reasoning_effort"], "low")
        self.assertNotIn("temperature", options["json"])
        self.ws.assert_not_called()

    def test_status_or_free_text_cannot_pass_as_a_tool_call(self):
        for response in [
            httpx.Response(401, text="body-sentinel"),
            httpx.Response(
                200, json={"choices": [{"message": {"content": "body-sentinel"}}]}
            ),
            httpx.Response(200, text="body-sentinel"),
            httpx.Response(200, content=b" " * (512 * 1024) + completion().content),
            completion(name="another_tool"),
            completion('{"extra":true}'),
        ]:
            self.http.return_value.__enter__.return_value = response
            self.assertEqual(self.run_probe("text", "--live")[0], 1)

    def test_voice_uses_header_and_sends_only_setup(self):
        self.socket.recv.side_effect = ['{"usageMetadata":{}}', b'{"setupComplete":{}}']
        self.assertEqual(self.run_probe("voice", "--live")[0], 0)
        self.http.assert_not_called()
        args, options = self.ws.call_args
        self.assertEqual(
            args,
            (
                "wss://generativelanguage.googleapis.com/ws/"
                "google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent",
            ),
        )
        self.assertEqual(
            options["additional_headers"], {"x-goog-api-key": "voice-sentinel"}
        )
        self.socket.send.assert_called_once()
        payload = self.socket.send.call_args.args[0]
        self.assertNotIn("sentinel", payload)
        message = json.loads(payload)
        self.assertEqual(list(message), ["setup"])
        self.assertEqual(message["setup"]["model"], "models/gemini-3.8-live")
        self.assertEqual(
            message["setup"]["generationConfig"]["responseModalities"], ["AUDIO"]
        )

        speech = message["setup"]["generationConfig"]["speechConfig"]
        self.assertEqual(speech["voiceConfig"]["prebuiltVoiceConfig"]["voiceName"], "Kore")

    def test_probe_tracks_the_compiled_desk_defaults(self):
        src = Path(__file__).resolve().parents[2] / "rs" / "read" / "src"
        desk = (src / "runtime" / "desk_config.rs").read_text()
        dictate = (src / "agent" / "voice.rs").read_text()
        models = (src / "desk" / "llm" / "mod.rs").read_text()
        for model in smoke.CHAT_MODELS:
            self.assertIn(f'"{model}"', models)
        for name, value in (
            ("DEFAULT_MODEL", smoke.CHAT_MODEL),
            ("DEFAULT_VOICE_MODEL", smoke.VOICE_MODEL),
            ("DEFAULT_VOICE_NAME", smoke.VOICE_NAME),
        ):
            self.assertIn(f'pub const {name}: &str = "{value}";', desk)
        self.assertIn(
            f'pub const TRANSCRIPTION_MODEL: &str = "{smoke.DICTATION_MODEL}";',
            dictate,
        )

    def test_dictation_checks_only_transcription_and_requires_no_chat_secret(self):
        del os.environ["MISTRAL_API_KEY"]
        self.assertEqual(self.run_probe("dictate")[0], 0)
        self.ws.assert_not_called()
        self.assertEqual(self.run_probe("dictate", "--live")[0], 0)
        self.http.assert_not_called()
        self.socket.send.assert_called_once()
        self.assertEqual(
            json.loads(self.socket.send.call_args.args[0]),
            {
                "setup": {
                    "model": "models/gemini-3.5-transcribe-live",
                    "inputAudioTranscription": {},
                }
            },
        )
        self.assertEqual(
            self.ws.call_args.kwargs["additional_headers"],
            {"x-goog-api-key": "voice-sentinel"},
        )

    def test_missing_voice_library_only_blocks_voice(self):
        with patch.object(smoke, "connect", None):
            self.assertEqual(self.run_probe("voice", "--live")[0], 2)
            self.assertEqual(self.run_probe("dictate", "--live")[0], 2)
            self.assertEqual(self.run_probe("text", "--live")[0], 0)

    def test_failed_connection_or_setup_cannot_echo_sensitive_details(self):
        self.http.side_effect = RuntimeError("header-sentinel")
        self.socket.recv.return_value = '{"error":{"message":"body-sentinel"}}'
        status, output = self.run_probe("both", "--live")
        self.assertEqual(status, 1)
        self.assertIn("connection or protocol error", output)
        self.assertIn("setup rejected", output)
        self.socket.recv.side_effect = TimeoutError("voice-sentinel")
        self.assertEqual(self.run_probe("voice", "--live")[0], 1)
