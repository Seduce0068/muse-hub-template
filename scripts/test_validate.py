#!/usr/bin/env python3
"""Unit tests for scripts/validate.py URL, type, and duplicate hardening."""
import json
import pathlib
import sys
import tempfile
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import validate


def _valid_record(tweet_id="1001", url="https://x.com/user/status/1001", extracted_urls=None):
    return {
        "tweet_id": tweet_id,
        "url": url,
        "captured_at": "2026-12-19T00:00:00Z",
        "kind": "artifact",
        "target": ["agent"],
        "signal_quality": "primary",
        "verification_stage": "api_verified",
        "action_status": "triage",
        "summary": "sample",
        "extracted_urls": [] if extracted_urls is None else extracted_urls,
    }


def _write_repo(tmp: pathlib.Path, *, index="", records=None, tools=None, rejected=None):
    (tmp / "index.md").write_text(index, encoding="utf-8")
    xk = tmp / "x-knowledge"
    xk.mkdir(parents=True, exist_ok=True)
    for name, items in (
        ("records.jsonl", records or []),
        ("tools.jsonl", tools or []),
        ("rejected.jsonl", rejected or []),
    ):
        (xk / name).write_text(
            "".join(json.dumps(item) + "\n" for item in items),
            encoding="utf-8",
        )


class ValidateHardeningTest(unittest.TestCase):
    def test_valid_repo_passes(self):
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            _write_repo(
                root,
                index="`x-knowledge/records.jsonl`\n",
                records=[_valid_record(extracted_urls=["https://example.com/doc"])],
                tools=[{"repo": "org/tool", "url": "https://github.com/org/tool", "source_tweet_ids": ["1001"]}],
                rejected=[{"tweet_id": "2002"}],
            )
            errors, counts = validate.validate_repo(root)
            self.assertEqual(errors, [])
            self.assertEqual(counts, (1, 1, 1))

    def test_rejects_unsafe_url_schemes_and_control_chars(self):
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            _write_repo(
                root,
                records=[
                    _valid_record(tweet_id="1", url="javascript:alert(1)"),
                    _valid_record(tweet_id="2", extracted_urls=["file:///etc/passwd"]),
                    _valid_record(tweet_id="3", extracted_urls=["https://example.com/a\nb"]),
                ],
                tools=[{"repo": "org/bad", "url": "data:text/html,hi", "source_tweet_ids": ["1"]}],
            )
            errors, _ = validate.validate_repo(root)
            self.assertTrue(any("1: url" in e for e in errors), errors)
            self.assertTrue(any("2: extracted_urls" in e for e in errors), errors)
            self.assertTrue(any("3: extracted_urls" in e for e in errors), errors)
            self.assertTrue(any("org/bad: url" in e for e in errors), errors)

    def test_unhashable_tweet_id_does_not_crash(self):
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            rec = _valid_record()
            rec["tweet_id"] = ["unhashable"]
            _write_repo(
                root,
                records=[rec],
                tools=[{"repo": "org/tool", "url": "https://github.com/org/tool", "source_tweet_ids": [["bad"]]}],
                rejected=[{"tweet_id": {"bad": 1}}],
            )
            errors, _ = validate.validate_repo(root)
            self.assertEqual(len(errors), 3, errors)

    def test_duplicate_rejected_tweet_id_reported(self):
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            _write_repo(
                root,
                rejected=[{"tweet_id": "9001"}, {"tweet_id": "9001"}],
            )
            errors, _ = validate.validate_repo(root)
            self.assertTrue(any("rejected 内で tweet_id 重複" in e for e in errors), errors)




    def test_is_safe_http_url_rejects_malformed_ipv6_and_hostless(self):
        for bad in [
            "http://[::1",
            "http://[bad]/x",
            "https://@/x",
            "https://:443",
            "https://example.com:99999/x",
        ]:
            self.assertFalse(validate.is_safe_http_url(bad), f"expected reject: {bad}")
        self.assertTrue(validate.is_safe_http_url("https://[::1]:8443/ok"))


if __name__ == "__main__":
    unittest.main()
