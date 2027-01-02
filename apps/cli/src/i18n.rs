//! Zero-dependency CLI i18n helper (pure `std` + existing workspace crates).
//!
//! Locale resolution priority:
//! `--lang` > `ST_LANG` > `config.json` (`ui_locale`) > `LC_ALL` > `LANG` > `Locale::En`.

use std::sync::atomic::{AtomicU8, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Locale {
    En,
    Zh,
}

const UNSET: u8 = 0;
const LOCALE_EN: u8 = 1;
const LOCALE_ZH: u8 = 2;

static CLI_LANG_OVERRIDE: AtomicU8 = AtomicU8::new(UNSET);

fn parse_locale_tag(raw: &str) -> Option<Locale> {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() || lower == "auto" {
        return None;
    }
    if lower.starts_with("zh") {
        return Some(Locale::Zh);
    }
    if lower.starts_with("en") {
        return Some(Locale::En);
    }
    None
}

/// Store the explicit `--lang` CLI override for the current process.
pub(crate) fn set_cli_lang(raw: Option<&str>) {
    let code = match raw.and_then(parse_locale_tag) {
        Some(Locale::En) => LOCALE_EN,
        Some(Locale::Zh) => LOCALE_ZH,
        None => UNSET,
    };
    CLI_LANG_OVERRIDE.store(code, Ordering::Relaxed);
}

/// Pure locale resolver for deterministic testing without mutating process env.
pub(crate) fn resolve_locale_with(
    flag_lang: Option<&str>,
    env_st_lang: Option<&str>,
    cfg_ui_locale: Option<&str>,
    env_lc_all: Option<&str>,
    env_lang: Option<&str>,
) -> Locale {
    [flag_lang, env_st_lang, cfg_ui_locale, env_lc_all, env_lang]
        .into_iter()
        .flatten()
        .find_map(parse_locale_tag)
        .unwrap_or(Locale::En)
}

fn config_ui_locale() -> Option<String> {
    let path = shutong_home::resolve_data_paths_current().config_file;
    let raw = std::fs::read_to_string(path).ok()?;
    let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
    v.get("ui_locale")
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

/// Resolve the active CLI locale from `--lang`, env vars, and `config.json`.
pub(crate) fn locale() -> Locale {
    let flag_lang = match CLI_LANG_OVERRIDE.load(Ordering::Relaxed) {
        LOCALE_EN => Some("en"),
        LOCALE_ZH => Some("zh"),
        _ => None,
    };
    let env_st_lang = std::env::var("ST_LANG").ok();
    let cfg_ui_locale = config_ui_locale();
    let env_lc_all = std::env::var("LC_ALL").ok();
    let env_lang = std::env::var("LANG").ok();
    resolve_locale_with(
        flag_lang,
        env_st_lang.as_deref(),
        cfg_ui_locale.as_deref(),
        env_lc_all.as_deref(),
        env_lang.as_deref(),
    )
}

pub(crate) fn is_zh() -> bool {
    locale() == Locale::Zh
}

pub(crate) fn t<'a>(en: &'a str, zh: &'a str) -> &'a str {
    if is_zh() {
        zh
    } else {
        en
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_locale_precedence_and_fallbacks() {
        // Default when everything is None / empty / auto
        assert_eq!(resolve_locale_with(None, None, None, None, None), Locale::En);
        assert_eq!(
            resolve_locale_with(Some(""), Some("auto"), Some("AUTO"), Some(" "), Some("")),
            Locale::En
        );

        // LANG fallback
        assert_eq!(
            resolve_locale_with(None, None, None, None, Some("zh_CN.UTF-8")),
            Locale::Zh
        );
        assert_eq!(
            resolve_locale_with(None, None, None, None, Some("en_US.UTF-8")),
            Locale::En
        );

        // LC_ALL overrides LANG
        assert_eq!(
            resolve_locale_with(None, None, None, Some("zh-Hans"), Some("en_US.UTF-8")),
            Locale::Zh
        );
        assert_eq!(
            resolve_locale_with(None, None, None, Some("en_GB.UTF-8"), Some("zh_CN.UTF-8")),
            Locale::En
        );

        // config.json ui_locale overrides LC_ALL and LANG, unless "auto" or ""
        assert_eq!(
            resolve_locale_with(None, None, Some("zh-CN"), Some("en_US.UTF-8"), Some("en_US.UTF-8")),
            Locale::Zh
        );
        assert_eq!(
            resolve_locale_with(None, None, Some("auto"), Some("zh_CN.UTF-8"), Some("en_US.UTF-8")),
            Locale::Zh
        );

        // ST_LANG overrides config.json
        assert_eq!(
            resolve_locale_with(None, Some("en"), Some("zh-CN"), Some("zh_CN"), Some("zh_CN")),
            Locale::En
        );
        assert_eq!(
            resolve_locale_with(None, Some("ZH"), Some("en-US"), Some("en_US"), Some("en_US")),
            Locale::Zh
        );

        // --lang overrides ST_LANG and everything else
        assert_eq!(
            resolve_locale_with(Some("zh-TW"), Some("en"), Some("en"), Some("en"), Some("en")),
            Locale::Zh
        );
        assert_eq!(
            resolve_locale_with(Some("EN"), Some("zh"), Some("zh"), Some("zh"), Some("zh")),
            Locale::En
        );

        // Unknown / POSIX tags fall through cleanly
        assert_eq!(
            resolve_locale_with(None, None, None, Some("C"), Some("zh_CN.UTF-8")),
            Locale::Zh
        );
    }

    #[test]
    fn t_selects_string_according_to_cli_lang_override() {
        set_cli_lang(Some("en"));
        assert_eq!(locale(), Locale::En);
        assert!(!is_zh());
        assert_eq!(t("hello", "你好"), "hello");

        set_cli_lang(Some("zh-CN"));
        assert_eq!(locale(), Locale::Zh);
        assert!(is_zh());
        assert_eq!(t("hello", "你好"), "你好");

        // Restore unset state so other tests are unaffected
        set_cli_lang(None);
    }
}
