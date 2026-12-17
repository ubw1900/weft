use crate::ACTION_TRANSLATIONS;
use collections::{HashMap, HashSet};
use editor::{CompletionProvider, Editor};
use fuzzy::StringMatchCandidate;
use gpui::{Context, Entity, SharedString, Window};
use language::{self, ToOffset};
use project::{self, CompletionDisplayOptions};

pub struct ActionCompletionProvider {
    action_names: Vec<&'static str>,
    humanized_names: HashMap<&'static str, SharedString>,
}

impl ActionCompletionProvider {
    pub fn new(
        action_names: Vec<&'static str>,
        humanized_names: HashMap<&'static str, SharedString>,
    ) -> Self {
        Self {
            action_names,
            humanized_names,
        }
    }
}

impl CompletionProvider for ActionCompletionProvider {
    fn completions(
        &self,
        buffer: &Entity<language::Buffer>,
        buffer_position: language::Anchor,
        _trigger: editor::CompletionContext,
        _window: &mut Window,
        cx: &mut Context<Editor>,
    ) -> gpui::Task<anyhow::Result<Vec<project::CompletionResponse>>> {
        let buffer = buffer.read(cx);
        let query_byte_length = buffer
            .reversed_chars_at(buffer_position)
            .take_while(|&character| is_action_name_char(character))
            .map(char::len_utf8)
            .sum();

        let start_anchor = buffer.anchor_before(
            buffer_position
                .to_offset(&buffer)
                .saturating_sub(query_byte_length),
        );

        let replace_range = start_anchor..buffer_position;
        let snapshot = buffer.text_snapshot();
        let query: String = snapshot.text_for_range(replace_range.clone()).collect();
        let normalized_query = command_palette::normalize_action_query(&query);

        let mut candidates = Vec::with_capacity(self.action_names.len() * 2);
        for (index, &name) in self.action_names.iter().enumerate() {
            let humanized = self
                .humanized_names
                .get(name)
                .map_or(name, |name| name.as_ref());
            candidates.push(StringMatchCandidate::new(index, humanized));
            if let Some((localized, _)) = ACTION_TRANSLATIONS.get(name) {
                candidates.push(StringMatchCandidate::new(index, localized));
            }
        }

        let executor = cx.background_executor().clone();
        let executor_for_fuzzy = executor.clone();
        let action_names = self.action_names.clone();
        let humanized_names = self.humanized_names.clone();

        executor.spawn(async move {
            let mut matches = fuzzy::match_strings(
                &candidates,
                &normalized_query,
                true,
                true,
                candidates.len(),
                &Default::default(),
                executor_for_fuzzy,
            )
            .await;

            let mut matched_actions = HashSet::default();
            matches.retain(|item| matched_actions.insert(item.candidate_id));

            let completions: Vec<project::Completion> = matches
                .iter()
                .take(50)
                .map(|m| {
                    let action_name = action_names[m.candidate_id];
                    let label = ACTION_TRANSLATIONS
                        .get(action_name)
                        .map(|(name, _)| name.clone())
                        .or_else(|| humanized_names.get(action_name).map(ToString::to_string))
                        .unwrap_or_else(|| action_name.to_string());

                    project::Completion {
                        replace_range: replace_range.clone(),
                        label: language::CodeLabel::plain(label, None),
                        new_text: action_name.to_string(),
                        documentation: None,
                        source: project::CompletionSource::Custom,
                        icon_path: None,
                        icon_color: None,
                        match_start: None,
                        insert_text_mode: None,
                        confirm: None,
                        group: None,
                    }
                })
                .collect();

            Ok(vec![project::CompletionResponse {
                completions,
                display_options: CompletionDisplayOptions {
                    dynamic_width: true,
                },
                is_incomplete: false,
            }])
        })
    }

    fn is_completion_trigger(
        &self,
        _buffer: &Entity<language::Buffer>,
        _position: language::Anchor,
        text: &str,
        _trigger_in_words: bool,
        _cx: &mut Context<Editor>,
    ) -> bool {
        text.chars().last().is_some_and(is_action_name_char)
    }
}

fn is_action_name_char(character: char) -> bool {
    character.is_alphanumeric() || character == '_' || character == ':'
}
