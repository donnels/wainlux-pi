"""MCP client for the Rust K6 API, with explicitly gated HAT diagnostics."""

from __future__ import annotations

import json
import os
from typing import Any
from urllib.error import HTTPError, URLError
from urllib.request import Request, urlopen

from mcp.server.mcpserver import MCPServer

API_BASE = os.environ.get("LASER_API_BASE_URL", "http://127.0.0.1:8081").rstrip("/")
API_TOKEN = os.environ.get("LASER_API_TOKEN", "").strip()
MCP_HOST = os.environ.get("MCP_HOST", "127.0.0.1")
MCP_PORT = int(os.environ.get("MCP_PORT", "8082"))
MAX_REQUEST_BYTES = 256_000
MAX_TRACE_WINDOW = 100
mcp = MCPServer("wainlux-k6-preview")


def api_request(path: str, payload: dict[str, Any] | None = None) -> Any:
    body = json.dumps(payload).encode("utf-8") if payload is not None else None
    headers: dict[str, str] = {"Content-Type": "application/json"} if body is not None else {}
    token = os.environ.get("LASER_API_TOKEN", API_TOKEN).strip()
    if token:
        headers["Authorization"] = f"Bearer {token}"
    request = Request(
        f"{API_BASE}{path}",
        data=body,
        headers=headers,
        method="POST" if body is not None else "GET",
    )
    try:
        with urlopen(request, timeout=30) as response:
            return json.load(response)
    except HTTPError as error:
        raise RuntimeError(f"Laser API returned HTTP {error.code} for {path}") from None
    except URLError as error:
        raise RuntimeError(f"Laser API unavailable for {path}: {error.reason}") from None
    except (TimeoutError, json.JSONDecodeError) as error:
        raise RuntimeError(f"Invalid or timed-out Laser API response for {path}") from error


def valid_attempt_id(attempt_id: str) -> bool:
    return bool(attempt_id) and all(character.isascii() and (character.isalnum() or character in "-_") for character in attempt_id)


def _trace_window_request(attempt_id: str, side: str, count: int) -> dict[str, Any]:
    if not valid_attempt_id(attempt_id):
        raise ValueError("invalid attempt ID")
    if count < 1 or count > MAX_TRACE_WINDOW:
        raise ValueError(f"count must be between 1 and {MAX_TRACE_WINDOW}")
    return api_request(f"/api/jobs/{attempt_id}/trace/{side}?count={count}")


@mcp.tool()
def get_machine() -> dict[str, Any]:
    """Return the connected service's machine profile and accepted settings."""
    return api_request("/api/machine")

@mcp.tool()
def get_power() -> dict[str, Any]:
    """Return read-only UPS Lite battery telemetry or an explicit unavailable state."""
    return api_request("/api/power")


@mcp.tool()
def list_materials() -> list[dict[str, Any]]:
    """List configured piece/backing materials and their machine settings."""
    return api_request("/api/materials")


@mcp.tool()
def list_templates() -> list[dict[str, Any]]:
    """List declared card templates and their static field/element policies."""
    return api_request("/api/templates")


@mcp.tool()
def get_updates(cursor: int = 0, limit: int = 100) -> dict[str, Any]:
    """Poll new redacted run-log events since a prior cursor and return current state.

    Pass the returned next_cursor on the next call. This is read-only and has no
    plan, run, stop, review, or verdict operation.
    """
    if cursor < 0:
        raise ValueError("cursor must be non-negative")
    if limit < 1 or limit > 500:
        raise ValueError("limit must be between 1 and 500")
    page = api_request(f"/api/log?cursor={cursor}&limit={limit}")
    page["state"] = api_request("/api/state")
    return page


@mcp.tool()
def get_job_toc(limit: int = 10) -> dict[str, Any]:
    """List recent completed jobs as compact summaries, newest last.

    Includes attempt IDs for trace lookup, timing, short goal/outcome, final
    progress, completion method, trace truncation, and compact verdict. Omits
    raw trace events and submitted content. limit is bounded to 1..50 jobs.
    """
    if limit < 1 or limit > 50:
        raise ValueError("limit must be between 1 and 50")
    return api_request(f"/api/jobs/toc?limit={limit}")


@mcp.tool()
def get_job_trace_head(attempt_id: str, count: int = 30) -> dict[str, Any]:
    """Return the first trace events for one completed job.

    Use the attempt_id from get_job_toc. Includes trace size and truncation
    metadata. Opt-in raster bytes can reveal the image or QR data. count is
    bounded to 1..100 events.
    """
    return _trace_window_request(attempt_id, "head", count)


@mcp.tool()
def get_job_trace_tail(attempt_id: str, count: int = 30) -> dict[str, Any]:
    """Return the last trace events for one completed job.

    Use the attempt_id from get_job_toc. Includes trace size and truncation
    metadata. Opt-in raster bytes can reveal the image or QR data. count is
    bounded to 1..100 events.
    """
    return _trace_window_request(attempt_id, "tail", count)


@mcp.tool()
def get_audio_analysis(attempt_id: str) -> dict[str, Any]:
    """Return analyzer availability and timing/report metadata for an uploaded attempt.

    The result contains no recording bytes and does not fetch report HTML.
    """
    if not valid_attempt_id(attempt_id):
        raise ValueError("invalid attempt ID")
    availability = api_request("/api/audio-analyses/availability")
    analysis = api_request(f"/api/audio-analyses/{attempt_id}/metadata").get("analysis")
    return {
        "attempt_id": attempt_id,
        "analyzer_available": bool(availability.get("available")),
        "analysis": None if not analysis else analysis,
    }


@mcp.tool()
def preview_job(job: dict[str, Any]) -> dict[str, Any]:
    """Validate and compose a job without saving a review or contacting the laser.

    Returns stage names, sides, and raster geometry only. It omits generated
    pixels and submitted content. Use the operator UI to inspect exact pixels.
    """
    encoded_size = len(json.dumps(job).encode("utf-8"))
    if encoded_size > MAX_REQUEST_BYTES:
        raise ValueError(f"Job exceeds the {MAX_REQUEST_BYTES}-byte preview limit")

    preview = api_request("/api/jobs/preview", {"job": job})
    stages = [
        {
            "name": stage.get("name"),
            "side": stage.get("side"),
            "burns": [
                {key: burn[key] for key in ("x_mm", "y_mm", "w_mm", "h_mm", "width_px", "height_px") if key in burn}
                for burn in stage.get("burns", [])
            ],
        }
        for stage in preview.get("stages", [])
    ]
    return {"layout": preview.get("layout"), "stages": stages, "preview_only": True}


@mcp.tool()
def test_hat_display() -> dict[str, Any]:
    """Show a four-second HAT display pattern. Refused while laser work is active."""
    return api_request("/api/hat/display-test", {})


@mcp.tool()
def test_hat_led(color: str) -> dict[str, Any]:
    """Hold one RGB LED color for four seconds; color: red, green, blue or off."""
    if color not in {"red", "green", "blue", "off"}:
        raise ValueError("color must be red, green, blue, or off")
    return api_request("/api/hat/led-test", {"color": color})


@mcp.tool()
def test_hat_microphone() -> dict[str, Any]:
    """Run a bounded three-second HAT microphone capture; returns diagnostic status."""
    return api_request("/api/hat/microphone-test", {})


@mcp.tool()
def test_hat_audio_output() -> dict[str, Any]:
    """Show LISTEN NOW and attempt one short speaker tone when output is explicitly enabled."""
    return api_request("/api/hat/audio-test", {})

@mcp.tool()
def get_hat_test_feedback() -> list[dict[str, Any]]:
    """List operator-recorded Pi/HAT diagnostic results and comments."""
    return api_request("/api/hat/feedback")


if __name__ == "__main__":
    mcp.run(transport="streamable-http", host=MCP_HOST, port=MCP_PORT)
