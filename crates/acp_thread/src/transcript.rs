use super::*;

/// A closed conversation's display data, without its connection, project, buffers or responders.
pub struct ThreadTranscript {
    display_id: acp_v2::SessionId,
    parent_id: Option<acp_v2::SessionId>,
    title: Option<SharedString>,
    entries: Vec<AgentThreadEntry>,
    elicitations: ElicitationStore,
}

impl ThreadTranscript {
    pub fn capture(thread: &AcpThread, cx: &mut App) -> Self {
        let project = thread.project.read(cx);
        let languages = project.languages().clone();
        let path_style = project.path_style(cx);
        let display_id = acp_v2::SessionId::new(format!("transcript-{}", Uuid::new_v4()));
        // SessionMessage::side identifies outgoing messages by the displayed session's ID.
        let participant = |id: &acp_v2::SessionId| {
            if id == thread.session_id() { display_id.clone() } else { id.clone() }
        };
        // The live Markdown entities carry their renderer's list and selection state.
        let copy_message = |content: &MessageContent, prompt, cx: &mut App| {
            let mut copy = MessageContent::default();
            copy.replace_blocks(content.source_blocks.clone(), &languages, path_style, prompt, cx);
            copy
        };
        let mut elicitations = ElicitationStore::default();
        let mut entries = Vec::with_capacity(thread.entries.len());
        for entry in &thread.entries {
            entries.push(match entry {
                AgentThreadEntry::UserMessage(message) => AgentThreadEntry::UserMessage(UserMessage {
                    identity: message.identity.clone(),
                    client_id: None,
                    meta: None,
                    is_optimistic: false,
                    content: copy_message(&message.content, true, cx),
                    indented: message.indented,
                }),
                AgentThreadEntry::AssistantMessage(message) => {
                    let chunks = message.chunks.iter().map(|chunk| match chunk {
                        AssistantMessageChunk::Message { identity, block, .. } => AssistantMessageChunk::Message {
                            identity: identity.clone(), meta: None, block: copy_message(block, false, cx),
                        },
                        AssistantMessageChunk::Thought { identity, block, .. } => AssistantMessageChunk::Thought {
                            identity: identity.clone(), meta: None, block: copy_message(block, false, cx),
                        },
                    }).collect();
                    AgentThreadEntry::AssistantMessage(AssistantMessage {
                        chunks,
                        indented: message.indented,
                        is_subagent_output: message.is_subagent_output,
                    })
                }
                AgentThreadEntry::SessionMessage(message) => AgentThreadEntry::SessionMessage(SessionMessage {
                    identity: message.identity.clone(),
                    sender_session_id: message.sender_session_id.as_ref().map(participant),
                    recipient_session_id: message.recipient_session_id.as_ref().map(participant),
                    sender_message_id: message.sender_message_id.clone(),
                    recipient_message_id: message.recipient_message_id.clone(),
                    meta: None,
                    content: copy_message(&message.content, false, cx),
                }),
                AgentThreadEntry::ToolCall(call) => AgentThreadEntry::ToolCall(Self::copy_tool(call, &languages, cx)),
                AgentThreadEntry::ContextCompaction(compaction) => {
                    AgentThreadEntry::ContextCompaction(ContextCompaction {
                        id: compaction.id.clone(),
                        status: compaction.status.clone(),
                        error: compaction.error.as_ref().map(|error| {
                            let source = error.read(cx).source().clone();
                            cx.new(|cx| Markdown::new_deferred(source, None, cx))
                        }),
                        summary: copy_message(&compaction.summary, false, cx),
                        meta: None,
                    })
                }
                AgentThreadEntry::Elicitation(id) => {
                    if let Some((_, question)) = thread.elicitation(id) {
                        elicitations.elicitations.push(Elicitation {
                            id: id.clone(),
                            request: question.request.clone(),
                            v1_string_patterns: Default::default(),
                            status: match question.status {
                                ElicitationStatus::Accepted => ElicitationStatus::Accepted,
                                ElicitationStatus::Completed => ElicitationStatus::Completed,
                                ElicitationStatus::Declined => ElicitationStatus::Declined,
                                ElicitationStatus::Pending { .. } | ElicitationStatus::Canceled => ElicitationStatus::Canceled,
                            },
                        });
                    }
                    AgentThreadEntry::Elicitation(id.clone())
                }
            });
        }
        Self {
            display_id,
            parent_id: thread.parent_session_id.clone(),
            title: thread.title(),
            entries,
            elicitations,
        }
    }

    fn copy_tool(call: &ToolCall, languages: &Arc<LanguageRegistry>, cx: &mut App) -> ToolCall {
        let structured_content = call.structured_content.iter().map(|content| {
            // Terminals and diffs own processes or buffers. Keep their output, never the live handles.
            let block = match content {
                ToolCallContent::ContentBlock { block, .. } if block.image().is_some() => block.clone(),
                _ => {
                    let source = match content {
                        ToolCallContent::Terminal { terminal, .. } => {
                            let command = terminal.read(cx).command().read(cx).source();
                            format!("{command}\n\n{}", content.to_markdown(cx)).into()
                        }
                        ToolCallContent::Text { markdown, .. } => markdown.read(cx).source().clone(),
                        _ => content.to_markdown(cx).into(),
                    };
                    ContentBlock::from_markdown(cx.new(|cx| {
                        Markdown::new_deferred(source, Some(languages.clone()), cx)
                    }))
                }
            };
            ToolCallContent::ContentBlock { block, meta: None }
        }).collect();
        let mut copy = ToolCall {
            id: call.id.clone(),
            label: ToolCall::new_label(
                call.origin,
                call.effective_title(),
                call.tool_name.as_ref(),
                call.kind(),
                languages.clone(),
                cx,
            ),
            origin: call.origin,
            title: call.title.clone(),
            name: call.name.clone(),
            reported_kind: call.reported_kind.clone(),
            reported_status: call.reported_status.clone(),
            meta: None,
            structured_content,
            local_status: Some(call.status()),
            authorization: None,
            locations: call.locations.clone(),
            resolved_locations: Vec::new(),
            raw_input: call.raw_input.clone(),
            raw_output: call.raw_output.clone(),
            raw_output_content: None,
            advertises_cancel: false,
            tool_name: call.tool_name.clone(),
            subagent_session_info: None,
            subagent_batch: Vec::new(),
        };
        copy.update_raw_output_content(languages, cx);
        copy
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The new ID is local to this display, never registered with the agent.
    pub fn into_thread(
        self,
        connection: Rc<dyn AgentConnection>,
        project: Entity<Project>,
        cx: &mut Context<AcpThread>,
    ) -> AcpThread {
        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        let mut thread = AcpThread::new(
            self.parent_id,
            self.title,
            None,
            connection,
            project,
            action_log,
            self.display_id,
            watch::Receiver::constant(acp_v2::PromptCapabilities::new()),
            cx,
        );
        thread.submissions = SessionSubmissions::new(SubmissionTransport::AgentOwned);
        thread.replaying = true;
        thread.entries = self.entries;
        thread.elicitations = self.elicitations;
        for index in 0..thread.entries.len() {
            thread.claim_images(index, cx);
        }
        thread.claimed_entry_count = thread.entries.len();
        thread
    }
}
