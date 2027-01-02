#!/usr/bin/env python3
"""Unit tests for scripts/check_i18n_backend.py."""

from __future__ import annotations

import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import check_i18n_backend as guard  # noqa: E402


class CheckI18nBackendTest(unittest.TestCase):
    def test_clean_english_rust_passes(self) -> None:
        src = '''
fn greet(name: &str) -> String {
    format!("Hello, {name}!")
}
'''
        self.assertEqual(guard.check_source(src), [])

    def test_comments_and_cfg_test_cjk_pass(self) -> None:
        src = '''
// 中文行注释应该忽略
/* 嵌套 /* 中文块注释 */ 也应该忽略 */
fn ok() -> &'static str {
    "English only"
}

#[cfg(test)]
mod tests {
    #[test]
    fn sample() {
        let s = "测试里的中文允许出现";
        assert!(!s.is_empty());
    }
}
'''
        self.assertEqual(guard.check_source(src), [])

    def test_bilingual_translation_calls_and_skills_md_zh_pass(self) -> None:
        src = '''
const SKILLS_MD_ZH: &str = "中文技能说明";

fn labels() -> Vec<&'static str> {
    vec![
        tr("Open", "打开"),
        t("Close", "关闭"),
        i18n::t("Ok", "确定"),
        crate::i18n::t(
            "Cancel",
            "取消",
        ),
    ]
}
'''
        self.assertEqual(guard.check_source(src), [])

    def test_bare_hardcoded_cjk_in_production_code_fails(self) -> None:
        src = '''
fn err_msg() -> &'static str {
    "未翻译的中文错误"
}
'''
        violations = guard.check_source(src)
        self.assertEqual(len(violations), 1)
        self.assertEqual(violations[0][0], 3)
        self.assertEqual(violations[0][1], "未翻译的中文错误")

    def test_cjk_in_first_arg_of_tr_fails(self) -> None:
        src = '''
fn bad_tr() -> &'static str {
    tr("中文放错位置", "Chinese")
}
'''
        violations = guard.check_source(src)
        self.assertEqual(len(violations), 1)
        self.assertEqual(violations[0][1], "中文放错位置")

    def test_cli_exit_code_on_pass_and_fail(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            ok_file = Path(tmp) / "ok.rs"
            bad_file = Path(tmp) / "bad.rs"
            ok_file.write_text('fn ok() -> &\'static str { "ok" }\n', encoding="utf-8")
            bad_file.write_text('fn bad() -> &\'static str { "硬编码中文" }\n', encoding="utf-8")
            self.assertEqual(guard.main([str(ok_file)]), 0)
            self.assertEqual(guard.main([str(bad_file)]), 1)


if __name__ == "__main__":
    unittest.main()
