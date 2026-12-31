use super::thread_view::ThreadView;
use acp_thread::{Elicitation, ElicitationEntryId, ElicitationStatus};
use agent_client_protocol::{schema::IndexMap, v2::schema as acp};
use collections::{HashMap, HashSet};
use component::{Component, ComponentScope, example_group_with_title, single_example};
use editor::{Editor, EditorEvent};
use futures::channel::oneshot;
use gpui::{Animation, AnimationExt as _, Rems};
use gpui::{
    AnyElement, App, BoxShadow, ClipboardItem, Div, Empty, Entity, Focusable, FontWeight,
    KeyDownEvent, MouseButton, Role, ScrollHandle, SharedString, Subscription, TextStyleRefinement,
    Toggled, Window, div, linear_color_stop, linear_gradient, rgb,
};
use settings::Settings as _;

use std::cell::Cell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;
use ui::{
    Button, Checkbox, Color, ContextMenu, Icon, IconButton, IconName, IconSize, Label, LabelSize,
    ToggleState, prelude::*, right_click_menu, utils::WithRemSize,
};

/// A `{name}_other` text field next to a `{name}` selection field renders inline as the
/// select's last option, so a question can offer both preset and typed answers.
const OTHER_FIELD_SUFFIX: &str = "_other";

#[derive(Clone)]
struct ElicitationOption {
    value: String,
    label: SharedString,
    description: Option<SharedString>,
}

enum ElicitationFieldState {
    Text(Entity<Editor>),
    Boolean(bool),
    SingleSelect {
        selection: Entity<SingleSelection>,
        has_other_choice: bool,
    },
    MultiSelect(HashSet<String>),
}

enum SingleSelection {
    Unselected,
    Preset(String),
    Other,
}

#[derive(PartialEq, Eq)]
enum ElicitationFieldValue {
    Text(String),
    Boolean(bool),
    SingleSelect { value: Option<String> },
    MultiSelect(HashSet<String>),
}

#[derive(PartialEq, Eq)]
pub(crate) struct ElicitationFormSubmission {
    fields: HashMap<String, ElicitationFieldValue>,
    v1_string_patterns: Arc<BTreeMap<String, String>>,
}

pub(crate) struct ElicitationFormState {
    fields: HashMap<String, ElicitationFieldState>,
    field_errors: HashMap<String, SharedString>,
    is_submitting: bool,
    questions: QuestionScroll,
    v1_string_patterns: Arc<BTreeMap<String, String>>,
    _subscriptions: Vec<Subscription>,
}

/// Which question the form shows at the top. Click handlers move it without a view update, so the
/// active index lives in a shared cell; wheel scrolling leaves it alone, like Cursor's counter.
#[derive(Clone, Default)]
struct QuestionScroll {
    handle: ScrollHandle,
    active: Rc<Cell<usize>>,
}

impl QuestionScroll {
    fn go_to(&self, ix: usize, window: &mut Window) {
        self.active.set(ix);
        self.handle.scroll_to_top_of_item(ix);
        window.refresh();
    }
}

impl ElicitationFormState {
    fn new(schema: &acp::ElicitationSchema, window: &mut Window, cx: &mut App) -> Self {
        Self::with_v1_string_patterns(schema, BTreeMap::new(), window, cx)
    }

    pub(crate) fn with_v1_string_patterns(
        schema: &acp::ElicitationSchema,
        v1_string_patterns: BTreeMap<String, String>,
        window: &mut Window,
        cx: &mut App,
    ) -> Self {
        let properties = &schema.properties;
        let required = schema.required.as_deref().unwrap_or_default();
        let mut fields = HashMap::default();

        for (name, property) in properties {
            // The store rejects forms whose required properties can't be rendered, so these
            // are optional and left out of the form.
            if !acp_thread::is_renderable_elicitation_property(property) {
                continue;
            }
            let title = property_title(name, property);
            let field = match property {
                acp::ElicitationPropertySchema::String(schema) => {
                    let options = single_select_options(schema);
                    if options.is_empty() {
                        let pattern = v1_string_patterns.get(name).map(String::as_str);
                        let default = schema.default.as_ref().filter(|default| {
                            validate_string_value(title.clone(), schema, pattern, default).is_ok()
                        });
                        let is_inline_other = is_inline_other_field(name, properties);
                        let editor = cx.new(|cx| {
                            let mut editor = Editor::single_line(window, cx);
                            if is_inline_other {
                                editor.set_placeholder_text(&title, window, cx);
                                // Cursor's inline "Other" textarea: 13px at a 1.4 line height.
                                editor.set_text_style_refinement(TextStyleRefinement {
                                    font_size: Some(px(13.).into()),
                                    line_height: Some(px(18.2).into()),
                                    ..Default::default()
                                });
                            }
                            if let Some(default) = default {
                                editor.set_text(default.clone(), window, cx);
                            }
                            editor
                        });
                        ElicitationFieldState::Text(editor)
                    } else {
                        // Only an explicit schema default is preselected; required choices stay
                        // empty until the user picks one, and validation reports them if skipped.
                        let selection = single_select_default_value(schema, &options)
                            .map_or(SingleSelection::Unselected, SingleSelection::Preset);
                        let other_name = format!("{name}{OTHER_FIELD_SUFFIX}");
                        // Required fields must still be submitted independently.
                        let has_other_choice = !required.contains(name)
                            && !required.contains(&other_name)
                            && is_inline_other_field(&other_name, properties);
                        ElicitationFieldState::SingleSelect {
                            selection: cx.new(|_| selection),
                            has_other_choice,
                        }
                    }
                }
                acp::ElicitationPropertySchema::Number(schema) => {
                    let default =
                        schema
                            .default
                            .map(|default| default.to_string())
                            .filter(|default| {
                                validate_number_value(title.clone(), schema, default).is_ok()
                            });
                    let editor = cx.new(|cx| {
                        let mut editor = Editor::single_line(window, cx);
                        if let Some(default) = default {
                            editor.set_text(default, window, cx);
                        }
                        editor
                    });
                    ElicitationFieldState::Text(editor)
                }
                acp::ElicitationPropertySchema::Integer(schema) => {
                    let default =
                        schema
                            .default
                            .map(|default| default.to_string())
                            .filter(|default| {
                                validate_integer_value(title.clone(), schema, default).is_ok()
                            });
                    let editor = cx.new(|cx| {
                        let mut editor = Editor::single_line(window, cx);
                        if let Some(default) = default {
                            editor.set_text(default, window, cx);
                        }
                        editor
                    });
                    ElicitationFieldState::Text(editor)
                }
                acp::ElicitationPropertySchema::Boolean(schema) => {
                    ElicitationFieldState::Boolean(schema.default.unwrap_or(false))
                }
                acp::ElicitationPropertySchema::Array(schema) => {
                    ElicitationFieldState::MultiSelect(
                        multi_select_default_value(schema)
                            .unwrap_or_default()
                            .into_iter()
                            .collect(),
                    )
                }
                _ => continue,
            };
            fields.insert(name.clone(), field);
        }

        let mut subscriptions = Vec::new();
        for (name, field) in &fields {
            if let ElicitationFieldState::SingleSelect {
                selection,
                has_other_choice: true,
            } = field
                && let Some(ElicitationFieldState::Text(editor)) =
                    fields.get(&format!("{name}{OTHER_FIELD_SUFFIX}"))
            {
                if matches!(selection.read(cx), SingleSelection::Unselected)
                    && !editor.read(cx).text(cx).is_empty()
                {
                    selection.write(cx, SingleSelection::Other);
                }
                let selection = selection.clone();
                subscriptions.push(cx.subscribe(editor, move |_, event: &EditorEvent, cx| {
                    if matches!(event, EditorEvent::Edited { .. })
                        && !matches!(selection.read(cx), SingleSelection::Other)
                    {
                        selection.write(cx, SingleSelection::Other);
                    }
                }));
            }
        }

        Self {
            fields,
            field_errors: HashMap::default(),
            is_submitting: false,
            questions: QuestionScroll::default(),
            v1_string_patterns: Arc::new(v1_string_patterns),
            _subscriptions: subscriptions,
        }
    }

    fn snapshot(&self, cx: &App) -> ElicitationFormSubmission {
        ElicitationFormSubmission {
            v1_string_patterns: self.v1_string_patterns.clone(),
            fields: self
                .fields
                .iter()
                .filter_map(|(name, field)| {
                    let value = match field {
                        ElicitationFieldState::Text(editor) => {
                            if let Some(base) = name.strip_suffix(OTHER_FIELD_SUFFIX)
                                && let Some(ElicitationFieldState::SingleSelect {
                                    selection,
                                    has_other_choice: true,
                                }) = self.fields.get(base)
                                && !matches!(selection.read(cx), SingleSelection::Other)
                            {
                                return None;
                            }
                            ElicitationFieldValue::Text(editor.read(cx).text(cx))
                        }
                        ElicitationFieldState::Boolean(value) => {
                            ElicitationFieldValue::Boolean(*value)
                        }
                        ElicitationFieldState::SingleSelect { selection, .. } => {
                            ElicitationFieldValue::SingleSelect {
                                value: match selection.read(cx) {
                                    SingleSelection::Preset(value) => Some(value.clone()),
                                    _ => None,
                                },
                            }
                        }
                        ElicitationFieldState::MultiSelect(values) => {
                            ElicitationFieldValue::MultiSelect(values.clone())
                        }
                    };
                    Some((name.clone(), value))
                })
                .collect(),
        }
    }

    pub(crate) fn begin_submission(&mut self, cx: &App) -> Option<ElicitationFormSubmission> {
        if self.is_submitting {
            return None;
        }
        self.is_submitting = true;
        Some(self.snapshot(cx))
    }

    pub(crate) fn validation_matches_current_values(
        &mut self,
        submission: &ElicitationFormSubmission,
        cx: &App,
    ) -> bool {
        let is_current = self.snapshot(cx) == *submission;
        if !is_current {
            self.is_submitting = false;
        }
        is_current
    }

    #[cfg(test)]
    pub(crate) fn collect(
        &self,
        schema: &acp::ElicitationSchema,
        cx: &App,
    ) -> Result<IndexMap<String, acp::ElicitationContentValue>, HashMap<String, SharedString>> {
        self.snapshot(cx).validate(schema)
    }

    pub(crate) fn set_errors(&mut self, errors: HashMap<String, SharedString>) {
        self.field_errors = errors;
        self.is_submitting = false;
    }

    pub(crate) fn set_field_error(
        &mut self,
        field_name: impl Into<String>,
        error: impl Into<SharedString>,
    ) {
        self.field_errors.insert(field_name.into(), error.into());
    }

    pub(crate) fn set_boolean(&mut self, field_name: &str, value: bool) {
        if let Some(ElicitationFieldState::Boolean(field)) = self.fields.get_mut(field_name) {
            *field = value;
            self.field_errors.remove(field_name);
        }
    }

    pub(crate) fn set_single_select(&mut self, field_name: &str, value: String, cx: &mut App) {
        if let Some(ElicitationFieldState::SingleSelect { selection, .. }) =
            self.fields.get(field_name)
        {
            selection.write(cx, SingleSelection::Preset(value));
            self.field_errors.remove(field_name);
        }
    }

    pub(crate) fn set_multi_select(&mut self, field_name: &str, value: String, selected: bool) {
        if let Some(ElicitationFieldState::MultiSelect(values)) = self.fields.get_mut(field_name) {
            if selected {
                values.insert(value);
            } else {
                values.remove(&value);
            }
            self.field_errors.remove(field_name);
        }
    }

    /// Whether every question has an answer, which Cursor requires before Continue unlocks.
    #[cfg(test)]
    fn is_answered(&self, schema: &acp::ElicitationSchema, cx: &App) -> bool {
        self.fields
            .iter()
            .all(|(name, field)| self.is_question_answered(name, field, schema, cx))
    }

    /// A choice with an inline "Other" field needs an answer even when optional, since the typed
    /// text can answer it; other optional fields never hold the form back.
    fn is_question_answered(
        &self,
        name: &str,
        field: &ElicitationFieldState,
        schema: &acp::ElicitationSchema,
        cx: &App,
    ) -> bool {
        if is_inline_other_field(name, &schema.properties) {
            return true;
        }
        let has_text = |field: &ElicitationFieldState| match field {
            ElicitationFieldState::Text(editor) => !editor.read(cx).text(cx).is_empty(),
            _ => false,
        };
        let other_name = format!("{name}{OTHER_FIELD_SUFFIX}");
        let other_field = is_inline_other_field(&other_name, &schema.properties)
            .then(|| self.fields.get(&other_name))
            .flatten();
        let is_required = schema
            .required
            .as_deref()
            .unwrap_or_default()
            .iter()
            .any(|required| required == name);
        if other_field.is_none() && !is_required {
            return true;
        }
        let has_other_text = other_field.is_some_and(has_text);
        match field {
            ElicitationFieldState::Text(_) => has_text(field),
            ElicitationFieldState::Boolean(_) => true,
            ElicitationFieldState::SingleSelect {
                selection,
                has_other_choice,
            } => match selection.read(cx) {
                SingleSelection::Preset(_) => true,
                SingleSelection::Other => has_other_text,
                SingleSelection::Unselected => !*has_other_choice && has_other_text,
            },
            ElicitationFieldState::MultiSelect(values) => !values.is_empty() || has_other_text,
        }
    }
}

impl ElicitationFormSubmission {
    pub(crate) fn validate(
        &self,
        schema: &acp::ElicitationSchema,
    ) -> Result<IndexMap<String, acp::ElicitationContentValue>, HashMap<String, SharedString>> {
        let required = schema.required.as_deref().unwrap_or_default();
        let mut content = IndexMap::new();
        let mut errors = HashMap::default();

        for (name, property) in &schema.properties {
            let is_required = required.iter().any(|required| required == name);
            let Some(field) = self.fields.get(name) else {
                continue;
            };
            let pattern = self.v1_string_patterns.get(name).map(String::as_str);

            let field_content = match (property, field) {
                (
                    acp::ElicitationPropertySchema::String(schema),
                    ElicitationFieldValue::Text(value),
                ) => {
                    if value.is_empty() {
                        if is_required {
                            Err(format!("{}是必填项", property_title(name, property)).into())
                        } else {
                            Ok(None)
                        }
                    } else {
                        validate_string_value(
                            property_title(name, property),
                            schema,
                            pattern,
                            value,
                        )
                        .map(|()| Some(value.clone().into()))
                    }
                }
                (
                    acp::ElicitationPropertySchema::String(schema),
                    ElicitationFieldValue::SingleSelect { value },
                ) => {
                    if let Some(value) = value {
                        validate_single_select_value(property_title(name, property), schema, value)
                            .and_then(|()| {
                                validate_string_value(
                                    property_title(name, property),
                                    schema,
                                    pattern,
                                    value,
                                )
                            })
                            .map(|()| Some(value.clone().into()))
                    } else if is_required {
                        Err(format!("{}是必填项", property_title(name, property)).into())
                    } else {
                        Ok(None)
                    }
                }
                (
                    acp::ElicitationPropertySchema::Number(schema),
                    ElicitationFieldValue::Text(value),
                ) => {
                    let value = value.trim();
                    if value.is_empty() {
                        if is_required {
                            Err(format!("{}是必填项", property_title(name, property)).into())
                        } else {
                            Ok(None)
                        }
                    } else {
                        validate_number_value(property_title(name, property), schema, value)
                            .map(|parsed| Some(parsed.into()))
                    }
                }
                (
                    acp::ElicitationPropertySchema::Integer(schema),
                    ElicitationFieldValue::Text(value),
                ) => {
                    let value = value.trim();
                    if value.is_empty() {
                        if is_required {
                            Err(format!("{}是必填项", property_title(name, property)).into())
                        } else {
                            Ok(None)
                        }
                    } else {
                        validate_integer_value(property_title(name, property), schema, value)
                            .map(|parsed| Some(parsed.into()))
                    }
                }
                (
                    acp::ElicitationPropertySchema::Boolean(schema),
                    ElicitationFieldValue::Boolean(value),
                ) => {
                    if is_required || *value || schema.default.is_some() {
                        Ok(Some((*value).into()))
                    } else {
                        Ok(None)
                    }
                }
                (
                    acp::ElicitationPropertySchema::Array(schema),
                    ElicitationFieldValue::MultiSelect(selected),
                ) => {
                    let mut values = multi_select_options(schema)
                        .into_iter()
                        .filter_map(|option| {
                            selected.contains(&option.value).then_some(option.value)
                        })
                        .collect::<Vec<_>>();
                    values.sort();
                    if values.is_empty() && !is_required {
                        Ok(None)
                    } else if schema
                        .min_items
                        .is_some_and(|min_items| values.len() < min_items as usize)
                    {
                        Err(format!("{}需要更多选择", property_title(name, property)).into())
                    } else if schema
                        .max_items
                        .is_some_and(|max_items| values.len() > max_items as usize)
                    {
                        Err(format!("{}选择过多", property_title(name, property)).into())
                    } else {
                        Ok(Some(values.into()))
                    }
                }
                _ => Ok(None),
            };

            match field_content {
                Ok(Some(value)) => {
                    content.insert(name.clone(), value);
                }
                Ok(None) => {}
                Err(error) => {
                    errors.insert(name.clone(), error);
                }
            }
        }

        if errors.is_empty() {
            Ok(content)
        } else {
            Err(errors)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{KeyUpEvent, Keystroke, PlatformInput, TestAppContext, VisualTestContext};
    use std::cell::RefCell;

    struct TestElicitationView {
        elicitation: Elicitation,
        form_state: ElicitationFormState,
        events: Rc<RefCell<Vec<String>>>,
    }

    impl TestElicitationView {
        fn new(schema: acp::ElicitationSchema, window: &mut Window, cx: &mut App) -> Self {
            Self {
                form_state: ElicitationFormState::new(&schema, window, cx),
                elicitation: Elicitation {
                    id: ElicitationEntryId("keyboard-test".into()),
                    request: acp::CreateElicitationRequest::new(
                        acp::ElicitationFormMode::new(preview_request_scope(0), schema),
                        "选择一个答案。",
                    ),
                    v1_string_patterns: BTreeMap::new(),
                    status: pending_status(),
                },
                events: Rc::default(),
            }
        }

        fn editor(&self, field_name: &str) -> Entity<Editor> {
            match self.form_state.fields.get(field_name) {
                Some(ElicitationFieldState::Text(editor)) => editor.clone(),
                _ => panic!("expected a text field named {field_name}"),
            }
        }
    }

    impl Render for TestElicitationView {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let response_handler = |response: &'static str| -> RespondHandler {
                let events = self.events.clone();
                let expected_id = self.elicitation.id.clone();
                Rc::new(move |id, _, _| {
                    assert_eq!(id, expected_id);
                    events.borrow_mut().push(response.into());
                })
            };
            let handlers = ElicitationCardHandlers {
                on_submit: response_handler("submit"),
                on_decline: response_handler("decline"),
                on_cancel: response_handler("cancel"),
                on_dismiss_url: response_handler("dismiss"),
                on_open_url: {
                    let events = self.events.clone();
                    let expected_id = self.elicitation.id.clone();
                    Rc::new(move |id, url, _, _| {
                        assert_eq!(id, expected_id);
                        events.borrow_mut().push(format!("open: {url}"));
                    })
                },
                on_boolean_change: {
                    let events = self.events.clone();
                    Rc::new(move |_, name, value, _| {
                        events.borrow_mut().push(format!("{name}: {value}"));
                    })
                },
                on_single_select_change: {
                    let events = self.events.clone();
                    Rc::new(move |_, name, value, _| {
                        events.borrow_mut().push(format!("{name}: {value}"));
                    })
                },
                on_multi_select_change: {
                    let events = self.events.clone();
                    Rc::new(move |_, name, value, selected, _| {
                        events
                            .borrow_mut()
                            .push(format!("{name}: {value} = {selected}"));
                    })
                },
            };

            div()
                .key_context("AcpThread")
                .on_action(|_: &crate::CycleModeSelector, _, _| {
                    panic!("form navigation must not cycle the agent mode");
                })
                .on_action(|_: &zed_actions::agent::Chat, _, _| {
                    panic!("form submission must not send a chat message");
                })
                .child(
                    ElicitationCard::new(
                        0,
                        &self.elicitation,
                        "Claude Code".into(),
                        Some(&self.form_state),
                        handlers,
                    )
                    .render(cx),
                )
        }
    }

    fn init_keyboard_test(cx: &mut TestAppContext) {
        crate::conversation_view::tests::init_test(cx);
        cx.update(|cx| {
            let bindings = settings::KeymapFile::load_asset_allow_partial_failure(
                "keymaps/default-linux.json",
                cx,
            )
            .expect("default keymap should load");
            cx.bind_keys(bindings);
        });
    }

    fn press_keys(cx: &mut VisualTestContext, keys: &str) {
        for key in keys.split_whitespace() {
            cx.simulate_keystrokes(key);
            cx.update(|window, cx| {
                // Click handlers activate buttons on key release, not key press.
                window.dispatch_event(
                    PlatformInput::KeyUp(KeyUpEvent {
                        keystroke: Keystroke::parse_with_os(key, cx.platform_info().os)
                            .expect("valid test keystroke"),
                    }),
                    cx,
                );
            });
            cx.run_until_parked();
        }
    }

    #[gpui::test]
    fn form_text_fields_submit_on_enter(cx: &mut TestAppContext) {
        init_keyboard_test(cx);
        let (view, cx) = cx.add_window_view(|window, cx| {
            TestElicitationView::new(
                acp::ElicitationSchema::new()
                    .string("other", true)
                    .property("count", acp::IntegerPropertySchema::new(), true)
                    .property("amount", acp::NumberPropertySchema::new(), true),
                window,
                cx,
            )
        });
        let events = view.read_with(cx, |view, _| view.events.clone());
        let fields = [
            ("other", "  My answer  "),
            ("count", "2"),
            ("amount", "1.5"),
        ];

        // Enter waits until every required field has an answer.
        for (field_name, value) in fields {
            let editor = view.read_with(cx, |view, _| view.editor(field_name));
            cx.update(|window, cx| window.focus(&editor.focus_handle(cx), cx));
            cx.simulate_input(value);
            press_keys(cx, "enter");
        }
        assert_eq!(*events.borrow(), ["submit"]);

        for (field_name, value) in fields {
            let editor = view.read_with(cx, |view, _| view.editor(field_name));
            cx.update(|window, cx| window.focus(&editor.focus_handle(cx), cx));
            press_keys(cx, "enter");
            assert_eq!(editor.read_with(cx, |editor, cx| editor.text(cx)), value);
        }
        assert_eq!(*events.borrow(), ["submit", "submit", "submit", "submit"]);

        view.update(cx, |view, cx| {
            assert!(view.form_state.begin_submission(cx).is_some());
            cx.notify();
        });
        press_keys(cx, "enter");
        assert_eq!(events.borrow().len(), 4);
    }

    #[gpui::test]
    fn form_tab_navigation_reaches_fields_and_actions(cx: &mut TestAppContext) {
        init_keyboard_test(cx);
        let (view, cx) = cx.add_window_view(|window, cx| {
            TestElicitationView::new(
                acp::ElicitationSchema::new()
                    .string("first", false)
                    .string("other", false),
                window,
                cx,
            )
        });
        let (first, other, events) = view.read_with(cx, |view, _| {
            (
                view.editor("first"),
                view.editor("other"),
                view.events.clone(),
            )
        });
        cx.update(|window, cx| window.focus(&first.focus_handle(cx), cx));

        press_keys(cx, "tab");
        cx.update(|window, cx| assert!(other.focus_handle(cx).is_focused(window)));
        press_keys(cx, "shift-tab");
        cx.update(|window, cx| assert!(first.focus_handle(cx).is_focused(window)));

        press_keys(cx, "tab tab");
        let skip_focus =
            cx.update(|window, cx| window.focused(cx).expect("Skip should be focused"));
        press_keys(cx, "shift-tab");
        cx.update(|window, cx| assert!(other.focus_handle(cx).is_focused(window)));
        press_keys(cx, "tab");
        cx.update(|window, _| assert!(skip_focus.is_focused(window)));
        press_keys(cx, "enter tab enter");
        assert_eq!(*events.borrow(), ["cancel", "submit"]);
        let continue_focus =
            cx.update(|window, cx| window.focused(cx).expect("Continue should be focused"));

        press_keys(cx, "shift-tab space");
        assert_eq!(*events.borrow(), ["cancel", "submit", "cancel"]);

        view.update(cx, |view, cx| {
            assert!(view.form_state.begin_submission(cx).is_some());
            cx.notify();
        });
        press_keys(cx, "shift-tab");
        cx.update(|window, cx| assert!(other.focus_handle(cx).is_focused(window)));
        press_keys(cx, "tab");
        cx.update(|window, _| assert!(skip_focus.is_focused(window)));

        view.update(cx, |view, cx| {
            view.form_state.set_errors(HashMap::default());
            cx.notify();
        });
        press_keys(cx, "tab");
        cx.update(|window, _| assert!(continue_focus.is_focused(window)));
    }

    #[gpui::test]
    fn form_escape_skips(cx: &mut TestAppContext) {
        init_keyboard_test(cx);
        let (view, cx) = cx.add_window_view(|window, cx| {
            TestElicitationView::new(
                acp::ElicitationSchema::new().string("other", false),
                window,
                cx,
            )
        });
        let (editor, events) =
            view.read_with(cx, |view, _| (view.editor("other"), view.events.clone()));
        cx.update(|window, cx| window.focus(&editor.focus_handle(cx), cx));
        press_keys(cx, "escape");
        assert_eq!(*events.borrow(), ["cancel"]);
    }

    #[gpui::test]
    fn form_choices_are_keyboard_accessible(cx: &mut TestAppContext) {
        init_keyboard_test(cx);
        let (view, cx) = cx.add_window_view(|window, cx| {
            TestElicitationView::new(
                acp::ElicitationSchema::new()
                    .string("answer", false)
                    .property("boolean", acp::BooleanPropertySchema::new(), false)
                    .property(
                        "choice",
                        acp::StringPropertySchema::new()
                            .enum_values(vec!["first".into(), "second".into()]),
                        false,
                    )
                    .property(
                        "multiple",
                        acp::MultiSelectPropertySchema::new(vec!["first".into(), "second".into()]),
                        false,
                    ),
                window,
                cx,
            )
        });
        let (editor, events) =
            view.read_with(cx, |view, _| (view.editor("answer"), view.events.clone()));
        cx.update(|window, cx| window.focus(&editor.focus_handle(cx), cx));
        // Space picks the focused choice; Enter on a choice continues, as in Cursor.
        press_keys(cx, "tab space tab space tab space tab space tab space enter");
        assert_eq!(
            *events.borrow(),
            [
                "boolean: true",
                "choice: first",
                "choice: second",
                "multiple: first = true",
                "multiple: second = true",
                "submit",
            ]
        );
    }

    #[gpui::test]
    fn form_single_select_other_is_exclusive(cx: &mut TestAppContext) {
        init_keyboard_test(cx);
        let schema = acp::ElicitationSchema::new()
            .property(
                "choice",
                acp::StringPropertySchema::new()
                    .enum_values(vec!["first".into(), "second".into()])
                    .default_value("first"),
                false,
            )
            .string("choice_other", false);
        let (view, cx) = cx.add_window_view(|window, cx| {
            TestElicitationView::new(schema.clone(), window, cx)
        });
        let bounds = cx
            .debug_bounds("elicitation-select-other-0-choice")
            .expect("Other row should be visible");
        let badge = gpui::point(bounds.origin.x + px(12.), bounds.center().y);
        cx.simulate_click(badge, gpui::Modifiers::default());
        view.read_with(cx, |view, cx| {
            let form = &view.form_state;
            assert!(matches!(
                form.fields.get("choice"),
                Some(ElicitationFieldState::SingleSelect { selection, .. })
                    if matches!(selection.read(cx), SingleSelection::Other)
            ));
            assert!(!form.is_answered(&schema, cx));
        });

        cx.simulate_input("custom");
        view.read_with(cx, |view, cx| {
            let content = view.form_state.collect(&schema, cx).expect("valid answer");
            assert_eq!(content.get("choice"), None);
            assert_eq!(content.get("choice_other"), Some(&"custom".into()));
        });

        view.update(cx, |view, cx| {
            view.form_state.set_single_select("choice", "second".into(), cx);
            let content = view.form_state.collect(&schema, cx).expect("valid answer");
            assert_eq!(content.get("choice"), Some(&"second".into()));
            assert_eq!(content.get("choice_other"), None);
        });

        cx.simulate_input("x");
        view.read_with(cx, |view, cx| {
            let content = view.form_state.collect(&schema, cx).expect("valid answer");
            assert_eq!(content.get("choice"), None);
            assert_eq!(content.get("choice_other"), Some(&"customx".into()));
        });
    }

    #[gpui::test]
    fn form_enter_moves_to_next_unanswered_question(cx: &mut TestAppContext) {
        init_keyboard_test(cx);
        let (view, cx) = cx.add_window_view(|window, cx| {
            TestElicitationView::new(
                acp::ElicitationSchema::new()
                    .property(
                        "q01",
                        acp::StringPropertySchema::new().enum_values(vec!["a".into(), "b".into()]),
                        true,
                    )
                    .property(
                        "q02",
                        acp::StringPropertySchema::new().enum_values(vec!["a".into(), "b".into()]),
                        false,
                    )
                    .string("q02_other", false),
                window,
                cx,
            )
        });
        let (other, events, active) = view.read_with(cx, |view, _| {
            (
                view.editor("q02_other"),
                view.events.clone(),
                view.form_state.questions.active.clone(),
            )
        });
        cx.update(|window, cx| window.focus(&other.focus_handle(cx), cx));

        press_keys(cx, "enter");
        assert_eq!(active.get(), 1);
        press_keys(cx, "enter");
        assert_eq!(active.get(), 0, "wraps around to an earlier unanswered question");

        cx.simulate_input("z");
        view.update(cx, |view, cx| {
            view.form_state.set_single_select("q01", "a".to_string(), cx);
            cx.notify();
        });
        press_keys(cx, "enter");
        assert_eq!(*events.borrow(), ["submit"]);
    }

    #[gpui::test]
    fn tab_navigation_between_form_and_url_cards(cx: &mut TestAppContext) {
        struct Cards {
            form: Entity<TestElicitationView>,
            url: Entity<TestElicitationView>,
        }

        impl Render for Cards {
            fn render(
                &mut self,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> impl IntoElement {
                v_flex().child(self.form.clone()).child(self.url.clone())
            }
        }

        init_keyboard_test(cx);
        let (cards, cx) = cx.add_window_view(|window, cx| Cards {
            form: cx.new(|cx| {
                TestElicitationView::new(
                    acp::ElicitationSchema::new().string("other", false),
                    window,
                    cx,
                )
            }),
            url: cx.new(|cx| {
                let mut view = TestElicitationView::new(acp::ElicitationSchema::new(), window, cx);
                view.elicitation.id = ElicitationEntryId("url-test".into());
                view.elicitation.request = acp::CreateElicitationRequest::new(
                    acp::ElicitationUrlMode::new(
                        preview_request_scope(1),
                        acp::ElicitationId::new("url-test"),
                        "https://example.com/authorize",
                    ),
                    "授权访问。",
                );
                view
            }),
        });
        let (form, url) = cards.read_with(cx, |cards, _| (cards.form.clone(), cards.url.clone()));
        let (editor, form_events) =
            form.read_with(cx, |form, _| (form.editor("other"), form.events.clone()));
        let url_events = url.read_with(cx, |url, _| url.events.clone());
        cx.update(|window, cx| window.focus(&editor.focus_handle(cx), cx));

        press_keys(cx, "tab enter");
        assert_eq!(*form_events.borrow(), ["cancel"]);
        press_keys(cx, "tab tab enter");
        assert_eq!(
            *url_events.borrow(),
            ["open: https://example.com/authorize", "submit"]
        );

        press_keys(cx, "shift-tab enter");
        assert_eq!(*form_events.borrow(), ["cancel", "submit"]);
        press_keys(cx, "shift-tab enter");
        assert_eq!(*form_events.borrow(), ["cancel", "submit", "cancel"]);
        press_keys(cx, "shift-tab");
        cx.update(|window, cx| assert!(editor.focus_handle(cx).is_focused(window)));

        url.update(cx, |url, cx| {
            url.elicitation.status = ElicitationStatus::Accepted;
            cx.notify();
        });
        press_keys(cx, "tab tab tab enter tab enter");
        assert_eq!(
            *url_events.borrow(),
            [
                "open: https://example.com/authorize",
                "submit",
                "open: https://example.com/authorize",
                "dismiss",
            ]
        );
        assert_eq!(*form_events.borrow(), ["cancel", "submit", "cancel"]);
    }

    #[test]
    fn string_validation_rejects_email_format_mismatch() {
        let schema = acp::StringPropertySchema::email();

        validate_string_value("电子邮件".into(), &schema, None, "user@example.com")
            .expect("valid email should be accepted");
        assert_eq!(
            validate_string_value("电子邮件".into(), &schema, None, "not-an-email")
                .expect_err("invalid email should be rejected")
                .to_string(),
            "电子邮件必须是有效的电子邮件地址"
        );

        let format = acp::StringFormat::Other("future-email".into());
        assert_eq!(string_format_json_name(&format), None);
        assert_eq!(string_format_label(&format), None);
        let schema = acp::StringPropertySchema::new().format(format);
        validate_string_value("电子邮件".into(), &schema, None, "not-an-email")
            .expect("unknown formats should be annotations");

        let pattern = Some("^prod-[0-9]+$");
        validate_string_value("电子邮件".into(), &schema, pattern, "prod-42")
            .expect("known constraints should still apply alongside unknown formats");
        assert_eq!(
            validate_string_value("电子邮件".into(), &schema, pattern, "not-an-email")
                .expect_err("unknown formats should not bypass known constraints")
                .to_string(),
            "电子邮件与请求的模式不匹配"
        );
    }

    #[test]
    fn string_validation_only_uses_v1_patterns() {
        use acp_thread::elicitation::{ElicitationRequest, request_from_v1};

        let request = serde_json::json!({
            "mode": "form",
            "sessionId": "session",
            "message": "Choose an environment",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "environment": { "type": "string", "minLength": 3, "pattern": "^prod-[0-9]+$" }
                }
            }
        });
        let legacy = request_from_v1(serde_json::from_value(request.clone()).expect("v1 request"))
            .expect("converted v1 request");
        let current = ElicitationRequest::from(
            serde_json::from_value::<acp::CreateElicitationRequest>(request).expect("v2 request"),
        );
        for (request, accepts_other_environment) in [(legacy, false), (current, true)] {
            let acp::ElicitationMode::Form(mode) = request.request.mode else {
                panic!("expected form");
            };
            let mut submission = ElicitationFormSubmission {
                fields: HashMap::default(),
                v1_string_patterns: Arc::new(request.v1_string_patterns),
            };
            for (value, valid) in [
                ("prod-42", true),
                ("dev-42", accepts_other_environment),
                ("x", false),
            ] {
                submission.fields.insert(
                    "environment".into(),
                    ElicitationFieldValue::Text(value.into()),
                );
                assert_eq!(submission.validate(&mode.requested_schema).is_ok(), valid);
            }
        }
    }

    #[test]
    fn string_validation_supports_bounded_advanced_patterns() {
        let schema = acp::StringPropertySchema::new();
        let pattern = Some(r"^prod-(?=[0-9]+$)([0-9])\1$");

        validate_string_value("环境".into(), &schema, pattern, "prod-44")
            .expect("lookahead and backreference should be accepted");
        assert_eq!(
            validate_string_value("环境".into(), &schema, pattern, "prod-45")
                .expect_err("backreference mismatch should be rejected")
                .to_string(),
            "环境与请求的模式不匹配"
        );
    }

    #[test]
    fn string_validation_rejects_patterns_outside_resource_limits() {
        let schema = acp::StringPropertySchema::new();
        let oversized_pattern = "a".repeat(MAX_ELICITATION_PATTERN_BYTES + 1);
        assert_eq!(
            validate_string_value("值".into(), &schema, Some(&oversized_pattern), "a")
                .expect_err("oversized pattern should be rejected")
                .to_string(),
            "值包含无效的验证模式"
        );

        let oversized_value = "a".repeat(MAX_ELICITATION_PATTERN_INPUT_BYTES + 1);
        assert_eq!(
            validate_string_value("值".into(), &schema, Some(".*"), &oversized_value)
                .expect_err("oversized pattern input should be rejected")
                .to_string(),
            "值过长,无法安全验证"
        );
    }

    #[test]
    fn number_validation_rejects_non_finite_values() {
        let schema = acp::NumberPropertySchema::new();

        assert_eq!(
            validate_number_value("金额".into(), &schema, "42.5")
                .expect("finite number should be accepted"),
            42.5
        );

        for value in ["NaN", "inf", "-inf", "1e309"] {
            assert_eq!(
                validate_number_value("金额".into(), &schema, value)
                    .expect_err("non-finite number should be rejected")
                    .to_string(),
                "金额必须是有限数字"
            );
        }
    }

    #[test]
    fn should_render_pending_and_accepted_url_elicitations() {
        let pending = Elicitation {
            id: ElicitationEntryId("pending".into()),
            request: acp::CreateElicitationRequest::new(
                acp::ElicitationFormMode::new(
                    preview_request_scope(0),
                    acp::ElicitationSchema::new(),
                ),
                "审查此请求。",
            ),
            v1_string_patterns: BTreeMap::new(),
            status: pending_status(),
        };
        assert!(should_render_elicitation(&pending));

        let accepted_url = Elicitation {
            id: ElicitationEntryId("accepted-url".into()),
            request: acp::CreateElicitationRequest::new(
                acp::ElicitationUrlMode::new(
                    preview_request_scope(1),
                    acp::ElicitationId::new("accepted-url"),
                    "https://auth.example.com/device",
                ),
                "在浏览器中授权 Weft。",
            ),
            v1_string_patterns: BTreeMap::new(),
            status: ElicitationStatus::Accepted,
        };
        assert!(should_render_elicitation(&accepted_url));

        let accepted_form = Elicitation {
            id: ElicitationEntryId("accepted-form".into()),
            request: acp::CreateElicitationRequest::new(
                acp::ElicitationFormMode::new(
                    preview_request_scope(2),
                    acp::ElicitationSchema::new(),
                ),
                "审查此请求。",
            ),
            v1_string_patterns: BTreeMap::new(),
            status: ElicitationStatus::Accepted,
        };
        assert!(!should_render_elicitation(&accepted_form));

        let pending_unknown = Elicitation {
            id: ElicitationEntryId("pending-unknown".into()),
            request: acp::CreateElicitationRequest::new(
                acp::OtherElicitationMode::new("future", preview_request_scope(3), IndexMap::new()),
                "使用未来的输入模式。",
            ),
            v1_string_patterns: BTreeMap::new(),
            status: pending_status(),
        };
        assert!(!should_render_elicitation(&pending_unknown));
    }

    #[test]
    fn url_host_presentation_shows_destination() {
        assert_eq!(
            url_host_presentation("https://auth.example.com/device"),
            Some(UrlHostPresentation {
                host: "auth.example.com".to_string(),
            })
        );
    }

    #[test]
    fn display_url_segments_never_elide_url_characters() {
        let url = format!(
            "https://auth.example.com/oauth/authorize?state={}",
            "a".repeat(MAX_URL_DISPLAY_SEGMENT_CHARS * 2)
        );

        let display_url_segments = display_url_segments(&url)
            .into_iter()
            .map(|segment| segment.to_string())
            .collect::<Vec<_>>();
        assert!(display_url_segments.len() > 1);
        assert!(
            !display_url_segments
                .iter()
                .any(|segment| segment.contains('…'))
        );
        assert!(
            display_url_segments
                .iter()
                .all(|segment| segment.chars().count() <= MAX_URL_DISPLAY_SEGMENT_CHARS)
        );
        assert_eq!(display_url_segments.concat(), url);
    }

    #[test]
    fn display_url_segments_use_larger_url_boundaries() {
        let url = "https://auth.example.com/oauth/authorize?client_id=zed-desktop&scope=repository";

        let display_url_segments = display_url_segments(url)
            .into_iter()
            .map(|segment| segment.to_string())
            .collect::<Vec<_>>();
        assert_eq!(display_url_segments.concat(), url);
        assert_eq!(display_url_segments[0], "https://auth.example.com/");
        assert!(
            display_url_segments
                .iter()
                .any(|segment| segment.ends_with('?'))
        );
        assert!(
            display_url_segments
                .iter()
                .any(|segment| segment.ends_with('&'))
        );
    }

    #[test]
    fn single_select_options_include_titled_descriptions() {
        let schema = acp::StringPropertySchema::new().one_of(vec![
            acp::EnumOption::new("production", "生产环境").description("使用实时资源"),
        ]);

        let options = single_select_options(&schema);

        let [option] = options.as_slice() else {
            panic!("预期一个选项,实际得到 {}", options.len());
        };
        assert_eq!(option.value, "production");
        assert_eq!(option.label.to_string(), "生产环境");
        assert_eq!(
            option
                .description
                .as_ref()
                .map(|description| description.to_string()),
            Some("使用实时资源".to_string())
        );
    }

    #[test]
    fn multi_select_options_include_titled_descriptions() {
        let schema = acp::MultiSelectPropertySchema::titled(vec![
            acp::EnumOption::new("repository", "仓库访问权限").description("读取和更新仓库"),
        ]);

        let options = multi_select_options(&schema);

        let [option] = options.as_slice() else {
            panic!("预期一个选项,实际得到 {}", options.len());
        };
        assert_eq!(option.value, "repository");
        assert_eq!(option.label.to_string(), "仓库访问权限");
        assert_eq!(
            option
                .description
                .as_ref()
                .map(|description| description.to_string()),
            Some("读取和更新仓库".to_string())
        );
    }

    #[gpui::test]
    async fn form_state_preserves_string_whitespace(cx: &mut TestAppContext) {
        crate::conversation_view::tests::init_test(cx);

        let metadata = |level: &str| {
            serde_json::Map::from_iter([(
                "fixture".into(),
                serde_json::json!({"level": level, "nested": [null, {"enabled": true}]}),
            )])
        };
        let mut scopes = acp::MultiSelectPropertySchema::titled(vec![
            acp::EnumOption::new("repository", "仓库")
                .description("读取仓库")
                .meta(metadata("item-choice")),
        ])
        .default_value(vec!["repository".into()])
        .meta(metadata("array-property"));
        let acp::MultiSelectItems::Titled(items) = &mut scopes.items else {
            panic!("expected titled items");
        };
        items.meta = Some(metadata("items"));
        let schema = acp::ElicitationSchema::new()
            .meta(metadata("schema"))
            .property(
                "token",
                acp::StringPropertySchema::new()
                    .title("令牌")
                    .default_value("  secret  ")
                    .format(acp::StringFormat::Other("future-token".into()))
                    .meta(metadata("string-property")),
                true,
            )
            .property(
                "environment",
                acp::StringPropertySchema::new()
                    .one_of(vec![
                        acp::EnumOption::new("production", "生产环境")
                            .description("使用实时资源")
                            .meta(metadata("choice")),
                    ])
                    .default_value("production")
                    .meta(metadata("select-property")),
                true,
            )
            .property("scopes", scopes, true);
        let request = acp::CreateElicitationRequest::new(
            acp::ElicitationFormMode::new(preview_request_scope(0), schema),
            "提供令牌和访问选项",
        )
        .meta(metadata("request"));
        let expected_content = IndexMap::from([
            (
                "token".into(),
                acp::ElicitationContentValue::from("  secret  "),
            ),
            (
                "environment".into(),
                acp::ElicitationContentValue::from("production"),
            ),
            (
                "scopes".into(),
                acp::ElicitationContentValue::from(vec!["repository".to_string()]),
            ),
        ]);
        let store = cx.update(|cx| cx.new(|_| acp_thread::ElicitationStore::default()));
        let (elicitation_id, response_task) = store.update(cx, |store, cx| {
            store
                .request_elicitation_with_id(request.clone(), cx)
                .expect("form request should be accepted")
        });

        cx.add_window(|window, cx| {
            let schema = store.read_with(cx, |store, _cx| {
                let (_, elicitation) = store.elicitation(&elicitation_id).expect("stored form");
                assert_eq!(elicitation.request, request);
                let acp::ElicitationMode::Form(mode) = &elicitation.request.mode else {
                    panic!("expected form mode");
                };
                mode.requested_schema.clone()
            });
            let mut form_state = ElicitationFormState::new(&schema, window, cx);
            assert!(matches!(
                form_state.fields.get("token"),
                Some(ElicitationFieldState::Text(_))
            ));
            let submission = form_state
                .begin_submission(cx)
                .expect("submission should start");
            let content = submission
                .validate(&schema)
                .expect("unknown format annotations should not reject valid existing fields");
            assert_eq!(
                content.keys().collect::<Vec<_>>(),
                ["token", "environment", "scopes"]
            );
            assert!(form_state.validation_matches_current_values(&submission, cx));
            assert_eq!(content, expected_content);
            store.update(cx, |store, cx| {
                store.respond_to_elicitation(
                    &elicitation_id,
                    acp::CreateElicitationResponse::new(acp::ElicitationAction::Accept(
                        acp::ElicitationAcceptAction::new().content(content),
                    )),
                    cx,
                );
                let (_, elicitation) = store.elicitation(&elicitation_id).expect("submitted form");
                assert_eq!(elicitation.request, request);
                assert!(matches!(elicitation.status, ElicitationStatus::Accepted));
            });

            Editor::single_line(window, cx)
        });
        assert_eq!(
            response_task.await,
            acp::CreateElicitationResponse::new(acp::ElicitationAction::Accept(
                acp::ElicitationAcceptAction::new().content(expected_content),
            ))
        );
    }

    #[gpui::test]
    fn form_state_prevents_duplicate_submissions(cx: &mut TestAppContext) {
        crate::conversation_view::tests::init_test(cx);

        cx.add_window(|window, cx| {
            let schema = acp::ElicitationSchema::new().string("name", true);
            let mut form_state = ElicitationFormState::new(&schema, window, cx);

            assert!(form_state.begin_submission(cx).is_some());
            assert!(form_state.begin_submission(cx).is_none());

            form_state.set_errors(HashMap::default());
            assert!(form_state.begin_submission(cx).is_some());

            Editor::single_line(window, cx)
        });
    }

    #[gpui::test]
    fn form_state_discards_validation_for_stale_values(cx: &mut TestAppContext) {
        crate::conversation_view::tests::init_test(cx);

        cx.add_window(|window, cx| {
            let schema = acp::ElicitationSchema::new().property(
                "name",
                acp::StringPropertySchema::new().default_value("before"),
                true,
            );
            let mut form_state = ElicitationFormState::new(&schema, window, cx);
            let submission = form_state
                .begin_submission(cx)
                .expect("first submission should start");
            let editor = match form_state.fields.get("name") {
                Some(ElicitationFieldState::Text(editor)) => editor.clone(),
                _ => panic!("expected a text field"),
            };

            editor.update(cx, |editor, cx| editor.set_text("after", window, cx));

            assert!(!form_state.validation_matches_current_values(&submission, cx));
            assert!(form_state.begin_submission(cx).is_some());

            Editor::single_line(window, cx)
        });
    }

    #[gpui::test]
    fn form_state_discards_invalid_optional_single_select_default(cx: &mut TestAppContext) {
        crate::conversation_view::tests::init_test(cx);

        cx.add_window(|window, cx| {
            let schema = acp::ElicitationSchema::new().property(
                "environment",
                acp::StringPropertySchema::new()
                    .title("环境")
                    .enum_values(vec!["production".to_string(), "staging".to_string()])
                    .default_value("development"),
                false,
            );
            let form_state = ElicitationFormState::new(&schema, window, cx);
            let content = form_state
                .collect(&schema, cx)
                .expect("invalid optional default should be ignored");

            assert_eq!(content.get("environment"), None);

            Editor::single_line(window, cx)
        });
    }

    #[gpui::test]
    fn form_state_skips_unrenderable_optional_properties_and_invalid_defaults(
        cx: &mut TestAppContext,
    ) {
        crate::conversation_view::tests::init_test(cx);

        cx.add_window(|window, cx| {
            let schema: acp::ElicitationSchema = serde_json::from_value(serde_json::json!({
                "type": "object",
                "properties": {
                    "when": {"type": "_future"},
                    "labels": {"type": "array", "items": {"type": "_future"}},
                    "code": {"type": "string", "minLength": 4, "default": "abc"},
                    "count": {"type": "integer", "minimum": 1, "default": 0},
                    "ratio": {"type": "number", "maximum": 1, "default": 2},
                    "tags": {
                        "type": "array",
                        "items": {"type": "string", "enum": ["a", "b"]},
                        "default": ["a", "c"],
                    },
                },
            }))
            .expect("form schema");
            let form_state = ElicitationFormState::new(&schema, window, cx);
            assert!(!form_state.fields.contains_key("when"));
            assert!(!form_state.fields.contains_key("labels"));
            let content = form_state
                .collect(&schema, cx)
                .expect("invalid defaults should be ignored");

            assert!(content.is_empty(), "{content:?}");

            Editor::single_line(window, cx)
        });
    }

    #[gpui::test]
    fn form_state_leaves_required_single_select_unselected(cx: &mut TestAppContext) {
        crate::conversation_view::tests::init_test(cx);

        cx.add_window(|window, cx| {
            let schema = acp::ElicitationSchema::new().property(
                "environment",
                acp::StringPropertySchema::new()
                    .title("环境")
                    .enum_values(vec!["production".to_string(), "staging".to_string()])
                    .default_value("development"),
                true,
            );
            let form_state = ElicitationFormState::new(&schema, window, cx);
            let errors = form_state
                .collect(&schema, cx)
                .expect_err("required select must be picked by the user");

            assert_eq!(
                errors
                    .get("environment")
                    .expect("environment should have an error")
                    .to_string(),
                "环境是必填项"
            );

            Editor::single_line(window, cx)
        });
    }

    #[gpui::test]
    fn form_state_waits_for_every_question(cx: &mut TestAppContext) {
        crate::conversation_view::tests::init_test(cx);

        cx.add_window(|window, cx| {
            let schema = acp::ElicitationSchema::new()
                .property(
                    "q01",
                    acp::StringPropertySchema::new().enum_values(vec!["a".into(), "b".into()]),
                    true,
                )
                .property(
                    "q02",
                    acp::MultiSelectPropertySchema::new(vec!["x".into(), "y".into()]),
                    false,
                )
                .string("q02_other", false)
                .string("note", false);
            let mut form_state = ElicitationFormState::new(&schema, window, cx);
            assert!(!form_state.is_answered(&schema, cx));

            form_state.set_single_select("q01", "a".to_string(), cx);
            assert!(
                !form_state.is_answered(&schema, cx),
                "an optional choice with an Other field still needs an answer"
            );

            let Some(ElicitationFieldState::Text(other)) = form_state.fields.get("q02_other") else {
                panic!("q02_other should be a text field");
            };
            other.update(cx, |editor, cx| editor.set_text("z", window, cx));
            assert!(
                form_state.is_answered(&schema, cx),
                "typed Other text answers the choice, and plain optional fields never block"
            );

            Editor::single_line(window, cx)
        });
    }

    #[gpui::test]
    fn form_state_rejects_invalid_single_select_value(cx: &mut TestAppContext) {
        crate::conversation_view::tests::init_test(cx);

        cx.add_window(|window, cx| {
            let schema = acp::ElicitationSchema::new().property(
                "environment",
                acp::StringPropertySchema::new()
                    .title("环境")
                    .enum_values(vec!["production".to_string(), "staging".to_string()]),
                false,
            );
            let mut form_state = ElicitationFormState::new(&schema, window, cx);
            form_state.set_single_select("environment", "development".to_string(), cx);

            let errors = form_state
                .collect(&schema, cx)
                .expect_err("invalid selected value should be rejected");
            assert_eq!(
                errors
                    .get("environment")
                    .expect("environment should have an error")
                    .to_string(),
                "环境必须是提供的选项之一"
            );

            Editor::single_line(window, cx)
        });
    }

    #[gpui::test]
    fn form_state_reports_all_validation_errors(cx: &mut TestAppContext) {
        crate::conversation_view::tests::init_test(cx);

        cx.add_window(|window, cx| {
            let schema = acp::ElicitationSchema::new()
                .string("account", true)
                .property(
                    "age",
                    acp::IntegerPropertySchema::new().title("年龄").minimum(18),
                    true,
                )
                .property(
                    "environment",
                    acp::StringPropertySchema::new()
                        .title("环境")
                        .enum_values(vec!["production".to_string(), "staging".to_string()]),
                    false,
                );
            let mut form_state = ElicitationFormState::new(&schema, window, cx);
            if let Some(ElicitationFieldState::Text(editor)) = form_state.fields.get("age") {
                editor.update(cx, |editor, cx| editor.set_text("abc", window, cx));
            }
            form_state.set_single_select("environment", "development".to_string(), cx);

            let errors = form_state
                .collect(&schema, cx)
                .expect_err("all invalid fields should be reported");
            assert_eq!(
                errors
                    .get("account")
                    .expect("account should have an error")
                    .to_string(),
                "账户是必填项"
            );
            assert_eq!(
                errors
                    .get("age")
                    .expect("age should have an error")
                    .to_string(),
                "年龄必须是整数"
            );
            assert_eq!(
                errors
                    .get("environment")
                    .expect("environment should have an error")
                    .to_string(),
                "环境必须是提供的选项之一"
            );

            Editor::single_line(window, cx)
        });
    }
}

#[derive(RegisterComponent)]
pub struct ElicitationCardPreview;

impl Component for ElicitationCardPreview {
    fn scope() -> ComponentScope {
        ComponentScope::Agent
    }

    fn description() -> &'static str {
        "代理面板中呈现的 ACP 请求卡片。"
    }

    fn preview(window: &mut Window, cx: &mut App) -> AnyElement {
        v_flex()
            .gap_6()
            .children([
                example_group_with_title(
                    "表单请求",
                    vec![
                        single_example(
                            "待处理表单",
                            render_form_preview(0, pending_status(), &[], window, cx),
                        )
                        .width(px(640.)),
                        single_example(
                            "验证错误",
                            render_form_preview(
                                1,
                                pending_status(),
                                &[
                                    ("account_name", "账户名是必填项"),
                                    ("environment", "选择环境"),
                                    ("scopes", "至少选择一个访问范围"),
                                ],
                                window,
                                cx,
                            ),
                        )
                        .width(px(640.)),
                    ],
                )
                .into_any_element(),
                example_group_with_title(
                    "URL 请求",
                    vec![
                        single_example(
                            "URL 授权",
                            render_url_preview(3, pending_status(), window, cx),
                        )
                        .width(px(640.)),
                    ],
                )
                .into_any_element(),
                example_group_with_title(
                    "终端状态",
                    vec![
                        single_example(
                            "已拒绝",
                            render_form_preview(6, ElicitationStatus::Declined, &[], window, cx),
                        )
                        .width(px(640.)),
                        single_example(
                            "已取消",
                            render_form_preview(7, ElicitationStatus::Canceled, &[], window, cx),
                        )
                        .width(px(640.)),
                    ],
                )
                .into_any_element(),
            ])
            .into_any_element()
    }
}

fn render_form_preview(
    entry_ix: usize,
    status: ElicitationStatus,
    field_errors: &[(&'static str, &'static str)],
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let request = acp::CreateElicitationRequest::new(
        acp::ElicitationFormMode::new(preview_request_scope(entry_ix), preview_form_schema()),
        "选择 Weft 应如何连接到此账户。",
    );
    let mut form_state = matches!(status, ElicitationStatus::Pending { .. }).then(|| {
        let acp::ElicitationMode::Form(mode) = &request.mode else {
            unreachable!();
        };
        ElicitationFormState::new(&mode.requested_schema, window, cx)
    });
    if let Some(form_state) = &mut form_state {
        for (field_name, error) in field_errors {
            form_state.set_field_error(*field_name, *error);
        }
    }

    render_preview_card(entry_ix, request, status, form_state.as_ref(), cx)
}

fn preview_url() -> &'static str {
    "https://auth.example.com/oauth/authorize?client_id=zed-desktop&redirect_uri=zed%3A%2F%2Fagent%2Facp%2Fcallback&scope=profile%20repository%20terminal&state=9b8b0a873a1e4b57b7f9f7b6d2d3d0f4"
}

fn render_url_preview(
    entry_ix: usize,
    status: ElicitationStatus,
    _window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let request = acp::CreateElicitationRequest::new(
        acp::ElicitationUrlMode::new(
            preview_request_scope(entry_ix),
            acp::ElicitationId::new(format!("preview-url-{entry_ix}")),
            preview_url(),
        ),
        "在浏览器中授权 Weft 以完成登录。",
    );

    render_preview_card(entry_ix, request, status, None, cx)
}

fn render_preview_card(
    entry_ix: usize,
    request: acp::CreateElicitationRequest,
    status: ElicitationStatus,
    form_state: Option<&ElicitationFormState>,
    cx: &App,
) -> AnyElement {
    let elicitation = Elicitation {
        id: ElicitationEntryId(format!("preview-elicitation-{entry_ix}").into()),
        request,
        v1_string_patterns: BTreeMap::new(),
        status,
    };

    div()
        .w_full()
        .max_w(px(640.))
        .child(
            ElicitationCard::new(
                entry_ix,
                &elicitation,
                "示例代理".into(),
                form_state,
                ElicitationCardHandlers::noop(),
            )
            .render(cx),
        )
        .into_any_element()
}

fn pending_status() -> ElicitationStatus {
    let (respond_tx, _response_rx) = oneshot::channel();
    ElicitationStatus::Pending { respond_tx }
}

fn preview_request_scope(index: usize) -> acp::ElicitationRequestScope {
    acp::ElicitationRequestScope::new(acp::RequestId::Number(index as i64))
}

fn preview_form_schema() -> acp::ElicitationSchema {
    acp::ElicitationSchema::new()
        .property(
            "account_name",
            acp::StringPropertySchema::new()
                .title("账户名")
                .description("用于在代理面板中标记此连接。")
                .default_value("工作"),
            true,
        )
        .property(
            "environment",
            acp::StringPropertySchema::new()
                .title("环境")
                .description("选择此凭据应针对的环境。")
                .one_of(vec![
                    acp::EnumOption::new("production", "生产环境")
                        .description("使用实时账户和生产资源。"),
                    acp::EnumOption::new("staging", "预发布环境")
                        .description("首先根据预发布数据验证更改。"),
                    acp::EnumOption::new("development", "开发环境"),
                ])
                .default_value("staging"),
            true,
        )
        .property(
            "scopes",
            acp::MultiSelectPropertySchema::titled(vec![
                acp::EnumOption::new("profile", "配置文件")
                    .description("读取账户身份和基本个人资料详情。"),
                acp::EnumOption::new("repository", "仓库访问权限")
                    .description("读取和更新连接到此账户的仓库。"),
                acp::EnumOption::new("terminal", "终端命令"),
            ])
            .title("访问权限")
            .description("选择代理在此授权中可以使用的内容。")
            .min_items(1)
            .default_value(vec!["profile".to_string(), "repository".to_string()]),
            true,
        )
        .property(
            "remember",
            acp::BooleanPropertySchema::new()
                .title("记住授权")
                .description("存储此授权以供将来的会话使用。")
                .default_value(true),
            false,
        )
}

fn single_select_options(schema: &acp::StringPropertySchema) -> Vec<ElicitationOption> {
    if let Some(options) = &schema.one_of {
        return options
            .iter()
            .map(|option| ElicitationOption {
                value: option.value.clone(),
                label: SharedString::from(option.title.clone()),
                description: option.description.clone().map(SharedString::from),
            })
            .collect();
    }

    schema
        .enum_values
        .as_deref()
        .unwrap_or_default()
        .iter()
        .map(|value| ElicitationOption {
            value: value.clone(),
            label: SharedString::from(value.clone()),
            description: None,
        })
        .collect()
}

fn single_select_default_value(
    schema: &acp::StringPropertySchema,
    options: &[ElicitationOption],
) -> Option<String> {
    schema
        .default
        .as_ref()
        .filter(|default| {
            options
                .iter()
                .any(|option| option.value.as_str() == default.as_str())
        })
        .cloned()
}

/// A default with an unknown value or the wrong number of selections doesn't match its schema
/// and is ignored.
fn multi_select_default_value(schema: &acp::MultiSelectPropertySchema) -> Option<Vec<String>> {
    let default = schema.default.as_ref()?;
    let options = multi_select_options(schema);
    let all_offered = default
        .iter()
        .all(|value| options.iter().any(|option| &option.value == value));
    let count = default.len() as u64;
    let count_allowed = schema.min_items.is_none_or(|min_items| count >= min_items)
        && schema.max_items.is_none_or(|max_items| count <= max_items);
    (all_offered && count_allowed).then(|| default.clone())
}

fn multi_select_options(schema: &acp::MultiSelectPropertySchema) -> Vec<ElicitationOption> {
    match &schema.items {
        acp::MultiSelectItems::String(items) => items
            .values
            .iter()
            .map(|value| ElicitationOption {
                value: value.clone(),
                label: SharedString::from(value.clone()),
                description: None,
            })
            .collect(),
        acp::MultiSelectItems::Titled(items) => items
            .options
            .iter()
            .map(|option| ElicitationOption {
                value: option.value.clone(),
                label: SharedString::from(option.title.clone()),
                description: option.description.clone().map(SharedString::from),
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn validate_number_value(
    title: SharedString,
    schema: &acp::NumberPropertySchema,
    value: &str,
) -> Result<f64, SharedString> {
    let parsed = value
        .parse::<f64>()
        .map_err(|_| SharedString::from(format!("{title}必须是数字")))?;
    if !parsed.is_finite() {
        return Err(format!("{title}必须是有限数字").into());
    }
    if let Some(minimum) = schema.minimum
        && parsed < minimum
    {
        return Err(format!("{title}必须至少为 {minimum}").into());
    }
    if let Some(maximum) = schema.maximum
        && parsed > maximum
    {
        return Err(format!("{title}必须至多为 {maximum}").into());
    }

    Ok(parsed)
}

fn validate_integer_value(
    title: SharedString,
    schema: &acp::IntegerPropertySchema,
    value: &str,
) -> Result<i64, SharedString> {
    let parsed = value
        .parse::<i64>()
        .map_err(|_| SharedString::from(format!("{title}必须是整数")))?;
    if let Some(minimum) = schema.minimum
        && parsed < minimum
    {
        return Err(format!("{title}必须至少为 {minimum}").into());
    }
    if let Some(maximum) = schema.maximum
        && parsed > maximum
    {
        return Err(format!("{title}必须至多为 {maximum}").into());
    }

    Ok(parsed)
}

fn validate_string_value(
    title: SharedString,
    schema: &acp::StringPropertySchema,
    v1_pattern: Option<&str>,
    value: &str,
) -> Result<(), SharedString> {
    let length = value.chars().count();
    if schema
        .min_length
        .is_some_and(|min_length| length < min_length as usize)
    {
        return Err(format!("{title}太短").into());
    }
    if schema
        .max_length
        .is_some_and(|max_length| length > max_length as usize)
    {
        return Err(format!("{title}太长").into());
    }

    validate_string_pattern_and_format(title, schema, v1_pattern, value)
}

fn validate_single_select_value(
    title: SharedString,
    schema: &acp::StringPropertySchema,
    value: &str,
) -> Result<(), SharedString> {
    let options = single_select_options(schema);
    if options.iter().any(|option| option.value.as_str() == value) {
        Ok(())
    } else {
        Err(format!("{title}必须是提供的选项之一").into())
    }
}

const MAX_ELICITATION_PATTERN_BYTES: usize = 16 * 1024;
const MAX_ELICITATION_PATTERN_INPUT_BYTES: usize = 1024 * 1024;
const ELICITATION_PATTERN_BACKTRACK_LIMIT: usize = 10_000;
const ELICITATION_PATTERN_COMPILED_SIZE_LIMIT: usize = 1024 * 1024;
const ELICITATION_PATTERN_DFA_SIZE_LIMIT: usize = 1024 * 1024;

fn validate_string_pattern_and_format(
    title: SharedString,
    schema: &acp::StringPropertySchema,
    v1_pattern: Option<&str>,
    value: &str,
) -> Result<(), SharedString> {
    let format = schema.format.as_ref().and_then(string_format_json_name);
    if v1_pattern.is_none() && format.is_none() {
        return Ok(());
    }
    if v1_pattern.is_some_and(|pattern| pattern.len() > MAX_ELICITATION_PATTERN_BYTES) {
        return Err(format!("{title}包含无效的验证模式").into());
    }
    if v1_pattern.is_some() && value.len() > MAX_ELICITATION_PATTERN_INPUT_BYTES {
        return Err(format!("{title}过长,无法安全验证").into());
    }

    let mut validation_schema = serde_json::Map::new();
    validation_schema.insert(
        "type".to_string(),
        serde_json::Value::String("string".into()),
    );
    if let Some(pattern) = v1_pattern {
        validation_schema.insert(
            "pattern".to_string(),
            serde_json::Value::String(pattern.into()),
        );
    }
    if let Some(format) = format {
        validation_schema.insert(
            "format".to_string(),
            serde_json::Value::String(format.into()),
        );
    }

    let validation_schema = serde_json::Value::Object(validation_schema);
    let validator = jsonschema::options()
        .should_validate_formats(true)
        .with_pattern_options(
            jsonschema::PatternOptions::fancy_regex()
                .backtrack_limit(ELICITATION_PATTERN_BACKTRACK_LIMIT)
                .size_limit(ELICITATION_PATTERN_COMPILED_SIZE_LIMIT)
                .dfa_size_limit(ELICITATION_PATTERN_DFA_SIZE_LIMIT),
        )
        .build(&validation_schema)
        .map_err(|_| {
            if v1_pattern.is_some() {
                format!("{title}包含无效的验证模式")
            } else {
                format!("{title}包含无效的验证格式")
            }
        })?;
    let value = serde_json::Value::String(value.to_string());
    if let Err(error) = validator.validate(&value) {
        if matches!(
            error.kind(),
            jsonschema::error::ValidationErrorKind::BacktrackLimitExceeded { .. }
        ) {
            return Err(format!("{title}的验证模式过于复杂").into());
        }
    } else {
        return Ok(());
    }

    match (
        v1_pattern.is_some(),
        schema.format.as_ref().and_then(string_format_label),
    ) {
        (true, Some(_)) => Err(format!("{title}与请求的约束不匹配").into()),
        (true, None) => Err(format!("{title}与请求的模式不匹配").into()),
        (false, Some(format)) => Err(format!("{title}必须是{format}").into()),
        (false, None) => Ok(()),
    }
}

fn string_format_json_name(format: &acp::StringFormat) -> Option<&'static str> {
    match format {
        acp::StringFormat::Email => Some("email"),
        acp::StringFormat::Uri => Some("uri"),
        acp::StringFormat::Date => Some("date"),
        acp::StringFormat::DateTime => Some("date-time"),
        _ => None,
    }
}

fn string_format_label(format: &acp::StringFormat) -> Option<&'static str> {
    match format {
        acp::StringFormat::Email => Some("有效的电子邮件地址"),
        acp::StringFormat::Uri => Some("有效的 URI"),
        acp::StringFormat::Date => Some("有效的日期"),
        acp::StringFormat::DateTime => Some("有效的日期和时间"),
        _ => None,
    }
}

fn property_title(name: &str, property: &acp::ElicitationPropertySchema) -> SharedString {
    let title = match property {
        acp::ElicitationPropertySchema::String(schema) => schema.title.as_deref(),
        acp::ElicitationPropertySchema::Number(schema) => schema.title.as_deref(),
        acp::ElicitationPropertySchema::Integer(schema) => schema.title.as_deref(),
        acp::ElicitationPropertySchema::Boolean(schema) => schema.title.as_deref(),
        acp::ElicitationPropertySchema::Array(schema) => schema.title.as_deref(),
        _ => None,
    };
    SharedString::from(title.unwrap_or(name).to_string())
}

fn is_inline_other_field(
    name: &str,
    properties: &IndexMap<String, acp::ElicitationPropertySchema>,
) -> bool {
    let is_text = matches!(properties.get(name), Some(acp::ElicitationPropertySchema::String(other))
        if single_select_options(other).is_empty());
    is_text
        && name
            .strip_suffix(OTHER_FIELD_SUFFIX)
            .and_then(|base| properties.get(base))
            .is_some_and(|base| match base {
                acp::ElicitationPropertySchema::String(base) => {
                    !single_select_options(base).is_empty()
                }
                acp::ElicitationPropertySchema::Array(base) => {
                    !multi_select_options(base).is_empty()
                }
                _ => false,
            })
}

fn option_letter(ix: usize) -> SharedString {
    match u8::try_from(ix) {
        Ok(ix) if ix < 26 => char::from(b'A' + ix).to_string().into(),
        _ => (ix + 1).to_string().into(),
    }
}

const QUESTION_TEXT_SIZE: LabelSize = LabelSize::Custom(Rems(13. / 16.));
const QUESTION_LABEL_WEIGHT: FontWeight = FontWeight(590.);

/// Cursor's primary and secondary text tones: inactive questions, and unpicked options once
/// a question has an answer, recede to the secondary tone.
fn question_text_color(is_primary: bool, cx: &App) -> Color {
    let foreground = cx.theme().colors().editor_foreground;
    Color::Custom(if is_primary {
        foreground
    } else {
        foreground.opacity(0.74)
    })
}

fn render_keybinding_hint(keybinding: &'static str) -> Div {
    div()
        .ml(px(2.))
        .text_size(rems_from_px(10.))
        .line_height(rems_from_px(13.))
        .opacity(0.5)
        .child(keybinding)
}

fn render_option_badge(letter: SharedString, is_selected: bool, has_error: bool, cx: &App) -> Div {
    let highlight = gpui::Hsla::from(rgb(0xf1b467));
    let border_color = if is_selected {
        highlight
    } else if has_error {
        Color::Error.color(cx)
    } else {
        // The theme's `border` is near the card's background; this matches Cursor's panel border.
        ThreadView::card_emphasized_border_color(cx)
    };

    div()
        .flex_none()
        .min_w(px(19.))
        .h(px(19.))
        .p(px(1.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(3.))
        .border_1()
        .border_color(border_color)
        .when(is_selected, |this| this.bg(highlight))
        .child(
            Label::new(letter)
                .size(LabelSize::Custom(rems_from_px(10.)))
                .weight(FontWeight::BOLD)
                .color(if is_selected {
                    Color::Custom(cx.theme().colors().editor_background)
                } else {
                    Color::Default
                }),
        )
}

fn property_description(property: &acp::ElicitationPropertySchema) -> Option<SharedString> {
    match property {
        acp::ElicitationPropertySchema::String(schema) => schema.description.clone(),
        acp::ElicitationPropertySchema::Number(schema) => schema.description.clone(),
        acp::ElicitationPropertySchema::Integer(schema) => schema.description.clone(),
        acp::ElicitationPropertySchema::Boolean(schema) => schema.description.clone(),
        acp::ElicitationPropertySchema::Array(schema) => schema.description.clone(),
        _ => None,
    }
    .map(SharedString::from)
}

type RespondHandler = Rc<dyn Fn(ElicitationEntryId, &mut Window, &mut App)>;
type OpenUrlHandler = Rc<dyn Fn(ElicitationEntryId, String, &mut Window, &mut App)>;
type BooleanHandler = Rc<dyn Fn(ElicitationEntryId, String, bool, &mut App)>;
type SelectHandler = Rc<dyn Fn(ElicitationEntryId, String, String, &mut App)>;
type MultiSelectHandler = Rc<dyn Fn(ElicitationEntryId, String, String, bool, &mut App)>;

#[derive(Clone)]
pub(crate) struct ElicitationCardHandlers {
    on_submit: RespondHandler,
    on_decline: RespondHandler,
    on_cancel: RespondHandler,
    on_dismiss_url: RespondHandler,
    on_open_url: OpenUrlHandler,
    on_boolean_change: BooleanHandler,
    on_single_select_change: SelectHandler,
    on_multi_select_change: MultiSelectHandler,
}

impl ElicitationCardHandlers {
    pub(crate) fn new(
        on_submit: impl Fn(ElicitationEntryId, &mut Window, &mut App) + 'static,
        on_decline: impl Fn(ElicitationEntryId, &mut Window, &mut App) + 'static,
        on_cancel: impl Fn(ElicitationEntryId, &mut Window, &mut App) + 'static,
        on_dismiss_url: impl Fn(ElicitationEntryId, &mut Window, &mut App) + 'static,
        on_open_url: impl Fn(ElicitationEntryId, String, &mut Window, &mut App) + 'static,
        on_boolean_change: impl Fn(ElicitationEntryId, String, bool, &mut App) + 'static,
        on_single_select_change: impl Fn(ElicitationEntryId, String, String, &mut App) + 'static,
        on_multi_select_change: impl Fn(ElicitationEntryId, String, String, bool, &mut App) + 'static,
    ) -> Self {
        Self {
            on_submit: Rc::new(on_submit),
            on_decline: Rc::new(on_decline),
            on_cancel: Rc::new(on_cancel),
            on_dismiss_url: Rc::new(on_dismiss_url),
            on_open_url: Rc::new(on_open_url),
            on_boolean_change: Rc::new(on_boolean_change),
            on_single_select_change: Rc::new(on_single_select_change),
            on_multi_select_change: Rc::new(on_multi_select_change),
        }
    }

    pub(crate) fn noop() -> Self {
        Self::new(
            |_, _, _| {},
            |_, _, _| {},
            |_, _, _| {},
            |_, _, _| {},
            |_, _, _, _| {},
            |_, _, _, _| {},
            |_, _, _, _| {},
            |_, _, _, _, _| {},
        )
    }
}

pub(crate) fn should_render_elicitation(elicitation: &Elicitation) -> bool {
    matches!(
        (&elicitation.status, &elicitation.request.mode),
        (
            ElicitationStatus::Pending { .. },
            acp::ElicitationMode::Form(_) | acp::ElicitationMode::Url(_)
        ) | (ElicitationStatus::Accepted, acp::ElicitationMode::Url(_))
    )
}

/// Pending forms dock above the message editor instead of rendering inline in the thread.
pub(crate) fn is_docked_elicitation(elicitation: &Elicitation) -> bool {
    matches!(
        (&elicitation.status, &elicitation.request.mode),
        (
            ElicitationStatus::Pending { .. },
            acp::ElicitationMode::Form(_)
        )
    )
}

/// Docks a form card on the composer's top edge, sliding up from behind it when it first mounts.
pub(crate) fn elicitation_tray(
    elicitation_id: &ElicitationEntryId,
    card: impl IntoElement,
    cx: &App,
) -> AnyElement {
    let composer_max_width = ThreadView::composer_max_width(cx);

    h_flex()
        .w_full()
        .px_4()
        .justify_center()
        .child(
            div()
                .when_some(composer_max_width, |this, max_w| this.flex_basis(max_w))
                .when(composer_max_width.is_none(), |this| this.w_full())
                .flex_shrink_1()
                .flex_grow_0()
                .max_w_full()
                // Cursor's tray inset from the composer's edges.
                .px(px(9.))
                .child(
                    div().relative().child(card).with_animation(
                        SharedString::from(format!("elicitation-tray-{}", elicitation_id.0)),
                        Animation::new(Duration::from_millis(220))
                            .with_easing(gpui::ease_out_quint()),
                        |tray, delta| tray.opacity(delta).top(px(24. * (1. - delta))),
                    ),
                ),
        )
        .into_any_element()
}

const MIN_URL_DISPLAY_SEGMENT_CHARS: usize = 16;
const MAX_URL_DISPLAY_SEGMENT_CHARS: usize = 64;

#[derive(Debug, PartialEq, Eq)]
struct UrlHostPresentation {
    host: String,
}

fn url_host_presentation(url: &str) -> Option<UrlHostPresentation> {
    let url = url::Url::parse(url).ok()?;
    let host = url.host_str()?.to_string();

    Some(UrlHostPresentation { host })
}

fn display_url_segments(url: &str) -> Vec<SharedString> {
    let mut segments = Vec::new();
    let mut segment = String::new();
    let mut segment_chars = 0;
    let mut characters = url.chars().peekable();

    while let Some(character) = characters.next() {
        segment.push(character);
        segment_chars += 1;

        let should_split_at_boundary = segment_chars >= MIN_URL_DISPLAY_SEGMENT_CHARS
            && is_url_display_segment_boundary(character);
        let should_split_at_length = segment_chars >= MAX_URL_DISPLAY_SEGMENT_CHARS;

        if characters.peek().is_some() && (should_split_at_boundary || should_split_at_length) {
            segments.push(std::mem::take(&mut segment).into());
            segment_chars = 0;
        }
    }

    if !segment.is_empty() {
        segments.push(segment.into());
    }

    segments
}

fn is_url_display_segment_boundary(character: char) -> bool {
    matches!(character, '/' | '?' | '&' | '#')
}

pub(crate) struct ElicitationCard<'a> {
    entry_ix: usize,
    elicitation: &'a Elicitation,
    requester_name: SharedString,
    form_source: Option<SharedString>,
    form_state: Option<&'a ElicitationFormState>,
    handlers: ElicitationCardHandlers,
}

impl<'a> ElicitationCard<'a> {
    pub(crate) fn new(
        entry_ix: usize,
        elicitation: &'a Elicitation,
        requester_name: SharedString,
        form_state: Option<&'a ElicitationFormState>,
        handlers: ElicitationCardHandlers,
    ) -> Self {
        Self {
            entry_ix,
            elicitation,
            requester_name,
            form_source: None,
            form_state,
            handlers,
        }
    }

    pub(super) fn form_source(mut self, source: Option<SharedString>) -> Self {
        self.form_source = source;
        self
    }

    pub(crate) fn render(self, cx: &App) -> Div {
        if let (acp::ElicitationMode::Form(mode), ElicitationStatus::Pending { .. }) =
            (&self.elicitation.request.mode, &self.elicitation.status)
        {
            return self.render_form_card(mode, cx);
        }

        let border_color = ThreadView::card_border_color(cx);
        let header_background = cx
            .theme()
            .colors()
            .element_background
            .blend(cx.theme().colors().editor_foreground.opacity(0.025));
        let tool_name_font_size = rems_from_px(13_f32);
        let is_pending = matches!(&self.elicitation.status, ElicitationStatus::Pending { .. });
        let is_accepted_url = matches!(
            (&self.elicitation.status, &self.elicitation.request.mode),
            (ElicitationStatus::Accepted, acp::ElicitationMode::Url(_))
        );
        let (status_label, status_icon, status_color) = match &self.elicitation.status {
            ElicitationStatus::Pending { .. } => ("等待输入", IconName::Info, Color::Info),
            ElicitationStatus::Accepted if is_accepted_url => {
                ("等待完成", IconName::Info, Color::Info)
            }
            ElicitationStatus::Accepted => ("已提交", IconName::Check, Color::Success),
            ElicitationStatus::Declined => ("已拒绝", IconName::Close, Color::Muted),
            ElicitationStatus::Canceled => ("已取消", IconName::Circle, Color::Muted),
            ElicitationStatus::Completed => ("已完成", IconName::Check, Color::Success),
        };

        let body = v_flex()
            .gap_2()
            .p_3()
            .child(Label::new(self.elicitation.request.message.clone()).size(LabelSize::Small));
        let body = match &self.elicitation.request.mode {
            acp::ElicitationMode::Url(mode) if is_pending || is_accepted_url => {
                body.child(self.render_url_elicitation(mode))
            }
            _ => body,
        };

        v_flex()
            .key_context("Elicitation")
            .tab_group()
            .on_action(|_: &menu::SelectNext, window, cx| window.focus_next(cx))
            .on_action(|_: &menu::SelectPrevious, window, cx| window.focus_prev(cx))
            .mx_5()
            .my_1p5()
            .rounded_md()
            .border_1()
            .border_color(border_color)
            .overflow_hidden()
            .child(
                h_flex()
                    .h_8()
                    .p_1()
                    .w_full()
                    .justify_between()
                    .bg(header_background)
                    .child(
                        h_flex()
                            .min_w_0()
                            .gap_1p5()
                            .px_1()
                            .child(
                                Icon::new(status_icon)
                                    .size(IconSize::Small)
                                    .color(status_color),
                            )
                            .child(
                                Label::new(format!("请求输入:{}", self.requester_name))
                                    .size(LabelSize::Custom(tool_name_font_size))
                                    .truncate(),
                            ),
                    )
                    .child(
                        Label::new(status_label)
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
            )
            .child(body)
            .when(is_pending || is_accepted_url, |this| {
                this.child(self.render_actions(cx))
            })
    }

    /// Renders a pending form as a list of numbered questions with lettered options.
    fn render_form_card(&self, mode: &acp::ElicitationFormMode, cx: &App) -> Div {
        let schema = &mode.requested_schema;
        let questions = self
            .form_state
            .map(|state| {
                schema
                    .properties
                    .iter()
                    .filter(|(field_name, _)| {
                        !is_inline_other_field(field_name, &schema.properties)
                    })
                    .filter_map(|(field_name, property)| {
                        Some((field_name, property, state.fields.get(field_name)?))
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let question_count = questions.len();
        let is_numbered = question_count > 1;
        let question_scroll = self.form_state.map(|state| state.questions.clone());
        let active_question = question_scroll.as_ref().map_or(0, |question_scroll| {
            question_scroll
                .active
                .get()
                .min(question_count.saturating_sub(1))
        });
        let message = self.elicitation.request.message.clone();
        let on_cancel = self.handlers.on_cancel.clone();
        let elicitation_id = self.elicitation.id.clone();
        let on_submit = self.handlers.on_submit.clone();
        let submit_id = self.elicitation.id.clone();
        let unanswered = self
            .form_state
            .map(|state| {
                questions
                    .iter()
                    .enumerate()
                    .filter(|(_, (field_name, _, field))| {
                        !state.is_question_answered(field_name, field, schema, cx)
                    })
                    .map(|(ix, _)| ix)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let can_submit =
            self.form_state.is_some_and(|state| !state.is_submitting) && unanswered.is_empty();
        // Like Cursor, the first unanswered question after the active one, then wrapping around.
        let next_unanswered = question_scroll.clone().zip(
            unanswered
                .iter()
                .copied()
                .find(|ix| *ix > active_question)
                .or_else(|| unanswered.first().copied().filter(|ix| *ix < active_question)),
        );
        let ui_font_size = theme_settings::ThemeSettings::get_global(cx).ui_font_size(cx);
        let background = cx
            .theme()
            .colors()
            .background
            .blend(ThreadView::chat_surface_bg(cx));

        let content = v_flex()
            .w_full()
            .gap_3()
            .whitespace_normal()
            .text_size(rems_from_px(13.))
            .line_height(rems_from_px(18.))
            .child(
                h_flex()
                    .flex_none()
                    .ml_1()
                    .gap_2()
                    .line_height(rems_from_px(19.5))
                    .child(
                        div().mt(px(2.)).child(
                            Icon::new(IconName::CircleHelp)
                                .size(IconSize::Small)
                                .color(Color::Custom(cx.theme().colors().text.opacity(0.7))),
                        ),
                    )
                    .child(Label::new("问题").size(QUESTION_TEXT_SIZE))
                    .when_some(self.form_source.clone(), |header, source| {
                        header.child(
                            Label::new(source)
                                .size(QUESTION_TEXT_SIZE)
                                .color(Color::Muted)
                                .truncate(),
                        )
                    })
                    .when_some(
                        question_scroll.clone().filter(|_| is_numbered),
                        |this, question_scroll| {
                            this.child(self.render_question_nav(
                                question_scroll,
                                question_count,
                                cx,
                            ))
                        },
                    ),
            )
            .when(!message.is_empty(), |this| {
                this.child(
                    div().px_1().child(
                        Label::new(message)
                            .size(QUESTION_TEXT_SIZE)
                            .color(Color::Muted),
                    ),
                )
            })
            .child(
                div()
                    .relative()
                    .h(px(200.))
                    .flex_none()
                    .child(
                        v_flex()
                            .id(("elicitation-questions", self.entry_ix))
                            .w_full()
                            .h_full()
                            .overflow_y_scroll()
                            .when_some(self.form_state, |this, state| {
                                this.track_scroll(&state.questions.handle)
                            })
                            .gap_3()
                            .children(questions.into_iter().enumerate().map(
                                |(ix, (field_name, property, field))| {
                                    let number = is_numbered.then_some(ix + 1);
                                    let advance = question_scroll
                                        .clone()
                                        .filter(|_| ix + 1 < question_count)
                                        .map(|question_scroll| (question_scroll, ix + 1));
                                    // The last question fills the viewport so stepping to it can
                                    // scroll it to the top.
                                    div()
                                        .w_full()
                                        .flex_none()
                                        .when(ix + 1 == question_count, |this| {
                                            this.min_h(px(200.))
                                        })
                                        .child(self.render_field(
                                            field_name,
                                            property,
                                            field,
                                            number,
                                            ix == active_question,
                                            advance,
                                            schema,
                                            cx,
                                        ))
                                },
                            )),
                    )
                    // GPUI has no text mask; background overlays reproduce Cursor's four stops.
                    // Like Cursor, the fade drops once the last question is active.
                    .when(active_question + 1 < question_count, |this| {
                        this.child(
                            v_flex()
                                .absolute()
                                .bottom_0()
                                .left_0()
                                .w_full()
                                .children(
                                    [(2., 0., 0.2), (6., 0.2, 0.6), (8., 0.6, 1.)]
                                        .into_iter()
                                        .map(|(height, start, end)| {
                                            div().h(px(height)).flex_none().bg(linear_gradient(
                                                180.,
                                                linear_color_stop(background.opacity(start), 0.),
                                                linear_color_stop(background.opacity(end), 1.),
                                            ))
                                        }),
                                ),
                        )
                    }),
            )
            .child(self.render_form_actions(can_submit, background, cx));

        v_flex()
            .key_context("Elicitation")
            .tab_group()
            .on_action(|_: &menu::SelectNext, window, cx| window.focus_next(cx))
            .on_action(|_: &menu::SelectPrevious, window, cx| window.focus_prev(cx))
            // Enter anywhere in the card, text fields included, continues once every question is
            // answered and otherwise moves to the next unanswered one. Space still picks the
            // focused option, and the Skip button handles Enter itself.
            .on_action(move |_: &menu::Confirm, window, cx| {
                if can_submit {
                    on_submit(submit_id.clone(), window, cx);
                } else if let Some((question_scroll, next_question)) = &next_unanswered {
                    question_scroll.go_to(*next_question, window);
                }
            })
            .on_key_down(move |event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    on_cancel(elicitation_id.clone(), window, cx);
                }
            })
            .w_full()
            .p(px(6.))
            .rounded_t(px(8.))
            .border_1()
            .border_b_0()
            // Cursor tints a pending questionnaire's border: its secondary yellow (78%) mixed to 36%.
            .border_color(gpui::Hsla::from(rgb(0xf1b467)).opacity(0.78 * 0.36))
            .bg(background)
            .overflow_hidden()
            // The agent panel sets the rem to the agent font size, which would shrink these
            // sizes; they are Cursor's pixel values at the UI rem.
            .child(WithRemSize::new(ui_font_size).w_full().child(content))
    }

    fn render_question_nav(
        &self,
        question_scroll: QuestionScroll,
        question_count: usize,
        cx: &App,
    ) -> AnyElement {
        let current = question_scroll
            .active
            .get()
            .min(question_count.saturating_sub(1));
        let scroll_to = move |ix: usize| {
            let question_scroll = question_scroll.clone();
            move |_: &gpui::ClickEvent, window: &mut Window, _: &mut App| {
                question_scroll.go_to(ix, window);
            }
        };

        h_flex()
            .ml_auto()
            .mr(px(2.))
            .gap_1()
            .child(
                IconButton::new(
                    ("elicitation-prev-question", self.entry_ix),
                    IconName::ChevronUp,
                )
                .size(ButtonSize::None)
                .width(px(16.))
                .icon_size(IconSize::Custom(rems_from_px(11.)))
                .icon_color(Color::Muted)
                .disabled(current == 0)
                .on_click(scroll_to(current.saturating_sub(1))),
            )
            .child(
                Label::new(format!("{} / {}", current + 1, question_count))
                    .size(LabelSize::Custom(rems_from_px(12.)))
                    .color(question_text_color(false, cx)),
            )
            .child(
                IconButton::new(
                    ("elicitation-next-question", self.entry_ix),
                    IconName::ChevronDown,
                )
                .size(ButtonSize::None)
                .width(px(16.))
                .icon_size(IconSize::Custom(rems_from_px(11.)))
                .icon_color(Color::Muted)
                .disabled(current + 1 >= question_count)
                .on_click(scroll_to(current + 1)),
            )
            .into_any_element()
    }

    fn render_form_actions(
        &self,
        can_submit: bool,
        background: gpui::Hsla,
        cx: &App,
    ) -> AnyElement {
        let on_submit = self.handlers.on_submit.clone();
        let on_cancel = self.handlers.on_cancel.clone();
        let submit_id = self.elicitation.id.clone();
        let cancel_id = self.elicitation.id.clone();
        let highlight = gpui::Hsla::from(rgb(0xf1b467));
        let editor_background = cx.theme().colors().editor_background;
        let focused_border_color = cx.theme().colors().border_focused;
        let primary_text = question_text_color(true, cx).color(cx);
        let focus_ring = move || {
            vec![
                BoxShadow::new(px(0.), px(0.), focused_border_color)
                    .spread_radius(px(2.))
                    .inset(),
            ]
        };

        h_flex()
            .w_full()
            .flex_none()
            .gap_2()
            .justify_end()
            .text_size(rems_from_px(12.))
            .line_height(rems_from_px(16.))
            // Cursor's text button: no padding on the right, and only the text brightens on hover.
            .child(
                h_flex()
                    .id(("elicitation-skip", self.entry_ix))
                    .role(Role::Button)
                    .aria_label("跳过")
                    .tab_index(0)
                    .h(px(20.))
                    .pl(px(6.))
                    .rounded(px(4.))
                    .text_color(question_text_color(false, cx).color(cx))
                    .cursor_pointer()
                    .hover(move |this| this.text_color(primary_text))
                    .focus_visible(move |this| this.text_color(primary_text).shadow(focus_ring()))
                    // Enter would otherwise reach the card and continue instead of skipping.
                    .on_action({
                        let on_cancel = on_cancel.clone();
                        let cancel_id = cancel_id.clone();
                        move |_: &menu::Confirm, window, cx| {
                            on_cancel(cancel_id.clone(), window, cx);
                        }
                    })
                    .on_click(move |_, window, cx| {
                        on_cancel(cancel_id.clone(), window, cx);
                    })
                    .child(
                        h_flex()
                            .items_end()
                            .gap(px(2.))
                            .child("跳过")
                            .child(render_keybinding_hint("Esc")),
                    ),
            )
            // A filled button in the selection highlight; `Button` only offers faint tints.
            .child(
                h_flex()
                    .id(("elicitation-continue", self.entry_ix))
                    .role(Role::Button)
                    .aria_label("继续")
                    .h(px(20.))
                    .px(px(6.))
                    .rounded(px(4.))
                    // Cursor dims the whole button to half opacity until every question is
                    // answered. GPUI's `opacity` fades the text and fill separately, which muddies
                    // the text into the fill, so both are pre-blended over the card instead.
                    .when(!can_submit, |this| {
                        this.text_color(background.blend(editor_background.opacity(0.5)))
                            .bg(background.blend(highlight.opacity(0.5)))
                            .cursor_not_allowed()
                    })
                    .when(can_submit, |this| {
                        this.text_color(editor_background)
                            .bg(highlight)
                            .tab_index(0)
                            .cursor_pointer()
                            // Cursor's hover mixes 80% yellow with its 24% yellow tint.
                            .hover(move |this| this.bg(highlight.opacity(0.848)))
                            .focus_visible(move |this| this.shadow(focus_ring()))
                            .on_click(move |_, window, cx| {
                                on_submit(submit_id.clone(), window, cx);
                            })
                    })
                    .child(
                        h_flex()
                            .items_end()
                            .gap(px(2.))
                            .child("继续")
                            .child(render_keybinding_hint("⏎")),
                    ),
            )
            .into_any_element()
    }

    fn render_field(
        &self,
        field_name: &str,
        property: &acp::ElicitationPropertySchema,
        field: &ElicitationFieldState,
        number: Option<usize>,
        is_active: bool,
        advance: Option<(QuestionScroll, usize)>,
        schema: &acp::ElicitationSchema,
        cx: &App,
    ) -> AnyElement {
        let error = self
            .form_state
            .and_then(|state| state.field_errors.get(field_name));
        let label = property_title(field_name, property);
        let description = property_description(property);
        let border_color = cx.theme().colors().border.opacity(0.8);
        let focused_border_color = cx.theme().colors().border_focused;
        let field_border_color = if error.is_some() {
            Color::Error.color(cx)
        } else {
            border_color
        };
        let editor_background = cx.theme().colors().editor_background;
        let label_color = if error.is_some() {
            Color::Error
        } else {
            question_text_color(is_active, cx)
        };

        if let ElicitationFieldState::Boolean(value) = field {
            let checkbox_state = if *value {
                ToggleState::Selected
            } else {
                ToggleState::Unselected
            };
            let next_value = !*value;
            let on_boolean_change = self.handlers.on_boolean_change.clone();
            let elicitation_id = self.elicitation.id.clone();
            let field_name = field_name.to_string();
            let row_id = format!("elicitation-bool-row-{}-{field_name}", self.entry_ix);
            let checkbox_id = format!("elicitation-bool-{}-{field_name}", self.entry_ix);

            return v_flex()
                .flex_none()
                .gap_1()
                .child(
                    h_flex()
                        .id(row_id)
                        .tab_index(0)
                        .w_full()
                        .items_start()
                        .gap_1()
                        .cursor_pointer()
                        .focus_visible(|this| this.bg(cx.theme().colors().element_hover))
                        .on_click(move |_, _window, cx| {
                            on_boolean_change(
                                elicitation_id.clone(),
                                field_name.clone(),
                                next_value,
                                cx,
                            );
                        })
                        .child(
                            div()
                                .flex_none()
                                .child(Checkbox::new(checkbox_id, checkbox_state)),
                        )
                        .child(
                            v_flex()
                                .min_w_0()
                                .flex_1()
                                .gap_0p5()
                                .child(Label::new(label).color(label_color))
                                .when_some(description, |this, description| {
                                    this.child(Label::new(description).color(Color::Muted))
                                }),
                        ),
                )
                .when_some(error.cloned(), |this, error| {
                    this.child(Label::new(error).size(LabelSize::Small).color(Color::Error))
                })
                .into_any_element();
        }

        let group_label = label.clone();

        v_flex()
            .flex_none()
            .gap(px(2.))
            .child(
                h_flex()
                    .ml(px(10.))
                    .gap_2()
                    .items_start()
                    .line_height(rems_from_px(17.55))
                    .when_some(number, |this, number| {
                        this.child(
                            div().flex_none().min_w(px(12.)).child(
                                Label::new(format!("{number}."))
                                    .size(QUESTION_TEXT_SIZE)
                                    .weight(QUESTION_LABEL_WEIGHT)
                                    .color(question_text_color(is_active, cx)),
                            ),
                        )
                    })
                    .child(
                        v_flex().min_w_0().child(
                            Label::new(label)
                                .size(QUESTION_TEXT_SIZE)
                                .weight(QUESTION_LABEL_WEIGHT)
                                .color(label_color),
                        ),
                    )
                    .when(matches!(field, ElicitationFieldState::MultiSelect(_)), |this| {
                        this.child(
                            Label::new("可多选")
                                .flex_none()
                                .size(LabelSize::Custom(rems_from_px(11.)))
                                .color(Color::Muted),
                        )
                    }),
            )
            .when_some(description, |this, description| {
                this.child(Label::new(description).color(Color::Muted))
            })
            .child(div().mt(px(4.)).child(match field {
                ElicitationFieldState::Text(editor) => div()
                    .track_focus(&editor.focus_handle(cx).tab_stop(true))
                    .rounded_sm()
                    .border_1()
                    .border_color(field_border_color)
                    .focus_visible(|this| this.border_color(focused_border_color))
                    .bg(editor_background)
                    .px_1()
                    .py_0p5()
                    .text_sm()
                    .child(editor.clone().into_any_element())
                    .into_any_element(),
                ElicitationFieldState::Boolean(_) => Empty.into_any_element(),
                ElicitationFieldState::SingleSelect { .. }
                | ElicitationFieldState::MultiSelect(_) => {
                    let options = match property {
                        acp::ElicitationPropertySchema::String(schema) => {
                            single_select_options(schema)
                        }
                        acp::ElicitationPropertySchema::Array(schema) => {
                            multi_select_options(schema)
                        }
                        _ => Vec::new(),
                    };
                    let other_name = format!("{field_name}{OTHER_FIELD_SUFFIX}");
                    let other_editor = is_inline_other_field(&other_name, &schema.properties)
                        .then(|| self.form_state?.fields.get(&other_name))
                        .flatten()
                        .and_then(|field| match field {
                            ElicitationFieldState::Text(editor) => Some(editor),
                            _ => None,
                        });
                    self.render_select(
                        field_name,
                        group_label,
                        field,
                        options,
                        other_editor,
                        advance,
                        is_active,
                        error.is_some(),
                        cx,
                    )
                }
            }))
            .when_some(error.cloned(), |this, error| {
                this.child(Label::new(error).size(LabelSize::Small).color(Color::Error))
            })
            .into_any_element()
    }

    fn render_select(
        &self,
        field_name: &str,
        group_label: SharedString,
        field: &ElicitationFieldState,
        options: Vec<ElicitationOption>,
        other_editor: Option<&Entity<Editor>>,
        advance: Option<(QuestionScroll, usize)>,
        is_active: bool,
        has_error: bool,
        cx: &App,
    ) -> AnyElement {
        let entry_ix = self.entry_ix;
        let elicitation_id = self.elicitation.id.clone();
        let field_name = field_name.to_string();
        let on_single_select_change = self.handlers.on_single_select_change.clone();
        let on_multi_select_change = self.handlers.on_multi_select_change.clone();
        let is_multiple = matches!(field, ElicitationFieldState::MultiSelect(_));
        let selection_kind = if is_multiple { "multi" } else { "select" };
        let colors = cx.theme().colors();
        let hover_background = colors.element_hover;
        let focused_background = colors.element_selected;
        let focused_border_color = colors.border_focused;
        let option_count = options.len();
        let other_has_text =
            other_editor.is_some_and(|editor| !editor.read(cx).text(cx).is_empty());
        let other_selection = match field {
            ElicitationFieldState::SingleSelect {
                selection,
                has_other_choice: true,
            } => Some(selection),
            _ => None,
        };
        let other_is_selected = other_selection.map_or(other_has_text, |selection| {
            matches!(selection.read(cx), SingleSelection::Other)
        });
        let has_selection = other_is_selected
            || match field {
                ElicitationFieldState::SingleSelect { selection, .. } => {
                    matches!(selection.read(cx), SingleSelection::Preset(_))
                }
                ElicitationFieldState::MultiSelect(values) => !values.is_empty(),
                _ => false,
            };

        v_flex()
            .id(format!("elicitation-{selection_kind}-{entry_ix}-{field_name}"))
            .w_full()
            .role(if is_multiple {
                Role::Group
            } else {
                Role::RadioGroup
            })
            .aria_label(group_label)
            .children(options.into_iter().enumerate().map(|(ix, option)| {
                let row_id = format!(
                    "elicitation-{selection_kind}-option-{entry_ix}-{field_name}-{}",
                    option.value
                );
                let is_selected = match field {
                    ElicitationFieldState::SingleSelect { selection, .. } => {
                        matches!(selection.read(cx), SingleSelection::Preset(value) if value == &option.value)
                    }
                    ElicitationFieldState::MultiSelect(values) => values.contains(&option.value),
                    _ => false,
                };
                let option_value = option.value;
                let elicitation_id = elicitation_id.clone();
                let field_name = field_name.clone();
                let on_single_select_change = on_single_select_change.clone();
                let on_multi_select_change = on_multi_select_change.clone();
                let advance = advance.clone();
                let copy_label = option.label.clone();
                let copy_description = option.description.clone();

                let row = h_flex()
                    .id(row_id)
                    .role(if is_multiple {
                        Role::CheckBox
                    } else {
                        Role::RadioButton
                    })
                    .aria_label(option.label.clone())
                    .when_some(option.description.clone(), |this, description| {
                        this.aria_description(description)
                    })
                    .aria_toggled(if is_selected {
                        Toggled::True
                    } else {
                        Toggled::False
                    })
                    .w_full()
                    .items_start()
                    .gap_2()
                    .px_1()
                    .py(px(3.))
                    .rounded(px(4.))
                    .border_1()
                    .border_color(gpui::transparent_black())
                    .tab_index(0)
                    .cursor_pointer()
                    .hover(move |this| this.bg(hover_background))
                    .focus_visible(move |this| {
                        this.bg(focused_background).shadow(vec![
                            BoxShadow::new(px(0.), px(0.), focused_border_color)
                                .spread_radius(px(2.))
                                .inset(),
                        ])
                    })
                    .on_click(move |_, window, cx| {
                        if is_multiple {
                            on_multi_select_change(
                                elicitation_id.clone(),
                                field_name.clone(),
                                option_value.clone(),
                                !is_selected,
                                cx,
                            );
                        } else {
                            on_single_select_change(
                                elicitation_id.clone(),
                                field_name.clone(),
                                option_value.clone(),
                                cx,
                            );
                            if let Some((question_scroll, next_question)) = &advance {
                                question_scroll.go_to(*next_question, window);
                            }
                        }
                    })
                    .child(render_option_badge(
                        option_letter(ix),
                        is_selected,
                        has_error,
                        cx,
                    ))
                    .child(
                        v_flex()
                            .min_w_0()
                            .flex_1()
                            .gap_0p5()
                            .child(Label::new(option.label).size(QUESTION_TEXT_SIZE).color(
                                question_text_color(
                                    is_selected || (is_active && !has_selection),
                                    cx,
                                ),
                            ))
                            .when_some(option.description, |this, description| {
                                this.child(
                                    Label::new(description)
                                        .size(QUESTION_TEXT_SIZE)
                                        .color(Color::Muted),
                                )
                            }),
                    );

                right_click_menu(("elicitation-option-menu", ix))
                    .trigger(move |_, _, _| row)
                    .menu(move |window, cx| {
                        let text = match &copy_description {
                            Some(description) => format!("{copy_label}\n{description}"),
                            None => copy_label.to_string(),
                        };
                        ContextMenu::build(window, cx, move |menu, _, _| {
                            menu.entry("复制选项文字", None, move |_, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                            })
                        })
                    })
            }))
            .when_some(other_editor, |this, editor| {
                let row_id = format!("elicitation-{selection_kind}-other-{entry_ix}-{field_name}");
                this.child(
                    h_flex()
                        .debug_selector(|| row_id.clone())
                        .id(row_id)
                        .track_focus(&editor.focus_handle(cx).tab_stop(true))
                        .when_some(other_selection.cloned(), |this, selection| {
                            // The editor handles mouse presses on its text before they can bubble.
                            this.capture_any_mouse_down(move |event, _, cx| {
                                if event.button == MouseButton::Left {
                                    selection.write(cx, SingleSelection::Other);
                                }
                            })
                        })
                        .w_full()
                        .items_start()
                        .gap_2()
                        .px_1()
                        .py(px(3.))
                        .rounded(px(4.))
                        .border_1()
                        .border_color(gpui::transparent_black())
                        .hover(move |this| this.bg(hover_background))
                        .focus_visible(move |this| {
                            this.bg(focused_background).shadow(vec![
                                BoxShadow::new(px(0.), px(0.), focused_border_color)
                                    .spread_radius(px(2.))
                                    .inset(),
                            ])
                        })
                        .child(render_option_badge(
                            option_letter(option_count),
                            other_is_selected,
                            false,
                            cx,
                        ))
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .text_size(rems_from_px(13.))
                                .line_height(rems_from_px(18.2))
                                .child(editor.clone()),
                        ),
                )
            })
            .into_any_element()
    }

    fn render_url_elicitation(&self, mode: &acp::ElicitationUrlMode) -> AnyElement {
        v_flex()
            .gap_2()
            .when_some(url_host_presentation(&mode.url), |this, presentation| {
                this.child(
                    h_flex()
                        .gap_1()
                        .child(
                            Label::new("目标地址")
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                        .child(Label::new(presentation.host).size(LabelSize::Small)),
                )
            })
            .child(Self::render_url_summary(&mode.url))
            .into_any_element()
    }

    fn render_url_summary(url: &str) -> AnyElement {
        h_flex()
            .gap_1()
            .w_full()
            .min_w_0()
            .items_start()
            .child(
                div().h(rems_from_px(16_f32)).flex().items_center().child(
                    Icon::new(IconName::Link)
                        .size(IconSize::XSmall)
                        .color(Color::Muted),
                ),
            )
            .child(h_flex().min_w_0().flex_1().flex_wrap().children(
                display_url_segments(url).into_iter().map(|segment| {
                    Label::new(segment)
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                }),
            ))
            .into_any_element()
    }

    fn render_actions(&self, cx: &App) -> AnyElement {
        let open_url = match &self.elicitation.request.mode {
            acp::ElicitationMode::Url(mode) => Some(mode.url.clone()),
            _ => None,
        };
        let is_accepted_url =
            open_url.is_some() && matches!(self.elicitation.status, ElicitationStatus::Accepted);
        let is_submitting = self.form_state.is_some_and(|state| state.is_submitting);
        let (accept_label, accept_icon, accept_icon_color) = if is_accepted_url {
            ("重新打开", IconName::ArrowUpRight, Color::Muted)
        } else if open_url.is_some() {
            ("打开", IconName::ArrowUpRight, Color::Muted)
        } else {
            ("提交", IconName::Check, Color::Success)
        };
        let border_color = ThreadView::card_border_color(cx);
        let on_submit = self.handlers.on_submit.clone();
        let on_open_url = self.handlers.on_open_url.clone();
        let on_decline = self.handlers.on_decline.clone();
        let on_cancel = self.handlers.on_cancel.clone();
        let on_dismiss_url = self.handlers.on_dismiss_url.clone();
        let submit_id = self.elicitation.id.clone();
        let decline_id = self.elicitation.id.clone();
        let cancel_id = self.elicitation.id.clone();
        let dismiss_id = self.elicitation.id.clone();

        h_flex()
            .w_full()
            .p_1()
            .gap_1()
            .justify_end()
            .border_t_1()
            .border_color(border_color)
            .child(
                Button::new(("elicitation-accept", self.entry_ix), accept_label)
                    .tab_index(0_isize)
                    .start_icon(
                        Icon::new(accept_icon)
                            .size(IconSize::XSmall)
                            .color(accept_icon_color),
                    )
                    .label_size(LabelSize::Small)
                    .disabled(is_submitting)
                    .on_click(move |_, window, cx| {
                        if let Some(url) = &open_url {
                            on_open_url(submit_id.clone(), url.clone(), window, cx);
                            if !is_accepted_url {
                                on_submit(submit_id.clone(), window, cx);
                            }
                        } else {
                            on_submit(submit_id.clone(), window, cx);
                        }
                    }),
            )
            .when(!is_accepted_url, |this| {
                this.child(
                    Button::new(("elicitation-decline", self.entry_ix), "拒绝")
                        .tab_index(0_isize)
                        .start_icon(
                            Icon::new(IconName::Close)
                                .size(IconSize::XSmall)
                                .color(Color::Error),
                        )
                        .label_size(LabelSize::Small)
                        .on_click(move |_, window, cx| {
                            on_decline(decline_id.clone(), window, cx);
                        }),
                )
                .child(
                    Button::new(("elicitation-cancel", self.entry_ix), "取消")
                        .tab_index(0_isize)
                        .label_size(LabelSize::Small)
                        .on_click(move |_, window, cx| {
                            on_cancel(cancel_id.clone(), window, cx);
                        }),
                )
            })
            .when(is_accepted_url, |this| {
                this.child(
                    Button::new(("elicitation-dismiss-url", self.entry_ix), "取消")
                        .tab_index(0_isize)
                        .label_size(LabelSize::Small)
                        .on_click(move |_, window, cx| {
                            on_dismiss_url(dismiss_id.clone(), window, cx);
                        }),
                )
            })
            .into_any_element()
    }
}
