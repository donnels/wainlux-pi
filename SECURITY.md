# Security Policy

## Reporting a Vulnerability or Safety Issue

Please report security vulnerabilities, accidental credential exposure, or laser-safety bugs by opening a GitHub issue on this repository:

- https://github.com/donnels/wainlux-pi/issues

Include the affected component (Rust service, CLI, MCP server, audio analyzer, SPARE `pi-health`, or container image), reproduction steps, and expected vs. observed behavior. Do **not** include real WiFi passwords, recovery codes, tokens, or vendor binaries in reports.

## Current Security Boundaries

- **No built-in authentication yet:** The laser service (`:8081`), UI, and HTTP API currently accept any client on the network. Run only on a trusted LAN and never expose ports to the internet.
- **Physical laser safety:** Software `STOP` is not a certified emergency stop. Real-mode operation requires operator presence, rated eye protection (445–455 nm), and visual confirmation of physical rest before handling stock or jigs.
- **Container supply chain (ADR-029):** Base images are pinned by multi-platform SHA-256 digest and scanned locally with Trivy (`scripts/CONTAINER_update.sh`). Secret findings cannot be overridden; temporary vulnerability exceptions are time-boxed and documented in each container's README.
- **Clean-room boundary:** Vendor binaries and decompiled outputs are excluded from distribution (see [CLEAN_ROOM.adoc](CLEAN_ROOM.adoc) and [CONTRIBUTING.md](CONTRIBUTING.md)).
