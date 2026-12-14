import unittest
from unittest.mock import call, patch

import mcp_server


class McpReadOnlyTests(unittest.TestCase):
    def test_get_power_delegates_without_mutating_hardware(self):
        with patch.object(mcp_server, "api_request", return_value={"available": False}) as mock:
            self.assertEqual(mcp_server.get_power(), {"available": False})
        mock.assert_called_once_with("/api/power")

    def test_get_updates_validates_bounds_and_attaches_state(self):
        with self.assertRaises(ValueError):
            mcp_server.get_updates(cursor=-1)
        with self.assertRaises(ValueError):
            mcp_server.get_updates(limit=0)
        with self.assertRaises(ValueError):
            mcp_server.get_updates(limit=501)

        responses = {
            "/api/log?cursor=2&limit=5": {"events": [{"event": "ran"}], "next_cursor": 3, "has_more": False},
            "/api/state": {"phase": "idle", "running": False},
        }
        with patch.object(mcp_server, "api_request", side_effect=lambda path, payload=None: dict(responses[path])):
            result = mcp_server.get_updates(cursor=2, limit=5)
        self.assertEqual(result["next_cursor"], 3)
        self.assertEqual(result["state"]["phase"], "idle")

    def test_get_job_toc_bounds_limit_and_delegates(self):
        with self.assertRaises(ValueError):
            mcp_server.get_job_toc(0)
        with self.assertRaises(ValueError):
            mcp_server.get_job_toc(51)

        with patch.object(mcp_server, "api_request", return_value={"jobs": [{"attempt_id": "job-1"}]}) as mock:
            result = mcp_server.get_job_toc(15)
        mock.assert_called_once_with("/api/jobs/toc?limit=15")
        self.assertEqual(result["jobs"][0]["attempt_id"], "job-1")

    def test_trace_head_and_tail_validate_attempt_id_and_count(self):
        for fn in (mcp_server.get_job_trace_head, mcp_server.get_job_trace_tail):
            with self.assertRaises(ValueError):
                fn("../escape", 10)
            with self.assertRaises(ValueError):
                fn("job-1", 0)
            with self.assertRaises(ValueError):
                fn("job-1", 101)

        with patch.object(mcp_server, "api_request", return_value={"events": []}) as mock:
            mcp_server.get_job_trace_head("123-square", 20)
            mcp_server.get_job_trace_tail("123-square", 15)
        self.assertEqual(mock.call_args_list[0].args, ("/api/jobs/123-square/trace/head?count=20",))
        self.assertEqual(mock.call_args_list[1].args, ("/api/jobs/123-square/trace/tail?count=15",))

    def test_get_audio_analysis_validates_id_and_returns_metadata_only(self):
        with self.assertRaises(ValueError):
            mcp_server.get_audio_analysis("bad/id")

        responses = {
            "/api/audio-analyses/availability": {"available": True},
            "/api/audio-analyses/job-1/metadata": {"attempt_id": "job-1", "analysis": {"report_url": "/api/audio-analyses/job-1/report"}},
        }
        with patch.object(mcp_server, "api_request", side_effect=lambda path, payload=None: responses[path]):
            result = mcp_server.get_audio_analysis("job-1")
        self.assertEqual(result, {
            "attempt_id": "job-1",
            "analyzer_available": True,
            "analysis": {"report_url": "/api/audio-analyses/job-1/report"},
        })

    def test_preview_job_strips_pixels_and_enforces_size_limit(self):
        with self.assertRaises(ValueError):
            mcp_server.preview_job({"blob": "x" * (mcp_server.MAX_REQUEST_BYTES + 1)})

        fake_preview = {
            "layout": {"reach_mm": [80, 75]},
            "stages": [{
                "name": "front",
                "side": "front",
                "burns": [{"x_mm": 1, "y_mm": 2, "w_mm": 10, "h_mm": 10, "width_px": 200, "height_px": 200, "png": "data:secret", "svg": "<svg/>"}],
            }],
        }
        with patch.object(mcp_server, "api_request", return_value=fake_preview) as mock:
            result = mcp_server.preview_job({"piece": "bamboo"})
        mock.assert_called_once_with("/api/jobs/preview", {"job": {"piece": "bamboo"}})
        self.assertTrue(result["preview_only"])
        burn = result["stages"][0]["burns"][0]
        self.assertNotIn("png", burn)
        self.assertNotIn("svg", burn)
        self.assertEqual(burn["width_px"], 200)

    def test_hat_diagnostics_are_bounded_and_delegate_safely(self):
        with self.assertRaises(ValueError):
            mcp_server.test_hat_led("purple")
        with patch.object(mcp_server, "api_request", return_value={"accepted": True}) as mock:
            mcp_server.test_hat_display()
            mcp_server.test_hat_led("blue")
            mcp_server.test_hat_microphone()
            mcp_server.test_hat_audio_output()
            mcp_server.get_hat_test_feedback()
        self.assertEqual(
            mock.call_args_list,
            [
                call("/api/hat/display-test", {}),
                call("/api/hat/led-test", {"color": "blue"}),
                call("/api/hat/microphone-test", {}),
                call("/api/hat/audio-test", {}),
                call("/api/hat/feedback"),
            ],
        )

    def test_api_request_attaches_bearer_token_when_configured(self):
        class FakeResp:
            def __enter__(self): return self
            def __exit__(self, *args): return False
            def read(self): return b'{"ok":true}'

        captured = {}
        def fake_urlopen(req, timeout=30):
            captured["auth"] = req.get_header("Authorization")
            return FakeResp()

        with patch.dict("os.environ", {"LASER_API_TOKEN": "wlx_test_secret"}), patch.object(mcp_server, "urlopen", side_effect=fake_urlopen):
            self.assertEqual(mcp_server.api_request("/api/health"), {"ok": True})
        self.assertEqual(captured["auth"], "Bearer wlx_test_secret")


if __name__ == "__main__":
    unittest.main()
