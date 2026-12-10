import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
from audio_api import AnalyzerHandler, MAX_AUDIO_BYTES, analyze_submission, parse_multipart, persist_submission, validate_submission


def multipart(fields, boundary="test-boundary"):
    chunks = []
    for name, value, filename, content_type in fields:
        chunks.extend((
            f"--{boundary}\r\n".encode(),
            f'Content-Disposition: form-data; name="{name}"'.encode() + (f'; filename="{filename}"'.encode() if filename else b"") + b"\r\n",
            f"Content-Type: {content_type}\r\n\r\n".encode(),
            value if isinstance(value, bytes) else value.encode(),
            b"\r\n",
        ))
    chunks.append(f"--{boundary}--\r\n".encode())
    return parse_multipart(f"multipart/form-data; boundary={boundary}", b"".join(chunks))


def submission(attempt_id="1794321995-audio_power_sweep_low", step="audio_power_sweep_low", recording_id="321995", mode="real"):
    attempt = {"id": attempt_id, "mode": mode}
    if step is not None:
        attempt["step"] = step
    events = [
        {"event": "sync_marker", "attempt_id": attempt_id, "recording_id": recording_id},
        {"event": "ran", "attempt": attempt, "outcome": {"ok": True}},
    ]
    return multipart([
        ("audio", b"synthetic recording", "voice.m4a", "audio/mp4"),
        ("attempt_id", attempt_id, None, "text/plain"),
        ("expected_id", recording_id, None, "text/plain"),
        ("run_log", json.dumps(events), None, "application/json"),
    ])


class AudioApiTests(unittest.TestCase):
    def test_completed_run_without_audio_or_sync_gets_timing_report(self):
        from audio_api import analyze_run_log

        payload = {"attempt_id":"123456-content", "run_log":[{"event":"ran","attempt":{"id":"123456-content","mode":"real","goal":"Synthetic card"},"outcome":{"started":1000,"ended":1003,"elapsed_ms":3000,"receive_trace":{"started_at_unix_ms":1000100,"duration_ms":2800,"events":[{"at_ms":100,"kind":"status_frame","frame_bytes":"FF FF 00 63","percent":99,"job_index":1}]}}}]}
        with tempfile.TemporaryDirectory() as directory:
            report, timing = analyze_run_log(payload, directory)
            document = report.decode()
            self.assertIn("No audio recording", document)
            self.assertIn("Synthetic card", document)
            self.assertIn("FF FF 00 63", document)
            self.assertIn('"has_audio":false', document)
            self.assertNotIn("<audio", document)
            self.assertTrue((Path(directory)/"123456-content"/"report.analysis.html").is_file())
            self.assertGreaterEqual(timing["analyzer_total_ms"],0)

    def test_log_only_request_preserves_existing_audio_report_and_sync_log(self):
        from audio_api import analyze_run_log

        with tempfile.TemporaryDirectory() as directory:
            audio_path, log_path, attempt_id, _ = persist_submission(submission(), directory)
            original_log = log_path.read_bytes()
            report_path = audio_path.parent / "report.analysis.html"
            report_path.write_text("<html>Existing recording report</html>")
            events = json.loads(original_log)
            report, _ = analyze_run_log({"attempt_id":attempt_id,"run_log":events}, directory)
            self.assertIn(b"Existing recording report",report)
            self.assertEqual(log_path.read_bytes(),original_log)

    def test_log_only_request_without_trace_still_has_summary_timings(self):
        from audio_api import analyze_run_log

        payload = {"attempt_id":"123456-content","run_log":[{"event":"ran","attempt":{"id":"123456-content","mode":"real"},"outcome":{"elapsed_ms":4000,"band_timings":[{"transfer_ms":300,"setup_ms":200,"wait_ms":3500}]}}]}
        with tempfile.TemporaryDirectory() as directory:
            report, _ = analyze_run_log(payload,directory)
        self.assertIn(b"no packet trace available",report)
        self.assertIn(b"3500 ms",report)
        payload["run_log"][0]["attempt"]["mode"] = "simulator"
        with tempfile.TemporaryDirectory() as directory:
            report, _ = analyze_run_log(payload,directory)
        self.assertIn(b"4000 ms",report)

    def test_redact_serial_rebuilds_report_without_trace(self):
        from audio_api import analyze_run_log, redact_artifacts

        payload = {"attempt_id":"123456-content", "run_log":[{"event":"ran","attempt":{"id":"123456-content","mode":"real"},"outcome":{"elapsed_ms":3000,"receive_trace":{"started_at_unix_ms":1000100,"duration_ms":2800,"events":[{"at_ms":100,"kind":"status_frame","frame_bytes":"FF FF 00 63","percent":99}]}}}], "trace_jsonl":"{\"raw\":\"secret raster\"}\n"}
        with tempfile.TemporaryDirectory() as directory:
            analyze_run_log(payload, directory)
            attempt = Path(directory)/"123456-content"
            removed = redact_artifacts(directory, "123456-content", audio=False, serial=True)
            self.assertEqual(removed, {"audio":False,"serial":True})
            self.assertFalse((attempt/"trace.jsonl").exists())
            self.assertNotIn("FF FF 00 63", (attempt/"report.analysis.html").read_text())
            self.assertNotIn("events", json.loads((attempt/"run-log.json").read_text())[0]["outcome"]["receive_trace"])

    def test_redact_audio_deletes_recording_and_keeps_report(self):
        from audio_api import analyze_run_log, redact_artifacts

        payload = {"attempt_id":"123456-content","run_log":[{"event":"ran","attempt":{"id":"123456-content","mode":"real","goal":"Synthetic card"},"outcome":{"elapsed_ms":3000}}]}
        with tempfile.TemporaryDirectory() as directory:
            analyze_run_log(payload, directory)
            attempt = Path(directory)/"123456-content"
            (attempt/"audio.m4a").write_bytes(b"speech")
            redact_artifacts(directory, "123456-content", audio=True, serial=False)
            removed = redact_artifacts(directory, "123456-content", audio=False, serial=True)
            self.assertEqual(removed, {"audio":True,"serial":True})
            self.assertEqual(list(attempt.glob("audio.*")), [])
            self.assertIn("Synthetic card", (attempt/"report.analysis.html").read_text())

    def test_accepts_matching_completed_real_attempt(self):
        audio, suffix, attempt_id, expected_id, events = validate_submission(submission())
        self.assertEqual(audio, b"synthetic recording")
        self.assertEqual(suffix, ".m4a")
        self.assertEqual(attempt_id, "1794321995-audio_power_sweep_low")
        self.assertEqual(expected_id, "321995")
        self.assertEqual(len(events), 2)

    def test_audio_and_filtered_log_persist_under_attempt_on_analyzer(self):
        parts = submission()
        with tempfile.TemporaryDirectory() as directory:
            audio_path, log_path, attempt_id, expected_id = persist_submission(parts, directory)
            self.assertEqual(audio_path.parent, Path(directory) / attempt_id)
            self.assertEqual(audio_path.read_bytes(), b"synthetic recording")
            saved_events = json.loads(log_path.read_text(encoding="utf-8"))
            self.assertEqual(len(saved_events), 2)
            self.assertEqual(expected_id, "321995")

    def test_analysis_returns_persistence_process_and_report_timing(self):
        def fake_analyzer(command, **kwargs):
            self.assertEqual(kwargs["timeout"], 900)
            report_path = Path(command[command.index("--html-report") + 1])
            report_path.write_text("<html>synthetic report</html>", encoding="utf-8")
            timing = {"probe_ms":2,"decode_ms":3,"sync_correlation_ms":4,"playback_encode_ms":5,"analysis_compute_ms":14}
            return subprocess.CompletedProcess(command, 0, json.dumps({"timing":timing}).encode(), b"")

        with tempfile.TemporaryDirectory() as directory, patch("audio_api.subprocess.run", side_effect=fake_analyzer):
            report, timing = analyze_submission(submission(), directory)
        self.assertIn(b"synthetic report", report)
        for key in ("persistence_ms", "analysis_process_ms", "report_read_ms", "analyzer_total_ms"):
            self.assertIsInstance(timing[key], int)
            self.assertGreaterEqual(timing[key], 0)
        self.assertEqual(timing["analysis"]["sync_correlation_ms"], 4)

    def test_upload_limit_has_room_for_long_wifi_card_recording(self):
        self.assertEqual(MAX_AUDIO_BYTES, 64 * 1024 * 1024)

    def test_rejects_mismatched_recording_id(self):
        with self.assertRaisesRegex(ValueError, "does not match"):
            validate_submission(submission(recording_id="999999"))

    def test_accepts_matching_wifi_card_run(self):
        audio, suffix, attempt_id, expected_id, _ = validate_submission(
            submission(attempt_id="1794321995-wifi-content", step="wifi-content")
        )
        self.assertEqual(audio, b"synthetic recording")
        self.assertEqual(suffix, ".m4a")
        self.assertEqual(attempt_id, "1794321995-wifi-content")
        self.assertEqual(expected_id, "321995")

    def test_rejects_simulator_run(self):
        with self.assertRaisesRegex(ValueError, "completed Real run"):
            validate_submission(submission(mode="simulator"))

    def test_rejects_missing_completed_run(self):
        parts = submission()
        parts["run_log"] = (json.dumps([{"event":"sync_marker","attempt_id":"1794321995-audio_power_sweep_low","recording_id":"321995"}]).encode(), None, "application/json")
        with self.assertRaisesRegex(ValueError, "sync marker and completed run"):
            validate_submission(parts)

    def test_api_requires_configured_bearer_token(self):
        with patch.dict(os.environ, {"AUDIO_ANALYZER_TOKEN":"secret"}):
            handler = object.__new__(AnalyzerHandler)
            handler.path = "/api/analyze"
            handler.headers = {"Authorization":"Bearer wrong"}
            handler.send_error = lambda status, message: setattr(handler, "error", (status, message))
            handler.do_POST()
            self.assertEqual(handler.error[0], 401)

    def test_pin_rejects_oversized_or_negative_content_length(self):
        with patch.dict(os.environ, {"AUDIO_ANALYZER_TOKEN": "secret"}):
            for length in ("-1", "0", "99999"):
                handler = object.__new__(AnalyzerHandler)
                handler.path = "/api/pin/123456-square"
                handler.headers = {"Authorization": "Bearer secret", "Content-Length": length}
                handler.send_error = lambda status, message, handler=handler: setattr(handler, "error", (status, message))
                handler.do_POST()
                self.assertEqual(handler.error[0], 413)


if __name__ == "__main__":
    unittest.main()
