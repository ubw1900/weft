use std::fmt;
use std::sync::Arc;

use crate::{AgentTool, ToolCallEventStream, ToolInput};
use agent_client_protocol::{schema::IndexMap, v2::schema as acp_v2};
use anyhow::Result;
use gpui::{App, SharedString, Task};
use language_model::LanguageModelToolResultContent;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Suffix of the free-text field paired with a question's selection field. The UI renders a
/// `{key}_other` text field inline as the last option of the `{key}` select.
const OTHER_SUFFIX: &str = "_other";

/// Ask the user one or more questions, each with selectable options and/or a
/// free-text answer.
///
/// Use this when you need decisions or information from the user mid-task —
/// for example choosing between implementation approaches, confirming an
/// assumption, or supplying a value you can't infer. All questions are shown
/// together in a single form, and the answers are returned to you verbatim.
///
/// Ask related questions in ONE call by putting them all in `questions`,
/// instead of calling this tool several times.
///
/// For each question you control the shape of the answer:
/// - Provide `options` (two or more) to present clickable choices.
/// - Set `multi_select` to `true` when the user may select several options.
/// - Set `allow_free_text` to `true` to let the user type their own answer. Do
///   this when the listed options might not be exhaustive, or when you want a
///   free-form reply with no preset options at all.
///
/// Each question must provide either at least two `options`, or set
/// `allow_free_text` to `true` (or both). If both are supplied, the user may
/// pick options or type their own answer, and a typed answer takes precedence.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct AskUserToolInput {
    /// The questions to ask, in display order. Provide at least one.
    pub questions: Vec<AskUserQuestion>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct AskUserQuestion {
    /// The question to ask the user. Keep it short and specific.
    pub question: String,
    /// The answer choices to present as selectable options. Each entry is the
    /// exact label shown, and is returned verbatim when chosen. Provide at
    /// least two options, or leave empty and set `allow_free_text` to `true`.
    #[serde(default)]
    pub options: Vec<String>,
    /// Allow selecting multiple options instead of just one. Defaults to false.
    /// Requires at least two options. Selected answers are returned as an array.
    #[serde(default)]
    pub multi_select: bool,
    /// Whether the user may type their own free-form answer instead of (or in
    /// addition to) picking an option. Set to `true` when the options may not
    /// be exhaustive, or when you want a free-form reply.
    #[serde(default)]
    pub allow_free_text: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AskUserToolOutput {
    Answered { answers: Vec<AskUserAnswer> },
    Error { error: String },
}

#[derive(Debug, Serialize, Deserialize)]
pub struct AskUserAnswer {
    pub question: String,
    pub answer: Option<AskUserAnswerValue>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AskUserAnswerValue {
    Text(String),
    Multiple(Vec<String>),
}

impl fmt::Display for AskUserAnswerValue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text(answer) => formatter.write_str(answer),
            Self::Multiple(answers) => formatter.write_str(&answers.join("\n")),
        }
    }
}

impl From<AskUserToolOutput> for LanguageModelToolResultContent {
    fn from(value: AskUserToolOutput) -> Self {
        match value {
            AskUserToolOutput::Answered { answers } => answers
                .iter()
                .map(|answer| {
                    format!(
                        "问题:{}\n用户回答:{}",
                        answer.question,
                        answer
                            .answer
                            .as_ref()
                            .map(ToString::to_string)
                            .unwrap_or_else(|| "(未回答)".to_string())
                    )
                })
                .collect::<Vec<_>>()
                .join("\n\n")
                .into(),
            AskUserToolOutput::Error { error } => error.into(),
        }
    }
}

pub struct AskUserTool;

impl AskUserTool {
    pub(crate) const COLLABORATION_DESCRIPTION: &str = "Ask the user only for an essential decision or missing information you cannot resolve independently.
First check the request, project instructions, available tools and shared board. Do not repeat a peer's
question or ask about task allocation, routine technical decisions or tool permissions. Use normal
authorization for permissions.

Prefer the integration owner for team-wide decisions when practical. Explain trade-offs and recommend
an option when useful. After the answer, share relevant non-sensitive decisions via `delm_status`.
Never post credentials, secrets or private user information.

Combine related questions in one call using `questions`. Provide at least two `options` or set
`allow_free_text` to true for a typed answer. Set `multi_select` to true only with two or more options.
A typed answer takes precedence over selected options.";
}

impl AgentTool for AskUserTool {
    type Input = AskUserToolInput;
    type Output = AskUserToolOutput;

    const NAME: &'static str = "ask_user";

    fn kind() -> acp_v2::ToolKind {
        acp_v2::ToolKind::Other
    }

    fn initial_title(
        &self,
        input: Result<Self::Input, serde_json::Value>,
        _cx: &mut App,
    ) -> SharedString {
        match input.as_ref().map(|input| input.questions.as_slice()) {
            Ok([question]) if !question.question.is_empty() => {
                SharedString::from(question.question.clone())
            }
            Ok(questions) if questions.len() > 1 => {
                format!("提出 {} 个问题", questions.len()).into()
            }
            _ => "正在提问".into(),
        }
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<Self::Output, Self::Output>> {
        cx.spawn(async move |cx| {
            let input = input
                .recv()
                .await
                .map_err(|error| AskUserToolOutput::Error {
                    error: error.to_string(),
                })?;

            if input.questions.is_empty() {
                return Err(AskUserToolOutput::Error {
                    error: "The `ask_user` tool needs at least one question.".to_string(),
                });
            }
            if let Some(question) = input.questions.iter().find(|question| {
                (question.multi_select || !question.allow_free_text) && question.options.len() < 2
            }) {
                return Err(AskUserToolOutput::Error {
                    error: format!(
                        "Question \"{}\" needs at least two `options`. For a free-text-only \
                         question, set `allow_free_text` to true and `multi_select` to false.",
                        question.question
                    ),
                });
            }

            let schema = build_schema(&input.questions);

            let prompt =
                cx.update(|cx| event_stream.request_elicitation(String::new(), schema, cx));
            let response = prompt.await.map_err(|error| AskUserToolOutput::Error {
                error: error.to_string(),
            })?;

            let content = match response.action {
                acp_v2::ElicitationAction::Accept(accept) => accept.content.unwrap_or_default(),
                acp_v2::ElicitationAction::Decline => {
                    return Err(AskUserToolOutput::Error {
                        error: "用户拒绝回答问题。".to_string(),
                    });
                }
                acp_v2::ElicitationAction::Cancel => {
                    return Err(AskUserToolOutput::Error {
                        error: "用户跳过了问题,未作答。".to_string(),
                    });
                }
                _ => {
                    return Err(AskUserToolOutput::Error {
                        error: "问题被关闭,未获得答案。".to_string(),
                    });
                }
            };

            let answers = input
                .questions
                .into_iter()
                .enumerate()
                .map(|(ix, question)| {
                    let key = question_key(ix);
                    // A typed answer takes precedence over picked options.
                    let answer = string_field(&content, &format!("{key}{OTHER_SUFFIX}"))
                        .map(AskUserAnswerValue::Text)
                        .or_else(|| {
                            if question.multi_select {
                                match content.get(&key) {
                                    Some(acp_v2::ElicitationContentValue::StringArray(values))
                                        if !values.is_empty() =>
                                    {
                                        Some(AskUserAnswerValue::Multiple(values.clone()))
                                    }
                                    _ => None,
                                }
                            } else {
                                string_field(&content, &key).map(AskUserAnswerValue::Text)
                            }
                        });
                    AskUserAnswer {
                        question: question.question,
                        answer,
                    }
                })
                .collect::<Vec<_>>();

            if answers.iter().all(|answer| answer.answer.is_none()) {
                return Err(AskUserToolOutput::Error {
                    error: "用户提交了表单但未提供答案。".to_string(),
                });
            }

            let title = match answers.as_slice() {
                [
                    AskUserAnswer {
                        answer: Some(AskUserAnswerValue::Multiple(selected)),
                        ..
                    },
                ] => format!("已选择 {} 项", selected.len()),
                [
                    AskUserAnswer {
                        answer: Some(answer),
                        ..
                    },
                ] => format!("已回答:{answer}"),
                _ => format!("已回答 {} 个问题", answers.len()),
            };
            event_stream.update_fields(|update| update.title(title));

            Ok(AskUserToolOutput::Answered { answers })
        })
    }
}

/// Zero-padded so the schema's sorted property map keeps questions in display order.
fn question_key(ix: usize) -> String {
    format!("q{:02}", ix + 1)
}

/// Builds the elicitation form schema for the questions.
///
/// For each question, options become a single- or multi-select field `qNN` titled with the question
/// (required unless free text is also allowed), and free text becomes a `qNN_other` field,
/// required only when there are no options to choose from.
fn build_schema(questions: &[AskUserQuestion]) -> acp_v2::ElicitationSchema {
    let mut schema = acp_v2::ElicitationSchema::new();

    for (ix, question) in questions.iter().enumerate() {
        let key = question_key(ix);
        if !question.options.is_empty() {
            schema = if question.multi_select {
                schema.property(
                    key.clone(),
                    acp_v2::MultiSelectPropertySchema::new(question.options.clone())
                        .title(question.question.clone())
                        .min_items(1),
                    !question.allow_free_text,
                )
            } else {
                let enum_options = question
                    .options
                    .iter()
                    .map(|label| acp_v2::EnumOption::new(label.clone(), label.clone()))
                    .collect::<Vec<_>>();
                schema.property(
                    key.clone(),
                    acp_v2::StringPropertySchema::new()
                        .title(question.question.clone())
                        .one_of(enum_options),
                    !question.allow_free_text,
                )
            };
        }

        if question.allow_free_text {
            let title = if question.options.is_empty() {
                question.question.clone()
            } else {
                "其他...".to_string()
            };
            schema = schema.property(
                format!("{key}{OTHER_SUFFIX}"),
                acp_v2::StringPropertySchema::new().title(title),
                question.options.is_empty(),
            );
        }
    }

    schema
}

/// Extracts a non-empty string value for `key` from an elicitation response.
fn string_field(
    content: &IndexMap<String, acp_v2::ElicitationContentValue>,
    key: &str,
) -> Option<String> {
    match content.get(key) {
        Some(acp_v2::ElicitationContentValue::String(value)) if !value.is_empty() => {
            Some(value.clone())
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    fn accept_with(
        entries: impl IntoIterator<Item = (&'static str, &'static str)>,
    ) -> acp_v2::CreateElicitationResponse {
        let content: IndexMap<String, acp_v2::ElicitationContentValue> = entries
            .into_iter()
            .map(|(key, value)| {
                (
                    key.to_string(),
                    acp_v2::ElicitationContentValue::String(value.to_string()),
                )
            })
            .collect();
        acp_v2::CreateElicitationResponse::new(acp_v2::ElicitationAction::Accept(
            acp_v2::ElicitationAcceptAction::new().content(content),
        ))
    }

    fn question(question: &str, options: &[&str], allow_free_text: bool) -> AskUserQuestion {
        AskUserQuestion {
            question: question.into(),
            options: options.iter().map(|option| option.to_string()).collect(),
            multi_select: false,
            allow_free_text,
        }
    }

    fn answers(output: Result<AskUserToolOutput, AskUserToolOutput>) -> Vec<Option<String>> {
        match output {
            Ok(AskUserToolOutput::Answered { answers }) => answers
                .into_iter()
                .map(|answer| answer.answer.map(|value| value.to_string()))
                .collect(),
            other => panic!("预期得到答案,实际得到 {other:?}"),
        }
    }

    #[gpui::test]
    async fn test_ask_user_returns_selected_option(cx: &mut TestAppContext) {
        let (event_stream, mut event_rx) = ToolCallEventStream::test();
        let tool_call_id = event_stream.tool_call_id().clone();
        let tool = Arc::new(AskUserTool);
        let task = cx.update(|cx| {
            tool.run(
                ToolInput::resolved(AskUserToolInput {
                    questions: vec![question("哪种方法?", &["方法 A", "方法 B"], false)],
                }),
                event_stream,
                cx,
            )
        });

        let request = event_rx.expect_elicitation().await;
        assert!(Arc::ptr_eq(&request.tool_call_id.0, &tool_call_id.0));
        assert!(request.schema.properties.contains_key("q01"));
        assert!(!request.schema.properties.contains_key("q01_other"));

        request
            .response
            .send(accept_with([("q01", "方法 B")]))
            .unwrap();

        assert_eq!(answers(task.await), [Some("方法 B".to_string())]);
    }

    #[gpui::test]
    async fn test_ask_user_multiple_questions(cx: &mut TestAppContext) {
        let (event_stream, mut event_rx) = ToolCallEventStream::test();
        let tool = Arc::new(AskUserTool);
        let task = cx.update(|cx| {
            tool.run(
                ToolInput::resolved(AskUserToolInput {
                    questions: vec![
                        question("语言?", &["Rust", "Go"], true),
                        question("名字?", &[], true),
                        question("饮品?", &["茶", "咖啡"], true),
                    ],
                }),
                event_stream,
                cx,
            )
        });

        let request = event_rx.expect_elicitation().await;
        let keys = request
            .schema
            .properties
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(keys, ["q01", "q01_other", "q02_other", "q03", "q03_other"]);

        request
            .response
            .send(accept_with([
                ("q01", "Rust"),
                ("q01_other", "Zig"),
                ("q02_other", "widget"),
            ]))
            .unwrap();

        assert_eq!(
            answers(task.await),
            [Some("Zig".to_string()), Some("widget".to_string()), None]
        );
    }

    #[gpui::test]
    async fn test_ask_user_cancel_is_an_error(cx: &mut TestAppContext) {
        let (event_stream, mut event_rx) = ToolCallEventStream::test();
        let tool = Arc::new(AskUserTool);
        let task = cx.update(|cx| {
            tool.run(
                ToolInput::resolved(AskUserToolInput {
                    questions: vec![question("继续?", &["是", "否"], false)],
                }),
                event_stream,
                cx,
            )
        });

        let request = event_rx.expect_elicitation().await;
        request
            .response
            .send(acp_v2::CreateElicitationResponse::new(
                acp_v2::ElicitationAction::Cancel,
            ))
            .unwrap();

        match task.await {
            Err(AskUserToolOutput::Error { error }) => {
                assert!(error.contains("跳过"), "得到:{error}");
            }
            other => panic!("预期得到错误,实际得到 {other:?}"),
        }
    }

    #[gpui::test]
    async fn test_ask_user_requires_options_or_free_text(cx: &mut TestAppContext) {
        let (event_stream, _event_rx) = ToolCallEventStream::test();
        let tool = Arc::new(AskUserTool);
        let result = cx
            .update(|cx| {
                tool.run(
                    ToolInput::resolved(AskUserToolInput {
                        questions: vec![question("继续?", &["仅一个"], false)],
                    }),
                    event_stream,
                    cx,
                )
            })
            .await;

        match result {
            Err(AskUserToolOutput::Error { error }) => {
                assert!(error.contains("at least two"), "得到:{error}");
            }
            other => panic!("预期得到错误,实际得到 {other:?}"),
        }
    }
}
