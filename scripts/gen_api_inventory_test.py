#!/usr/bin/env python3
"""Regression tests for scripts/gen_api_inventory.py."""

from __future__ import annotations

import importlib.util
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "gen_api_inventory.py"
spec = importlib.util.spec_from_file_location("gen_api_inventory", SCRIPT)
assert spec and spec.loader
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)


class GenApiInventoryTests(unittest.TestCase):
    def test_parses_multiline_nested_and_chained_routes(self) -> None:
        src = """
        pub(crate) async fn serve() {
            let app = axum::Router::new()
                .route(
                    "/api/session_upload",
                    post(http::sessions::session_upload_api),
                )
                .route(
                    "/api/v2/items",
                    get(list_items_api).post(create_item_api),
                )
                .fallback(fallback_empty);
        }
        """
        block = mod.extract_router_block(src)
        routes = mod.parse_routes(block)
        self.assertEqual(len(routes), 2)
        rows = []
        for path, expr in routes:
            for method, handler in mod.parse_methods_handlers(expr):
                rows.append((method, path, handler))
        self.assertEqual(
            rows,
            [
                ("POST", "/api/session_upload", "http::sessions::session_upload_api"),
                ("GET", "/api/v2/items", "list_items_api"),
                ("POST", "/api/v2/items", "create_item_api"),
            ],
        )

    def test_strips_cfg_test_blocks_from_router_and_cli(self) -> None:
        src = """
        pub(crate) async fn serve() {
            let app = axum::Router::new()
                .route("/api/real", get(real_api))
                .fallback(fallback_empty);
        }

        #[cfg(test)]
        mod tests {
            fn fake() {
                let _s = "/api/fake_only_in_test";
                let _r = r#".route("/api/fake_route", post(fake_api))"#;
            }
        }
        """
        clean = mod.strip_rust_cfg_test(src)
        self.assertIn("/api/real", clean)
        self.assertNotIn("/api/fake_only_in_test", clean)
        self.assertNotIn("/api/fake_route", clean)

    def test_duplicate_route_detection(self) -> None:
        entries = [
            ("GET", "/api/a", "h1"),
            ("POST", "/api/a", "h2"),
            ("GET", "/api/a", "h3"),
        ]
        self.assertEqual(mod.find_duplicate_routes(entries), [("GET", "/api/a")])

    def test_nested_ui_scan_includes_features_and_excludes_tests(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            ui = Path(td)
            (ui / "features/search").mkdir(parents=True)
            (ui / "features/search/SearchPage.tsx").write_text("fetch('/api/search')")
            (ui / "features/search/SearchPage.test.tsx").write_text("fetch('/api/test_only')")
            corpus = mod.collect_ui_corpus(ui)
            self.assertIn("/api/search", corpus)
            self.assertNotIn("/api/test_only", corpus)


if __name__ == "__main__":
    unittest.main()
