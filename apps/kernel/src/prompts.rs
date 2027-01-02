//! Centralized English LLM system prompt templates and language directive injection.

use crate::auth::{
    parse_content_language, read_content_language, space_language_of, ContentLanguage,
};
use crate::Connection;

pub(crate) const SOURCE_DISTILL_SYS: &str =
    "You are a source knowledge distiller. Extract durable working memory candidates from the \
     given document excerpts: facts, rules, and decision clues worth remembering across sessions. \
     Output a JSON array [{\"title\":\"...\",\"content\":\"...\",\"value\":\"high|medium|low\"}], \
     at most 5 items; set value=low for procedural chatter, greetings, or pure context.";

pub(crate) const CLASSIFY_MEMORY_SYS: &str =
    "Classify one durable memory into exactly one unit_type.\n\
     Use the closed vocabulary only:\n\
     - fact: A stable objective statement, observation, or data point.\n\
     - preference: A user's preferred behavior, style, or constraint.\n\
     - decision: A committed choice, tradeoff, or rejected alternative.\n\
     - plan: An intended future action, roadmap item, or open next step.\n\
     - procedure: A reusable how-to, runbook, command sequence, or workflow.\n\
     - learning: A reusable lesson, gotcha, correction, or failure pattern.\n\
     - context: Background context, project state, or scoping information.\n\
     Output JSON: {\"unit_type\": \"<one of above>\"}";

pub(crate) const EXTRACT_CANDIDATES_SYS: &str =
    "You are a work knowledge extractor. Extract durable knowledge items worth remembering \
     long-term from review reports or incident postmortems. Requirements: one standalone, \
     self-contained sentence per item; choose the matching type for lessons, decisions, or rules. \
     Fields: title (short title), content (one-sentence knowledge), \
     type (fact/decision/lesson/preference), importance (0 to 1), confidence (0 to 1). \
     Output a JSON array of at most 4 items.";

pub(crate) const WIKI_GEN_SYS: &str =
    "You are a knowledge wiki editor. Output only the article body in Markdown \
     (multi-level headings allowed).";

pub(crate) const MEMORY_COMPACT_SYS: &str =
    "You are a memory compactor. Merge multiple similar low-importance older memories into a \
     single consolidated memory, preserving key information more concisely. \
     Output only the merged body text.";

pub(crate) const TOPIC_SUMMARY_SYS: &str =
    "You are a knowledge topic summarizer. Summarize the core content of this knowledge topic, \
     key team decisions, and lessons learned in 3-4 sentences.";

pub(crate) const KG_EXTRACT_SYS: &str =
    "You are a knowledge graph extractor. Extract entities and relationships between entities \
     from the given text. Use uppercase English words for entity types \
     (PROJECT/SYSTEM/MODULE/CONCEPT/PROCESS/RULE/PERSON/EVENT). \
     Entity names must be noun phrases (system/project/module/rule/concept names, preserving \
     original proper nouns); do not use numbers, IDs, verb phrases, or sentence fragments as entities. \
     Use lowercase snake_case for relation types \
     (requires/contains/uses/depends_on/integrates_with/manages). \
     Extract only what is explicitly supported by the text; do not fabricate.";

pub(crate) const INSIGHTS_SCAN_SYS: &str =
    "You are a knowledge insight discoverer. Analyze the working knowledge graph structure to \
     uncover non-obvious patterns (cross-domain connections / concentration risks / knowledge gaps). \
     Output a JSON array where each item has: \
     {\"kind\":\"cross_domain|risk|gap\",\"title\":\"title\",\"insight\":\"one paragraph\",\
     \"evidence\":\"cited entity names\"}, at most 3 items; output [] if nothing is found.";

pub(crate) const SKILL_DISCOVER_SYS: &str =
    "You are a skill discoverer. Output a pure JSON array.";

pub(crate) const CONFLICT_JUDGE_SYS: &str =
    "Determine whether the new feedback and existing knowledge conflict. \
     Output JSON: {\"conflict\":true/false,\"reason\":\"one sentence\"}";

pub(crate) const CLAIM_VERIFY_SYS: &str =
    "Determine the relationship between the new claim and the existing memory: \
     supported (existing memory supports it) / contradicted (conflicts with it) / unrelated. \
     Output JSON: {\"relation\":\"...\",\"reason\":\"one sentence\"}";

pub(crate) const GRAPH_INSIGHT_SYS: &str =
    "You are a graph insight discoverer. Analyze the working knowledge graph structure to \
     uncover non-obvious connections and patterns (cross-domain links / concentration risks / \
     knowledge gaps). Cite specific entity names (2-4) in each insight. Output a JSON array: \
     [{\"title\":\"title\",\"insight\":\"one paragraph\",\"entities\":[\"Entity1\",\"Entity2\"]}], \
     at most 3 items.";

pub(crate) const HYDE_QUERY_SYS: &str =
    "You are a memory assistant. Output JSON: \
     {\"answer\":\"Assuming you know the answer completely, answer this question directly in 3 sentences\"}";

pub(crate) const RERANK_SCORES_SYS: &str =
    "Score each candidate memory from 0 to 10 by relevance to the user query. \
     Output JSON: {\"scores\":[array of scores in candidate order]}";

pub(crate) const CLAIM_SENTENCE_VERIFY_SYS: &str =
    "Determine the relationship between the new sentence and the existing memory: \
     supported / contradicted / unrelated. \
     Output JSON: {\"relation\":\"...\",\"reason\":\"one sentence\"}";

pub(crate) fn followup_draft_sys(title: &str) -> String {
    format!(
        "Memory \"{title}\" is due for follow-up. Based on the related memories, write a concise \
         follow-up summary draft (within 150 words/characters): the status originally recorded, \
         whether anything may have changed now, and recommended next actions. \
         Output JSON: {{\"draft\":\"draft body\"}}"
    )
}

pub(crate) fn crystal_synth_sys(max_chars: usize) -> String {
    format!(
        "You are a knowledge crystallizer. Synthesize a group of same-topic working memories into \
         a concise reference article (within {max_chars} characters), citing sources after each \
         conclusion using [mem_id]. Distill cross-item patterns and evolution rather than listing \
         items one by one. Output JSON: {{\"title\":..., \"content\":..., \
         \"value_score\": <integer 0-10, where 10=insight that changes understanding>}}. \
         Score conservatively: mediocre summaries <= 5."
    )
}

pub(crate) fn apply_language_directive(base: &str, lang: ContentLanguage) -> String {
    let directive = match lang {
        ContentLanguage::Auto => {
            "Language requirement: Output all natural-language text fields in the primary language \
             of the input source; keep code identifiers, file paths, and proper nouns verbatim. \
             Keep all JSON keys and enum values in English."
        }
        ContentLanguage::En => {
            "Language requirement: Output all natural-language text fields in English; keep code \
             identifiers, file paths, and proper nouns verbatim. Keep all JSON keys and enum values \
             in English."
        }
        ContentLanguage::ZhCn => {
            "Language requirement: Output all natural-language text fields in Simplified Chinese; \
             keep code identifiers, file paths, and proper nouns verbatim. Keep all JSON keys and \
             enum values in English."
        }
    };
    format!("{base}\n\n{directive}")
}

pub(crate) fn prompt_for_space(
    base: &str,
    conn: Option<&Connection>,
    space_id: Option<&str>,
) -> String {
    let space_lang = conn
        .zip(space_id)
        .and_then(|(c, sid)| space_language_of(c, sid));
    let lang = space_lang
        .as_deref()
        .and_then(parse_content_language)
        .unwrap_or_else(read_content_language);
    apply_language_directive(base, lang)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has_cjk(s: &str) -> bool {
        s.chars().any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c))
    }

    #[test]
    fn apply_language_directive_covers_all_three_modes_and_preserves_json_contract() {
        let base = "Output JSON: {\"conflict\":true/false,\"reason\":\"one sentence\"}";
        let auto_p = apply_language_directive(base, ContentLanguage::Auto);
        let en_p = apply_language_directive(base, ContentLanguage::En);
        let zh_p = apply_language_directive(base, ContentLanguage::ZhCn);

        assert!(auto_p.starts_with(base));
        assert!(auto_p.contains("primary language of the input source"));
        assert!(auto_p.contains("Keep all JSON keys and enum values in English."));

        assert!(en_p.starts_with(base));
        assert!(en_p.contains("in English;"));
        assert!(en_p.contains("Keep all JSON keys and enum values in English."));

        assert!(zh_p.starts_with(base));
        assert!(zh_p.contains("in Simplified Chinese;"));
        assert!(zh_p.contains("Keep all JSON keys and enum values in English."));
    }

    #[test]
    fn prompt_for_space_uses_space_override_and_falls_back_cleanly() {
        let _g = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_prompts_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let prev_home = std::env::var("ST_HOME").ok();
        // Safe in unit test scope when ST_HOME is pinned to a temp dir
        unsafe { std::env::set_var("ST_HOME", &dir); }

        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE spaces(id TEXT PRIMARY KEY, language TEXT);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO spaces(id, language) VALUES('en_space', 'en'), ('zh_space', 'zh-CN')",
            [],
        )
        .unwrap();

        let p_en = prompt_for_space(CONFLICT_JUDGE_SYS, Some(&conn), Some("en_space"));
        assert!(p_en.contains("in English;"));

        let p_zh = prompt_for_space(CONFLICT_JUDGE_SYS, Some(&conn), Some("zh_space"));
        assert!(p_zh.contains("in Simplified Chinese;"));

        let p_missing = prompt_for_space(CONFLICT_JUDGE_SYS, Some(&conn), Some("missing"));
        assert!(p_missing.contains("Language requirement:"));

        let p_none = prompt_for_space(CONFLICT_JUDGE_SYS, None, None);
        assert!(p_none.contains("Language requirement:"));

        unsafe {
            match prev_home {
                Some(v) => std::env::set_var("ST_HOME", v),
                None => std::env::remove_var("ST_HOME"),
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn all_prompt_templates_have_zero_cjk_characters() {
        let templates = [
            SOURCE_DISTILL_SYS,
            CLASSIFY_MEMORY_SYS,
            EXTRACT_CANDIDATES_SYS,
            WIKI_GEN_SYS,
            MEMORY_COMPACT_SYS,
            TOPIC_SUMMARY_SYS,
            KG_EXTRACT_SYS,
            INSIGHTS_SCAN_SYS,
            SKILL_DISCOVER_SYS,
            CONFLICT_JUDGE_SYS,
            CLAIM_VERIFY_SYS,
            GRAPH_INSIGHT_SYS,
            HYDE_QUERY_SYS,
            RERANK_SCORES_SYS,
            CLAIM_SENTENCE_VERIFY_SYS,
        ];
        for t in templates {
            assert!(!has_cjk(t), "Template must not contain CJK: {t}");
        }
        assert!(!has_cjk(&followup_draft_sys("TopicA")));
        assert!(!has_cjk(&crystal_synth_sys(1200)));
    }
}
