use std::cell::{Cell, RefCell};
use std::collections::VecDeque;

use hex_domain::{ChatAdapter, ChatId};

use super::*;

#[derive(Default)]
struct Peer {
    turns: RefCell<Vec<RecordedTurn>>,
    models: RefCell<VecDeque<Result<ModelTurn, ModelError>>>,
    seen: RefCell<Vec<Vec<ChatMessage>>>,
    attempts: Cell<u32>,
    failed: Cell<bool>,
    closed: Cell<bool>,
    turn_failures: Cell<usize>,
    record_failures: Cell<usize>,
    close_failures: Cell<usize>,
    tool_unavailable: bool,
    typing_fails: bool,
    post_fails: bool,
    stop_on_wait: bool,
    calls: RefCell<Vec<ToolCallId>>,
    replies: RefCell<Vec<(Conversation, MessageText)>>,
    waits: RefCell<Vec<Duration>>,
    events: RefCell<Vec<ChatEvent>>,
}

fn text(s: &str) -> MessageText {
    MessageText::parse(s).unwrap()
}

fn answer() -> ModelTurn {
    Turn::Answer {
        text: text("answer"),
        continuation: None,
    }
}

fn tools(names: &[&str]) -> ModelTurn {
    Turn::Tools {
        text: None,
        calls: ToolCalls::new(
            names
                .iter()
                .enumerate()
                .map(|(i, name)| ToolCall {
                    name: (*name).into(),
                    provider_id: format!("p{i}"),
                    arguments: format!(r#"{{"index":{i}}}"#),
                })
                .collect(),
        )
        .unwrap(),
        continuation: None,
    }
}

fn fault(remaining: &Cell<usize>) -> Result<(), LedgerError> {
    let left = remaining.get();
    if left == 0 {
        Ok(())
    } else {
        remaining.set(left - 1);
        Err(LedgerError::InUse)
    }
}

impl ConversationStore for Peer {
    fn load(&self, _: MessageId) -> Result<ChatProgress, LedgerError> {
        assert!(!self.closed.get());
        let turns = self.turns.borrow();
        let state = match (self.failed.get(), turns.last()) {
            (true, _) => ChatState::Replying(None),
            (_, Some(Turn::Answer { text, .. })) => ChatState::Replying(Some(text.clone())),
            _ => ChatState::Working {
                turns: turns.len() as u32,
                pending: turns.iter().enumerate().find_map(|(turn, entry)| {
                    let Turn::Tools { calls, .. } = entry else {
                        return None;
                    };
                    let (position, call) = calls
                        .as_slice()
                        .iter()
                        .enumerate()
                        .find(|(_, call)| call.outcome.is_none())?;
                    Some(PendingCall {
                        turn: turn as u32,
                        position: position as u32,
                        call: call.call.clone(),
                    })
                }),
            },
        };
        Ok(ChatProgress {
            attempts: self.attempts.get(),
            state,
        })
    }

    fn history(&self, _: MessageId) -> Result<Vec<ChatMessage>, LedgerError> {
        let mut history = vec![ChatMessage::Question(text("question"))];
        history.extend(self.turns.borrow().iter().cloned().map(ChatMessage::Turn));
        Ok(history)
    }

    fn count_attempt(&self, _: MessageId) -> Result<(), LedgerError> {
        self.attempts.set(self.attempts.get() + 1);
        Ok(())
    }

    fn record_turn(
        &self,
        _: MessageId,
        position: u32,
        turn: &ModelTurn,
    ) -> Result<(), LedgerError> {
        fault(&self.turn_failures)?;
        let mut turns = self.turns.borrow_mut();
        assert_eq!(position as usize, turns.len());
        turns.push(match turn {
            Turn::Answer { text, continuation } => Turn::Answer {
                text: text.clone(),
                continuation: continuation.clone(),
            },
            Turn::Tools {
                text,
                calls,
                continuation,
            } => Turn::Tools {
                text: text.clone(),
                continuation: continuation.clone(),
                calls: ToolCalls::new(
                    calls
                        .as_slice()
                        .iter()
                        .cloned()
                        .map(|call| RecordedCall {
                            call,
                            outcome: None,
                        })
                        .collect(),
                )
                .unwrap(),
            },
        });
        self.attempts.set(0);
        Ok(())
    }

    fn record_outcome(
        &self,
        _: MessageId,
        turn: u32,
        call: u32,
        outcome: &ToolOutcome,
    ) -> Result<(), LedgerError> {
        let mut turns = self.turns.borrow_mut();
        let Turn::Tools { calls, .. } = &mut turns[turn as usize] else {
            panic!("expected tools")
        };
        let mut recorded = calls.as_slice().to_vec();
        assert!(
            recorded[call as usize]
                .outcome
                .replace(outcome.clone())
                .is_none()
        );
        *calls = ToolCalls::new(recorded).unwrap();
        self.attempts.set(0);
        Ok(())
    }

    fn record_failure(&self, _: MessageId) -> Result<u32, LedgerError> {
        fault(&self.record_failures)?;
        self.failed.set(true);
        self.attempts.set(0);
        Ok(0)
    }

    fn close(&self, _: MessageId) -> Result<(), LedgerError> {
        fault(&self.close_failures)?;
        self.closed.set(true);
        Ok(())
    }
}

impl LanguageModel for Peer {
    fn turn(
        &self,
        history: &[ChatMessage],
        _: &[&ToolDescription],
    ) -> Result<ModelTurn, ModelError> {
        assert!(self.attempts.get() >= 1);
        self.seen.borrow_mut().push(history.to_vec());
        self.models
            .borrow_mut()
            .pop_front()
            .expect("unexpected model request")
    }
}

impl Tool for Peer {
    fn description(&self) -> &ToolDescription {
        static DESCRIPTION: ToolDescription = ToolDescription {
            name: "tool",
            description: "test",
            schema: "{}",
        };
        &DESCRIPTION
    }

    fn run(&self, id: ToolCallId, arguments: &str) -> Result<ToolOutcome, ToolUnavailable> {
        assert!(self.attempts.get() >= 1);
        self.calls.borrow_mut().push(id);
        if self.tool_unavailable {
            return Err(ToolUnavailable);
        }
        if arguments == r#"{"index":0}"# {
            Ok(ToolOutcome::Failed("business failure".into()))
        } else {
            let turns = self.turns.borrow();
            let Some(Turn::Tools { calls, .. }) = turns.last() else {
                panic!("expected tools")
            };
            assert_eq!(
                calls.as_slice()[0].outcome,
                Some(ToolOutcome::Failed("business failure".into()))
            );
            Ok(ToolOutcome::Succeeded("success".into()))
        }
    }
}

impl ChatChannel for Peer {
    fn typing(&self, _: &Conversation) -> Result<(), ChannelError> {
        if self.typing_fails {
            Err(ChannelError::Timeout)
        } else {
            Ok(())
        }
    }

    fn reply(&self, conversation: &Conversation, text: &MessageText) -> Result<(), ChannelError> {
        self.replies
            .borrow_mut()
            .push((conversation.clone(), text.clone()));
        if self.post_fails {
            Err(ChannelError::Status(404))
        } else {
            Ok(())
        }
    }
}

impl ChatRuntime for Peer {
    fn stopped(&self, wait: Duration) -> bool {
        if wait.is_zero() {
            return false;
        }
        self.waits.borrow_mut().push(wait);
        self.stop_on_wait
    }

    fn report(&self, event: ChatEvent) {
        self.events.borrow_mut().push(event);
    }
}

impl Peer {
    fn run(&self, models: impl IntoIterator<Item = Result<ModelTurn, ModelError>>) -> MessageId {
        self.models.borrow_mut().extend(models);
        let conversation = Conversation {
            adapter: ChatAdapter::new("slack"),
            workspace: ChatId::parse("T1").unwrap(),
            channel: ChatId::parse("D1").unwrap(),
            root: MessageTs::parse("1.2").unwrap(),
        };
        let id = MessageId::derive(&conversation, &conversation.root);
        AnswerChat::new(self, self, self, &[self], self).run(&ClaimedMessage {
            id,
            conversation: conversation.clone(),
        });
        assert!(self.models.borrow().is_empty());
        for (root, _) in &*self.replies.borrow() {
            assert_eq!(root, &conversation);
        }
        id
    }

    fn waits(&self) -> Vec<u64> {
        self.waits.borrow().iter().map(Duration::as_secs).collect()
    }

    fn assert_reply(&self, reply: &str) {
        let replies = self.replies.borrow();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].1.as_str(), reply);
        assert!(self.closed.get());
    }
}

#[test]
fn runs_ordered_calls_and_returns_business_and_unknown_tool_failures() {
    let peer = Peer::default();
    let id = peer.run([Ok(tools(&["tool", "tool", "unknown"])), Ok(answer())]);
    assert_eq!(
        *peer.calls.borrow(),
        [ToolCallId::derive(id, 0, 0), ToolCallId::derive(id, 0, 1)]
    );
    let seen = peer.seen.borrow();
    let ChatMessage::Turn(Turn::Tools { calls, .. }) = &seen[1][1] else {
        panic!("expected tools")
    };
    assert_eq!(
        calls
            .as_slice()
            .iter()
            .map(|call| call.outcome.as_ref().unwrap())
            .collect::<Vec<_>>(),
        [
            &ToolOutcome::Failed("business failure".into()),
            &ToolOutcome::Succeeded("success".into()),
            &ToolOutcome::Failed("This tool is not available.".into()),
        ]
    );
    peer.assert_reply("answer");
}

#[test]
fn unavailable_tool_retries_the_same_identity_four_times_then_apologizes() {
    let peer = Peer {
        tool_unavailable: true,
        ..Peer::default()
    };
    let id = peer.run([Ok(tools(&["tool"]))]);
    assert_eq!(*peer.calls.borrow(), [ToolCallId::derive(id, 0, 0); 4]);
    assert_eq!(peer.waits(), [1, 3, 9]);
    peer.assert_reply(FAILURE_REPLY);
}

#[test]
fn retries_each_retryable_model_error_and_not_terminal_errors() {
    for error in [
        ModelError::Timeout,
        ModelError::Transport,
        ModelError::RateLimited,
        ModelError::Unavailable { status: 503 },
    ] {
        let peer = Peer {
            typing_fails: true,
            ..Peer::default()
        };
        peer.run([Err(error), Ok(answer())]);
        assert_eq!(peer.waits(), [1]);
        assert_eq!(
            peer.events
                .borrow()
                .iter()
                .filter(|event| matches!(event, ChatEvent::TypingFailed(_)))
                .count(),
            2
        );
        peer.assert_reply("answer");
    }
    let peer = Peer::default();
    peer.run([Err(ModelError::InvalidResponse)]);
    assert!(peer.waits().is_empty());
    peer.assert_reply(FAILURE_REPLY);
}

#[test]
fn eight_tool_turns_or_exhausted_durable_attempts_end_the_loop() {
    let peer = Peer::default();
    peer.run((0..8).map(|_| Ok(tools(&["unknown"]))));
    peer.assert_reply(FAILURE_REPLY);

    let peer = Peer {
        attempts: Cell::new(4),
        ..Peer::default()
    };
    peer.run([]);
    assert!(peer.seen.borrow().is_empty());
    peer.assert_reply(FAILURE_REPLY);
}

#[test]
fn retries_the_unwritten_turn_without_reissuing_the_model_call() {
    let peer = Peer {
        turn_failures: Cell::new(3),
        ..Peer::default()
    };
    peer.run([Ok(answer())]);
    assert_eq!(peer.waits(), [1, 3, 9]);
    peer.assert_reply("answer");
}

#[test]
fn unrecordable_failure_posts_one_apology_then_only_repairs_storage() {
    let peer = Peer {
        turn_failures: Cell::new(4),
        record_failures: Cell::new(5),
        close_failures: Cell::new(4),
        ..Peer::default()
    };
    peer.run([Ok(answer())]);
    assert_eq!(peer.waits(), [1, 3, 9, 1, 3, 9, 30, 30, 1, 3, 9, 30]);
    assert!(peer.failed.get());
    peer.assert_reply(FAILURE_REPLY);
}

#[test]
fn terminal_post_failure_closes_and_never_switches_to_an_apology() {
    let peer = Peer {
        post_fails: true,
        close_failures: Cell::new(4),
        ..Peer::default()
    };
    peer.run([Ok(answer())]);
    assert_eq!(peer.waits(), [1, 3, 9, 30]);
    peer.assert_reply("answer");
}

#[test]
fn shutdown_during_backoff_leaves_the_message_open() {
    let peer = Peer {
        stop_on_wait: true,
        ..Peer::default()
    };
    peer.run([Err(ModelError::Timeout)]);
    assert_eq!(peer.waits(), [1]);
    assert_eq!(peer.attempts.get(), 1);
    assert!(!peer.closed.get());
    assert!(peer.replies.borrow().is_empty());
}

#[test]
fn tool_and_continuation_content_is_not_debugged() {
    let sensitive = "private payload";
    let turn = Turn::Tools {
        text: Some(text(sensitive)),
        continuation: Some(Continuation {
            format: sensitive.into(),
            data: sensitive.into(),
        }),
        calls: ToolCalls::new(vec![RecordedCall {
            call: ToolCall {
                provider_id: sensitive.into(),
                name: sensitive.into(),
                arguments: sensitive.into(),
            },
            outcome: Some(ToolOutcome::Failed(sensitive.into())),
        }])
        .unwrap(),
    };
    assert!(!format!("{turn:?}").contains(sensitive));
}
