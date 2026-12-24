//! Questions an agent asks the user (`user_input_request`) and how answers are built.
//!
//! A port of `packages/client-runtime/src/state/pendingUserInput.ts` (attachments aside): the
//! same rules decide when a question counts as answered and what is sent back, so every T3
//! client answers a provider the same way.

use std::collections::HashMap;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuestionOption {
    pub label: String,
    pub description: String,
    /// What is sent back when picked; the label when absent.
    pub value: Option<String>,
}

impl QuestionOption {
    pub fn answer_value(&self) -> &str {
        self.value.as_deref().unwrap_or(&self.label)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Question {
    pub id: String,
    pub header: String,
    pub question: String,
    pub options: Vec<QuestionOption>,
    pub multi_select: bool,
    /// `None` means a custom answer is allowed.
    pub allow_custom_answer: Option<bool>,
    pub initial_answer: Option<String>,
    /// `None` means required.
    pub required: Option<bool>,
}

impl Question {
    pub fn allows_custom(&self) -> bool {
        self.allow_custom_answer != Some(false)
    }

    fn optional(&self) -> bool {
        self.required == Some(false)
    }
}

/// Whether picking an option is the whole answer, so a click in the timeline sends it.
pub fn answered_by_one_pick(questions: &[Question]) -> bool {
    matches!(questions, [only] if !only.multi_select)
}

/// What the user has entered for one question so far.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DraftAnswer {
    pub selected: Vec<String>,
    pub custom: Option<String>,
}

/// One answer as sent: a string, or a list for multi-select questions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    Single(String),
    Multi(Vec<String>),
}

/// `answers` for `runtime-request.respond`.
pub fn answers_to_json(answers: &[(String, Answer)]) -> serde_json::Map<String, serde_json::Value> {
    answers
        .iter()
        .map(|(id, answer)| {
            let value = match answer {
                Answer::Single(s) => serde_json::Value::String(s.clone()),
                Answer::Multi(list) => serde_json::Value::Array(
                    list.iter()
                        .cloned()
                        .map(serde_json::Value::String)
                        .collect(),
                ),
            };
            (id.clone(), value)
        })
        .collect()
}

fn trimmed(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|v| !v.is_empty())
}

/// Option values stay exact; a selection that names an option by its label (for options with no
/// explicit value) resolves to the trimmed label.
fn resolve_option_value(question: &Question, value: &str) -> Option<String> {
    if question
        .options
        .iter()
        .any(|o| o.value.as_deref() == Some(value))
    {
        return Some(value.to_owned());
    }
    let label = value.trim();
    (!label.is_empty()
        && question
            .options
            .iter()
            .any(|o| o.value.is_none() && o.label.trim() == label))
    .then(|| label.to_owned())
}

fn normalized_selection(question: &Question, selected: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for value in selected {
        if let Some(resolved) = resolve_option_value(question, value)
            && !out.contains(&resolved)
        {
            out.push(resolved);
        }
    }
    out
}

/// The answer to submit for one question, or `None` while it is unanswered.
pub fn resolve_answer(question: &Question, draft: Option<&DraftAnswer>) -> Option<Answer> {
    let custom: Option<String> = if !question.allows_custom() {
        None
    } else if question.initial_answer.is_some() {
        draft.and_then(|d| d.custom.clone())
    } else {
        trimmed(draft.and_then(|d| d.custom.as_deref())).map(str::to_owned)
    };
    if let Some(custom) = custom.as_ref().filter(|c| !c.is_empty()) {
        return Some(Answer::Single(custom.clone()));
    }
    if question.optional() && question.options.is_empty() {
        return Some(Answer::Single(String::new()));
    }
    let selected = normalized_selection(question, draft.map_or(&[][..], |d| &d.selected));
    if question.multi_select {
        // Checking nothing answers "none of these" unless the provider requires a choice.
        return if !selected.is_empty() {
            Some(Answer::Multi(selected))
        } else if let Some(custom) = custom {
            Some(Answer::Single(custom))
        } else if question.required == Some(true) {
            None
        } else {
            Some(Answer::Multi(Vec::new()))
        };
    }
    selected
        .into_iter()
        .next()
        .map(Answer::Single)
        .or_else(|| custom.map(Answer::Single))
}

pub fn set_custom_answer(
    question: &Question,
    draft: Option<&DraftAnswer>,
    text: &str,
) -> DraftAnswer {
    if !question.allows_custom() {
        return draft.cloned().unwrap_or_default();
    }
    let keep_selection = question.initial_answer.is_none() && text.trim().is_empty();
    DraftAnswer {
        custom: Some(text.to_owned()),
        selected: if keep_selection {
            normalized_selection(question, draft.map_or(&[][..], |d| &d.selected))
        } else {
            Vec::new()
        },
    }
}

pub fn is_option_selected(question: &Question, draft: Option<&DraftAnswer>, value: &str) -> bool {
    if question.allows_custom() && trimmed(draft.and_then(|d| d.custom.as_deref())).is_some() {
        return false;
    }
    resolve_option_value(question, value).is_some_and(|resolved| {
        normalized_selection(question, draft.map_or(&[][..], |d| &d.selected)).contains(&resolved)
    })
}

/// Toggles an offered option. An unknown option returns the draft unchanged.
pub fn toggle_option(question: &Question, draft: Option<&DraftAnswer>, value: &str) -> DraftAnswer {
    let Some(resolved) = resolve_option_value(question, value) else {
        return draft.cloned().unwrap_or_default();
    };
    if question.multi_select {
        let mut selected = normalized_selection(question, draft.map_or(&[][..], |d| &d.selected));
        match selected.iter().position(|s| *s == resolved) {
            Some(ix) => {
                selected.remove(ix);
            }
            None => selected.push(resolved),
        }
        return DraftAnswer {
            custom: Some(String::new()),
            selected,
        };
    }
    DraftAnswer {
        custom: Some(String::new()),
        selected: vec![resolved],
    }
}

/// The answers keyed by question id, or `None` while a question still needs one. An optional
/// question left unanswered is skipped.
pub fn build_answers(
    questions: &[Question],
    drafts: &HashMap<String, DraftAnswer>,
) -> Option<Vec<(String, Answer)>> {
    let mut out = Vec::new();
    for question in questions {
        match resolve_answer(question, drafts.get(&question.id)) {
            Some(answer) => out.push((question.id.clone(), answer)),
            None if question.optional() => {}
            None => return None,
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn option(label: &str, value: Option<&str>) -> QuestionOption {
        QuestionOption {
            label: label.into(),
            description: String::new(),
            value: value.map(str::to_owned),
        }
    }

    fn question(id: &str, options: Vec<QuestionOption>) -> Question {
        Question {
            id: id.into(),
            header: id.into(),
            question: format!("{id}?"),
            options,
            multi_select: false,
            allow_custom_answer: None,
            initial_answer: None,
            required: None,
        }
    }

    fn single(s: &str) -> Option<Answer> {
        Some(Answer::Single(s.into()))
    }

    #[test]
    fn a_single_choice_answers_with_the_options_value_else_its_label() {
        let q = question(
            "db",
            vec![option("Postgres", Some("pg")), option("SQLite", None)],
        );
        let d = toggle_option(&q, None, "pg");
        assert_eq!(resolve_answer(&q, Some(&d)), single("pg"));
        let d = toggle_option(&q, Some(&d), "SQLite");
        assert_eq!(
            resolve_answer(&q, Some(&d)),
            single("SQLite"),
            "replaces the pick"
        );
        assert!(!is_option_selected(&q, Some(&d), "pg"));
        assert!(is_option_selected(&q, Some(&d), "SQLite"));
    }

    #[test]
    fn unknown_options_are_ignored_and_a_value_option_is_not_matched_by_its_label() {
        let q = question("db", vec![option("Postgres", Some("pg"))]);
        let d = toggle_option(&q, None, "mysql");
        assert_eq!(d, DraftAnswer::default());
        let d = toggle_option(&q, None, "Postgres");
        assert_eq!(resolve_answer(&q, Some(&d)), None);
    }

    #[test]
    fn multi_select_toggles_and_answers_with_a_list_in_selection_order() {
        let mut q = question(
            "f",
            vec![option("a", None), option("b", None), option("c", None)],
        );
        q.multi_select = true;
        let d = toggle_option(&q, None, "c");
        let d = toggle_option(&q, Some(&d), "a");
        assert_eq!(
            resolve_answer(&q, Some(&d)),
            Some(Answer::Multi(vec!["c".into(), "a".into()]))
        );
        let d = toggle_option(&q, Some(&d), "c");
        assert_eq!(
            resolve_answer(&q, Some(&d)),
            Some(Answer::Multi(vec!["a".into()]))
        );
    }

    #[test]
    fn checking_nothing_answers_none_of_these_unless_a_choice_is_required() {
        let mut q = question("f", vec![option("a", None)]);
        q.multi_select = true;
        assert_eq!(resolve_answer(&q, None), Some(Answer::Multi(vec![])));
        q.required = Some(true);
        assert_eq!(resolve_answer(&q, None), None);
    }

    #[test]
    fn a_custom_answer_wins_over_selections_and_clears_them() {
        let q = question("db", vec![option("Postgres", None)]);
        let picked = toggle_option(&q, None, "Postgres");
        let typed = set_custom_answer(&q, Some(&picked), "  DuckDB ");
        assert_eq!(resolve_answer(&q, Some(&typed)), single("DuckDB"));
        assert!(typed.selected.is_empty());
        assert!(!is_option_selected(&q, Some(&typed), "Postgres"));
        // Clearing the text keeps nothing selected, and the question is unanswered again.
        let cleared = set_custom_answer(&q, Some(&typed), "  ");
        assert_eq!(resolve_answer(&q, Some(&cleared)), None);
    }

    #[test]
    fn custom_answers_can_be_disallowed() {
        let mut q = question("db", vec![option("Postgres", None)]);
        q.allow_custom_answer = Some(false);
        let typed = set_custom_answer(&q, None, "DuckDB");
        assert_eq!(resolve_answer(&q, Some(&typed)), None);
        assert!(!q.allows_custom());
    }

    #[test]
    fn a_free_text_question_with_no_options_takes_the_trimmed_text() {
        let q = question("name", vec![]);
        assert_eq!(resolve_answer(&q, None), None);
        let d = set_custom_answer(&q, None, " Ada ");
        assert_eq!(resolve_answer(&q, Some(&d)), single("Ada"));
    }

    #[test]
    fn an_initial_answer_keeps_the_text_exactly_without_trimming() {
        let mut q = question("name", vec![]);
        q.initial_answer = Some("x".into());
        let d = set_custom_answer(&q, None, "");
        // Clearing a prefilled answer is an (empty) answer, as in the TS client.
        assert_eq!(resolve_answer(&q, Some(&d)), single(""));
        assert_eq!(resolve_answer(&q, None), None, "untouched is unanswered");
        let d = set_custom_answer(&q, None, "  ");
        assert_eq!(resolve_answer(&q, Some(&d)), single("  "));
        let d = set_custom_answer(&q, None, " keep ");
        assert_eq!(resolve_answer(&q, Some(&d)), single(" keep "));
    }

    #[test]
    fn optional_questions_are_skipped_but_required_ones_block_the_submit() {
        let a = question("a", vec![option("x", None)]);
        let mut b = question("b", vec![option("y", None)]);
        b.required = Some(false);
        let mut drafts = HashMap::new();
        assert_eq!(build_answers(&[a.clone(), b.clone()], &drafts), None);
        drafts.insert("a".to_owned(), toggle_option(&a, None, "x"));
        assert_eq!(
            build_answers(&[a.clone(), b.clone()], &drafts),
            Some(vec![("a".to_owned(), Answer::Single("x".into()))])
        );
        drafts.insert("b".to_owned(), toggle_option(&b, None, "y"));
        assert_eq!(build_answers(&[a, b], &drafts).unwrap().len(), 2);
    }

    #[test]
    fn answers_serialize_as_strings_and_lists() {
        let json = answers_to_json(&[
            ("a".into(), Answer::Single("x".into())),
            ("b".into(), Answer::Multi(vec!["y".into(), "z".into()])),
        ]);
        assert_eq!(
            serde_json::Value::Object(json),
            serde_json::json!({"a": "x", "b": ["y", "z"]})
        );
    }
}
