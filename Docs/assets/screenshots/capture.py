#!/usr/bin/env python3
"""Capture light & dark README screenshots of Citadel's embedded Web UI.

Seeds an isolated temporary vault initialized by the real `citadel` binary,
starts `citadel ui` on a free loopback port, drives headless Chrome at
1200x750 @ 2x DPR (2400x1500 PNGs), validates every output PNG, and cleans up.
"""

from __future__ import annotations

import hashlib
import os
import shutil
import socket
import sqlite3
import struct
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

VIEWS = ("sources", "browser", "changes", "sql")
THEMES = ("light", "dark")
VIEWPORT_W = 1200
VIEWPORT_H = 750
SCALE = 2
EXPECTED_W = VIEWPORT_W * SCALE
EXPECTED_H = VIEWPORT_H * SCALE
PNG_MAGIC = b"\x89PNG\r\n\x1a\n"


def find_chrome() -> str:
    env_bin = os.environ.get("CHROME_BIN")
    if env_bin:
        if os.path.isfile(env_bin) and os.access(env_bin, os.X_OK):
            return env_bin
        raise SystemExit(
            f"error: CHROME_BIN={env_bin!r} is not an executable file. "
            "Set CHROME_BIN to a valid Google Chrome or Chromium binary."
        )

    candidates = [
        shutil.which("google-chrome"),
        shutil.which("chromium"),
        shutil.which("chromium-browser"),
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
    ]
    for path in candidates:
        if path and os.path.isfile(path) and os.access(path, os.X_OK):
            return path

    raise SystemExit(
        "error: Google Chrome or Chromium not found. "
        "Install Chrome/Chromium or set CHROME_BIN=/path/to/chrome."
    )


def find_citadel_bin(repo_root: Path) -> str:
    env_bin = os.environ.get("CITADEL_BIN")
    if env_bin:
        if os.path.isfile(env_bin) and os.access(env_bin, os.X_OK):
            return env_bin
        raise SystemExit(f"error: CITADEL_BIN={env_bin!r} is not executable.")

    for candidate in (
        repo_root / "target" / "debug" / "citadel",
        repo_root / "target" / "release" / "citadel",
    ):
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return str(candidate)

    which = shutil.which("citadel")
    if which:
        return which

    raise SystemExit(
        "error: citadel binary not found. Run `cargo build` or set CITADEL_BIN."
    )


def pick_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def sha256_hex(text: str) -> str:
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def wait_for_health(url: str, timeout_secs: float = 10.0) -> None:
    deadline = time.monotonic() + timeout_secs
    last_err: Exception | None = None
    while time.monotonic() < deadline:
        try:
            with urllib.request.urlopen(url, timeout=1.0) as resp:
                if resp.status == 200:
                    return
        except (urllib.error.URLError, OSError) as exc:
            last_err = exc
        time.sleep(0.15)
    raise SystemExit(f"error: citadel ui did not become healthy at {url}: {last_err}")


def seed_demo_vault(db_path: Path, schema_path: Path) -> None:
    conn = sqlite3.connect(str(db_path))
    try:
        conn.executescript(schema_path.read_text(encoding="utf-8"))
        conn.execute("PRAGMA foreign_keys = ON")

        sources = [
            (
                1,
                "sqlite-docs",
                "web",
                "https://www.sqlite.org/docs.html",
                '["database","fts5","reference"]',
                '["/fts5*","/wal*","/pragma*"]',
                '["/releaselog*"]',
                500,
                4,
                0,
                86400,
                "ok",
                "2026-11-29T09:15:00Z",
                None,
                "2026-11-01T08:00:00Z",
            ),
            (
                2,
                "rust-book",
                "web",
                "https://doc.rust-lang.org/book/",
                '["rust","language"]',
                "[]",
                "[]",
                500,
                5,
                0,
                86400,
                "ok",
                "2026-11-29T08:42:00Z",
                None,
                "2026-11-02T10:30:00Z",
            ),
            (
                3,
                "team-runbooks",
                "local",
                "/Users/dev/notes/runbooks",
                '["internal","ops"]',
                "[]",
                "[]",
                500,
                5,
                0,
                0,
                "ok",
                "2026-11-29T10:05:00Z",
                None,
                "2026-11-05T14:20:00Z",
            ),
        ]
        conn.executemany(
            """
            INSERT INTO sources (
                id, name, kind, origin, tags, include_patterns, exclude_patterns,
                max_pages, max_depth, render_js, refresh_interval_secs, status,
                last_synced_at, last_error, created_at
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            """,
            sources,
        )

        fts5_sections = [
            (
                0,
                "Overview",
                "SQLite FTS5 Extension > Overview",
                1,
                "FTS5 is an SQLite virtual table module that provides full-text search "
                "functionality to database applications. It supports BM25 relevance "
                "ranking, phrase queries, prefix matching, and snippet extraction.",
                32,
            ),
            (
                1,
                "External Content Tables",
                "SQLite FTS5 Extension > External Content Tables",
                2,
                "An external content FTS5 table stores only the inverted index while "
                "reading source text from a regular table (`content='pages'`). Keep the "
                "index synchronized with `AFTER INSERT`, `AFTER UPDATE`, and `AFTER DELETE` "
                "triggers inside the same write transaction.",
                44,
            ),
            (
                2,
                "Tokenizers & Ranking",
                "SQLite FTS5 Extension > Tokenizers & Ranking",
                2,
                "Configure `tokenize='porter unicode61'` for English stemming with "
                "diacritic folding, or `trigram` for substring queries. Use `bm25(sections_fts)` "
                "and `snippet(sections_fts, 1, '[', ']', '...', 18)` to rank and highlight matches.",
                37,
            ),
        ]
        fts5_md = "\n\n".join(f"## {h}\n\n{body}" for _, h, _, _, body, _ in fts5_sections)

        ownership_sections = [
            (
                0,
                "Ownership Rules",
                "Understanding Ownership > Ownership Rules",
                2,
                "Each value in Rust has a single owner. When the owner goes out of scope, "
                "the value is dropped automatically with zero garbage-collection overhead.",
                25,
            ),
            (
                1,
                "References and Borrowing",
                "Understanding Ownership > References and Borrowing",
                2,
                "Borrowing lets functions inspect data without taking ownership. At any "
                "point you may have either one mutable reference or any number of "
                "immutable references.",
                27,
            ),
        ]
        ownership_md = "\n\n".join(
            f"## {h}\n\n{body}" for _, h, _, _, body, _ in ownership_sections
        )

        runbook_sections = [
            (
                0,
                "Triage Checklist",
                "Incident Response Playbook > Triage Checklist",
                2,
                "Confirm scope in the health dashboard, check recent deployment diffs, "
                "and capture a read-only snapshot before mutating production state.",
                21,
            ),
            (
                1,
                "Escalation Path",
                "Incident Response Playbook > Escalation Path",
                2,
                "Page the primary on-call within 5 minutes for Sev-1 outages and post a "
                "status update every 15 minutes until mitigation is verified.",
                24,
            ),
        ]
        runbook_md = "\n\n".join(
            f"## {h}\n\n{body}" for _, h, _, _, body, _ in runbook_sections
        )

        pages = [
            # Flagship page (id=1, newest change -> auto-selected in Knowledge Browser)
            (
                1,
                1,
                "https://www.sqlite.org/fts5.html",
                "SQLite FTS5 Extension",
                fts5_md,
                sha256_hex(fts5_md),
                1840,
                '"fts5-v347"',
                None,
                "active",
                200,
                None,
                "2026-11-01T08:00:00Z",
                "2026-11-29T09:15:00Z",
                "2026-11-29T09:15:00Z",
            ),
            (
                2,
                1,
                "https://www.sqlite.org/wal.html",
                "Write-Ahead Logging",
                "## WAL Mode\n\nWAL provides significantly faster concurrent reads and writes.",
                sha256_hex("wal"),
                1420,
                '"wal-v347"',
                None,
                "active",
                200,
                None,
                "2026-11-01T08:00:00Z",
                "2026-11-29T09:15:00Z",
                "2026-11-26T12:00:00Z",
            ),
            (
                3,
                1,
                "https://www.sqlite.org/pragma.html",
                "Pragma Statements",
                "## query_only\n\nSetting PRAGMA query_only = ON prevents any database writes.",
                sha256_hex("pragma"),
                2310,
                '"pragma-v347"',
                None,
                "active",
                200,
                None,
                "2026-11-01T08:00:00Z",
                "2026-11-29T09:15:00Z",
                "2026-11-22T09:30:00Z",
            ),
            (
                4,
                2,
                "https://doc.rust-lang.org/book/ch04-01-what-is-ownership.html",
                "Understanding Ownership",
                ownership_md,
                sha256_hex(ownership_md),
                2150,
                '"rust-ch04"',
                None,
                "active",
                200,
                None,
                "2026-11-02T10:30:00Z",
                "2026-11-29T08:42:00Z",
                "2026-11-25T16:10:00Z",
            ),
            (
                5,
                2,
                "https://doc.rust-lang.org/book/ch09-02-recoverable-errors.html",
                "Recoverable Errors with Result",
                "## Propagating Errors\n\nUse the `?` operator and `thiserror` for typed errors.",
                sha256_hex("result"),
                1680,
                '"rust-ch09"',
                None,
                "active",
                200,
                None,
                "2026-11-02T10:30:00Z",
                "2026-11-29T08:42:00Z",
                "2026-11-24T11:20:00Z",
            ),
            (
                6,
                2,
                "https://doc.rust-lang.org/book/ch16-00-concurrency.html",
                "Fearless Concurrency",
                "## Threads and Channels\n\nOwnership and Send/Sync prevent data races at compile time.",
                sha256_hex("concurrency"),
                1930,
                '"rust-ch16"',
                None,
                "active",
                200,
                None,
                "2026-11-02T10:30:00Z",
                "2026-11-29T08:42:00Z",
                "2026-11-20T18:05:00Z",
            ),
            (
                7,
                3,
                "incident-response.md",
                "Incident Response Playbook",
                runbook_md,
                sha256_hex(runbook_md),
                890,
                None,
                None,
                "active",
                None,
                None,
                "2026-11-05T14:20:00Z",
                "2026-11-29T10:05:00Z",
                "2026-11-29T10:05:00Z",
            ),
            (
                8,
                3,
                "release-checklist.md",
                "Release & Rollback Checklist",
                "## Tagging\n\nBump version, verify CI green, and push annotated tag `vX.Y.Z`.",
                sha256_hex("release"),
                640,
                None,
                None,
                "active",
                None,
                None,
                "2026-11-05T14:20:00Z",
                "2026-11-29T10:05:00Z",
                "2026-11-27T15:00:00Z",
            ),
            (
                9,
                3,
                "sqlite-backup.md",
                "SQLite Online Backup Guide",
                "## VACUUM INTO\n\nCreate consistent point-in-time snapshots without stopping readers.",
                sha256_hex("backup"),
                520,
                None,
                None,
                "active",
                None,
                None,
                "2026-11-05T14:20:00Z",
                "2026-11-29T10:05:00Z",
                "2026-11-21T09:10:00Z",
            ),
            # Health rows: 1 stale, 1 error
            (
                10,
                1,
                "https://www.sqlite.org/legacy-wal.html",
                "Legacy WAL Notes",
                "## Deprecated\n\nSuperseded by wal.html.",
                sha256_hex("legacy-wal"),
                210,
                None,
                None,
                "stale",
                None,
                None,
                "2026-11-01T08:00:00Z",
                "2026-11-29T09:15:00Z",
                "2026-11-10T08:00:00Z",
            ),
            (
                11,
                2,
                "https://doc.rust-lang.org/book/ch21-removed.html",
                "Deprecated Macro Appendix",
                "## Removed\n\nLast cached copy before upstream removal.",
                sha256_hex("removed"),
                310,
                None,
                None,
                "error",
                404,
                "HTTP 404 Not Found",
                "2026-11-02T10:30:00Z",
                "2026-11-29T08:42:00Z",
                "2026-11-14T10:00:00Z",
            ),
        ]
        conn.executemany(
            """
            INSERT INTO pages (
                id, source_id, uri, title, content_md, content_hash, word_count,
                etag, last_modified, status, http_status, error_message,
                first_seen_at, last_checked_at, last_changed_at
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            """,
            pages,
        )

        # Current schema and sanitizer stamps, so opening the vault neither migrates nor
        # re-sanitizes it: web Sources at medium, local ones at low, no page pending.
        conn.execute("UPDATE sources SET safety_level = 'medium' WHERE kind = 'web'")
        conn.execute(
            """
            UPDATE pages SET
                applied_md_level = (SELECT safety_level FROM sources WHERE id = source_id),
                applied_html_level = (
                    SELECT CASE kind WHEN 'web' THEN safety_level END
                    FROM sources WHERE id = source_id
                ),
                sanitizer_version = 1
            """
        )
        conn.execute("PRAGMA user_version = 1")

        section_rows = []
        for ordinal, heading, heading_path, level, body, wc in fts5_sections:
            section_rows.append((1, 1, ordinal, heading, heading_path, level, body, wc))
        for ordinal, heading, heading_path, level, body, wc in ownership_sections:
            section_rows.append((4, 2, ordinal, heading, heading_path, level, body, wc))
        for ordinal, heading, heading_path, level, body, wc in runbook_sections:
            section_rows.append((7, 3, ordinal, heading, heading_path, level, body, wc))

        conn.executemany(
            """
            INSERT INTO sections (
                page_id, source_id, ordinal, heading, heading_path, level, content_md, word_count
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?)
            """,
            section_rows,
        )

        fts5_diff = "\n".join(
            [
                "--- a/https://www.sqlite.org/fts5.html",
                "+++ b/https://www.sqlite.org/fts5.html",
                "@@ -18,7 +18,9 @@",
                " ## Tokenizers & Ranking",
                " ",
                "-Configure `tokenize='porter unicode61'` for English stemming.",
                "+Configure `tokenize='porter unicode61'` for English stemming with",
                "+diacritic folding, or `trigram` for substring queries.",
                "+Use `bm25(sections_fts)` and `snippet()` to rank and highlight matches.",
                " ",
                "-Default BM25 weights are 1.0 for all columns.",
                "+Custom column weights can be passed directly to `bm25(tbl, 10.0, 1.0)`.",
            ]
        )
        runbook_diff = "\n".join(
            [
                "--- a/incident-response.md",
                "+++ b/incident-response.md",
                "@@ -8,5 +8,5 @@",
                " ## Escalation Path",
                " ",
                "-Page the primary on-call within 15 minutes for Sev-1 outages.",
                "+Page the primary on-call within 5 minutes for Sev-1 outages and post a",
                "+status update every 15 minutes until mitigation is verified.",
            ]
        )
        conn.executemany(
            """
            INSERT INTO page_revisions (page_id, previous_hash, new_hash, unified_diff, changed_at)
            VALUES (?, ?, ?, ?, ?)
            """,
            [
                (1, sha256_hex("fts5-old"), sha256_hex(fts5_md), fts5_diff, "2026-11-29T09:15:00Z"),
                (7, sha256_hex("runbook-old"), sha256_hex(runbook_md), runbook_diff, "2026-11-29T10:05:00Z"),
            ],
        )

        conn.executemany(
            """
            INSERT INTO sync_runs (
                source_id, started_at, finished_at, status,
                pages_added, pages_updated, pages_unchanged, pages_stale, pages_failed, error_message
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            """,
            [
                (1, "2026-11-29T09:14:40Z", "2026-11-29T09:15:00Z", "ok", 0, 1, 2, 1, 0, None),
                (2, "2026-11-29T08:41:35Z", "2026-11-29T08:42:00Z", "ok", 0, 0, 3, 0, 1, None),
                (3, "2026-11-29T10:04:58Z", "2026-11-29T10:05:00Z", "ok", 0, 1, 2, 0, 0, None),
            ],
        )

        conn.commit()
    finally:
        conn.close()


def verify_png(path: Path, expected_w: int = EXPECTED_W, expected_h: int = EXPECTED_H) -> None:
    if not path.is_file():
        raise AssertionError(f"missing PNG: {path}")
    data = path.read_bytes()
    if len(data) < 24 or data[:8] != PNG_MAGIC:
        raise AssertionError(f"invalid PNG header: {path}")
    width, height = struct.unpack(">II", data[16:24])
    if (width, height) != (expected_w, expected_h):
        raise AssertionError(
            f"unexpected PNG dimensions for {path.name}: {width}x{height} "
            f"(expected {expected_w}x{expected_h})"
        )


def maybe_optimize_png(path: Path) -> None:
    oxipng = shutil.which("oxipng")
    if oxipng:
        subprocess.run([oxipng, "-o", "4", "--strip", "safe", str(path)], check=False)


def capture_all(output_dir: Path) -> list[Path]:
    repo_root = Path(__file__).resolve().parents[3]
    chrome = find_chrome()
    citadel_bin = find_citadel_bin(repo_root)
    output_dir.mkdir(parents=True, exist_ok=True)

    port = pick_free_port()
    base_url = f"http://127.0.0.1:{port}"
    generated: list[Path] = []

    with tempfile.TemporaryDirectory(prefix="citadel-screenshots-") as tmp_dir:
        tmp_path = Path(tmp_dir)
        env = os.environ.copy()
        env["CITADEL_HOME"] = str(tmp_path)
        env["CITADEL_NO_UPDATE_CHECK"] = "1"

        db_path = tmp_path / "vault.db"
        schema_path = repo_root / "src" / "db" / "schema.sql"
        seed_demo_vault(db_path, schema_path)

        ui_proc = subprocess.Popen(
            [citadel_bin, "--data-dir", str(tmp_path), "ui", "--port", str(port), "--no-open"],
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
        )
        try:
            wait_for_health(f"{base_url}/api/health")

            for view in VIEWS:
                for theme in THEMES:
                    out_path = output_dir / f"{view}-{theme}.png"
                    url = f"{base_url}/?theme={theme}#{view}"
                    cmd = [
                        chrome,
                        "--headless=new",
                        "--disable-gpu",
                        "--hide-scrollbars",
                        f"--force-device-scale-factor={SCALE}",
                        f"--window-size={VIEWPORT_W},{VIEWPORT_H}",
                        "--virtual-time-budget=3000",
                        f"--screenshot={out_path}",
                        url,
                    ]
                    subprocess.run(cmd, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
                    maybe_optimize_png(out_path)
                    verify_png(out_path)
                    generated.append(out_path)
                    size_kb = out_path.stat().st_size / 1024
                    print(f"captured {out_path.name} ({EXPECTED_W}x{EXPECTED_H}, {size_kb:.1f} KB)")
        finally:
            ui_proc.terminate()
            try:
                ui_proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                ui_proc.kill()
                ui_proc.wait(timeout=5)

    return generated


def main() -> int:
    output_dir = Path(__file__).resolve().parent
    capture_all(output_dir)
    return 0


if __name__ == "__main__":
    sys.exit(main())
